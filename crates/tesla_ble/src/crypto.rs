//! Tesla vehicle-command crypto primitives: the ECDH-derived session
//! key.
//!
//! Key derivation per Tesla's vehicle-command spec
//! (`pkg/protocol/protocol/session.go`):
//!
//! 1. ECDH: own private scalar × vehicle ephemeral public key → shared
//!    point; take the 32-byte X coordinate.
//! 2. SHA-1(X), first 16 bytes.
//! 3. That 16-byte value is the AES-128 session key for
//!    `AES_GCM_PERSONALIZED` signatures.
//!
//! SHA-1 is intentional and matches Tesla's spec — it's a KDF hash here,
//! not collision-sensitive. Don't "upgrade" to SHA-256 unless Tesla
//! changes the wire format, or every command fails to decrypt.

use anyhow::{Context, Result};
use p256::PublicKey;
use p256::SecretKey;
use p256::ecdh::diffie_hellman;
use sha1::{Digest, Sha1};

/// Length of the derived AES-GCM session key in bytes (AES-128).
pub const SESSION_KEY_LEN: usize = 16;

/// The 16-byte symmetric session key derived from an ECDH exchange
/// with one Tesla vehicle domain.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionKey(pub [u8; SESSION_KEY_LEN]);

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Don't log the full key to journals; show length only.
        write!(f, "SessionKey({} bytes)", self.0.len())
    }
}

impl SessionKey {
    pub fn as_bytes(&self) -> &[u8; SESSION_KEY_LEN] {
        &self.0
    }
}

/// Derive the AES-128-GCM session key for one Tesla domain.
///
/// `our_secret` is the user's BLE private key (loaded from
/// `/root/.ble/key_private.pem`). `vehicle_pubkey_sec1` is the 65-byte
/// uncompressed SEC1 public key the car returned in its `SessionInfo`
/// response (`0x04 || X(32) || Y(32)`).
///
/// Errors:
/// * vehicle pubkey doesn't decode as a valid P-256 point (car sent
///   garbage or we got the wrong domain's session-info back)
/// * ECDH multiplication produces the point at infinity (shouldn't
///   happen with valid inputs but the p256 crate flags it)
pub fn derive_session_key(
    our_secret: &SecretKey,
    vehicle_pubkey_sec1: &[u8],
) -> Result<SessionKey> {
    let vehicle_pub = PublicKey::from_sec1_bytes(vehicle_pubkey_sec1)
        .context("decode vehicle SEC1 public key")?;
    // diffie_hellman gives us the shared secret as a SharedSecret
    // newtype around the X coordinate. raw_secret_bytes() exposes the
    // 32 raw bytes we need to hash.
    let shared = diffie_hellman(our_secret.to_nonzero_scalar(), vehicle_pub.as_affine());
    let x_bytes = shared.raw_secret_bytes();

    // SHA-1 of the X coordinate, truncated to 16 bytes = AES-128 key.
    let mut hasher = Sha1::new();
    hasher.update(x_bytes);
    let digest = hasher.finalize();

    let mut key = [0u8; SESSION_KEY_LEN];
    key.copy_from_slice(&digest[..SESSION_KEY_LEN]);
    Ok(SessionKey(key))
}

/// HMAC-SHA256 over the concatenation of `parts` (RFC 2104). Written
/// out over `sha2` so the BLE crate needs no extra dependency.
fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    use sha2::Sha256;
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let d: [u8; 32] = Sha256::digest(key).into();
        k[..32].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    for p in parts {
        inner.update(p);
    }
    let inner: [u8; 32] = inner.finalize().into();
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner);
    outer.finalize().into()
}

/// Label Tesla uses to derive the SessionInfo-authentication subkey
/// (`labelSessionInfo` in vehicle-command `internal/authentication`).
const LABEL_SESSION_INFO: &[u8] = b"session info";
/// Metadata TLV tags (signatures.proto `Tag`).
const TAG_SIGNATURE_TYPE: u8 = 0;
const TAG_PERSONALIZATION: u8 = 2;
const TAG_CHALLENGE: u8 = 6;
const TAG_END: u8 = 0xff;
/// `SIGNATURE_TYPE_HMAC` (not HMAC_PERSONALIZED = 8).
const SIGNATURE_TYPE_HMAC: u8 = 6;

