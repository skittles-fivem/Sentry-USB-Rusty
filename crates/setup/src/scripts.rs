//! Embedded runtime scripts that get installed to /root/bin/.
//!
//! These are small shell scripts needed at runtime (after setup). They'll
//! eventually be ported to Rust subcommands, but for now they're installed
//! as bash scripts to maintain compatibility.

use anyhow::Result;

const REMOUNTFS_RW: &str = r#"#!/bin/bash
mount / -o remount,rw
for _mp in /sentryusb /boot/firmware /boot; do
  if findmnt "$_mp" > /dev/null 2>&1; then
    mount "$_mp" -o remount,rw
    break
  fi
done
"#;

const MOUNTOPTSFORIMAGE: &str = r#"#!/bin/bash -eu
source="$1"
read -r offset <<<"$(sfdisk -l -q -o START "$source" | tail -1)"
fstype=$(blkid --probe -o value -s TYPE --offset $((offset*512)) "$source")
offsetopt="offset=$((offset*512))"
timeopt="time_offset=-420"
case $fstype in
  vfat)  echo vfat "utf8,umask=000,$offsetopt,$timeopt" ;;
  exfat) echo exfat "umask=000,$offsetopt,$timeopt" ;;
  *)     echo "$fstype" "$offsetopt,$timeopt" ;;
esac
"#;

const MOUNTIMAGE: &str = r#"#!/bin/bash -eu
source="$1"
mountpoint="$2"
shift 3
opts="$*"
read -r fstype moreopts <<<"$(/root/bin/mountoptsforimage "$source")"
mount -t "$fstype" -o "$opts,$moreopts" "$source" "$mountpoint"
"#;

const MAKE_SNAPSHOT: &str = r#"#!/bin/bash -eu
# Thin wrapper around `sentryusb snapshot make` — kept because
# archiveloop and external scripts call this path by filename.
# Forwards "$@" so `make_snapshot.sh nofsck` reaches the Rust binary
# which actually handles the flag (skips the loop-mount + fsck pass).
sentryusb snapshot make "$@"
"#;

const RELEASE_SNAPSHOT: &str = r#"#!/bin/bash -eu
sentryusb snapshot release "$@"
"#;

const MANAGE_FREE_SPACE: &str = r#"#!/bin/bash -eu
sentryusb space manage "$@"
"#;

const FORCE_SYNC: &str = r#"#!/bin/bash -eu
# Force an immediate archive sync by sending SIGUSR1 to archiveloop.
pkill -USR1 -f archiveloop || echo "archiveloop not running"
"#;

const ENABLE_GADGET: &str = r#"#!/bin/bash -eu
sentryusb gadget enable "$@"
"#;

const DISABLE_GADGET: &str = r#"#!/bin/bash -eu
sentryusb gadget disable "$@"
"#;

/// autofs map script for `/tmp/snapshots` (and, through the symlink
/// `auto.sentryusb-usb`, `/tmp/snapshots-usb`) — resolves snap-NNN names to
/// the right disk image + fstype for on-demand read-only mounts.
const AUTO_SENTRYUSB: &str = include_str!("../../../run/auto.sentryusb");

/// Store paths shared by archiveloop (sourced): twin of
/// `sentryusb_config::stores`.
const STORES_SH: &str = include_str!("../../../run/stores.sh");

/// autofs map script for `/var/www/html/fs` — resolves Music/LightShow/Boombox
/// to the corresponding backing disk image with an rw mount, and refuses while
/// archiveloop holds the images (checking or presenting them). Installed Pis
/// get the hold check from apply_auto_www_media_hold.
const AUTO_WWW: &str = include_str!("../../../run/auto.www");

// ── archiveloop + supporting bash scripts ──────────────────────────────────
//
// Pulled in via `include_str!` from the vendored `run/` tree at compile
// time. Before this, the Rust setup runner only wrote out the small
// helper scripts above and silently relied on the Go-era pi-gen image
// having pre-installed `archiveloop`, `archive-clips.sh`, etc. Anyone
// running `curl | bash install-pi.sh` on a clean Pi OS would end up
// with a working binary, a perfectly-formatted /root/sentryusb.conf,
// systemd-archive enabled… and an empty /root/bin/ where the script
// the service tries to exec is supposed to live. Service crashloops,
// no archive ever runs.

const ARCHIVELOOP: &str = include_str!("../../../run/archiveloop");
const ARCHIVE_CONTROL: &str = include_str!("../../../run/archive-control.sh");
const SYSTEM_TEMPERATURE: &str = include_str!("../../../run/system-temperature.sh");
const POST_ARCHIVE_PROCESS: &str = include_str!("../../../run/post-archive-process.sh");
const AWAKE_START: &str = include_str!("../../../run/awake_start");
const AWAKE_STOP: &str = include_str!("../../../run/awake_stop");
const SEND_LIVE_ACTIVITY: &str = include_str!("../../../run/send-live-activity");
const SEND_PUSH_MESSAGE: &str = include_str!("../../../run/send-push-message");
const TEMPERATURE_MONITOR: &str = include_str!("../../../run/temperature_monitor");
const WAITFORIDLE: &str = include_str!("../../../run/waitforidle");
const WIFI_KEEPER: &str = include_str!("../../../run/wifi-keeper");

