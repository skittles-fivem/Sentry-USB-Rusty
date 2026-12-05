//! Post-quantum Sentry Cloud pairing and key rotation (Pi side).
//!
//! `SENTRYCLOUD_PQ` in sentryusb.conf:
//! - `off` (default): pairing and rotation exactly as before;
//! - `offer`: the Pi also sends ML-KEM-768 keys; if the browser answers
//!   with a ciphertext the wrapping key is hybrid (X25519 + ML-KEM), else the
//!   classic exchange is used;
//! - `require`: like offer, but a classic answer is refused, so a downgrade
//!   can't be forced.
//!
//! Off by default because the browser side (Sentry Cloud web app / Sentry
//! Connect) must implement docs/sentry-cloud-post-quantum.md first.
//! The Pi's long-term ML-KEM key is kept beside the credentials file
//! (`<credentials>.mlkem`), sealed with the same device-bound local key.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use sentryusb_cloud_crypto::hybrid::{self, MlKemKeyPair};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PqMode {
    Off,
    Offer,
    Require,
}

impl PqMode {
    pub fn parse(value: Option<&str>) -> PqMode {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("offer" | "on" | "yes" | "true" | "1") => PqMode::Offer,
            Some("require" | "required") => PqMode::Require,
            _ => PqMode::Off,
        }
    }

    /// From sentryusb.conf (missing or unreadable means off).
    pub fn configured() -> PqMode {
        let (active, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path()).unwrap_or_default();
        PqMode::parse(active.get("SENTRYCLOUD_PQ").map(String::as_str))
    }
}

/// The ML-KEM secret to mix in, given what the browser answered.
/// `ciphertext_b64` is the browser's `...MlKemCt` field.
pub fn browser_secret(
    mode: PqMode,
    keypair: Option<&MlKemKeyPair>,
    ciphertext_b64: Option<&str>,
    what: &str,
) -> Result<Option<[u8; 32]>> {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as B64;
    match (mode, keypair, ciphertext_b64.filter(|c| !c.is_empty())) {
        (PqMode::Off, _, _) => Ok(None),
        (_, Some(kp), Some(ct)) => {
            let ct = B64.decode(ct).map_err(|_| anyhow!("{what}: bad ML-KEM ciphertext base64"))?;
            Ok(Some(kp.decapsulate(&ct).map_err(|e| anyhow!("{what}: ML-KEM: {e}"))?))
        }
        (PqMode::Require, _, _) => Err(anyhow!(
            "{what}: Sentry Cloud answered without post-quantum (ML-KEM) key agreement, and SENTRYCLOUD_PQ=require"
        )),
        (PqMode::Offer, _, _) => Ok(None),
    }
}

fn path_for(credentials_path: &str) -> String {
    format!("{credentials_path}.mlkem")
}

#[derive(Serialize, Deserialize)]
struct OnDisk {
    version: u32,
    #[serde(rename = "piId")]
    pi_id: String,
    #[serde(rename = "publicKey")]
    public_key: String,
    #[serde(rename = "wrappedSeed")]
    wrapped_seed: String,
}

/// Save the long-term key for `pi_id` (mode 0600, atomic replace).
pub fn save_long_term(credentials_path: &str, pi_id: &str, local_wrap_key: &[u8; 32], kp: &MlKemKeyPair) -> Result<()> {
    let doc = OnDisk {
        version: 1,
        pi_id: pi_id.to_string(),
        public_key: kp.public_b64(),
        wrapped_seed: hybrid::wrap_seed(local_wrap_key, &kp.to_seed(), pi_id).map_err(|e| anyhow!("wrap ML-KEM seed: {e}"))?,
    };
    let path = path_for(credentials_path);
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&doc)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The long-term key for `pi_id`, if this Pi has one.
pub fn load_long_term(credentials_path: &str, pi_id: &str, local_wrap_key: &[u8; 32]) -> Result<Option<MlKemKeyPair>> {
    let text = match std::fs::read_to_string(path_for(credentials_path)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let doc: OnDisk = serde_json::from_str(&text)?;
    if doc.pi_id != pi_id {
        return Ok(None);
    }
    let seed = hybrid::unwrap_seed(local_wrap_key, &doc.wrapped_seed, pi_id).map_err(|e| anyhow!("unwrap ML-KEM seed: {e}"))?;
    Ok(Some(MlKemKeyPair::from_seed(seed)))
}

/// Remove the long-term key (unpairing, revocation).
pub fn delete_long_term(credentials_path: &str) {
    let path = path_for(credentials_path);
    if std::path::Path::new(&path).exists() {
        let _ = sentryusb_cloud_crypto::credentials::secure_delete(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as B64;

    #[test]
    fn modes_parse_with_off_as_the_default() {
        assert_eq!(PqMode::parse(None), PqMode::Off);
        assert_eq!(PqMode::parse(Some("")), PqMode::Off);
        assert_eq!(PqMode::parse(Some("off")), PqMode::Off);
        assert_eq!(PqMode::parse(Some("Offer")), PqMode::Offer);
        assert_eq!(PqMode::parse(Some("require")), PqMode::Require);
        assert_eq!(PqMode::parse(Some("nonsense")), PqMode::Off);
    }

    #[test]
    fn the_browser_answer_decides_hybrid_or_classic() {
        let kp = MlKemKeyPair::generate().unwrap();
        let (ct, ss) = hybrid::encapsulate(&kp.public_bytes()).unwrap();
        let ct = B64.encode(ct);
        // Hybrid when offered/required and answered.
        assert_eq!(browser_secret(PqMode::Offer, Some(&kp), Some(&ct), "t").unwrap(), Some(ss));
        assert_eq!(browser_secret(PqMode::Require, Some(&kp), Some(&ct), "t").unwrap(), Some(ss));
        // Classic answer: fine when offered, refused when required.
        assert_eq!(browser_secret(PqMode::Offer, Some(&kp), None, "t").unwrap(), None);
        assert!(browser_secret(PqMode::Require, Some(&kp), None, "t").is_err());
        assert!(browser_secret(PqMode::Require, None, Some(&ct), "t").is_err());
        // Off ignores any ciphertext.
        assert_eq!(browser_secret(PqMode::Off, Some(&kp), Some(&ct), "t").unwrap(), None);
        // A garbled ciphertext is an error, not a silent downgrade.
        assert!(browser_secret(PqMode::Offer, Some(&kp), Some("!!"), "t").is_err());
    }

    #[test]
    fn the_long_term_key_is_saved_for_this_pi_only() {
        let d = tempfile::tempdir().unwrap();
        let creds = d.path().join("cloud-credentials.json").to_string_lossy().to_string();
        let key = [5u8; 32];
        assert!(load_long_term(&creds, "pi", &key).unwrap().is_none());
        let kp = MlKemKeyPair::generate().unwrap();
        save_long_term(&creds, "pi", &key, &kp).unwrap();
        let back = load_long_term(&creds, "pi", &key).unwrap().unwrap();
        assert_eq!(back.public_bytes(), kp.public_bytes());
        assert!(load_long_term(&creds, "other-pi", &key).unwrap().is_none());
        assert!(load_long_term(&creds, "pi", &[6u8; 32]).is_err());
        delete_long_term(&creds);
        assert!(load_long_term(&creds, "pi", &key).unwrap().is_none());
    }
}
