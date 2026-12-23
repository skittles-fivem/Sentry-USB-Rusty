//! Hostname, mDNS, SSH, Samba, timezone, package, and RTC configuration.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::info;

use crate::env::SetupEnv;
use crate::SetupEmitter;

/// Sets the hostname and `/etc/hosts`, returning false when already configured.
pub async fn configure_hostname(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    let hostname = env.get("SENTRYUSB_HOSTNAME", "sentryusb");
    if std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim() != hostname {
        emitter.progress(&format!("Setting hostname to '{}'", hostname));
    }
    apply_hostname(&hostname).await
}

/// One DNS label: letters, digits and hyphens, 1 to 63 long, no hyphen at
/// either end. What a name must be before it is applied outside a setup run.
pub fn is_valid_hostname(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// Makes `hostname` the Pi's name now: `/etc/hostname`, the running system,
/// `/etc/hosts`, and Avahi so `<name>.local` answers at once. Root must be
/// writable. Returns false when it already has that name.
pub async fn apply_hostname(hostname: &str) -> Result<bool> {
    let current = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let current = current.trim();
    if current == hostname {
        return Ok(false);
    }

    std::fs::write("/etc/hostname", format!("{}\n", hostname))?;
    if sentryusb_shell::run("hostnamectl", &["set-hostname", hostname]).await.is_err() {
        sentryusb_shell::run("hostname", &[hostname]).await?;
    }

    let hosts = std::fs::read_to_string("/etc/hosts").unwrap_or_default();
    let new_hosts = if hosts.contains(current) && !current.is_empty() {
        hosts.replace(current, hostname)
    } else if !hosts.contains(hostname) {
        format!("{}\n127.0.1.1\t{}\n", hosts.trim_end(), hostname)
    } else {
        hosts
    };
    std::fs::write("/etc/hosts", new_hosts)?;

    // Restart Avahi so it advertises the new hostname immediately.
    if sentryusb_shell::run("systemctl", &["-q", "is-active", "avahi-daemon"]).await.is_ok() {
        let _ = sentryusb_shell::run("systemctl", &["restart", "avahi-daemon"]).await;
    }
    Ok(true)
}

const AVAHI_DAEMON_CONF: &str = "/etc/avahi/avahi-daemon.conf";

/// Avahi daemon settings, mirrored by setup/pi/avahi-ipv4-only.sh.
/// IPv4-only mDNS avoids stale SLAAC addresses and browser PNA blocks.
/// No workstation record keeps answers within a 512-byte legacy-unicast
/// packet; otherwise avahi drops records, the A record included.
const AVAHI_IPV4_ONLY: &[(&str, &str, &str)] = &[
    ("server", "use-ipv6", "no"),
    ("publish", "publish-aaaa-on-ipv4", "no"),
    ("publish", "publish-workstation", "no"),
];

/// Sets one INI key in its named section, deduplicating only within that section.
fn set_ini_key(content: &str, section: &str, key: &str, value: &str) -> (String, bool) {
    let header = format!("[{section}]");
    let desired = format!("{key}={value}");
    let mut out: Vec<&str> = Vec::new();
    let mut in_section = false;
    let mut found_section = false;
    let mut done = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_section && !done {
                // Keep trailing blank lines attached to their section.
                let mut pos = out.len();
                while pos > 0 && out[pos - 1].trim().is_empty() {
                    pos -= 1;
                }
                out.insert(pos, &desired);
                done = true;
            }
            in_section = trimmed == header;
            found_section |= in_section;
            out.push(line);
            continue;
        }
        if in_section && !trimmed.is_empty() {
            let uncommented = trimmed
                .strip_prefix(['#', ';'])
                .map(str::trim_start)
                .unwrap_or(trimmed);
            if let Some(after_key) = uncommented.strip_prefix(key) {
                if after_key.trim_start().starts_with('=') {
                    if !done {
                        out.push(&desired);
                        done = true;
                    }
                    continue;
                }
            }
        }
        out.push(line);
    }
    if !done {
        if !found_section {
            out.push(&header);
        }
        out.push(&desired);
    }
    let mut new_content = out.join("\n");
    new_content.push('\n');
    let changed = new_content != content;
    (new_content, changed)
}

/// Builds an IPv4-only Avahi config; unreadable existing files are preserved.
fn avahi_ipv4_only_rewrite() -> Option<String> {
    let content = match std::fs::read_to_string(AVAHI_DAEMON_CONF) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            tracing::warn!("avahi-daemon.conf unreadable, leaving as-is: {e}");
            return None;
        }
    };
    let mut current = content;
    let mut changed = false;
    for (section, key, value) in AVAHI_IPV4_ONLY {
        let (next, ch) = set_ini_key(&current, section, key, value);
        current = next;
        changed |= ch;
    }
    changed.then_some(current)
}

/// The one mDNS advertisement, shared with the update migration and
/// sentryusb-ble.py (which rewrites any installed file that differs).
const AVAHI_SERVICE_TEMPLATE: &str = include_str!("../../../setup/pi/avahi-sentryusb.service");

/// Device suffix as sentryusb-ble.py derives it: the last 4 characters of
/// /etc/machine-id, uppercased. The script falls back to the Bluetooth
/// address when machine-id is unreadable; setup uses 0000 and leaves the
/// script to correct it when it starts.
fn device_suffix(machine_id: Option<&str>) -> String {
    match machine_id.map(str::trim) {
        Some(id) if !id.is_empty() => {
            let start = id.char_indices().rev().nth(3).map_or(0, |(i, _)| i);
            id[start..].to_uppercase()
        }
        _ => "0000".to_string(),
    }
}

fn avahi_service_xml(suffix: &str) -> String {
    AVAHI_SERVICE_TEMPLATE.replace("@DEVICE_SUFFIX@", suffix)
}