pub(crate) fn archive_runtime_scripts() -> &'static [(&'static str, &'static str)] {
    &[
        ("archive-control.sh", ARCHIVE_CONTROL),
        ("system-temperature.sh", SYSTEM_TEMPERATURE),
        ("post-archive-process.sh", POST_ARCHIVE_PROCESS),
        ("awake_start", AWAKE_START),
        ("awake_stop", AWAKE_STOP),
        ("send-live-activity", SEND_LIVE_ACTIVITY),
        ("send-push-message", SEND_PUSH_MESSAGE),
        ("temperature_monitor", TEMPERATURE_MONITOR),
        ("waitforidle", WAITFORIDLE),
        ("wifi-keeper", WIFI_KEEPER),
        ("stores.sh", STORES_SH),
        ("archiveloop", ARCHIVELOOP),
    ]
}

/// The snapshot scripts for a script that cannot tell the two car drives
/// apart: the run/ versions, which keep handling the SD drive as before and
/// hand the USB drive to `sentryusb`. (An update installs these too, over
/// the wrappers above; either kind works.) With each, what shows that an
/// installed script is store-aware.
const STORE_SCRIPTS: &[(&str, &str, &[&str])] = &[
    ("stores.sh", STORES_SH, &["function active_store"]),
    ("release_snapshot.sh", include_str!("../../../run/release_snapshot.sh"), &[" snapshot release "]),
    ("make_snapshot.sh", include_str!("../../../run/make_snapshot.sh"), &[" snapshot make "]),
    ("manage_free_space.sh", include_str!("../../../run/manage_free_space.sh"), &[" space manage "]),
    ("enable_gadget.sh", include_str!("../../../run/enable_gadget.sh"), &["stores.sh", "sentryusb gadget enable", "/gadget-enable"]),
];

fn stale_store_scripts(dir: &std::path::Path) -> Vec<(&'static str, &'static str)> {
    let knows = |line: &str, marks: &[&str]| !line.trim_start().starts_with('#') && marks.iter().any(|m| line.contains(m));
    STORE_SCRIPTS
        .iter()
        .filter(|(name, _, marks)| {
            !std::fs::read_to_string(dir.join(name)).is_ok_and(|t| t.lines().any(|l| knows(l, marks)))
        })
        .map(|(name, content, _)| (*name, *content))
        .collect()
}

/// Before the car may use the removable USB drive, and after an update: the
/// installed scripts must know the two car drives apart. One that does not
/// would snapshot the SD drive in place of the USB drive, whose clips would
/// never be archived. Only such a script is replaced. Makes the root writable
/// itself, and only when there is something to replace. Returns the names of
/// the scripts it replaced.
pub fn ensure_store_scripts() -> Result<Vec<&'static str>> {
    let dir = std::path::Path::new("/root/bin");
    if stale_store_scripts(dir).is_empty() {
        return Ok(Vec::new());
    }
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
    ensure_store_scripts_in(dir)
}

fn ensure_store_scripts_in(dir: &std::path::Path) -> Result<Vec<&'static str>> {
    let stale = stale_store_scripts(dir);
    if !stale.is_empty() {
        crate::archive_runtime::install(dir, &stale)?;
    }
    Ok(stale.into_iter().map(|(name, _)| name).collect())
}

