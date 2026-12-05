//! Post-quantum Sentry Cloud key agreement: hybrid X25519 + ML-KEM-768.
//!
//! Sentry Cloud data is sealed with AES-256-GCM under 256-bit keys, which a
//! quantum computer doesn't break. What it could break is X25519, which
//! carries those keys to the Pi at pairing and key rotation: someone who
//! recorded that exchange could later recover every key. The hybrid adds an
//! ML-KEM-768 (FIPS 203) shared secret, and the wrapping key is derived from
//! both, so recovering it needs X25519 *and* ML-KEM broken.
//!
//! Protocol (docs/sentry-cloud-post-quantum.md): the Pi sends ML-KEM
//! encapsulation keys next to its X25519 keys; the browser encapsulates to
//! one and returns the ciphertext; both sides derive
//! `HKDF(ikm = mlkem_secret ‖ x25519_secret, salt, info ‖ HYBRID_INFO_SUFFIX)`.
//! With no ciphertext the classic derivation is used, unchanged.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ml_kem::kem::{Decapsulate, Encapsulate, KeyExport, TryKeyInit};
use ml_kem::{DecapsulationKey768, EncapsulationKey768};
use ring::rand::{SecureRandom, SystemRandom};

use crate::errors::CryptoError;
use crate::kdf;

pub const MLKEM768_PUBLIC_LEN: usize = 1184;
pub const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
pub const SEED_LEN: usize = 64;
/// Appended to the HKDF info of a hybrid derivation, so a hybrid key can
/// never equal a classic one.
pub const HYBRID_INFO_SUFFIX: &[u8] = b"|x25519+mlkem768-v1";

/// An ML-KEM-768 key pair, kept as its 64-byte seed (FIPS 203 `d ‖ z`).
pub struct MlKemKeyPair {
    seed: [u8; SEED_LEN],
    dk: DecapsulationKey768,
}

impl MlKemKeyPair {
    pub fn generate() -> Result<Self, CryptoError> {
        let mut seed = [0u8; SEED_LEN];
        SystemRandom::new().fill(&mut seed).map_err(|_| CryptoError::MlKemFailed)?;
        Ok(Self::from_seed(seed))
    }

    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        let dk = DecapsulationKey768::from_seed(seed.into());
        Self { seed, dk }
    }

    pub fn to_seed(&self) -> [u8; SEED_LEN] {
        self.seed
    }

    /// The encapsulation (public) key, 1184 bytes.
    pub fn public_bytes(&self) -> Vec<u8> {
        self.dk.encapsulation_key().to_bytes().as_slice().to_vec()
    }

    pub fn public_b64(&self) -> String {
        B64.encode(self.public_bytes())
    }

    /// The shared secret from a peer's ciphertext. ML-KEM never fails on a
    /// wrong ciphertext (implicit rejection): it yields an unrelated secret,
    /// and the AEAD unwrap that follows fails instead.
    pub fn decapsulate(&self, ciphertext: &[u8]) -> Result<[u8; 32], CryptoError> {
        if ciphertext.len() != MLKEM768_CIPHERTEXT_LEN {
            return Err(CryptoError::InvalidKeyLength { expected: MLKEM768_CIPHERTEXT_LEN, actual: ciphertext.len() });
        }
        let ss = self.dk.decapsulate_slice(ciphertext).map_err(|_| CryptoError::MlKemFailed)?;
        ss.as_slice().try_into().map_err(|_| CryptoError::MlKemFailed)
    }
}

impl Drop for MlKemKeyPair {
    fn drop(&mut self) {
        self.seed.fill(0);
    }
}

/// The browser's half, for tests and as the reference for other
/// implementations: encapsulate to a Pi's public key.
pub fn encapsulate(public: &[u8]) -> Result<(Vec<u8>, [u8; 32]), CryptoError> {
    if public.len() != MLKEM768_PUBLIC_LEN {
        return Err(CryptoError::InvalidKeyLength { expected: MLKEM768_PUBLIC_LEN, actual: public.len() });
    }
    let ek = EncapsulationKey768::new_from_slice(public).map_err(|_| CryptoError::MlKemFailed)?;
    let (ct, ss) = ek.encapsulate();
    let ss: [u8; 32] = ss.as_slice().try_into().map_err(|_| CryptoError::MlKemFailed)?;
    Ok((ct.as_slice().to_vec(), ss))
}