/// The tag the car attaches to a SessionInfo
/// (`RoutableMessage.signature_data.session_info_tag.tag`), recomputed
/// the way Tesla's reference does (`NativeSession.SessionInfoHMAC`):
///
/// ```text
/// subkey = HMAC-SHA256(K, "session info")
/// tag    = HMAC-SHA256(subkey,
///            TLV(SIGNATURE_TYPE, [HMAC=6]) || TLV(PERSONALIZATION, VIN)
///            || TLV(CHALLENGE, challenge) || 0xFF || encoded SessionInfo)
/// ```
///
/// `K` is the 16-byte ECDH session key, `VIN` the raw ASCII VIN, the
/// challenge the request UUID the car answered (the TLV is left out
/// when there is none, as Go's `metadata.Add(nil)` does), and
/// `encoded_info` the SessionInfo bytes exactly as received.
///
/// None when a metadata value is longer than a TLV can carry (255
/// bytes): the reference's `metadata.Add` refuses such a field
/// (`ErrMetadataFieldTooLong`) rather than truncating it, which would
/// make two different inputs hash alike.
pub fn session_info_hmac(
    key: &SessionKey,
    vin: &[u8],
    challenge: Option<&[u8]>,
    encoded_info: &[u8],
) -> Option<[u8; 32]> {
    fn tlv(meta: &mut Vec<u8>, tag: u8, value: &[u8]) -> Option<()> {
        let len = u8::try_from(value.len()).ok()?;
        meta.push(tag);
        meta.push(len);
        meta.extend_from_slice(value);
        Some(())
    }
    let mut meta = Vec::with_capacity(8 + vin.len() + 16);
    tlv(&mut meta, TAG_SIGNATURE_TYPE, &[SIGNATURE_TYPE_HMAC])?;
    tlv(&mut meta, TAG_PERSONALIZATION, vin)?;
    if let Some(c) = challenge {
        tlv(&mut meta, TAG_CHALLENGE, c)?;
    }
    meta.push(TAG_END);
    let subkey = hmac_sha256(key.as_bytes(), &[LABEL_SESSION_INFO]);
    Some(hmac_sha256(&subkey, &[&meta, encoded_info]))
}