/// Configures Avahi discovery and returns false when already healthy.
pub async fn configure_avahi(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    let hostname = env.get("SENTRYUSB_HOSTNAME", "sentryusb");
    let service_file = "/etc/avahi/services/sentryusb.service";
    let machine_id = std::fs::read_to_string("/etc/machine-id").ok();
    let desired = avahi_service_xml(&device_suffix(machine_id.as_deref()));

    let needs_install = sentryusb_shell::run("which", &["avahi-daemon"]).await.is_err();
    let existing = std::fs::read_to_string(service_file).unwrap_or_default();
    let content_matches = existing == desired;
    let mut conf_rewrite = avahi_ipv4_only_rewrite();

    // Correct files do not imply an enabled, running daemon.
    let daemon_healthy = !needs_install
        && sentryusb_shell::run("systemctl", &["-q", "is-enabled", "avahi-daemon"]).await.is_ok()
        && sentryusb_shell::run("systemctl", &["-q", "is-active", "avahi-daemon"]).await.is_ok();

    if !needs_install && content_matches && conf_rewrite.is_none() && daemon_healthy {
        return Ok(false);
    }

    emitter.begin_phase("avahi", "mDNS service");
    emitter.progress("Configuring Avahi mDNS service...");

    if needs_install {
        crate::apt::apt_install(
            |m| emitter.progress(m),
            &["avahi-daemon"],
            Duration::from_secs(600),
        ).await.context("failed to install avahi-daemon")?;
        // Recompute from the package-installed configuration.
        conf_rewrite = avahi_ipv4_only_rewrite();
    }

    if !content_matches {
        let _ = std::fs::create_dir_all("/etc/avahi/services");
        std::fs::write(service_file, desired)?;
    }

    if let Some(new_conf) = conf_rewrite {
        emitter.progress("Restricting mDNS advertising to IPv4...");
        let prev = format!("{AVAHI_DAEMON_CONF}.sentryusb-prev");
        if !Path::new(&prev).exists() {
            let _ = std::fs::copy(AVAHI_DAEMON_CONF, &prev);
        }
        // Replace atomically to survive power loss.
        let tmp = format!("{AVAHI_DAEMON_CONF}.sentryusb-tmp");
        std::fs::write(&tmp, new_conf)?;
        if let Ok(meta) = std::fs::metadata(AVAHI_DAEMON_CONF) {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        std::fs::rename(&tmp, AVAHI_DAEMON_CONF)?;
    }

    let _ = sentryusb_shell::run("systemctl", &["enable", "avahi-daemon"]).await;
    let _ = sentryusb_shell::run("systemctl", &["restart", "avahi-daemon"]).await;

    emitter.progress(&format!("mDNS configured: {}.local", hostname));
    Ok(true)
}

/// Applies conservative SSH hardening without disabling user password access.
pub async fn configure_ssh(emitter: &SetupEmitter) -> Result<bool> {
    let sshd_config = Path::new("/etc/ssh/sshd_config");
    if !sshd_config.exists() {
        info!("sshd_config not found, skipping SSH hardening");
        return Ok(false);
    }

    let content = std::fs::read_to_string(sshd_config)?;
    // Keep normal-account password access; restrict root to key authentication.
    let settings = [
        ("PermitRootLogin", "prohibit-password"),
        ("UsePAM", "yes"),
    ];

    // Remove only legacy lockout directives written verbatim by this setup.
    let aggressive_lines = ["PasswordAuthentication no", "ChallengeResponseAuthentication no"];
    let needs_cleanup = content.lines().any(|l| aggressive_lines.contains(&l.trim_start()));

    // Skip when desired directives are active and no legacy lines remain.
    let all_set = settings.iter().all(|(k, v)| {
        let expected = format!("{} {}", k, v);
        content.lines().any(|l| l.trim_start() == expected)
    });
    if all_set && !needs_cleanup {
        return Ok(false);
    }

    emitter.begin_phase("ssh", "SSH hardening");
    emitter.progress("Hardening SSH...");

    // Remove legacy lockout directives before applying current policy.
    let mut lines: Vec<String> = content
        .lines()
        .filter(|l| !aggressive_lines.contains(&l.trim_start()))
        .map(String::from)
        .collect();

    for (key, value) in &settings {
        let directive = format!("{} {}", key, value);
        let found = lines.iter_mut().any(|line| {
            if line.trim_start().starts_with(key)
                || line.trim_start().starts_with(&format!("#{}", key))
            {
                *line = directive.clone();
                true
            } else {
                false
            }
        });
        if !found {
            lines.push(directive);
        }
    }

    std::fs::write(sshd_config, lines.join("\n") + "\n")?;
    let _ = sentryusb_shell::run("systemctl", &["reload", "sshd"]).await;
    Ok(true)
}

/// Configures Samba with volatile runtime paths and persistent state on `/mutable`.
pub async fn configure_samba(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    if !env.get_bool("SAMBA_ENABLED", false) {
        info!("Samba not enabled, skipping");
        return Ok(false);
    }

    emitter.begin_phase("samba", "Samba share");
    emitter.progress("Configuring Samba...");

    let guest = env.get_bool("SAMBA_GUEST", false);
    let guest_ok = if guest { "yes" } else { "no" };

    let smbd_installed = sentryusb_shell::run("which", &["smbd"]).await.is_ok();

    if !smbd_installed {
        emitter.progress("Installing samba and dependencies...");

        // Redirect writable paths before package scripts can start Samba.
        let _ = std::fs::create_dir_all("/var/cache/samba");
        let _ = std::fs::create_dir_all("/var/run/samba");

        let fstab = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
        if !fstab.contains("samba") {
            let mut new_fstab = fstab;
            if !new_fstab.ends_with('\n') {
                new_fstab.push('\n');
            }
            new_fstab.push_str("tmpfs /var/run/samba tmpfs nodev,nosuid 0 0\n");
            new_fstab.push_str("tmpfs /var/cache/samba tmpfs nodev,nosuid 0 0\n");
            std::fs::write("/etc/fstab", new_fstab)?;
        }
        let _ = sentryusb_shell::run("mount", &["/var/cache/samba"]).await;
        let _ = sentryusb_shell::run("mount", &["/var/run/samba"]).await;

        // Persist Samba state across read-only-root reboots.
        if !Path::new("/var/lib/samba").is_symlink() {
            if sentryusb_shell::run("findmnt", &["--mountpoint", "/mutable"])
                .await
                .is_err()
            {
                let _ = sentryusb_shell::run("mount", &["/mutable"]).await;
            }
            let _ = std::fs::create_dir_all("/mutable/varlib");
            if Path::new("/var/lib/samba").is_dir() {
                let _ = sentryusb_shell::run(
                    "mv", &["/var/lib/samba", "/mutable/varlib/"],
                ).await;
            } else {
                let _ = std::fs::create_dir_all("/mutable/varlib/samba");
            }
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink("/mutable/varlib/samba", "/var/lib/samba");
        }

        let mut install = tokio::process::Command::new("apt-get");
        install.env("DEBIAN_FRONTEND", "noninteractive")
            .args(["-y", "install", "samba"]);
        let status = tokio::time::timeout(
            Duration::from_secs(300),
            install.status(),
        ).await.context("apt-get install samba timed out")??;
        if !status.success() {
            anyhow::bail!("apt-get install samba failed");
        }

        // `smbpasswd` requires a running daemon for initial registration.
        let _ = sentryusb_shell::run("service", &["smbd", "start"]).await;
        set_default_samba_password().await;
        let _ = sentryusb_shell::run("service", &["smbd", "stop"]).await;

        emitter.progress("Samba installed.");
    }

    // Remove the obsolete writable-state mount.
    sed_delete_line_matching("/etc/fstab", |l| {
        l == "tmpfs /mnt/smbexport tmpfs nodev,nosuid 0 0"
    })?;

    // Migrate link state to the mutable partition.
    if !Path::new("/mutable/TeslaCam").is_dir() && Path::new("/backingfiles/TeslaCam").is_dir() {
        emitter.progress("Moving TeslaCam symlink folder from backingfiles to mutable");
        let _ = sentryusb_shell::run(
            "mv", &["/backingfiles/TeslaCam", "/mutable/TeslaCam"],
        ).await;
    }

    // Keep installed Samba behavior aligned with the current template.
    let smb_conf = format!(
        r#"[global]
   deadtime = 2
   workgroup = WORKGROUP
   dns proxy = no
   log file = /var/log/samba.log.%m
   max log size = 1000
   syslog = 0
   panic action = /usr/share/samba/panic-action %d
   server role = standalone server
   passdb backend = tdbsam
   obey pam restrictions = yes
   unix password sync = yes
   passwd program = /usr/bin/passwd %u
   passwd chat = *Enter\snew\s*\spassword:* %n\n *Retype\snew\s*\spassword:* %n\n *password\supdated\ssuccessfully* .
   pam password change = yes
   map to guest = bad user
   min protocol = SMB2
   usershare allow guests = yes
   unix extensions = no
   wide links = yes

[TeslaCam]
   read only = yes
   locking = no
   path = /mutable/TeslaCam
   guest ok = {guest_ok}
   create mask = 0775
   veto files = /._*/.DS_Store/
   delete veto files = yes
   root preexec = /root/bin/make_snapshot.sh
"#
    );
    let _ = std::fs::create_dir_all("/etc/samba");
    std::fs::write("/etc/samba/smb.conf", smb_conf)?;
    let _ = sentryusb_shell::run("systemctl", &["enable", "smbd"]).await;
    let _ = sentryusb_shell::run("systemctl", &["restart", "smbd"]).await;

    Ok(true)
}

/// Registers the configured default Samba credential for `pi`.
async fn set_default_samba_password() {
    use tokio::io::AsyncWriteExt;

    let mut child = match tokio::process::Command::new("smbpasswd")
        .args(["-s", "-a", "pi"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            info!("smbpasswd spawn failed: {}", e);
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"raspberry\nraspberry\n").await;
        drop(stdin);
    }
    let _ = child.wait().await;
}

/// Removes matching lines from a file.
fn sed_delete_line_matching<F: Fn(&str) -> bool>(path: &str, pred: F) -> Result<()> {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let had_trailing = content.ends_with('\n');
    let kept: Vec<&str> = content.lines().filter(|l| !pred(l)).collect();
    let mut out = kept.join("\n");
    if had_trailing {
        out.push('\n');
    }
    std::fs::write(path, out)?;
    Ok(())
}

/// The archiveloop service.
///
/// It starts early (no default dependencies), so the car gets its drives
/// without waiting for the network. Without default dependencies systemd
/// also leaves a unit running at shutdown, so the unit asks to be stopped
/// itself (`Conflicts=`/`Before=shutdown.target`), and before the archive
/// shares are unmounted (`After=` the mount units, which only orders the
/// stop: the loop mounts them itself, so they are never part of the boot).
/// Left running, a transfer keeps the share busy; it then cannot be
/// unmounted before the network goes down, and the final sync waits on the
/// unreachable server until the hardware watchdog resets the Pi two minutes
/// later. The stop is bounded: the loop's exit trap releases keep-awake
/// over Bluetooth, which must not hold up a restart. Once the loop has
/// stopped, `ExecStopPost` takes the drives back from the car: the USB gadget
/// keeps the disk images open, which kept /backingfiles from being unmounted
/// and left the footage partition for the next boot to recover. However often
/// the loop ends, systemd starts it again.
/// apply_archive_service_shutdown in setup/pi/apply-runtime-patches.sh
/// writes the same text on units that are already set up.
pub(crate) const ARCHIVE_SERVICE: &str = r#"[Unit]
Description=SentryUSB archiveloop service
DefaultDependencies=no
After=mutable.mount backingfiles.mount mnt-archive.mount mnt-musicarchive.mount
Conflicts=shutdown.target
Before=shutdown.target
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart=/bin/bash /root/bin/archiveloop
ExecStopPost=-/usr/bin/timeout -k 2 15 /bin/bash /root/bin/disable_gadget.sh
ExecStopPost=-/usr/bin/timeout -k 1 2 /opt/sentryusb/sentryusb shutdown-trace note archive service stopped; drive release step finished or timed out
Restart=always
RestartSec=5
TimeoutStopSec=25

[Install]
WantedBy=backingfiles.mount
"#;

/// Installs the archiveloop systemd service.
pub fn install_archive_service() -> Result<()> {
    std::fs::write("/lib/systemd/system/sentryusb-archive.service", ARCHIVE_SERVICE)?;
    Ok(())
}

/// systemd's own settings: the hardware watchdog, and the limit on the last
/// phase of a restart. The 99- name makes it the last file systemd reads, after
/// Raspberry Pi OS's 40-rpi-enable-watchdog.conf; the 10- file of earlier
/// releases lost to that one. apply_hardware_watchdog in
/// setup/pi/apply-runtime-patches.sh writes the same three texts on Pis that
/// are already set up, and explains the values.
pub(crate) const WATCHDOG_DROPIN: &str = "\
# Managed by Sentry USB: a hung Pi restarts by itself.
[Manager]
RuntimeWatchdogSec=15s
RebootWatchdogSec=2min
";

/// Bounds the phase of a restart in which services stop (systemd: 30 minutes).
pub(crate) const REBOOT_TARGET_DROPIN: &str = "\
# Managed by Sentry USB: a restart that hangs is forced after 5 minutes.
[Unit]
JobTimeoutSec=5min
JobTimeoutAction=reboot-force
";

/// The same for a power-off.
pub(crate) const POWEROFF_TARGET_DROPIN: &str = "\
# Managed by Sentry USB: a power-off that hangs is forced after 5 minutes.
[Unit]
JobTimeoutSec=5min
JobTimeoutAction=poweroff-force
";

/// Installs the watchdog settings under `systemd_dir` (/etc/systemd) and
/// removes the file of earlier releases.
pub fn install_hardware_watchdog(systemd_dir: &Path) -> Result<()> {
    for (path, text) in [
        ("system.conf.d/99-sentryusb-watchdog.conf", WATCHDOG_DROPIN),
        ("system/reboot.target.d/99-sentryusb.conf", REBOOT_TARGET_DROPIN),
        ("system/poweroff.target.d/99-sentryusb.conf", POWEROFF_TARGET_DROPIN),
    ] {
        let path = systemd_dir.join(path);
        if std::fs::read_to_string(&path).is_ok_and(|now| now == text) {
            continue;
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, text).with_context(|| format!("could not write {}", path.display()))?;
    }
    match std::fs::remove_file(systemd_dir.join("system.conf.d/10-sentryusb-watchdog.conf")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// The stuck-Pi recovery (`sentryusb stuck-guard`, crates/sentryusb).
///
/// It restarts a Pi that stopped working while systemd still runs. Ordinary
/// dependencies: systemd stops it early in a shutdown, so it never acts
/// during one. Nothing follows from the guard itself failing. Exit 0 means it
/// is switched off in sentryusb.conf, 2 that an older program without it was
/// installed: neither is started again.
/// apply_stuck_guard in setup/pi/apply-runtime-patches.sh and
/// setup/pi/setup-sentryusb write the same text.
pub(crate) const STUCK_GUARD_SERVICE: &str = r#"[Unit]
Description=Sentry USB recovery (restarts a Pi that stopped working)

[Service]
Type=simple
Environment=MALLOC_ARENA_MAX=1 TOKIO_WORKER_THREADS=1
ExecStart=/opt/sentryusb/sentryusb stuck-guard
Restart=always
RestartSec=10
RestartPreventExitStatus=0 2
TimeoutStopSec=5
Nice=-5
OOMScoreAdjust=-900

[Install]
WantedBy=multi-user.target
"#;

/// Removable USB drive mode's watcher (`sentryusb drive-watch`,
/// crates/sentryusb/src/drive_watch.rs). Installed and enabled only in
/// removable mode, by the prepare action and by setup. No `After=` on
/// anything slow: it starts with the boot and waits for the drive itself (at
/// most USB_DRIVE_BOOT_WAIT). After /mutable, a small partition on the SD
/// card that holds its dropout history. Before archiveloop's connect, which waits for
/// the active-store file it writes.
pub const DRIVE_WATCH_SERVICE: &str = r#"[Unit]
Description=Sentry USB removable drive watcher (records on SD while the USB drive is away)
DefaultDependencies=no
After=mutable.mount
Before=sentryusb-archive.service shutdown.target
Conflicts=shutdown.target
ConditionPathExists=/opt/sentryusb/sentryusb

[Service]
Type=simple
ExecStart=/opt/sentryusb/sentryusb drive-watch
Restart=always
RestartSec=2
TimeoutStopSec=5
Nice=-5
OOMScoreAdjust=-900

[Install]
WantedBy=multi-user.target
"#;

/// Path of the watcher's unit.
pub const DRIVE_WATCH_UNIT: &str = "/etc/systemd/system/sentryusb-drive-watch.service";

/// Whether the installed unit is this version's.
pub fn drive_watch_unit_current() -> bool {
    std::fs::read_to_string(DRIVE_WATCH_UNIT).ok().as_deref() == Some(DRIVE_WATCH_SERVICE)
}

/// Write the watcher's unit when it is not this version's (the caller holds
/// the root writable). Returns whether it changed.
pub fn write_drive_watch_unit() -> Result<bool> {
    if drive_watch_unit_current() {
        return Ok(false);
    }
    std::fs::write(DRIVE_WATCH_UNIT, DRIVE_WATCH_SERVICE)?;
    let _ = std::process::Command::new("systemctl").arg("daemon-reload").status();
    Ok(true)
}

fn drive_watch_systemctl(verb: &str) -> Result<()> {
    let status = std::process::Command::new("systemctl").args([verb, DRIVE_WATCH_NAME]).status()?;
    if !status.success() {
        anyhow::bail!("systemctl {verb} {DRIVE_WATCH_NAME} failed ({status})");
    }
    Ok(())
}

/// Write and enable the watcher without starting it (the caller holds the
/// root writable). It does nothing while the mode is off.
pub fn enable_drive_watch_blocking() -> Result<bool> {
    let changed = write_drive_watch_unit()?;
    drive_watch_systemctl("enable")?;
    Ok(changed)
}

/// Write, enable and (re)start the watcher (the caller holds the root
/// writable). A restart picks up where it was: the active store and any
/// outstanding switch are read back.
pub fn install_drive_watch_blocking() -> Result<bool> {
    let changed = enable_drive_watch_blocking()?;
    drive_watch_systemctl("restart")?;
    Ok(changed)
}

const DRIVE_WATCH_NAME: &str = "sentryusb-drive-watch.service";

/// Rejoins saved Wi-Fi networks by itself (run/wifi-keeper), whatever state
/// the archive loop and the web server are in. apply_wifi_keeper in
/// setup/pi/apply-runtime-patches.sh and setup/pi/configure.sh write the same
/// text.
pub(crate) const WIFI_KEEPER_SERVICE: &str = r#"[Unit]
Description=Sentry USB Wi-Fi keeper (rejoins saved networks by itself)
ConditionPathExists=/root/bin/wifi-keeper
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart=/bin/bash /root/bin/wifi-keeper
Restart=on-failure
RestartSec=10
OOMScoreAdjust=-500

[Install]
WantedBy=multi-user.target
"#;

/// Installs and enables the Wi-Fi keeper; it starts with the next boot.
pub async fn install_wifi_keeper() -> Result<()> {
    std::fs::write("/etc/systemd/system/sentryusb-wifi-keeper.service", WIFI_KEEPER_SERVICE)?;
    let _ = sentryusb_shell::run("systemctl", &["daemon-reload"]).await;
    let _ = sentryusb_shell::run("systemctl", &["enable", "sentryusb-wifi-keeper.service"]).await;
    Ok(())
}

/// Installs and enables the stuck-Pi recovery; it starts with the next boot.
pub async fn install_stuck_guard() -> Result<()> {
    std::fs::write("/etc/systemd/system/sentryusb-stuck-guard.service", STUCK_GUARD_SERVICE)?;
    let _ = sentryusb_shell::run("systemctl", &["daemon-reload"]).await;
    let _ = sentryusb_shell::run("systemctl", &["enable", "sentryusb-stuck-guard.service"]).await;
    Ok(())
}

// ── Bounded shutdown ─────────────────────────────────────────────────────
//
// A reboot that hangs while stopping (a share whose server is gone, a USB
// driver stuck in its disconnect path) left the Pi dead until someone pulled
// the power. install_hardware_watchdog bounds the targets and systemd's last
// phase; these bound the shares and Bluetooth daemons, record how far a
// shutdown gets, and cover the kernel's device shutdown. apply_bounded_stops
// in setup/pi/apply-runtime-patches.sh writes the same text on units that
// are already set up (a test keeps them identical).

/// <mount>.d/99-sentryusb-stop.conf for the archive shares: a share whose
/// server is gone (Wi-Fi already down) is unmounted lazily and forcibly, and
/// never holds up a shutdown for more than 20 s. Only systemd's own unmount
/// uses this; archiveloop mounts and unmounts the shares itself.
pub(crate) const MOUNT_STOP_DROPIN: &str = "# Managed by Sentry USB: an unreachable share must not hold up a shutdown.
[Mount]
TimeoutSec=20s
ForceUnmount=yes
LazyUnmount=yes
";

/// The Bluetooth daemons' stop drop-in (the telemetry sampler sets its own 20 s).
pub(crate) const BLE_STOP_DROPIN: &str = "# Managed by Sentry USB: bounded stop, so a restart never waits on it.
[Service]
TimeoutStopSec=10
";

/// The shutdown trace: started as a reboot or power-off begins (wanted by
/// those targets, no default dependencies and no ordering, so nothing waits
/// for it and it is not stopped with the other services). It appends the
/// pending systemd jobs and new kernel messages to /mutable/shutdown.log until
/// /mutable goes away (crates/api/src/power.rs).
pub(crate) const SHUTDOWN_TRACE_SERVICE: &str = "[Unit]
Description=Sentry USB: record how far a shutdown gets (/mutable/shutdown.log)
DefaultDependencies=no
ConditionPathIsMountPoint=/mutable

[Service]
Type=simple
ExecStart=/opt/sentryusb/sentryusb shutdown-trace watch
TimeoutStopSec=3

[Install]
WantedBy=reboot.target poweroff.target halt.target
";

/// /usr/lib/systemd/system-shutdown/sentryusb-final-guard: the last guard.
/// The hardware watchdog does not cover the kernel's device shutdown (the
/// Pi's watchdog driver stops it in the reboot notifier, before the devices
/// are shut down), and every other Sentry USB process is gone by then; this
/// hook leaves a detached timer behind that restarts through sysrq.
pub(crate) const FINAL_GUARD_HOOK: &str = r#"#!/bin/sh
# Managed by Sentry USB. systemd-shutdown runs this after the final unmount,
# just before it asks the kernel to reboot or power off. The kernel then
# shuts every device down, and a driver stuck there (a USB Wi-Fi driver in
# its disconnect path) hangs the Pi for good: the hardware watchdog is
# already stopped at that point. So this starts a detached timer and exits
# at once: if the Pi is still up 90 s later, sysrq restarts (or powers off)
# the kernel directly, skipping the device shutdown. Everything is unmounted
# or read-only by now, so nothing is lost.
case "$1" in
    reboot) key=b ;;
    poweroff) key=o ;;
    *) exit 0 ;;