/// The key-wrapping key. Without an ML-KEM secret it's exactly the classic
/// `HKDF(x25519_secret, salt, info)`.
pub fn derive_kek(
    x25519_shared: &[u8; 32],
    mlkem_shared: Option<&[u8; 32]>,
    salt: &[u8],
    info: &[u8],
) -> Result<[u8; 32], CryptoError> {
    match mlkem_shared {
        None => kdf::derive_32(x25519_shared, salt, info),
        Some(pq) => {
            let mut ikm = [0u8; 64];
            ikm[..32].copy_from_slice(pq);
            ikm[32..].copy_from_slice(x25519_shared);
            let mut hybrid_info = info.to_vec();
            hybrid_info.extend_from_slice(HYBRID_INFO_SUFFIX);
            let out = kdf::derive_32(&ikm, salt, &hybrid_info);
            ikm.fill(0);
            out
        }
    }
}

/// Seal a long-term ML-KEM seed with the Pi's local wrap key (on disk).
pub fn wrap_seed(local_wrap_key: &[u8; 32], seed: &[u8; SEED_LEN], pi_id: &str) -> Result<String, CryptoError> {
    let key = crate::aead::Key::from_bytes(local_wrap_key)?;
    Ok(B64.encode(crate::aead::seal(&key, &crate::aad::pi_local_mlkem(pi_id), seed)?))
}

pub fn unwrap_seed(local_wrap_key: &[u8; 32], wrapped_b64: &str, pi_id: &str) -> Result<[u8; SEED_LEN], CryptoError> {
    let blob = B64.decode(wrapped_b64).map_err(|_| CryptoError::Base64Decode)?;
    let key = crate::aead::Key::from_bytes(local_wrap_key)?;
    let out = crate::aead::open(&key, &crate::aad::pi_local_mlkem(pi_id), &blob)?;
    out.as_slice()
        .try_into()
        .map_err(|_| CryptoError::InvalidKeyLength { expected: SEED_LEN, actual: out.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_and_browser_agree_and_sizes_are_standard() {
        let pi = MlKemKeyPair::generate().unwrap();
        assert_eq!(pi.public_bytes().len(), MLKEM768_PUBLIC_LEN);
        let (ct, browser_ss) = encapsulate(&pi.public_bytes()).unwrap();
        assert_eq!(ct.len(), MLKEM768_CIPHERTEXT_LEN);
        assert_eq!(pi.decapsulate(&ct).unwrap(), browser_ss);
    }

    #[test]
    fn a_key_pair_survives_its_seed() {
        let a = MlKemKeyPair::generate().unwrap();
        let b = MlKemKeyPair::from_seed(a.to_seed());
        assert_eq!(a.public_bytes(), b.public_bytes());
        let (ct, ss) = encapsulate(&a.public_bytes()).unwrap();
        assert_eq!(b.decapsulate(&ct).unwrap(), ss);
    }

    #[test]
    fn hybrid_and_classic_keks_differ_and_need_both_secrets() {
        let x = [7u8; 32];
        let pq = [9u8; 32];
        let classic = derive_kek(&x, None, b"salt", b"info").unwrap();
        assert_eq!(classic, kdf::derive_32(&x, b"salt", b"info").unwrap(), "classic path unchanged");
        let hybrid = derive_kek(&x, Some(&pq), b"salt", b"info").unwrap();
        assert_ne!(hybrid, classic);
        assert_ne!(hybrid, derive_kek(&[8u8; 32], Some(&pq), b"salt", b"info").unwrap());
        assert_ne!(hybrid, derive_kek(&x, Some(&[1u8; 32]), b"salt", b"info").unwrap());
    }

    #[test]
    fn wrong_sizes_are_errors_and_a_wrong_ciphertext_gives_another_secret() {
        let pi = MlKemKeyPair::generate().unwrap();
        assert!(pi.decapsulate(&[0u8; 10]).is_err());
        assert!(encapsulate(&[0u8; 10]).is_err());
        let (mut ct, ss) = encapsulate(&pi.public_bytes()).unwrap();
        ct[5] ^= 1;
        assert_ne!(pi.decapsulate(&ct).unwrap(), ss);
    }

    #[test]
    fn the_seed_is_sealed_to_this_pi() {
        let key = [3u8; 32];
        let pi = MlKemKeyPair::generate().unwrap();
        let wrapped = wrap_seed(&key, &pi.to_seed(), "pi-1").unwrap();
        assert_eq!(unwrap_seed(&key, &wrapped, "pi-1").unwrap(), pi.to_seed());
        assert!(unwrap_seed(&key, &wrapped, "pi-2").is_err());
        assert!(unwrap_seed(&[4u8; 32], &wrapped, "pi-1").is_err());
    }
}
