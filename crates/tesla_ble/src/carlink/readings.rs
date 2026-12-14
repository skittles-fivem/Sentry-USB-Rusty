//! The telemetry daemon's newest readings, handed to the API in one small
//! file for the status' `vehicle.state` block. The daemon writes the file;
//! the API only reads it. It lives in `/run` (RAM, emptied at a reboot, so a
//! `CLOCK_MONOTONIC` time in it is always of this boot), readable by root
//! only, and names the car by its hashed VIN, never by the VIN.

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::read::{Bcs, ChargeSnap, ClimateSnap, ClosuresSnap, MediaSnap, SwUpdateSnap};

/// Where the daemon writes and the API reads.
pub const READINGS_PATH: &str = "/run/sentryusb-carlink-readings.json";
/// A file over this is not ours (a full one is under 4 KB).
const MAX_BYTES: u64 = 64 * 1024;
const VERSION: u8 = 1;

/// One reading and when its reply arrived (`lease::mono_ms`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct At<T> {
    pub at_mono: u64,
    pub s: T,
}

/// The newest reading of each kind that worked. A kind not read yet is left
/// out; a failed read changes nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Readings {
    v: u8,
    /// `sentryusb_carlink::keys::vin_h` of the car that was read.
    pub vin_h: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bcs: Option<At<Bcs>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge: Option<At<ChargeSnap>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub climate: Option<At<ClimateSnap>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closures: Option<At<ClosuresSnap>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<At<MediaSnap>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_update: Option<At<SwUpdateSnap>>,
}

impl Readings {
    pub fn new(vin_h: String) -> Self {
        Readings { v: VERSION, vin_h, ..Default::default() }
    }

    /// Write to a temporary name in the same folder (mode 0600), then rename,
    /// so a reader never sees half a file. No fsync: the folder is RAM.
    pub fn store(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        // A leftover of a killed daemon could have other permissions.
        let _ = std::fs::remove_file(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let done = opts.open(&tmp).and_then(|mut f| f.write_all(&bytes)).and_then(|()| std::fs::rename(&tmp, path));
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        done
    }

    /// The file's readings; `None` when it is missing, damaged or of another
    /// version. The caller still checks `vin_h` and ignores a time later than
    /// now.
    pub fn load(path: &Path) -> Option<Readings> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        let r: Readings = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        (r.v == VERSION).then_some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("r.json");
        assert_eq!(Readings::load(&p), None);
        let mut r = Readings::new("ab".into());
        r.media = Some(At { at_mono: 7, s: MediaSnap { volume: Some(2.5) } });
        r.store(&p).unwrap();
        r.store(&p).unwrap();
        assert_eq!(Readings::load(&p), Some(r));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let whole = std::fs::read(&p).unwrap();
        std::fs::write(&p, &whole[..whole.len() / 2]).unwrap();
        assert_eq!(Readings::load(&p), None, "half a file");
        std::fs::write(&p, br#"{"v":2,"vin_h":"ab"}"#).unwrap();
        assert_eq!(Readings::load(&p), None, "another version");
    }
}
