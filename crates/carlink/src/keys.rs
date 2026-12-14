//! B.1 keys: the Pi's Ed25519 key, public-key text forms, kid, fingerprint,
//! `vin_h`, and the `actor` / `idem` helpers (SM computes those; the Pi has
//! them for vectors only). HMAC is written here by hand over sha2/sha1 0.11.

use std::fs::OpenOptions;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::encoding::{self, EncodingError, b64url_decode, b64url_encode, hex_lower};

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("random source failed")]
    Random,
    #[error("key file I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("key file must be a regular file with mode 0600 (found {0:o})")]
    Mode(u32),
    #[error("key file must be owned by the service user (root), found uid {0}")]
    Owner(u32),
    #[error("key file must not be a symlink, and its folder must not be group- or world-writable")]
    Unsafe,
    #[error("key file must hold exactly 32 bytes")]
    FileLength,
    #[error("This is a Sentry Mate key; paste the Pi key here")]
    IsSentryMateKey,
    #[error("This is a Sentry USB key; paste the Sentry Mate key here")]
    IsPiKey,
    #[error("This is not a valid key")]
    BadPrefix,
    #[error("This is not a valid key")]
    BadBase64,
    #[error("This is not a valid key")]
    BadLength,
    #[error("This is not a valid key")]
    NotAPoint,
    #[error("This is not a valid key")]
    NonCanonical,
    #[error("This is not a valid key")]
    Weak,
    #[error(transparent)]
    Value(#[from] EncodingError),
}

impl KeyError {
    /// The vectors' word for a refused key text or public key (`fp.json`).
    pub fn code(&self) -> &'static str {
        match self {
            KeyError::IsSentryMateKey => "is_sm_key",
            KeyError::IsPiKey => "is_pi_key",
            KeyError::BadPrefix => "bad_prefix",
            KeyError::BadBase64 => "bad_base64",
            KeyError::BadLength => "bad_length",
            KeyError::NotAPoint => "not_a_point",
            KeyError::NonCanonical => "non_canonical_key",
            KeyError::Weak => "weak_key",
            _ => "other",
        }
    }
}

/// B.1: a public key both sides may pin. Checked in this order: it decodes to a
/// point (`not_a_point`), its encoding is the one the point recompresses to
/// (`non_canonical_key`: y ≥ p, or x = 0 with the sign bit set), and it is not of
/// small order (`weak_key`). The decoding is `curve25519-dalek`'s.
pub fn check_public(b: &[u8; 32]) -> Result<VerifyingKey, KeyError> {
    let vk = VerifyingKey::from_bytes(b).map_err(|_| KeyError::NotAPoint)?;
    if vk.to_edwards().compress().to_bytes() != *b {
        return Err(KeyError::NonCanonical);
    }
    if vk.is_weak() {
        return Err(KeyError::Weak);
    }
    Ok(vk)
}

/// Which side a public key text belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRole {
    /// `smk1:`
    SentryMate,
    /// `spk1:`
    Pi,
}

impl KeyRole {
    pub fn prefix(self) -> &'static str {
        match self {
            KeyRole::SentryMate => "smk1:",
            KeyRole::Pi => "spk1:",
        }
    }
}

// ---------------------------------------------------------------- hashing

pub(crate) fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(h.finalize().as_slice());
    out
}

macro_rules! hmac_impl {
    ($name:ident, $hash:ty, $out:expr) => {
        /// RFC 2104 HMAC with a 64-byte block.
        pub fn $name(key: &[u8], msg: &[u8]) -> [u8; $out] {
            use sha2::Digest as _;
            const BLOCK: usize = 64;
            let mut k = Zeroizing::new([0u8; BLOCK]);
            if key.len() > BLOCK {
                let d = <$hash>::digest(key);
                k[..$out].copy_from_slice(d.as_slice());
            } else {
                k[..key.len()].copy_from_slice(key);
            }
            let mut ipad = Zeroizing::new([0x36u8; BLOCK]);
            let mut opad = Zeroizing::new([0x5cu8; BLOCK]);
            for i in 0..BLOCK {
                ipad[i] ^= k[i];
                opad[i] ^= k[i];
            }
            let mut inner = <$hash>::new();
            inner.update(&ipad[..]);
            inner.update(msg);
            let ih = inner.finalize();
            let mut outer = <$hash>::new();
            outer.update(&opad[..]);
            outer.update(ih.as_slice());
            let mut out = [0u8; $out];
            out.copy_from_slice(outer.finalize().as_slice());
            out
        }
    };
}

