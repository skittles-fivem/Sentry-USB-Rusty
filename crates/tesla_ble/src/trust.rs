//! What this Pi has learned to trust about each car, per VIN and domain,
//! kept on disk across reconnects and restarts.
//!
//! Two facts per (VIN, domain):
//!
//! * **`tag_verified`**: the car has produced a SessionInfo whose HMAC tag
//!   verified under our computation (see `session::verify_session_info`) at
//!   least once. Until then a tag that is missing or doesn't verify is
//!   logged as a warning and the session is still used, so a wrong
//!   assumption about the firmware's tag can't take every BLE feature
//!   (keep-awake, the Sentry hold, Home Assistant commands) down at once.
//!   From the first verifying tag on, the check is enforced for that car
//!   and domain: an unauthenticated SessionInfo is discarded.
//! * **`public_key`**: the car's public key for the domain, pinned (trust on
//!   first use) the first time a session under it completes a signed round
//!   trip. A later SessionInfo, from a handshake or a refresh, that names a
//!   different key is refused with a "re-pair to reset" error.
//!
//! What this does and doesn't protect against: the HMAC tag binds a
//! SessionInfo to the VIN and to the request it answers, under a key
//! derived from ECDH with the public key the SessionInfo itself names.
//! It doesn't, on its own, stop an active device in Bluetooth range that
//! answers the handshake with its own key (Tesla's reference client has
//! the same property). The pin does, once it's set: a device that wasn't
//! there for the first signed round trip can't substitute its key later.
//!
//! Re-pairing (sending the add-key request) clears the VIN's record, so a
//! car whose key really changed (module replacement) is recovered by
//! re-pairing.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::proto::universal_message::Domain;

/// On the writable partition, next to the BLE health record.
pub const DEFAULT_TRUST_PATH: &str = "/mutable/sentryusb-ble-trust.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainTrust {
    /// Hex of the car's SEC1 public key for this domain, once pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    /// The car has produced a verifying SessionInfo tag at least once.
    #[serde(default)]
    pub tag_verified: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    vins: BTreeMap<String, BTreeMap<String, DomainTrust>>,
}

fn domain_key(domain: Domain) -> String {
    format!("{domain:?}")
}

/// The on-disk trust record (one JSON file for all VINs).
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: PathBuf,
}

impl TrustStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> TrustFile {
        match std::fs::read(&self.path) {
            Ok(body) => serde_json::from_slice(&body).unwrap_or_else(|e| {
                warn!("trust: {} unreadable ({e}); starting fresh", self.path.display());
                TrustFile::default()
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => TrustFile::default(),
            Err(e) => {
                warn!("trust: could not read {}: {e}", self.path.display());
                TrustFile::default()
            }
        }
    }

    fn save(&self, file: &TrustFile) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(file).map_err(io::Error::other)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(&tmp, &self.path)
    }

    /// The record for `vin` / `domain` (default when there is none).
    pub fn get(&self, vin: &str, domain: Domain) -> DomainTrust {
        self.load()
            .vins
            .get(vin)
            .and_then(|d| d.get(&domain_key(domain)))
            .cloned()
            .unwrap_or_default()
    }

    /// Change the record for `vin` / `domain` and save it.
    pub fn update(
        &self,
        vin: &str,
        domain: Domain,
        change: impl FnOnce(&mut DomainTrust),
    ) -> io::Result<()> {
        let mut file = self.load();
        let entry = file
            .vins
            .entry(vin.to_string())
            .or_default()
            .entry(domain_key(domain))
            .or_default();
        let before = entry.clone();
        change(entry);
        if *entry == before {
            return Ok(());
        }
        self.save(&file)
    }

    /// Forget everything about `vin` (re-pair, new key).
    pub fn clear_vin(&self, vin: &str) -> io::Result<()> {
        let mut file = self.load();
        if file.vins.remove(vin).is_none() {
            return Ok(());
        }
        self.save(&file)
    }
}

