//! Hybrid release signatures: Ed25519 + ML-DSA-65 (FIPS 204).
//!
//! A release carries `SHA256SUMS` (`<sha256>  <name>` per line: the release
//! files, and `src/<path>` for the repository files the Pi installs from the
//! release) and `SHA256SUMS.sig`. The signature file holds both signatures;
//! **both** must verify, so a forgery needs to break Ed25519 *and* ML-DSA.
//!
//! Text formats, so keys fit in a GitHub secret or variable:
//! - secret key: `SUSB-SK1:` + hex(Ed25519 seed (32) ‖ ML-DSA-65 seed (32));
//! - public key: `SUSB-PK1:` + hex(Ed25519 public key (32) ‖ ML-DSA-65
//!   verifying key (1952));
//! - signature file: JSON `{"version":1,"key_id","ed25519","ml_dsa_65"}`,
//!   signatures in hex, `key_id` the first 16 hex digits of SHA-256(public key).
//!
//! The signed message is `MESSAGE_PREFIX` followed by the manifest bytes, so a
//! signature can't be replayed as anything else.

use std::collections::BTreeMap;
use std::fmt;

use ml_dsa::signature::SignatureEncoding;
use ml_dsa::{Generate, KeyExport, KeyInit, Keypair, MlDsa65, Signer, Verifier};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

const SK_PREFIX: &str = "SUSB-SK1:";
const PK_PREFIX: &str = "SUSB-PK1:";
const MESSAGE_PREFIX: &[u8] = b"sentryusb release manifest v1\n";
const ED_PK_LEN: usize = 32;
const MLDSA_VK_LEN: usize = 1952;

#[derive(Debug, PartialEq, Eq)]
pub enum SignError {
    BadSecretKey,
    BadPublicKey,
    BadSignatureFile(String),
    WrongKey { expected: String, found: String },
    Ed25519Invalid,
    MlDsaInvalid,
}

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignError::BadSecretKey => write!(f, "the signing key isn't a valid Sentry USB release key"),
            SignError::BadPublicKey => write!(f, "the release public key isn't valid"),
            SignError::BadSignatureFile(why) => write!(f, "the release signature file is invalid: {why}"),
            SignError::WrongKey { expected, found } => {
                write!(f, "the release is signed with key {found}, not this device's release key {expected}")
            }
            SignError::Ed25519Invalid => write!(f, "the release's Ed25519 signature doesn't match"),
            SignError::MlDsaInvalid => write!(f, "the release's ML-DSA-65 (post-quantum) signature doesn't match"),
        }
    }
}

impl std::error::Error for SignError {}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn sha256(b: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, b).as_ref().to_vec()
}

/// The short id shown for a public key: first 16 hex digits of its SHA-256.
pub fn key_id(public_key: &str) -> Result<String, SignError> {
    let raw = parse_public(public_key)?;
    Ok(to_hex(&sha256(&raw))[..16].to_string())
}

/// A new key pair: (secret key, public key), both as text.
pub fn generate() -> (String, String) {
    let rng = ring::rand::SystemRandom::new();
    let mut ed_seed = [0u8; 32];
    ring::rand::SecureRandom::fill(&rng, &mut ed_seed).expect("system random");
    let ml = ml_dsa::SigningKey::<MlDsa65>::generate();
    let ml_seed = ml.to_bytes();
    let mut sk = ed_seed.to_vec();
    sk.extend_from_slice(ml_seed.as_slice());
    let secret = format!("{SK_PREFIX}{}", to_hex(&sk));
    let public = public_from_secret(&secret).expect("fresh key");
    (secret, public)
}

struct Secret {
    ed: Ed25519KeyPair,
    ml: ml_dsa::SigningKey<MlDsa65>,
}

fn parse_secret(secret: &str) -> Result<Secret, SignError> {
    let raw = secret.trim().strip_prefix(SK_PREFIX).and_then(from_hex).ok_or(SignError::BadSecretKey)?;
    if raw.len() != 64 {
        return Err(SignError::BadSecretKey);
    }
    let ed = Ed25519KeyPair::from_seed_unchecked(&raw[..32]).map_err(|_| SignError::BadSecretKey)?;
    let seed = ml_dsa::Seed::try_from(&raw[32..]).map_err(|_| SignError::BadSecretKey)?;
    let ml = ml_dsa::SigningKey::<MlDsa65>::new(&seed);
    Ok(Secret { ed, ml })
}