hmac_impl!(hmac_sha256, sha2::Sha256, 32);
hmac_impl!(hmac_sha1, sha1::Sha1, 20);

// ---------------------------------------------------------------- public keys

/// A raw 32-byte Ed25519 public key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PublicKey([u8; 32]);

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PublicKey(kid={})", self.kid())
    }
}

impl PublicKey {
    /// From raw bytes, through [`check_public`].
    pub fn from_bytes(b: [u8; 32]) -> Result<Self, KeyError> {
        check_public(&b)?;
        Ok(PublicKey(b))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// `smk1:` / `spk1:` + base64url(32 bytes). A text with the other side's
    /// prefix is its own error (B.1). Strict (B.1a): no whitespace anywhere, so
    /// the stored `sm_pub` and the signed `rotate-key` `new_pub` have one form.
    pub fn parse_text(s: &str, want: KeyRole) -> Result<Self, KeyError> {
        let Some(rest) = s.strip_prefix(want.prefix()) else {
            return Err(if s.starts_with(KeyRole::SentryMate.prefix()) {
                KeyError::IsSentryMateKey
            } else if s.starts_with(KeyRole::Pi.prefix()) {
                KeyError::IsPiKey
            } else {
                KeyError::BadPrefix
            });
        };
        let raw = b64url_decode(rest).map_err(|_| KeyError::BadBase64)?;
        let arr: [u8; 32] = raw.as_slice().try_into().map_err(|_| KeyError::BadLength)?;
        PublicKey::from_bytes(arr)
    }

    /// The local pairing dialog's paste field: ASCII whitespace around the text
    /// (a copied line break) is cut, then [`PublicKey::parse_text`] applies.
    /// Never used for wire or stored values.
    pub fn parse_pasted(s: &str, want: KeyRole) -> Result<Self, KeyError> {
        Self::parse_text(s.trim_matches(|c: char| c.is_ascii_whitespace()), want)
    }

    pub fn to_text(&self, role: KeyRole) -> String {
        format!("{}{}", role.prefix(), b64url_encode(&self.0))
    }

    /// Lowercase hex of the first 8 bytes of SHA-256(pub).
    pub fn kid(&self) -> String {
        hex_lower(&sha256(&[&self.0])[..8])
    }

    /// base32 (RFC 4648, upper case, no padding) of the first 20 bytes of
    /// SHA-256("sentrymate-carlink-fp" ‖ 0x00 ‖ pub), as 8 groups of 4 joined by `-`.
    pub fn fingerprint(&self) -> String {
        let h = sha256(&[b"sentrymate-carlink-fp", &[0], &self.0]);
        let b32 = data_encoding::BASE32_NOPAD.encode(&h[..20]);
        let groups: Vec<&str> = (0..8).map(|i| &b32[i * 4..i * 4 + 4]).collect();
        groups.join("-")
    }

    /// RFC 8032 strict verification (`verify_strict` only, never `verify`).
    pub fn verify_strict(&self, msg: &[u8], sig: &[u8; 64]) -> bool {
        let Ok(vk) = VerifyingKey::from_bytes(&self.0) else {
            return false;
        };
        let sig = Signature::from_bytes(sig);
        vk.verify_strict(msg, &sig).is_ok()
    }
}

// ---------------------------------------------------------------- the Pi key

/// The Pi's signing key. The seed is zeroized on drop; `Debug` prints only the kid.
pub struct PiKey {
    sk: SigningKey,
}

impl std::fmt::Debug for PiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PiKey(kid={})", self.public().kid())
    }
}

