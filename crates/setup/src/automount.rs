//! Snapshot automount — port of `configure-automount.sh`.
//!
//! Installs autofs, wires `/tmp/snapshots` to the `auto.sentryusb` map
//! script, and converts existing per-snapshot `mnt` directories into
//! symlinks pointing at the autofs path (so snapshots mount on-demand
//! when something `cd`s into them, instead of all at boot).

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::SetupEmitter;

/// autofs master map file for the snapshot roots.
pub const MASTER_MAP: &str = "/etc/auto.master.d/sentryusb.autofs";
/// Map script for the SD store's `/tmp/snapshots`.
pub const MAP_SCRIPT: &str = "/root/bin/auto.sentryusb";
/// Symlink to [`MAP_SCRIPT`] for the USB store's `/tmp/snapshots-usb`: the
/// script picks its store from the name it was called by.
pub const USB_MAP_SCRIPT: &str = "/root/bin/auto.sentryusb-usb";

/// The master map: `/tmp/snapshots` always, plus `/tmp/snapshots-usb` in
/// removable-drive mode.
pub fn master_map_content(removable: bool) -> String {
    let mut out = format!("/tmp/snapshots  {MAP_SCRIPT}\n");
    if removable {
        out.push_str(&format!("/tmp/snapshots-usb  {USB_MAP_SCRIPT}\n"));
    }
    out
}

fn ensure_usb_map_link() -> Result<()> {
    match std::fs::read_link(USB_MAP_SCRIPT) {
        Ok(t) if t == Path::new("auto.sentryusb") => Ok(()),
        _ => {
            let _ = std::fs::remove_file(USB_MAP_SCRIPT);
            #[cfg(unix)]
            std::os::unix::fs::symlink("auto.sentryusb", USB_MAP_SCRIPT)
                .with_context(|| format!("could not link {USB_MAP_SCRIPT}"))?;
            Ok(())
        }
    }
}

const MAP_TEXT: &str = include_str!("../../../run/auto.sentryusb");

/// Whether everything [`ensure_usb_snapshot_map`] installs is in place, so
/// the root need not be made writable for it.
pub fn usb_snapshot_map_current() -> bool {
    std::fs::read_to_string(MAP_SCRIPT).ok().as_deref() == Some(MAP_TEXT)
        && std::fs::read_link(USB_MAP_SCRIPT).ok().as_deref() == Some(Path::new("auto.sentryusb"))
        && std::fs::read_to_string(MASTER_MAP).ok().as_deref() == Some(master_map_content(true).as_str())
}

/// Removable mode at runtime (the prepare action, the drive watcher): make
/// sure the store-aware map script, its `-usb` link and the second master
/// map line are installed, and reload autofs when anything changed. The
/// caller holds the root writable (`WritableRoot`). Returns whether it
/// changed anything.
pub fn ensure_usb_snapshot_map() -> Result<bool> {
    let mut changed = false;
    let script = MAP_TEXT;
    if std::fs::read_to_string(MAP_SCRIPT).ok().as_deref() != Some(script) {
        std::fs::create_dir_all("/root/bin")?;
        let tmp = format!("{MAP_SCRIPT}.new");
        std::fs::write(&tmp, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, MAP_SCRIPT)?;
        changed = true;
    }
    if std::fs::read_link(USB_MAP_SCRIPT).ok().as_deref() != Some(Path::new("auto.sentryusb")) {
        ensure_usb_map_link()?;
        changed = true;
    }
    let want = master_map_content(true);
    if std::fs::read_to_string(MASTER_MAP).ok().as_deref() != Some(want.as_str()) {
        std::fs::create_dir_all("/etc/auto.master.d")?;
        std::fs::write(MASTER_MAP, want)?;
        changed = true;
    }
    if changed {
        let _ = std::process::Command::new("systemctl").args(["reload-or-restart", "autofs"]).status();
    }
    Ok(changed)
}

/// Run the automount configuration phase. Silent no-op when autofs is
/// already installed and the map file is in place.
pub async fn configure_automount(emitter: &SetupEmitter) -> Result<bool> {
    let already_configured = sentryusb_shell::run("which", &["automount"]).await.is_ok()
        && Path::new("/etc/auto.master.d/sentryusb.autofs").exists();
    if already_configured {
        return Ok(false);
    }

    emitter.begin_phase("automount", "Snapshot automount");
    emitter.progress("Installing autofs...");

    crate::apt::apt_install(
        |m| emitter.progress(m),
        &["autofs"],
        Duration::from_secs(300),
    ).await.context("failed to install autofs")?;

    // The Raspbian Stretch autofs package didn't ship /etc/auto.master.d.
    let _ = std::fs::create_dir_all("/etc/auto.master.d");

    // `auto.sentryusb` is written into /root/bin by the runtime-scripts
    // phase. Writing it here would duplicate code and risk drift.
    let map_script = "/root/bin/auto.sentryusb";
    if !Path::new(map_script).exists() {
        anyhow::bail!(
            "{} not installed yet — runtime scripts phase must run before automount",
            map_script
        );
    }

    let removable = sentryusb_config::parse_file(sentryusb_config::find_config_path())
        .map(|(config, _)| sentryusb_config::stores::removable_mode(&config))
        .unwrap_or(false);
    if removable {
        ensure_usb_map_link()?;
    }
    std::fs::write(MASTER_MAP, master_map_content(removable))?;

    // Legacy image-mount wrapper superseded by autofs.
    let _ = std::fs::remove_file("/root/bin/mount_image.sh");

    emitter.progress("Converting snapshot mountpoints to symlinks");
    convert_snapshot_dirs_to_links(emitter).await;

    emitter.progress("Automount configured.");
    Ok(true)
}

/// For each existing `snap-*` dir under `/backingfiles/snapshots/`, replace
/// the real `mnt` subdirectory with a symlink into `/tmp/snapshots/snap-*`.
/// Existing bind-mounts are unmounted first so the rmdir succeeds.
async fn convert_snapshot_dirs_to_links(emitter: &SetupEmitter) {
    let snapshots_dir = "/backingfiles/snapshots";
    let entries = match std::fs::read_dir(snapshots_dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("snap-") {
            continue;
        }
        let snap_path = entry.path();
        let mnt = snap_path.join("mnt");

        if mnt.is_symlink() || !mnt.is_dir() {
            continue;
        }

        // Try to unmount; keep going even if it wasn't mounted.
        let _ = sentryusb_shell::run("umount", &[&mnt.to_string_lossy()]).await;
        if std::fs::remove_dir(&mnt).is_err() {
            emitter.progress(&format!(
                "Warning: could not remove {} — not converting to symlink",
                mnt.display()
            ));
            continue;
        }

        #[cfg(unix)]
        {
            let target = format!("/tmp/snapshots/{}", name);
            if let Err(e) = std::os::unix::fs::symlink(&target, &mnt) {
                emitter.progress(&format!(
                    "Warning: symlink {} → {} failed: {}",
                    mnt.display(), target, e
                ));
            }
        }
        #[cfg(not(unix))]
        let _ = (name, emitter);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn master_map_adds_the_usb_root_only_in_removable_mode() {
        assert_eq!(super::master_map_content(false), "/tmp/snapshots  /root/bin/auto.sentryusb\n");
        let both = super::master_map_content(true);
        assert!(both.starts_with("/tmp/snapshots  /root/bin/auto.sentryusb\n"));
        assert!(both.ends_with("/tmp/snapshots-usb  /root/bin/auto.sentryusb-usb\n"));
    }
}