/// The public key belonging to a secret key.
pub fn public_from_secret(secret: &str) -> Result<String, SignError> {
    let s = parse_secret(secret)?;
    let mut pk = s.ed.public_key().as_ref().to_vec();
    pk.extend_from_slice(s.ml.verifying_key().to_bytes().as_slice());
    Ok(format!("{PK_PREFIX}{}", to_hex(&pk)))
}

fn parse_public(public: &str) -> Result<Vec<u8>, SignError> {
    let raw = public.trim().strip_prefix(PK_PREFIX).and_then(from_hex).ok_or(SignError::BadPublicKey)?;
    if raw.len() != ED_PK_LEN + MLDSA_VK_LEN {
        return Err(SignError::BadPublicKey);
    }
    Ok(raw)
}

fn message(manifest: &[u8]) -> Vec<u8> {
    let mut m = MESSAGE_PREFIX.to_vec();
    m.extend_from_slice(manifest);
    m
}

/// Sign a manifest; returns the signature file's JSON.
pub fn sign(secret: &str, manifest: &[u8]) -> Result<String, SignError> {
    let s = parse_secret(secret)?;
    let msg = message(manifest);
    let ed_sig = s.ed.sign(&msg);
    let ml_sig = s.ml.sign(&msg);
    let public = public_from_secret(secret)?;
    Ok(format!(
        "{{\"version\":1,\"key_id\":\"{}\",\"ed25519\":\"{}\",\"ml_dsa_65\":\"{}\"}}\n",
        key_id(&public)?,
        to_hex(ed_sig.as_ref()),
        to_hex(&ml_sig.to_bytes())
    ))
}

fn json_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":");
    let rest = json[json.find(&pat)? + pat.len()..].trim_start();
    if let Some(r) = rest.strip_prefix('"') {
        return Some(&r[..r.find('"')?]);
    }
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Some(rest[..end].trim())
}

/// Check a manifest against its signature file with the given public key.
/// Both the Ed25519 and the ML-DSA-65 signature must verify.
pub fn verify(public: &str, manifest: &[u8], signature_json: &str) -> Result<(), SignError> {
    let raw = parse_public(public)?;
    let bad = |why: &str| SignError::BadSignatureFile(why.to_string());
    if json_field(signature_json, "version") != Some("1") {
        return Err(bad("unknown version"));
    }
    let expected = key_id(public)?;
    let found = json_field(signature_json, "key_id").ok_or_else(|| bad("no key_id"))?.to_string();
    if found != expected {
        return Err(SignError::WrongKey { expected, found });
    }
    let ed_sig = json_field(signature_json, "ed25519").and_then(from_hex).ok_or_else(|| bad("no Ed25519 signature"))?;
    let ml_sig = json_field(signature_json, "ml_dsa_65").and_then(from_hex).ok_or_else(|| bad("no ML-DSA-65 signature"))?;
    let msg = message(manifest);
    UnparsedPublicKey::new(&ED25519, &raw[..ED_PK_LEN])
        .verify(&msg, &ed_sig)
        .map_err(|_| SignError::Ed25519Invalid)?;
    let vk_bytes = ml_dsa::EncodedVerifyingKey::<MlDsa65>::try_from(&raw[ED_PK_LEN..]).map_err(|_| SignError::BadPublicKey)?;
    let vk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&vk_bytes);
    let sig = ml_dsa::Signature::<MlDsa65>::try_from(ml_sig.as_slice()).map_err(|_| SignError::MlDsaInvalid)?;
    vk.verify(&msg, &sig).map_err(|_| SignError::MlDsaInvalid)
}

/// A parsed `SHA256SUMS`: name → lowercase hex SHA-256.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Manifest(pub BTreeMap<String, String>);