esac
trigger=${SENTRYUSB_SYSRQ_TRIGGER:-/proc/sysrq-trigger}
delay=${SENTRYUSB_FINAL_GUARD_SECONDS:-90}
[ -w "$trigger" ] || exit 0
timer='sleep "$1"; echo "$2" > "$3"'
if command -v setsid > /dev/null 2>&1; then
    setsid sh -c "$timer" sentryusb-final-guard "$delay" "$key" "$trigger" < /dev/null > /dev/null 2>&1 &
else
    sh -c "$timer" sentryusb-final-guard "$delay" "$key" "$trigger" < /dev/null > /dev/null 2>&1 &
fi
exit 0
"#;

/// Where systemd-shutdown looks for its hooks.
pub(crate) const SHUTDOWN_HOOK_DIR: &str = "/usr/lib/systemd/system-shutdown";

/// Installs the final guard (executable) in `dir`.
pub fn install_final_guard_at(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    let path = dir.join("sentryusb-final-guard");
    let tmp = dir.join("sentryusb-final-guard.sentryusb-new");
    std::fs::write(&tmp, FINAL_GUARD_HOOK)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The files of the bounded shutdown, as (path, contents), under `etc`
/// (`/etc` on the Pi).
pub(crate) fn shutdown_files(etc: &std::path::Path) -> Vec<(std::path::PathBuf, &'static str)> {
    let sd = etc.join("systemd/system");
    let mut files = vec![
        (sd.join("mnt-archive.mount.d/99-sentryusb-stop.conf"), MOUNT_STOP_DROPIN),
        (sd.join("mnt-musicarchive.mount.d/99-sentryusb-stop.conf"), MOUNT_STOP_DROPIN),
        (sd.join("sentryusb-ble.service.d/99-sentryusb-stop.conf"), BLE_STOP_DROPIN),
        (sd.join("sentryusb-ble-adv.service.d/99-sentryusb-stop.conf"), BLE_STOP_DROPIN),
        (sd.join("sentryusb-shutdown-log.service"), SHUTDOWN_TRACE_SERVICE),
    ];
    files.sort();
    files
}

/// Installs the bounded stops of the shares and Bluetooth daemons and the
/// shutdown log unit under `etc` (the watchdog and target limits:
/// install_hardware_watchdog).
pub fn install_bounded_shutdown_at(etc: &std::path::Path) -> Result<()> {
    for (path, text) in shutdown_files(etc) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, text)?;
    }
    let unit = etc.join("systemd/system/sentryusb-shutdown-log.service");
    for target in ["reboot.target", "poweroff.target", "halt.target"] {
        let wants = etc.join(format!("systemd/system/{target}.wants"));
        std::fs::create_dir_all(&wants)?;
        let link = wants.join("sentryusb-shutdown-log.service");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&unit, &link)?;
    }
    Ok(())
}