impl PiKey {
    /// A new key from the OS random source.
    pub fn generate() -> Result<Self, KeyError> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut seed[..]).map_err(|_| KeyError::Random)?;
        Ok(Self::from_seed(&seed))
    }

    /// From a fixed seed (vectors and tests).
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        PiKey { sk: SigningKey::from_bytes(seed) }
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.sk.verifying_key().to_bytes())
    }

    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        self.sk.sign(msg).to_bytes()
    }

    /// Load the 32-byte seed file. Refuses (never fixes) a symlink, a file that
    /// is not a regular file with mode 0600 owned by this process's user (root
    /// on the Pi, B.1), a file that is not exactly 32 bytes, and a folder that is
    /// group- or world-writable. The checks run on the opened descriptor
    /// (`O_NOFOLLOW`, then `fstat`), so the path cannot be swapped in between.
    pub fn load(path: &Path) -> Result<Self, KeyError> {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if std::fs::metadata(parent)?.mode() & 0o022 != 0 {
            return Err(KeyError::Unsafe);
        }
        let mut f = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) {
            Ok(f) => f,
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(KeyError::Unsafe),
            Err(e) => return Err(e.into()),
        };
        let meta = f.metadata()?;
        let mode = meta.mode() & 0o7777;
        if !meta.file_type().is_file() || mode != 0o600 {
            return Err(KeyError::Mode(mode));
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(KeyError::Owner(meta.uid()));
        }
        if meta.len() != 32 {
            return Err(KeyError::FileLength);
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        f.read_exact(&mut seed[..])?;
        let mut extra = [0u8; 1];
        if f.read(&mut extra)? != 0 {
            return Err(KeyError::FileLength);
        }
        Ok(Self::from_seed(&seed))
    }

    /// Load the key, or create it (O_EXCL, mode 0600, fsync, then fsync the
    /// directory) when the file does not exist.
    pub fn load_or_create(path: &Path) -> Result<Self, KeyError> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => return Self::load(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let key = Self::generate()?;
        let seed = Zeroizing::new(key.sk.to_bytes());
        let mut f = match OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
            Ok(f) => f,
            // Lost a race with another creator: use theirs.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Self::load(path),
            Err(e) => return Err(e.into()),
        };
        f.write_all(&seed[..])?;
        f.sync_all()?;
        drop(f);
        crate::fsutil::fsync_parent(path)?;
        Ok(key)
    }
}

// ---------------------------------------------------------------- derived ids

/// `vin_h` = lowercase hex of the first 8 bytes of
/// SHA-256("sentrymate-vin" ‖ 0x00 ‖ VIN), VIN trimmed and upper case.
pub fn vin_h(vin: &str) -> Result<String, KeyError> {
    let v = encoding::canonical_vin(vin)?;
    Ok(hex_lower(&sha256(&[b"sentrymate-vin", &[0], v.as_bytes()])[..8]))
}

/// SM's `actor`: `u-` + hex of the first 6 bytes of
/// HMAC-SHA256(secret, "sentrymate-actor" ‖ 0x00 ‖ account id decimal).
pub fn actor(secret: &[u8; 32], account_id: u64) -> String {
    let mut msg = b"sentrymate-actor\0".to_vec();
    msg.extend_from_slice(account_id.to_string().as_bytes());
    format!("u-{}", hex_lower(&hmac_sha256(secret, &msg)[..6]))
}