/// Constant-time equality for authentication tags.
pub fn tags_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Check the car's SessionInfo tag against each allowed challenge (see
/// `session::SessionInfoResponse::authenticate`). True when one matches;
/// a challenge or VIN too long for a TLV never matches.
pub fn verify_session_info_tag(
    key: &SessionKey,
    vin: &[u8],
    challenges: &[Option<&[u8]>],
    encoded_info: &[u8],
    tag: &[u8],
) -> bool {
    challenges
        .iter()
        .filter_map(|c| session_info_hmac(key, vin, *c, encoded_info))
        .any(|expected| tags_equal(&expected, tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trip test: two keypairs, each derives the same shared
    /// session key from the other's public side. Proves the ECDH +
    /// SHA-1 chain is internally consistent without needing a captured
    /// real-world vector.
    #[test]
    fn ecdh_session_key_is_symmetric() {
        use p256::elliptic_curve::rand_core::OsRng;

        let alice = SecretKey::random(&mut OsRng);
        let bob = SecretKey::random(&mut OsRng);

        let alice_pub = alice.public_key().to_sec1_bytes().to_vec();
        let bob_pub = bob.public_key().to_sec1_bytes().to_vec();

        let k_alice = derive_session_key(&alice, &bob_pub).unwrap();
        let k_bob = derive_session_key(&bob, &alice_pub).unwrap();

        assert_eq!(
            k_alice.as_bytes(),
            k_bob.as_bytes(),
            "ECDH session key must be symmetric"
        );
        assert_eq!(k_alice.as_bytes().len(), SESSION_KEY_LEN);
    }

    /// Determinism: same inputs always produce the same key. Catches
    /// the "accidentally read uninitialized memory" or "RNG snuck in"
    /// regression.
    #[test]
    fn derive_session_key_is_deterministic() {
        use p256::elliptic_curve::rand_core::OsRng;

        let our = SecretKey::random(&mut OsRng);
        let their = SecretKey::random(&mut OsRng);
        let their_pub = their.public_key().to_sec1_bytes().to_vec();

        let k1 = derive_session_key(&our, &their_pub).unwrap();
        let k2 = derive_session_key(&our, &their_pub).unwrap();
        assert_eq!(k1.as_bytes(), k2.as_bytes());
    }

    /// Garbage vehicle pubkey is rejected, not silently returning
    /// a key derived from an attacker-controlled point at infinity.
    #[test]
    fn rejects_invalid_vehicle_pubkey() {
        use p256::elliptic_curve::rand_core::OsRng;

        let our = SecretKey::random(&mut OsRng);
        let bad = vec![0u8; 65]; // all-zeros isn't a valid SEC1 point
        assert!(derive_session_key(&our, &bad).is_err());
    }

    // Known-answer vectors computed independently with Python's stdlib
    // `hmac`/`hashlib`, following vehicle-command native.go
    // (SessionInfoHMAC) and metadata.go (TLV, bare 0xFF end tag).
    const KAT_INFO_HEX: &str = "08071241040102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f401a105555555555555555555555555555555525e8030000";
    const KAT_TAG_WITH_CHALLENGE: &str =
        "9c13c27757ccc0e4f71a0fce11f1b49d6ee7919bb45813be6eeab514c0534438";
    const KAT_TAG_NO_CHALLENGE: &str =
        "4a434af98a8f79687313ca18424b5d835aebc5a5a46cf221080fefed488cdd00";
    const KAT_VIN: &[u8] = b"5YJ3E1EA4JF000001";

    fn kat_key() -> SessionKey {
        let mut k = [0u8; SESSION_KEY_LEN];
        for (i, b) in k.iter_mut().enumerate() {
            *b = i as u8;
        }
        SessionKey(k)
    }

    fn kat_challenge() -> Vec<u8> {
        (0xa0u8..0xb0).collect()
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_case_2() {
        let out = hmac_sha256(b"Jefe", &[b"what do ya ", b"want for nothing?"]);
        assert_eq!(
            hex::encode(out),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn session_info_hmac_known_answer() {
        let info = hex::decode(KAT_INFO_HEX).unwrap();
        let ch = kat_challenge();
        assert_eq!(
            hex::encode(session_info_hmac(&kat_key(), KAT_VIN, Some(&ch), &info).unwrap()),
            KAT_TAG_WITH_CHALLENGE
        );
        assert_eq!(
            hex::encode(session_info_hmac(&kat_key(), KAT_VIN, None, &info).unwrap()),
            KAT_TAG_NO_CHALLENGE
        );
    }

    #[test]
    fn oversized_metadata_is_refused_not_truncated() {
        let info = hex::decode(KAT_INFO_HEX).unwrap();
        let long = vec![0xa0u8; 256];
        assert!(session_info_hmac(&kat_key(), KAT_VIN, Some(&long), &info).is_none());
        assert!(session_info_hmac(&kat_key(), &long, None, &info).is_none());
        assert!(session_info_hmac(&kat_key(), KAT_VIN, Some(&long[..255]), &info).is_some());
        // A tag over the first 255 bytes must not verify a 256-byte challenge.
        let tag = session_info_hmac(&kat_key(), KAT_VIN, Some(&long[..255]), &info).unwrap();
        assert!(!verify_session_info_tag(
            &kat_key(),
            KAT_VIN,
            &[Some(&long)],
            &info,
            &tag
        ));
    }

    #[test]
    fn session_info_tag_accepts_valid_and_rejects_tampering() {
        let info = hex::decode(KAT_INFO_HEX).unwrap();
        let ch = kat_challenge();
        let tag = hex::decode(KAT_TAG_WITH_CHALLENGE).unwrap();
        let key = kat_key();
        assert!(verify_session_info_tag(
            &key,
            KAT_VIN,
            &[Some(&ch)],
            &info,
            &tag
        ));

        // Wrong VIN.
        assert!(!verify_session_info_tag(
            &key,
            b"5YJ3E1EA4JF000002",
            &[Some(&ch)],
            &info,
            &tag
        ));
        // Wrong challenge (a different request's UUID).
        let mut other = ch.clone();
        other[0] ^= 1;
        assert!(!verify_session_info_tag(
            &key,
            KAT_VIN,
            &[Some(&other)],
            &info,
            &tag
        ));
        // Missing challenge when the tag covered one.
        assert!(!verify_session_info_tag(
            &key,
            KAT_VIN,
            &[None],
            &info,
            &tag
        ));
        // One flipped SessionInfo byte (e.g. the counter).
        let mut bad_info = info.clone();
        bad_info[1] ^= 1;
        assert!(!verify_session_info_tag(
            &key,
            KAT_VIN,
            &[Some(&ch)],
            &bad_info,
            &tag
        ));
        // Tampered tag, truncated tag.
        let mut bad_tag = tag.clone();
        bad_tag[31] ^= 0x80;
        assert!(!verify_session_info_tag(
            &key,
            KAT_VIN,
            &[Some(&ch)],
            &info,
            &bad_tag
        ));
        assert!(!verify_session_info_tag(
            &key,
            KAT_VIN,
            &[Some(&ch)],
            &info,
            &tag[..16]
        ));
        // Wrong session key.
        let mut k2 = *key.as_bytes();
        k2[0] ^= 1;
        assert!(!verify_session_info_tag(
            &SessionKey(k2),
            KAT_VIN,
            &[Some(&ch)],
            &info,
            &tag
        ));
        // Any listed challenge may match.
        assert!(verify_session_info_tag(
            &key,
            KAT_VIN,
            &[None, Some(&ch)],
            &info,
            &tag
        ));
    }
}