/// Installs the bounded shutdown on this Pi (takes effect at the next boot,
/// which setup ends with).
pub fn install_bounded_shutdown() -> Result<()> {
    install_bounded_shutdown_at(std::path::Path::new("/etc"))?;
    install_final_guard_at(std::path::Path::new(SHUTDOWN_HOOK_DIR))
}

/// Installs missing tools, checking binaries because Debian package ownership varies.
pub async fn install_required_packages(emitter: &SetupEmitter) -> Result<bool> {
    // Map runtime binaries to packages; ntpdig sets time and nc probes archives.
    let packages: &[(&str, &str)] = &[
        ("dos2unix", "dos2unix"),
        ("parted", "parted"),
        ("fdisk", "fdisk"),
        ("curl", "curl"),
        ("rsync", "rsync"),
        ("setsid", "util-linux"),
        ("jq", "jq"),
        ("ntpdig", "ntpsec-ntpdig"),
        ("nc", "netcat-openbsd"),
    ];
    let mut to_install: Vec<&str> = Vec::new();

    for (binary, package) in packages {
        if sentryusb_shell::run("which", &[binary]).await.is_err() {
            to_install.push(*package);
        }
    }

    if to_install.is_empty() {
        return Ok(false);
    }

    emitter.begin_phase("required_packages", "Installing required packages");
    emitter.progress(&format!("Installing: {}", to_install.join(", ")));
    crate::apt::apt_install(
        |m| emitter.progress(m),
        &to_install,
        Duration::from_secs(300),
    ).await.context("failed to install required packages")?;

    Ok(true)
}