/// SM's `idem`: hex of the first 16 bytes of SHA-256("sentrymate-idem" ‖ 0 ‖
/// account id ‖ 0 ‖ car slug ‖ 0 ‖ Idempotency-Key).
pub fn idem(account_id: u64, car: &str, idempotency_key: &str) -> Result<String, KeyError> {
    if !encoding::is_car_slug(car) {
        return Err(KeyError::Value(EncodingError::CarSlug));
    }
    if !encoding::is_idempotency_key(idempotency_key) {
        return Err(KeyError::Value(EncodingError::IdempotencyKey));
    }
    Ok(idem_hash(account_id, car, idempotency_key))
}

/// The `idem` hash without the shape checks (the vectors hash a key SM's HTTP
/// layer would refuse too, with `key_format_ok: false`).
pub fn idem_hash(account_id: u64, car: &str, idempotency_key: &str) -> String {
    let acct = account_id.to_string();
    let h = sha256(&[
        b"sentrymate-idem",
        &[0],
        acct.as_bytes(),
        &[0],
        car.as_bytes(),
        &[0],
        idempotency_key.as_bytes(),
    ]);
    hex_lower(&h[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::parse_hex_lower;

    fn unhex(s: &str) -> Vec<u8> {
        parse_hex_lower(s, s.len() / 2).unwrap()
    }

    #[test]
    fn hmac_sha256_rfc4231() {
        // Test cases 1, 2, 6 and 7.
        let cases: &[(Vec<u8>, Vec<u8>, &str)] = &[
            (vec![0x0b; 20], b"Hi There".to_vec(),
             "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"),
            (b"Jefe".to_vec(), b"what do ya want for nothing?".to_vec(),
             "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"),
            (vec![0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First".to_vec(),
             "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"),
            (vec![0xaa; 131],
             b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.".to_vec(),
             "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"),
        ];
        for (k, m, want) in cases {
            assert_eq!(hex_lower(&hmac_sha256(k, m)), *want);
        }
    }

    #[test]
    fn hmac_sha1_rfc2202() {
        let cases: &[(Vec<u8>, Vec<u8>, &str)] = &[
            (vec![0x0b; 20], b"Hi There".to_vec(), "b617318655057264e28bc0b6fb378c8ef146be00"),
            (b"Jefe".to_vec(), b"what do ya want for nothing?".to_vec(),
             "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"),
            (vec![0xaa; 20], vec![0xdd; 50], "125d7342b9ac11cd91a39af48aa17b4f63f175d3"),
            (vec![0xaa; 80], b"Test Using Larger Than Block-Size Key - Hash Key First".to_vec(),
             "aa4ae5e15272d00e95705637ce8a3b55ed402112"),
            (vec![0xaa; 80],
             b"Test Using Larger Than Block-Size Key and Larger Than One Block-Size Data".to_vec(),
             "e8e99d0f45237d786d6bbaa7965c7808bbff1a91"),
        ];
        for (k, m, want) in cases {
            assert_eq!(hex_lower(&hmac_sha1(k, m)), *want);
        }
    }

    #[test]
    fn rfc8032_test1() {
        let seed: [u8; 32] = unhex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
            .try_into()
            .unwrap();
        let k = PiKey::from_seed(&seed);
        assert_eq!(
            hex_lower(k.public().as_bytes()),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
        let sig = k.sign(b"");
        assert_eq!(
            hex_lower(&sig),
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        );
        assert!(k.public().verify_strict(b"", &sig));
        assert!(!k.public().verify_strict(b"x", &sig));
    }

    #[test]
    fn text_forms() {
        let k = PiKey::from_seed(&[1; 32]).public();
        let t = k.to_text(KeyRole::Pi);
        assert!(t.starts_with("spk1:"));
        assert_eq!(t.len(), 5 + 43);
        assert_eq!(PublicKey::parse_text(&t, KeyRole::Pi).unwrap(), k);
        assert!(matches!(PublicKey::parse_text(&t, KeyRole::SentryMate), Err(KeyError::IsPiKey)));
        let s = k.to_text(KeyRole::SentryMate);
        assert!(matches!(PublicKey::parse_text(&s, KeyRole::Pi), Err(KeyError::IsSentryMateKey)));
        assert!(matches!(PublicKey::parse_text("xyz1:AAAA", KeyRole::Pi), Err(KeyError::BadPrefix)));
        assert!(matches!(PublicKey::parse_text("spk1:AAAA", KeyRole::Pi), Err(KeyError::BadLength)));
        assert!(matches!(PublicKey::parse_text(&format!("{t}="), KeyRole::Pi), Err(KeyError::BadBase64)));
        // B.1a: no whitespace, not even around the text; only the paste field trims (ASCII only).
        assert!(matches!(PublicKey::parse_text(&format!("{t}\n"), KeyRole::Pi), Err(KeyError::BadBase64)));
        assert!(matches!(PublicKey::parse_text(&format!(" {t}"), KeyRole::Pi), Err(KeyError::BadPrefix)));
        assert_eq!(PublicKey::parse_pasted(&format!(" {t}\r\n"), KeyRole::Pi).unwrap(), k);
        assert!(PublicKey::parse_pasted(&format!("\u{a0}{t}"), KeyRole::Pi).is_err());
        // The identity point is of small order.
        let mut id = [0u8; 32];
        id[0] = 1;
        assert!(matches!(PublicKey::from_bytes(id), Err(KeyError::Weak)));
    }

    #[test]
    fn kid_fp_shapes() {
        let k = PiKey::from_seed(&[1; 32]).public();
        assert_eq!(k.kid().len(), 16);
        let fp = k.fingerprint();
        assert_eq!(fp.len(), 32 + 7);
        assert_eq!(fp.split('-').count(), 8);
        assert!(fp.chars().all(|c| c == '-' || c.is_ascii_uppercase() || ('2'..='7').contains(&c)));
        assert_eq!(format!("{:?}", PiKey::from_seed(&[1; 32])), format!("PiKey(kid={})", k.kid()));
    }

    #[test]
    fn vin_and_ids() {
        let a = vin_h(" 5yj3e1ea7kf000001 ").unwrap();
        assert_eq!(a, vin_h("5YJ3E1EA7KF000001").unwrap());
        assert_eq!(a.len(), 16);
        assert!(vin_h("SHORT").is_err());
        let act = actor(&[7; 32], 42);
        assert!(crate::encoding::is_actor(&act));
        let i = idem(42, "c1", "abcdefghijklmnop").unwrap();
        assert!(crate::encoding::is_idem(&i));
        assert!(idem(42, "c1", "short").is_err());
    }

    #[test]
    fn key_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pi.key");
        let k1 = PiKey::load_or_create(&p).unwrap();
        let meta = std::fs::metadata(&p).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.len(), 32);
        let k2 = PiKey::load_or_create(&p).unwrap();
        assert_eq!(k1.public(), k2.public());
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(PiKey::load(&p), Err(KeyError::Mode(0o644))));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Wrong length.
        let q = dir.path().join("short.key");
        std::fs::File::create(&q).unwrap();
        std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(PiKey::load(&q), Err(KeyError::FileLength)));
        // Symlink refused.
        let l = dir.path().join("link.key");
        std::os::unix::fs::symlink(&p, &l).unwrap();
        assert!(matches!(PiKey::load(&l), Err(KeyError::Unsafe)));
        // A group- or world-writable folder is refused.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(PiKey::load(&p), Err(KeyError::Unsafe)));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(PiKey::load(&p).is_ok());
    }

    /// B.1 "root-owned": a 0600 seed file owned by another user is refused.
    #[test]
    fn key_file_owner() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pi.key");
        PiKey::load_or_create(&p).unwrap();
        // SAFETY: no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            // chown needs root; the owner check itself is the same comparison.
            return;
        }
        std::os::unix::fs::chown(&p, Some(1000), Some(1000)).unwrap();
        assert!(matches!(PiKey::load(&p), Err(KeyError::Owner(1000))));
        assert!(PiKey::load_or_create(&p).is_err());
    }
}