/// Install all runtime helper scripts to /root/bin/.
///
/// Only announces a phase if at least one script is missing or has changed —
/// once installed, re-running setup is a no-op.
pub async fn install_runtime_scripts(emitter: &crate::SetupEmitter) -> Result<bool> {
    let _ = std::fs::create_dir_all("/root/bin");

    let scripts: &[(&str, &str)] = &[
        ("remountfs_rw", REMOUNTFS_RW),
        ("xfs-repair-tool.py", include_str!("../../../run/xfs-repair-tool.py")),
        ("mountoptsforimage", MOUNTOPTSFORIMAGE),
        ("mountimage", MOUNTIMAGE),
        ("make_snapshot.sh", MAKE_SNAPSHOT),
        ("release_snapshot.sh", RELEASE_SNAPSHOT),
        ("manage_free_space.sh", MANAGE_FREE_SPACE),
        ("force_sync.sh", FORCE_SYNC),
        ("enable_gadget.sh", ENABLE_GADGET),
        ("disable_gadget.sh", DISABLE_GADGET),
        ("auto.sentryusb", AUTO_SENTRYUSB),
        ("auto.www", AUTO_WWW),
        ("stores.sh", STORES_SH),
        // Archive flow — these are the universal scripts that don't depend
        // on which archive system the user picked. The per-system variants
        // (archive-clips.sh, archive-is-reachable.sh, connect-archive.sh,
        // disconnect-archive.sh, copy-music.sh, verify-and-configure-
        // archive.sh) are installed by `archive::install_archive_scripts`
        // based on ARCHIVE_SYSTEM, since each system has its own copy.
        ("archive-control.sh", ARCHIVE_CONTROL),
        ("system-temperature.sh", SYSTEM_TEMPERATURE),
        ("archiveloop", ARCHIVELOOP),
        ("post-archive-process.sh", POST_ARCHIVE_PROCESS),
        ("awake_start", AWAKE_START),
        ("awake_stop", AWAKE_STOP),
        ("send-live-activity", SEND_LIVE_ACTIVITY),
        ("send-push-message", SEND_PUSH_MESSAGE),
        ("temperature_monitor", TEMPERATURE_MONITOR),
        ("waitforidle", WAITFORIDLE),
        ("wifi-keeper", WIFI_KEEPER),
    ];

    // Skip the phase entirely if every script is already present and
    // byte-for-byte identical to what we'd write.
    let all_current = scripts.iter().all(|(name, content)| {
        let path = format!("/root/bin/{}", name);
        std::fs::read_to_string(&path)
            .map(|existing| existing == *content)
            .unwrap_or(false)
    });
    if all_current {
        // A previous setup may have installed the scripts while the tool
        // download was unavailable. Retry that independent preparation even
        // when there are no script changes to install.
        prepare_xfs_repair_tool(emitter).await;
        return Ok(false);
    }

    emitter.begin_phase("runtime_scripts", "Installing runtime scripts");
    emitter.progress("Installing runtime helper scripts...");

    for (name, content) in scripts {
        let path = format!("/root/bin/{}", name);
        std::fs::write(&path, content)?;
        let _ = sentryusb_shell::run("chmod", &["+x", &path]).await;
    }

    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink("/root/bin/mountimage", "/sbin/mount.sentryusb");
    }

    prepare_xfs_repair_tool(emitter).await;
    emitter.progress("Runtime scripts installed.");
    Ok(true)
}

// Prepare on the root card while setup has it writable. Repair can then work
// offline even when the external backingfiles filesystem is down. Failure is
// nonfatal, and a later setup run must be able to retry it.
async fn prepare_xfs_repair_tool(emitter: &crate::SetupEmitter) {
    if let Err(error) = sentryusb_shell::run_with_timeout(std::time::Duration::from_secs(240), "python3", &[
        "/root/bin/xfs-repair-tool.py", "--cache-persistent",
    ]).await {
        emitter.progress(&format!("XFS repair tool preparation deferred: {error}. Repair may need internet access."));
    }
}

#[cfg(test)]
mod tests {
    /// Both kinds of script an install can have are left alone; one from
    /// before the two car drives is replaced by the run/ version.
    #[test]
    fn scripts_that_do_not_know_the_usb_drive_are_replaced() {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("sentryusb-store-scripts-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        // Nothing there: everything is installed, executable.
        assert_eq!(super::ensure_store_scripts_in(&dir).unwrap().len(), super::STORE_SCRIPTS.len());
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("make_snapshot.sh")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        // The run/ versions, as an update leaves them.
        assert!(super::ensure_store_scripts_in(&dir).unwrap().is_empty());
        // The wrappers of a fresh install.
        for (name, text) in [
            ("make_snapshot.sh", super::MAKE_SNAPSHOT),
            ("release_snapshot.sh", super::RELEASE_SNAPSHOT),
            ("manage_free_space.sh", super::MANAGE_FREE_SPACE),
            ("enable_gadget.sh", super::ENABLE_GADGET),
        ] {
            write(name, text);
        }
        assert!(super::ensure_store_scripts_in(&dir).unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("make_snapshot.sh")).unwrap(), super::MAKE_SNAPSHOT);
        // Older bash ones, of which only a comment names the command.
        write("make_snapshot.sh", "#!/bin/bash -eu\n# as sentryusb snapshot make does\ncp /backingfiles/cam_disk.bin x\n");
        write("manage_free_space.sh", "#!/bin/bash -eu\nreserve=$1\n");
        assert_eq!(super::ensure_store_scripts_in(&dir).unwrap(), ["make_snapshot.sh", "manage_free_space.sh"]);
        assert_eq!(std::fs::read_to_string(dir.join("make_snapshot.sh")).unwrap(), include_str!("../../../run/make_snapshot.sh"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Fresh installs get the autofs map that refuses media mounts while
    /// archiveloop holds the images, at the same path archiveloop creates.
    #[test]
    fn auto_www_honours_the_archiveloop_media_hold() {
        assert!(super::AUTO_WWW.starts_with("#!/bin/dash\n"));
        assert!(super::AUTO_WWW.contains("if [ -e /run/sentryusb-media-held ]\nthen\n  exit 1\nfi\n"));
        assert!(super::ARCHIVELOOP.contains("WWW_MEDIA_HOLD=${WWW_MEDIA_HOLD:-/run/sentryusb-media-held}\n"));
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        assert!(patch.contains("run_patch apply_auto_www_media_hold\n"));
    }
}