/// Installs smartmontools (`smartctl`) so the web UI can show the drive's
/// health percentage. Best effort: a failure only logs, setup goes on.
/// Recommends are skipped (they pull in a mail system), and the `smartd`
/// daemon it ships is disabled: Sentry USB reads SMART itself, rarely.
pub async fn install_smartmontools(emitter: &SetupEmitter) -> bool {
    if smartctl_present() {
        return false;
    }
    emitter.progress("Installing smartmontools (drive health)...");
    let args = ["-y", "--no-install-recommends", "install", "smartmontools"];
    let timeout = Duration::from_secs(300);
    let mut ok = sentryusb_shell::run_with_timeout(timeout, "apt-get", &args).await.is_ok();
    if !ok {
        let _ = sentryusb_shell::run_with_timeout(Duration::from_secs(300), "apt-get", &["update"]).await;
        ok = sentryusb_shell::run_with_timeout(timeout, "apt-get", &args).await.is_ok();
    }
    if !ok {
        emitter.progress("smartmontools not installed (no internet?); drive health won't be shown. Continuing.");
        return false;
    }
    for unit in ["smartmontools.service", "smartd.service"] {
        let _ = sentryusb_shell::run("systemctl", &["disable", "--now", unit]).await;
    }
    true
}

fn smartctl_present() -> bool {
    ["/usr/sbin/smartctl", "/sbin/smartctl", "/usr/local/sbin/smartctl"]
        .iter()
        .any(|p| Path::new(p).exists())
}

/// Sets the system timezone and keeps `/etc/timezone` aligned with `/etc/localtime`.
pub async fn configure_timezone(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    let raw = match env.config.get("TIME_ZONE") {
        Some(v) if !v.is_empty() => v.clone(),
        _ => return Ok(false),
    };

    // `auto` must resolve to an IANA zone before `timedatectl`; UTC can
    // misalign local-time clip names with epoch-based telemetry.
    let tz = if raw.eq_ignore_ascii_case("auto") {
        match resolve_timezone_via_geoip().await {
            Some(z) => {
                emitter.progress(&format!("Auto-detected timezone: {}", z));
                z
            }
            None => {
                emitter.progress(
                    "Timezone 'auto' could not be geolocated — leaving system default. \
                     You can set it later in Settings.",
                );
                return Ok(false);
            }
        }
    } else {
        // Normalize aliases absent from minimal modern tzdata packages.
        normalize_timezone(&raw)
    };

    if current_timezone().as_deref() == Some(tz.as_str()) {
        return Ok(false);
    }

    emitter.progress(&format!("Setting timezone to {}", tz));
    // Invalid zones must not create a setup retry loop.
    if let Err(e) = sentryusb_shell::run("timedatectl", &["set-timezone", &tz]).await {
        emitter.progress(&format!(
            "Could not set timezone to {} ({}); leaving system default",
            tz, e
        ));
        return Ok(false);
    }

    // Maintain the legacy text file for consumers that do not read the symlink.
    let _ = std::fs::write("/etc/timezone", format!("{}\n", tz));

    Ok(true)
}

/// Resolves `auto` to an IANA timezone through the first-party geo-IP endpoint.
pub(crate) async fn resolve_timezone_via_geoip() -> Option<String> {
    // Do not fall back to third-party geo-IP services; a later boot can retry.
    const ENDPOINTS: &[&str] = &["https://sentryusb.com/api/geoip/me"];
    for url in ENDPOINTS {
        if let Ok(out) = sentryusb_shell::run("curl", &["-s", "--max-time", "5", url]).await {
            if let Some(tz) = extract_timezone(&out) {
                return Some(tz);
            }
        }
    }
    None
}

/// Extracts an IANA zone from supported flat, nested, or bare response shapes.
fn extract_timezone(body: &str) -> Option<String> {
    let t = body.trim();
    if t.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(t).ok()?;
        // Accept current and compatible legacy field shapes.
        let candidates = [
            v.get("timeZone").and_then(|x| x.as_str()), // sentryusb.com/api/geoip/me
            v.get("timezone").and_then(|x| x.as_str()),
            v.get("time_zone").and_then(|x| x.as_str()),
            v.get("tz").and_then(|x| x.as_str()),
            v.pointer("/location/time_zone").and_then(|x| x.as_str()),
            v.pointer("/location/timezone").and_then(|x| x.as_str()),
        ];
        for z in candidates.into_iter().flatten() {
            let z = z.trim();
            if is_valid_iana_zone(z) {
                return Some(z.to_string());
            }
        }
        return None;
    }
    if is_valid_iana_zone(t) {
        Some(t.to_string())
    } else {
        None
    }
}

/// Rejects values that do not resemble an `Area/Location` IANA zone.
pub(crate) fn is_valid_iana_zone(tz: &str) -> bool {
    !tz.is_empty()
        && tz.len() < 64
        && tz.contains('/')
        && !tz.chars().any(char::is_whitespace)
        && tz.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
}

/// Non-blocking boot retry for unresolved `TIME_ZONE=auto` installations.
pub async fn ensure_timezone_resolved() {
    let path = sentryusb_config::find_config_path();
    let Ok((active, commented)) = sentryusb_config::parse_file(path) else {
        return;
    };
    let raw = sentryusb_config::get_config_value(&active, &commented, "TIME_ZONE");
    if !matches!(raw.as_deref(), Some(v) if v.eq_ignore_ascii_case("auto")) {
        return;
    }
    // Never override an already resolved non-UTC zone.
    match current_timezone().as_deref() {
        Some("UTC") | Some("Etc/UTC") | None => {}
        Some(_) => return,
    }
    let Some(tz) = resolve_timezone_via_geoip().await else {
        return; // A later boot retries.
    };
    if current_timezone().as_deref() == Some(tz.as_str()) {
        return;
    }
    // Writable only for the persistent timezone write.
    let rw = sentryusb_config::rootfs::WritableRoot::acquire();
    if sentryusb_shell::run("timedatectl", &["set-timezone", &tz])
        .await
        .is_ok()
    {
        let _ = std::fs::write("/etc/timezone", format!("{}\n", tz));
        tracing::info!("timezone (auto) resolved on boot: {}", tz);
    }
    drop(rw);
}

/// Translates legacy tzdata aliases to canonical IANA names.
fn normalize_timezone(tz: &str) -> String {
    match tz {
        // US aliases.
        "US/Alaska" => "America/Anchorage",
        "US/Aleutian" => "America/Adak",
        "US/Arizona" => "America/Phoenix",
        "US/Central" => "America/Chicago",
        "US/East-Indiana" => "America/Indiana/Indianapolis",
        "US/Eastern" => "America/New_York",
        "US/Hawaii" => "Pacific/Honolulu",
        "US/Indiana-Starke" => "America/Indiana/Knox",
        "US/Michigan" => "America/Detroit",
        "US/Mountain" => "America/Denver",
        "US/Pacific" => "America/Los_Angeles",
        "US/Samoa" => "Pacific/Pago_Pago",
        // Single-name aliases.
        "GMT" | "UTC" | "Universal" | "Zulu" => "UTC",
        "Navajo" => "America/Denver",
        "Cuba" => "America/Havana",
        "Egypt" => "Africa/Cairo",
        "Eire" => "Europe/Dublin",
        "GB" | "GB-Eire" => "Europe/London",
        "Hongkong" => "Asia/Hong_Kong",
        "Iceland" => "Atlantic/Reykjavik",
        "Iran" => "Asia/Tehran",
        "Israel" => "Asia/Jerusalem",
        "Jamaica" => "America/Jamaica",
        "Japan" => "Asia/Tokyo",
        "Kwajalein" => "Pacific/Kwajalein",
        "Libya" => "Africa/Tripoli",
        "Poland" => "Europe/Warsaw",
        "Portugal" => "Europe/Lisbon",
        "Singapore" => "Asia/Singapore",
        "Turkey" => "Europe/Istanbul",
        other => return other.to_string(),
    }
    .to_string()
}

#[cfg(test)]
mod set_ini_key_tests {
    use super::set_ini_key;