/// The decision on one SessionInfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgement {
    /// Authentic. `newly_verified`: first verifying tag for this car and
    /// domain, so enforcement starts now.
    Accept { newly_verified: bool },
    /// The tag didn't verify, but this car has never produced a verifying
    /// tag: used, with a warning carrying the reason.
    AcceptUnenforced(String),
    /// The tag didn't verify and this car's tags have verified before.
    RejectTag(String),
    /// The car's public key isn't the one pinned for this VIN and domain.
    RejectKeyChanged,
}

/// Decide on a SessionInfo. `tag_error`: why its tag didn't verify, or
/// None when it did. `vehicle_public_key`: the key it names.
pub fn judge(trust: &DomainTrust, tag_error: Option<&str>, vehicle_public_key: &[u8]) -> Judgement {
    if let Some(pinned) = &trust.public_key {
        if !pinned.eq_ignore_ascii_case(&hex::encode(vehicle_public_key)) {
            return Judgement::RejectKeyChanged;
        }
    }
    match tag_error {
        None => Judgement::Accept {
            newly_verified: !trust.tag_verified,
        },
        Some(why) if trust.tag_verified => Judgement::RejectTag(why.to_string()),
        Some(why) => Judgement::AcceptUnenforced(why.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforcement_starts_with_the_first_verifying_tag() {
        let fresh = DomainTrust::default();
        assert_eq!(
            judge(&fresh, None, b"k"),
            Judgement::Accept { newly_verified: true }
        );
        assert_eq!(
            judge(&fresh, Some("bad tag"), b"k"),
            Judgement::AcceptUnenforced("bad tag".into())
        );
        let verified = DomainTrust { tag_verified: true, ..Default::default() };
        assert_eq!(
            judge(&verified, None, b"k"),
            Judgement::Accept { newly_verified: false }
        );
        assert_eq!(
            judge(&verified, Some("bad tag"), b"k"),
            Judgement::RejectTag("bad tag".into())
        );
    }

    #[test]
    fn a_pinned_key_must_match_even_with_a_valid_tag() {
        let pinned = DomainTrust {
            public_key: Some(hex::encode(b"car key")),
            tag_verified: true,
        };
        assert_eq!(
            judge(&pinned, None, b"car key"),
            Judgement::Accept { newly_verified: false }
        );
        assert_eq!(judge(&pinned, None, b"attacker key"), Judgement::RejectKeyChanged);
        // Unenforced tag mode still honours the pin.
        let pinned_unverified = DomainTrust {
            tag_verified: false,
            ..pinned
        };
        assert_eq!(
            judge(&pinned_unverified, Some("x"), b"attacker key"),
            Judgement::RejectKeyChanged
        );
    }

    #[test]
    fn store_round_trips_per_vin_and_domain_and_clears_per_vin() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path().join("sub/trust.json"));
        assert_eq!(store.get("VIN1", Domain::Infotainment), DomainTrust::default());
        store
            .update("VIN1", Domain::Infotainment, |t| t.tag_verified = true)
            .unwrap();
        store
            .update("VIN1", Domain::VehicleSecurity, |t| {
                t.public_key = Some("04ab".into())
            })
            .unwrap();
        store
            .update("VIN2", Domain::Infotainment, |t| t.tag_verified = true)
            .unwrap();
        assert!(store.get("VIN1", Domain::Infotainment).tag_verified);
        assert!(!store.get("VIN1", Domain::VehicleSecurity).tag_verified);
        assert_eq!(
            store.get("VIN1", Domain::VehicleSecurity).public_key.as_deref(),
            Some("04ab")
        );
        store.clear_vin("VIN1").unwrap();
        assert_eq!(store.get("VIN1", Domain::Infotainment), DomainTrust::default());
        assert!(store.get("VIN2", Domain::Infotainment).tag_verified);
    }

    #[test]
    fn an_unreadable_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.json");
        std::fs::write(&path, b"not json").unwrap();
        let store = TrustStore::new(&path);
        assert_eq!(store.get("VIN1", Domain::Infotainment), DomainTrust::default());
        store
            .update("VIN1", Domain::Infotainment, |t| t.tag_verified = true)
            .unwrap();
        assert!(store.get("VIN1", Domain::Infotainment).tag_verified);
    }
}
