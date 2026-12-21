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
//!
//! The store fails closed: a trust file that exists but can't be read or
//! parsed is an error, never an empty record (that would drop the pin and
//! tag enforcement and then be saved over). Sessions are refused until the
//! owner re-pairs, which sets the unreadable file aside as
//! `<file>.corrupt` and starts a new one, or repairs the file by hand.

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

    /// The whole file; empty only when there is no file yet. A file that
    /// can't be read, or doesn't parse (`InvalidData`), is an error.
    fn load(&self) -> io::Result<TrustFile> {
        match std::fs::read(&self.path) {
            Ok(body) => serde_json::from_slice(&body).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is corrupt: {e}", self.path.display()),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(TrustFile::default()),
            Err(e) => Err(io::Error::new(
                e.kind(),
                format!("could not read {}: {e}", self.path.display()),
            )),
        }
    }

    fn save(&self, file: &TrustFile) -> io::Result<()> {
        use std::io::Write;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(file).map_err(io::Error::other)?;
        // Per-process tmp name: the daemon and a direct-BLE ble-action can
        // both save; a shared tmp name would let one's rename publish the
        // other's half-written file. Synced before the rename so a power
        // cut can't leave an empty file behind.
        let tmp = self
            .path
            .with_extension(format!("json.tmp.{}", std::process::id()));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &self.path)
    }

    /// The record for `vin` / `domain` (default when there is none). An
    /// unreadable or corrupt file is an error: the caller must not treat
    /// the car as unpinned.
    pub fn get(&self, vin: &str, domain: Domain) -> io::Result<DomainTrust> {
        Ok(self
            .load()?
            .vins
            .get(vin)
            .and_then(|d| d.get(&domain_key(domain)))
            .cloned()
            .unwrap_or_default())
    }

    /// Change the record for `vin` / `domain` and save it. Never saves
    /// over a file it couldn't read.
    pub fn update(
        &self,
        vin: &str,
        domain: Domain,
        change: impl FnOnce(&mut DomainTrust),
    ) -> io::Result<()> {
        let mut file = self.load()?;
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

    /// Forget everything about `vin` (re-pair, new key). Re-pairing is the
    /// owner's way out of a corrupt file too: one that doesn't parse is
    /// renamed to `<file>.corrupt` (kept for a look, and so the other
    /// VINs' records could be restored by hand) and the store starts empty.
    /// A file that can't be read at all is left alone and is an error.
    pub fn clear_vin(&self, vin: &str) -> io::Result<()> {
        let mut file = match self.load() {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let aside = self.path.with_extension("json.corrupt");
                std::fs::rename(&self.path, &aside)?;
                warn!(
                    "trust: {e}; re-pair set it aside as {} and starts a new trust record",
                    aside.display()
                );
                return Ok(());
            }
            Err(e) => return Err(e),
        };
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
        assert_eq!(store.get("VIN1", Domain::Infotainment).unwrap(), DomainTrust::default());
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
        assert!(store.get("VIN1", Domain::Infotainment).unwrap().tag_verified);
        assert!(!store.get("VIN1", Domain::VehicleSecurity).unwrap().tag_verified);
        assert_eq!(
            store.get("VIN1", Domain::VehicleSecurity).unwrap().public_key.as_deref(),
            Some("04ab")
        );
        store.clear_vin("VIN1").unwrap();
        assert_eq!(store.get("VIN1", Domain::Infotainment).unwrap(), DomainTrust::default());
        assert!(store.get("VIN2", Domain::Infotainment).unwrap().tag_verified);
    }

    // Fail closed: a corrupt file is an error for get and update (nothing
    // is saved over it, so no pin is lost), until re-pairing sets it aside.
    #[test]
    fn a_corrupt_file_fails_closed_until_re_pair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.json");
        let store = TrustStore::new(&path);
        store
            .update("VIN1", Domain::VehicleSecurity, |t| t.public_key = Some("04ab".into()))
            .unwrap();
        std::fs::write(&path, b"{\"vins\": {\"VIN1\"").unwrap();

        let e = store.get("VIN1", Domain::VehicleSecurity).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("trust.json"), "{e}");
        let e = store
            .update("VIN1", Domain::Infotainment, |t| t.tag_verified = true)
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"vins\": {\"VIN1\"", "not saved over");

        // Re-pair: the corrupt file is kept aside and the store starts over.
        store.clear_vin("VIN1").unwrap();
        assert!(!path.exists());
        assert!(dir.path().join("trust.json.corrupt").exists());
        assert_eq!(store.get("VIN1", Domain::VehicleSecurity).unwrap(), DomainTrust::default());
    }

    // A file that can't be read at all (here: a directory in its place) is
    // an error too, and re-pair leaves it alone.
    #[test]
    fn an_unreadable_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.json");
        std::fs::create_dir(&path).unwrap();
        let store = TrustStore::new(&path);
        assert!(store.get("VIN1", Domain::Infotainment).is_err());
        assert!(store.update("VIN1", Domain::Infotainment, |t| t.tag_verified = true).is_err());
        assert!(store.clear_vin("VIN1").is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn save_leaves_no_tmp_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path().join("trust.json"));
        store.update("VIN1", Domain::Infotainment, |t| t.tag_verified = true).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["trust.json".to_string()]);
    }
}