    const STOCK: &str = "[server]\n#use-ipv6=yes\nuse-ipv4=yes\n\n[publish]\n#publish-aaaa-on-ipv4=yes\n";

    #[test]
    fn uncomments_stock_defaults_in_place() {
        let (out, changed) = set_ini_key(STOCK, "server", "use-ipv6", "no");
        assert!(changed);
        assert_eq!(out, "[server]\nuse-ipv6=no\nuse-ipv4=yes\n\n[publish]\n#publish-aaaa-on-ipv4=yes\n");
    }

    #[test]
    fn avahi_settings_turn_off_the_workstation_record() {
        let stock = "[server]\nuse-ipv4=yes\n\n[publish]\n#publish-workstation=yes\npublish-hinfo=no\n";
        let mut conf = stock.to_string();
        for (section, key, value) in super::AVAHI_IPV4_ONLY {
            conf = set_ini_key(&conf, section, key, value).0;
        }
        assert_eq!(
            conf,
            "[server]\nuse-ipv4=yes\nuse-ipv6=no\n\n[publish]\npublish-workstation=no\npublish-hinfo=no\npublish-aaaa-on-ipv4=no\n"
        );
    }

    #[test]
    fn idempotent_when_already_set() {
        let (once, _) = set_ini_key(STOCK, "publish", "publish-aaaa-on-ipv4", "no");
        let (twice, changed) = set_ini_key(&once, "publish", "publish-aaaa-on-ipv4", "no");
        assert!(!changed);
        assert_eq!(once, twice);
    }

    #[test]
    fn only_touches_key_in_target_section() {
        let conf = "[publish]\n#use-ipv6=yes\n";
        let (out, changed) = set_ini_key(conf, "server", "use-ipv6", "no");
        assert!(changed);
        assert_eq!(out, "[publish]\n#use-ipv6=yes\n[server]\nuse-ipv6=no\n");
    }

    #[test]
    fn inserts_key_when_section_exists_without_it() {
        let conf = "[server]\nuse-ipv4=yes\n\n[wide-area]\nenable-wide-area=yes\n";
        let (out, changed) = set_ini_key(conf, "server", "use-ipv6", "no");
        assert!(changed);
        assert_eq!(out, "[server]\nuse-ipv4=yes\nuse-ipv6=no\n\n[wide-area]\nenable-wide-area=yes\n");
    }

    #[test]
    fn appends_missing_section_at_end() {
        let conf = "[server]\nuse-ipv4=yes\n";
        let (out, changed) = set_ini_key(conf, "publish", "publish-aaaa-on-ipv4", "no");
        assert!(changed);
        assert_eq!(out, "[server]\nuse-ipv4=yes\n[publish]\npublish-aaaa-on-ipv4=no\n");
    }

    #[test]
    fn dedupes_conflicting_assignments_in_section() {
        let conf = "[server]\nuse-ipv6=yes\n# use-ipv6=no\nuse-ipv6=yes\n";
        let (out, changed) = set_ini_key(conf, "server", "use-ipv6", "no");
        assert!(changed);
        assert_eq!(out, "[server]\nuse-ipv6=no\n");
    }

    #[test]
    fn does_not_match_prefixed_keys() {
        let conf = "[server]\nuse-ipv6-foo=yes\n";
        let (out, changed) = set_ini_key(conf, "server", "use-ipv6", "no");
        assert!(changed);
        assert_eq!(out, "[server]\nuse-ipv6-foo=yes\nuse-ipv6=no\n");
    }
}

#[cfg(test)]
mod timezone_normalize_tests {
    use super::normalize_timezone;

    #[test]
    fn maps_us_aliases() {
        assert_eq!(normalize_timezone("US/Eastern"), "America/New_York");
        assert_eq!(normalize_timezone("US/Pacific"), "America/Los_Angeles");
        assert_eq!(normalize_timezone("US/Hawaii"), "Pacific/Honolulu");
    }

    #[test]
    fn passes_canonical_through() {
        assert_eq!(normalize_timezone("America/New_York"), "America/New_York");
        assert_eq!(normalize_timezone("Europe/Berlin"), "Europe/Berlin");
    }

    #[test]
    fn maps_single_name_legacy() {
        assert_eq!(normalize_timezone("Japan"), "Asia/Tokyo");
        assert_eq!(normalize_timezone("Eire"), "Europe/Dublin");
    }
}

#[cfg(test)]
mod timezone_extract_tests {
    use super::extract_timezone;

    #[test]
    fn parses_first_party_geoip_json() {
        let body = r#"{"ip":"203.0.113.7","country":"US","region":"CA","city":"Mountain View","timeZone":"America/Los_Angeles"}"#;
        assert_eq!(extract_timezone(body).as_deref(), Some("America/Los_Angeles"));
    }

    #[test]
    fn parses_bare_text_fallback() {
        assert_eq!(extract_timezone("America/New_York\n").as_deref(), Some("America/New_York"));
    }

    #[test]
    fn parses_nested_geolite2_shape() {
        let body = r#"{"location":{"time_zone":"Europe/Berlin"}}"#;
        assert_eq!(extract_timezone(body).as_deref(), Some("Europe/Berlin"));
    }