impl Manifest {
    /// `sha256sum` output: `<64 hex>  <name>` (a `*` before the name, binary
    /// mode, is accepted). Malformed lines are an error.
    pub fn parse(text: &str) -> Result<Manifest, String> {
        let mut m = BTreeMap::new();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let (hash, name) = line.split_once("  ").or_else(|| line.split_once(" *")).ok_or_else(|| format!("line {}: not `<sha256>  <name>`", i + 1))?;
            let hash = hash.trim().to_ascii_lowercase();
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("line {}: bad SHA-256", i + 1));
            }
            let name = name.trim_start_matches('*').to_string();
            if name.is_empty() || m.insert(name.clone(), hash).is_some() {
                return Err(format!("line {}: empty or repeated name", i + 1));
            }
        }
        Ok(Manifest(m))
    }

    pub fn hash_of(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Check bytes against the listed hash for `name`.
    pub fn check(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let want = self.hash_of(name).ok_or_else(|| format!("{name} isn't in the release's signed file list"))?;
        let got = to_hex(&sha256(bytes));
        if got == want { Ok(()) } else { Err(format!("{name} doesn't match the release's signed file list")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &[u8] = b"0000000000000000000000000000000000000000000000000000000000000000  sentryusb-linux-arm64-a72\n";

    #[test]
    fn a_signed_manifest_verifies() {
        let (sk, pk) = generate();
        assert!(sk.starts_with(SK_PREFIX) && pk.starts_with(PK_PREFIX));
        assert_eq!(public_from_secret(&sk).unwrap(), pk);
        let sig = sign(&sk, MANIFEST).unwrap();
        verify(&pk, MANIFEST, &sig).unwrap();
        // Deterministic for a given key and manifest.
        assert_eq!(sign(&sk, MANIFEST).unwrap(), sig);
    }

    #[test]
    fn a_changed_manifest_fails() {
        let (sk, pk) = generate();
        let sig = sign(&sk, MANIFEST).unwrap();
        let mut other = MANIFEST.to_vec();
        other[0] = b'1';
        assert_eq!(verify(&pk, &other, &sig), Err(SignError::Ed25519Invalid));
    }

    #[test]
    fn another_key_is_refused() {
        let (sk, _) = generate();
        let (_, pk2) = generate();
        let sig = sign(&sk, MANIFEST).unwrap();
        assert!(matches!(verify(&pk2, MANIFEST, &sig), Err(SignError::WrongKey { .. })));
    }

    #[test]
    fn both_signatures_are_required() {
        let (sk, pk) = generate();
        let sig = sign(&sk, MANIFEST).unwrap();
        // Corrupt only the ML-DSA signature: Ed25519 alone isn't enough.
        let ml = json_field(&sig, "ml_dsa_65").unwrap().to_string();
        let mut bad = ml.clone().into_bytes();
        bad[100] = if bad[100] == b'0' { b'1' } else { b'0' };
        let forged = sig.replace(&ml, std::str::from_utf8(&bad).unwrap());
        assert_eq!(verify(&pk, MANIFEST, &forged), Err(SignError::MlDsaInvalid));
        // And the other way round.
        let ed = json_field(&sig, "ed25519").unwrap().to_string();
        let mut bad = ed.clone().into_bytes();
        bad[10] = if bad[10] == b'0' { b'1' } else { b'0' };
        let forged = sig.replace(&ed, std::str::from_utf8(&bad).unwrap());
        assert_eq!(verify(&pk, MANIFEST, &forged), Err(SignError::Ed25519Invalid));
    }

    #[test]
    fn malformed_inputs_are_errors_not_panics() {
        let (sk, pk) = generate();
        assert_eq!(public_from_secret("SUSB-SK1:zz"), Err(SignError::BadSecretKey));
        assert_eq!(key_id("nope"), Err(SignError::BadPublicKey));
        assert!(verify(&pk, MANIFEST, "{}").is_err());
        assert!(verify(&pk, MANIFEST, "not json").is_err());
        let _ = sk;
    }

    #[test]
    fn manifests_parse_and_check_files() {
        let text = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  empty.bin\n\
                    E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855 *src/run/x\n";
        let m = Manifest::parse(text).unwrap();
        assert_eq!(m.0.len(), 2);
        m.check("empty.bin", b"").unwrap();
        m.check("src/run/x", b"").unwrap();
        assert!(m.check("empty.bin", b"x").is_err());
        assert!(m.check("missing", b"").is_err());
        assert!(Manifest::parse("abc  x").is_err());
        assert!(Manifest::parse("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  a\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  a").is_err());
    }
}