    #[test]
    fn rejects_rate_limited_and_garbage() {
        assert_eq!(extract_timezone(r#"{"error":"rate_limited","message":"Too many requests."}"#), None);
        assert_eq!(extract_timezone("<!doctype html>"), None);
        assert_eq!(extract_timezone(""), None);
        assert_eq!(extract_timezone("auto"), None);
    }
}

/// Reads `/etc/timezone`, falling back to the `/etc/localtime` symlink.
fn current_timezone() -> Option<String> {
    if let Ok(raw) = std::fs::read_to_string("/etc/timezone") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    let s = link.to_string_lossy();
    s.find("/zoneinfo/").map(|idx| s[idx + "/zoneinfo/".len()..].to_string())
}

/// Configures the Pi 5 RTC or an external DS3231 on other models.
pub async fn configure_rtc(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    if env.pi_model == crate::env::PiModel::Pi5 {
        return configure_rtc_pi5(env, emitter).await;
    }
    configure_rtc_ds3231(env, emitter).await
}

/// Configures the Pi 5 built-in RTC.
async fn configure_rtc_pi5(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    let config_path = match &env.piconfig_path {
        Some(p) => p.clone(),
        None => return Ok(false),
    };

    let enabled = env.get_bool("RTC_BATTERY_ENABLED", false);
    let trickle = env.get_bool("RTC_TRICKLE_CHARGE", false);

    // Skip when service and trickle-charge state already match.
    let service_path = "/lib/systemd/system/sentryusb-hwclock.service";
    let config = std::fs::read_to_string(&config_path).unwrap_or_default();
    let service_installed = Path::new(service_path).exists();
    let trickle_present = config.lines().any(|l| l.starts_with("dtparam=rtc_bbat_vchg"));

    if enabled && service_installed && (trickle == trickle_present) {
        return Ok(false);
    }
    if !enabled && !service_installed && !trickle_present {
        return Ok(false);
    }

    emitter.begin_phase("rtc", "Real-time clock");

    if enabled {
        emitter.progress("Enabling RTC battery support");

        // Do not let fake-hwclock compete with the hardware RTC.
        if sentryusb_shell::run("systemctl", &["is-enabled", "fake-hwclock.service"])
            .await
            .map(|o| o.trim() == "enabled")
            .unwrap_or(false)
        {
            emitter.progress("Disabling fake-hwclock");
            let _ = sentryusb_shell::run("systemctl", &["stop", "fake-hwclock.service"]).await;
            let _ = sentryusb_shell::run("systemctl", &["disable", "fake-hwclock.service"]).await;
        }

        emitter.progress("Creating sentryusb-hwclock.service");
        std::fs::write(service_path, SENTRYUSB_HWCLOCK_SERVICE)?;
        let _ = sentryusb_shell::run("systemctl", &["daemon-reload"]).await;
        let _ = sentryusb_shell::run("systemctl", &["enable", "sentryusb-hwclock.service"]).await;

        // Seed the RTC before any setup-triggered reboot.
        rtc_sync_systohc(emitter).await;

        update_trickle_charge(&config_path, trickle, emitter)?;

        emitter.progress("RTC battery support enabled");
    } else {
        emitter.progress("RTC battery support disabled, ensuring fake-hwclock is active");

        if Path::new(service_path).exists() {
            let _ = sentryusb_shell::run("systemctl", &["stop", "sentryusb-hwclock.service"]).await;
            let _ = sentryusb_shell::run("systemctl", &["disable", "sentryusb-hwclock.service"]).await;
            let _ = std::fs::remove_file(service_path);
            let _ = sentryusb_shell::run("systemctl", &["daemon-reload"]).await;
        }

        update_trickle_charge(&config_path, false, emitter)?;

        // Restore fake-hwclock when hardware RTC support is disabled.
        if sentryusb_shell::run("systemctl", &["is-enabled", "fake-hwclock.service"])
            .await
            .map(|o| o.trim() == "disabled")
            .unwrap_or(false)
        {
            emitter.progress("Re-enabling fake-hwclock");
            let _ = sentryusb_shell::run("systemctl", &["enable", "fake-hwclock.service"]).await;
        }

        emitter.progress("fake-hwclock restored");
    }

    Ok(true)
}

/// Configures an external DS3231 I²C RTC.
async fn configure_rtc_ds3231(env: &SetupEnv, emitter: &SetupEmitter) -> Result<bool> {
    if !env.get_bool("RTC_BATTERY_ENABLED", false) {
        return Ok(false);
    }

    let config_path = match &env.piconfig_path {
        Some(p) => p.clone(),
        None => return Ok(false),
    };
    let config = std::fs::read_to_string(&config_path).unwrap_or_default();
    if config.contains("dtoverlay=i2c-rtc,ds3231") {
        return Ok(false);
    }

    emitter.begin_phase("rtc", "Real-time clock");
    emitter.progress("Configuring RTC (DS3231)...");

    let addition = if env.get_bool("RTC_TRICKLE_CHARGE", false) {
        "\ndtoverlay=i2c-rtc,ds3231,trickle-resistor-ohms=11800\n"
    } else {
        "\ndtoverlay=i2c-rtc,ds3231\n"
    };
    std::fs::write(&config_path, format!("{}{}", config, addition))?;
    Ok(true)
}

/// Add or remove `dtparam=rtc_bbat_vchg=3000000` in config.txt.
fn update_trickle_charge(config_path: &str, enable: bool, emitter: &SetupEmitter) -> Result<()> {
    let content = std::fs::read_to_string(config_path).unwrap_or_default();
    let has_active = content.lines().any(|l| l.starts_with("dtparam=rtc_bbat_vchg"));

    if enable {
        if has_active {
            // Normalize existing trickle voltage.
            let new: String = content
                .lines()
                .map(|l| {
                    if l.trim_start_matches('#').starts_with("dtparam=rtc_bbat_vchg") {
                        "dtparam=rtc_bbat_vchg=3000000".to_string()
                    } else {
                        l.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(config_path, new + "\n")?;
        } else {
            emitter.progress("Enabling RTC trickle charging (3.0V)");
            let mut new = content;
            if !new.ends_with('\n') {
                new.push('\n');
            }
            new.push_str("dtparam=rtc_bbat_vchg=3000000\n");
            std::fs::write(config_path, new)?;
        }
    } else if has_active {
        emitter.progress("Removing RTC trickle charging");
        let kept: Vec<&str> = content
            .lines()
            .filter(|l| !l.starts_with("dtparam=rtc_bbat_vchg"))
            .collect();
        let mut new = kept.join("\n");
        if content.ends_with('\n') {
            new.push('\n');
        }
        std::fs::write(config_path, new)?;
    }
    Ok(())
}

/// Writes system time through the RTC ioctl when minimal images lack `hwclock`.
async fn rtc_sync_systohc(emitter: &SetupEmitter) {
    if !Path::new("/dev/rtc0").exists() {
        info!("RTC: /dev/rtc0 not found, skipping systohc sync");
        return;
    }
    let py = r#"
import fcntl, struct, time
t = time.gmtime()
# struct rtc_time: sec, min, hour, mday, mon(0-based), year-1900, wday, yday, isdst
data = struct.pack('9i', t.tm_sec, t.tm_min, t.tm_hour, t.tm_mday, t.tm_mon-1, t.tm_year-1900, t.tm_wday, t.tm_yday, -1)
with open('/dev/rtc0', 'wb') as f:
    fcntl.ioctl(f.fileno(), 0x4024700a, data)  # RTC_SET_TIME
"#;
    match sentryusb_shell::run("python3", &["-c", py]).await {
        Ok(_) => emitter.progress("Synced system time to RTC"),
        Err(_) => emitter.progress("Warning: failed to sync time to RTC"),
    }
}

const SENTRYUSB_HWCLOCK_SERVICE: &str = r#"[Unit]
Description=SentryUSB hardware clock sync
DefaultDependencies=no
After=dev-rtc0.device
Before=time-sync.target sysinit.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/bin/bash -c '\
  epoch=$(python3 -c "\
import fcntl, struct, calendar, time;\
f=open(\"/dev/rtc0\",\"rb\");\
d=fcntl.ioctl(f.fileno(),0x80247009,b\"\\x00\"*36);\
f.close();\
v=struct.unpack(\"9i\",d);\
t=time.struct_time((v[5]+1900,v[4]+1,v[3],v[2],v[1],v[0],v[6],v[7],v[8]));\
print(int(calendar.timegm(t)))\
" 2>/dev/null);\
  if [ -n "$epoch" ] && [ "$epoch" -gt 1704067200 ]; then\
    date -u -s "@$epoch" > /dev/null;\
  fi'

[Install]
WantedBy=sysinit.target
"#;

#[cfg(test)]
mod avahi_service_tests {
    use super::{avahi_service_xml, device_suffix};

    #[test]
    fn suffix_matches_the_ble_daemon() {
        assert_eq!(device_suffix(Some("0123456789abcdef0123456789abec92\n")), "EC92");
        assert_eq!(device_suffix(Some("ab")), "AB");
        assert_eq!(device_suffix(Some("  \n")), "0000");
        assert_eq!(device_suffix(None), "0000");
    }

    #[test]
    fn advertises_sentryusb_with_suffix_and_http_fallback() {
        let xml = avahi_service_xml("EC92");
        assert!(xml.contains("<name replace-wildcards=\"yes\">%h</name>"));
        assert!(xml.contains("<type>_sentryusb._tcp</type>"));
        assert!(xml.contains("<txt-record>path=/api</txt-record>"));
        assert!(xml.contains("<txt-record>suffix=EC92</txt-record>"));
        assert!(xml.contains("<type>_http._tcp</type>"));
        assert!(!xml.contains("@DEVICE_SUFFIX@"));
    }
}

#[cfg(test)]
mod bounded_shutdown_tests {
    use super::*;

    #[test]
    fn the_update_patch_writes_the_same_text() {
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        for text in [MOUNT_STOP_DROPIN, BLE_STOP_DROPIN, SHUTDOWN_TRACE_SERVICE, FINAL_GUARD_HOOK] {
            assert!(patch.contains(text.trim_end()), "apply-runtime-patches.sh has another text for:\n{text}");
        }
    }

    #[test]
    fn the_final_guard_is_an_executable_hook_that_never_waits() {
        use std::os::unix::fs::PermissionsExt;
        assert!(FINAL_GUARD_HOOK.starts_with("#!/bin/sh\n"));
        // Detached and in the background: systemd-shutdown waits for the hook
        // itself, never for the timer.
        assert!(FINAL_GUARD_HOOK.contains("setsid sh -c"));
        assert!(FINAL_GUARD_HOOK.lines().filter(|l| l.contains("sh -c \"$timer\"")).all(|l| l.trim_end().ends_with('&')));
        assert!(FINAL_GUARD_HOOK.contains("reboot) key=b"));
        assert!(FINAL_GUARD_HOOK.contains("poweroff) key=o"));
        let dir = std::env::temp_dir().join(format!("sentryusb-final-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        install_final_guard_at(&dir).unwrap();
        install_final_guard_at(&dir).unwrap();
        let path = dir.join("sentryusb-final-guard");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), FINAL_GUARD_HOOK);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!dir.join("sentryusb-final-guard.sentryusb-new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_trace_starts_with_a_shutdown_and_waits_for_nothing() {
        let has = |line: &str| SHUTDOWN_TRACE_SERVICE.lines().any(|l| l == line);
        assert!(has("DefaultDependencies=no"));
        assert!(has("WantedBy=reboot.target poweroff.target halt.target"));
        // Any ordering against mutable.mount would make its start wait for
        // the unmount (a stop is always ordered before a start).
        assert!(!SHUTDOWN_TRACE_SERVICE.contains("After=") && !SHUTDOWN_TRACE_SERVICE.contains("Before="));
        assert!(!SHUTDOWN_TRACE_SERVICE.contains("Conflicts="));
    }

    #[test]
    fn install_writes_every_file() {
        let dir = std::env::temp_dir().join(format!("sentryusb-bounded-shutdown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let etc = dir.as_path();
        install_bounded_shutdown_at(etc).unwrap();
        install_bounded_shutdown_at(etc).unwrap(); // twice is fine
        for (path, text) in shutdown_files(etc) {
            assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        }
        for t in ["reboot", "poweroff", "halt"] {
            let link = etc.join(format!("systemd/system/{t}.target.wants/sentryusb-shutdown-log.service"));
            assert!(std::fs::read_link(&link).unwrap().ends_with("sentryusb-shutdown-log.service"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod archive_service_tests {
    use super::ARCHIVE_SERVICE;

    #[test]
    fn the_archive_service_starts_early_and_stops_at_shutdown() {
        let has = |line: &str| ARCHIVE_SERVICE.lines().any(|l| l == line);
        // Early start: the car gets its drives without waiting for the network.
        assert!(has("DefaultDependencies=no"));
        assert!(has("WantedBy=backingfiles.mount"));
        assert!(!ARCHIVE_SERVICE.contains("network"));
        // Stopped at shutdown, before its shares are unmounted, within a bound.
        assert!(has("Conflicts=shutdown.target") && has("Before=shutdown.target"));
        assert!(has("After=mutable.mount backingfiles.mount mnt-archive.mount mnt-musicarchive.mount"));
        assert!(has("TimeoutStopSec=25"));
        // The drives come back from the car once the loop has stopped, so
        // the footage partition can be unmounted. A failure is ignored.
        // Bounded too: a gadget unbind stuck in the kernel must not hold up
        // a reboot, and the shutdown log records that the step finished.
        assert!(has("ExecStopPost=-/usr/bin/timeout -k 2 15 /bin/bash /root/bin/disable_gadget.sh"));
        assert!(ARCHIVE_SERVICE.contains("shutdown-trace note"));
        // The after-update patch and the legacy setup script write the same unit.
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        let legacy = include_str!("../../../setup/pi/configure.sh");
        assert!(patch.contains(ARCHIVE_SERVICE.trim_end()), "apply-runtime-patches.sh has another unit text");
        assert!(legacy.contains(ARCHIVE_SERVICE), "configure.sh has another unit text");
    }
}

#[cfg(test)]
mod hardware_watchdog_tests {
    use super::{install_hardware_watchdog, POWEROFF_TARGET_DROPIN, REBOOT_TARGET_DROPIN, WATCHDOG_DROPIN};

    #[test]
    fn the_patch_and_the_legacy_setup_write_the_same_texts() {
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        let legacy = include_str!("../../../setup/pi/setup-sentryusb");
        for (text, variable, path) in [
            (WATCHDOG_DROPIN, "want", "/etc/systemd/system.conf.d/99-sentryusb-watchdog.conf"),
            (REBOOT_TARGET_DROPIN, "want_reboot", "/etc/systemd/system/reboot.target.d/99-sentryusb.conf"),
            (POWEROFF_TARGET_DROPIN, "want_poweroff", "/etc/systemd/system/poweroff.target.d/99-sentryusb.conf"),
        ] {
            // The patch writes the variable and one newline.
            let body = text.strip_suffix('\n').unwrap();
            assert!(!body.ends_with('\n') && !body.contains('\''));
            assert!(patch.contains(&format!("    local {variable}='{body}'\n")), "apply-runtime-patches.sh has another text for {path}");
            assert!(legacy.contains(&format!("cat > {path} << 'EOF'\n{text}EOF\n")), "setup-sentryusb has another text for {path}");
        }
    }

    #[test]
    fn fresh_installs_stop_the_web_server_within_20_seconds() {
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        assert!(patch.contains("TimeoutStopSec=20' \"$unit\""));
        for script in [include_str!("../../../setup/pi/setup-sentryusb"), include_str!("../../../install-pi.sh")] {
            let unit = script.split("cat > /etc/systemd/system/sentryusb.service << 'EOF'\n").nth(1)
                .and_then(|rest| rest.split("\nEOF\n").next()).unwrap();
            assert_eq!(unit.lines().filter(|l| l.starts_with("TimeoutStopSec=")).collect::<Vec<_>>(), ["TimeoutStopSec=20"]);
        }
    }

    #[test]
    fn installs_the_files_and_removes_the_old_one() {
        let root = std::env::temp_dir().join(format!("sentryusb-watchdog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old = root.join("system.conf.d/10-sentryusb-watchdog.conf");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "[Manager]\nRuntimeWatchdogSec=15\n").unwrap();
        // Twice: the second run changes nothing.
        for _ in 0..2 {
            install_hardware_watchdog(&root).unwrap();
            assert!(!old.exists());
            let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
            assert_eq!(read("system.conf.d/99-sentryusb-watchdog.conf"), WATCHDOG_DROPIN);
            assert_eq!(read("system/reboot.target.d/99-sentryusb.conf"), REBOOT_TARGET_DROPIN);
            assert_eq!(read("system/poweroff.target.d/99-sentryusb.conf"), POWEROFF_TARGET_DROPIN);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod wifi_keeper_service_tests {
    use super::WIFI_KEEPER_SERVICE;

    #[test]
    fn the_wifi_keeper_service_is_the_same_everywhere_and_does_not_depend_on_the_archive_loop() {
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        let legacy = include_str!("../../../setup/pi/configure.sh");
        assert!(patch.contains(WIFI_KEEPER_SERVICE.trim_end()), "apply-runtime-patches.sh has another unit text");
        assert!(legacy.contains(WIFI_KEEPER_SERVICE), "configure.sh has another unit text");
        for other in ["sentryusb-archive", "sentryusb.service", "mutable.mount", "backingfiles", "FailureAction", "StartLimitAction"] {
            assert!(!WIFI_KEEPER_SERVICE.contains(other), "{other}");
        }
        // The script it runs is installed by setup and by every update.
        assert!(crate::scripts::archive_runtime_scripts().iter().any(|(name, text)| *name == "wifi-keeper" && text.contains("tick()")));
    }
}

#[cfg(test)]
mod drive_watch_service_tests {
    #[test]
    fn the_watcher_restarts_quickly_and_waits_for_nothing_slow() {
        let unit = super::DRIVE_WATCH_SERVICE;
        assert!(unit.contains("ExecStart=/opt/sentryusb/sentryusb drive-watch"));
        assert!(unit.contains("Restart=always") && unit.contains("RestartSec=2"));
        assert!(unit.contains("Before=sentryusb-archive.service"));
        assert!(!unit.contains("network") && !unit.contains("backingfiles.mount"));
        // Its dropout history is on /mutable, a nofail mount that
        // local-fs.target does not wait for.
        assert!(unit.lines().any(|l| l == "After=mutable.mount"));
        assert!(!unit.contains("Requires") && !unit.contains("local-fs.target"));
    }
}

#[cfg(test)]
mod stuck_guard_service_tests {
    use super::STUCK_GUARD_SERVICE;

    #[test]
    fn the_stuck_guard_service_is_the_same_everywhere_and_never_restarts_the_pi_by_failing() {
        let has = |line: &str| STUCK_GUARD_SERVICE.lines().any(|l| l == line);
        assert!(has("ExecStart=/opt/sentryusb/sentryusb stuck-guard") && has("Restart=always") && has("RestartSec=10"));
        assert!(has("OOMScoreAdjust=-900") && has("Nice=-5"));
        assert!(!STUCK_GUARD_SERVICE.contains("FailureAction") && !STUCK_GUARD_SERVICE.contains("StartLimitAction"));
        // Stopped early in a shutdown, like any service.
        assert!(!STUCK_GUARD_SERVICE.contains("DefaultDependencies"));
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        let shell_setup = include_str!("../../../setup/pi/setup-sentryusb");
        assert!(patch.contains(STUCK_GUARD_SERVICE.trim_end()), "apply-runtime-patches.sh has another unit text");
        assert!(shell_setup.contains(STUCK_GUARD_SERVICE), "setup-sentryusb has another unit text");
    }
}
