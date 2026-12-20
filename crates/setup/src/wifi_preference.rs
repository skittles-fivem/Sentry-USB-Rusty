//! Preferred Wi-Fi adapter (Settings > Network): which kind of Wi-Fi adapter
//! carries the Pi's station connection when it has a USB adapter and a
//! built-in one. archiveloop (`wifi_pref_*` in run/archiveloop) switches at
//! runtime; this module holds what the setting changes on disk and the
//! adapter classification shared by the web API and the hotspot.
//!
//! What it writes: one NetworkManager connection default,
//! /etc/NetworkManager/conf.d/sentryusb-wifi-preference.conf, giving the
//! backup adapter's connections a higher route metric (700; NetworkManager's
//! Wi-Fi default is 600). Both adapters may connect at boot with their own
//! profiles (netplan's included, which leave the metric unset), and the
//! preferred one carries the traffic from its first connection, whichever
//! driver loaded first. No profile is edited, so netplan regenerating its
//! profiles changes nothing. The file is written when the setting is saved
//! and removed for Automatic.
//!
//! "Both" (`usb-live`): the USB adapter is preferred as with `usb`, but the
//! built-in adapter is never put on standby. Both stay connected to the same
//! network; archiveloop's live checker moves the traffic to the built-in
//! adapter within seconds when the USB link fails and may archive over both
//! links at once. Two interfaces on one subnet need the ARP and reverse-path
//! settings in [`SYSCTL_CONF`] (each address answered and announced only by
//! its own interface, replies allowed back on either), written here while
//! that mode is set and removed otherwise.

use std::path::{Path, PathBuf};

/// The setting's key in sentryusb.conf.
pub const SETTING: &str = "PREFERRED_WIFI_ADAPTER";
/// The NetworkManager connection default written for usb/builtin.
pub const NM_CONF: &str = "/etc/NetworkManager/conf.d/sentryusb-wifi-preference.conf";
/// archiveloop's status for the web UI.
pub const STATUS_FILE: &str = "/run/sentryusb_wifi_pref.json";
/// archiveloop's runtime state (`standby=<iface>` while it holds a backup off).
pub const STATE_FILE: &str = "/run/sentryusb_wifi_pref.state";
/// The kernel settings for two Wi-Fi interfaces on one subnet (`usb-live`).
pub const SYSCTL_CONF: &str = "/etc/sysctl.d/90-sentryusb-wifi-live-backup.conf";
/// archiveloop's last archive run over one or both links (`usb-live`).
pub const ARCHIVE_LINKS_FILE: &str = "/run/sentryusb_archive_links.json";
/// The keys [`SYSCTL_CONF`] sets, with the value it sets and the kernel
/// default it goes back to when the mode is turned off. `all` only: the
/// kernel takes the larger of `all` and an interface's own value for these
/// three, so every interface is covered (also one added later), and no
/// `default` value is copied onto interfaces made while the mode is on,
/// where resetting `all` would not undo it.
pub const SYSCTL_KEYS: &[(&str, &str, &str)] = &[
    ("net.ipv4.conf.all.arp_ignore", "1", "0"),
    ("net.ipv4.conf.all.arp_announce", "2", "0"),
    ("net.ipv4.conf.all.rp_filter", "2", "0"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preference {
    Auto,
    Usb,
    Builtin,
    /// USB preferred, built-in connected as a live backup ("Both").
    UsbLive,
}

impl Preference {
    /// Missing, empty or unknown values are Automatic.
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase()).as_deref() {
            Some("usb") => Preference::Usb,
            Some("usb-live" | "usb-hot" | "both") => Preference::UsbLive,
            Some("builtin" | "built-in" | "internal") => Preference::Builtin,
            _ => Preference::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Preference::Auto => "auto",
            Preference::Usb => "usb",
            Preference::Builtin => "builtin",
            Preference::UsbLive => "usb-live",
        }
    }

    /// Which adapter carries the traffic: `usb-live` prefers the USB one.
    pub fn base(self) -> Self {
        match self {
            Preference::UsbLive => Preference::Usb,
            other => other,
        }
    }

    /// Both adapters stay connected (no standby).
    pub fn is_live(self) -> bool {
        self == Preference::UsbLive
    }
}

/// The saved preference.
pub fn current() -> Preference {
    let path = sentryusb_config::find_config_path();
    match sentryusb_config::parse_file(path) {
        Ok((active, _)) => Preference::parse(active.get(SETTING).map(String::as_str)),
        Err(_) => Preference::Auto,
    }
}

/// True when a network interface's resolved device path is on USB
/// (`…/usb1/1-1/1-1.2/1-1.2:1.0`); SDIO, PCIe and platform devices are not.
pub fn is_usb_device_path(path: &Path) -> bool {
    path.components().any(|c| {
        let c = c.as_os_str().to_string_lossy();
        c.strip_prefix("usb").is_some_and(|n| !n.is_empty() && n.chars().all(|ch| ch.is_ascii_digit()))
    })
}

/// One Wi-Fi adapter: interface name, on USB or not, kernel driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub usb: bool,
    pub driver: Option<String>,
}

/// The Wi-Fi adapters under a `class/net` directory (`/sys/class/net`), the
/// hotspot interface excluded, sorted by name.
pub fn adapters_in(class_net: &Path) -> Vec<Adapter> {
    let mut out: Vec<Adapter> = std::fs::read_dir(class_net)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let dir = entry.path();
            if name == "ap0" || !(dir.join("wireless").exists() || dir.join("phy80211").exists()) {
                return None;
            }
            let device: PathBuf = std::fs::canonicalize(dir.join("device")).ok()?;
            let driver = std::fs::canonicalize(device.join("driver"))
                .ok()
                .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()));
            Some(Adapter { name, usb: is_usb_device_path(&device), driver })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The adapters on this Pi.
pub fn adapters() -> Vec<Adapter> {
    adapters_in(Path::new("/sys/class/net"))
}

/// The interface to put the Away Mode hotspot (ap0) on when a preference is
/// set: the first built-in adapter. Its radio is free while it is the backup
/// on standby, and a USB adapter may not support a hotspot next to its
/// station at all. None means: keep the usual choice.
pub fn hotspot_parent(pref: Preference, adapters: &[Adapter]) -> Option<String> {
    if pref == Preference::Auto {
        return None;
    }
    let builtin = adapters.iter().find(|a| !a.usb)?;
    adapters.iter().any(|a| a.usb).then(|| builtin.name.clone())
}

/// The connection default for a preference; None for Automatic. The driver
/// names come from the adapters on the Pi (brcmfmac on a Pi when none is
/// up), so a Rockchip board's built-in driver is matched too.
pub fn nm_conf_text(pref: Preference, adapters: &[Adapter]) -> Option<String> {
    let mut builtin: Vec<String> = adapters.iter().filter(|a| !a.usb).filter_map(|a| a.driver.clone()).collect();
    builtin.sort();
    builtin.dedup();
    if builtin.is_empty() {
        builtin.push("brcmfmac".into());
    }
    let matcher = match pref.base() {
        Preference::Auto => return None,
        // The built-in Wi-Fi is the backup.
        Preference::Usb | Preference::UsbLive => builtin.iter().map(|d| format!("driver:{d}")).collect::<Vec<_>>().join(","),
        // Every other Wi-Fi device (USB adapters) is the backup.
        Preference::Builtin => {
            let mut m = vec!["type:wifi".to_string()];
            m.extend(builtin.iter().map(|d| format!("except:driver:{d}")));
            m.join(",")
        }
    };
    Some(format!(
        "# Managed by Sentry USB (Settings > Network > Preferred Wi-Fi adapter: {}).\n\
         # The backup Wi-Fi adapter's connections get a higher route metric, so the\n\
         # preferred adapter carries the traffic whenever both are connected.\n\
         [connection-sentryusb-wifi-backup]\n\
         match-device={matcher}\n\
         ipv4.route-metric=700\n\
         ipv6.route-metric=700\n",
        pref.as_str()
    ))
}

/// The adapter archiveloop holds on standby, from its state file text.
pub fn standby_in_state(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix("standby=")).map(str::trim).filter(|v| {
        !v.is_empty() && v.len() <= 15 && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    }).map(str::to_string)
}

/// True when the connection default at `path` already matches `pref`.
pub fn nm_conf_current(path: &Path, pref: Preference, adapters: &[Adapter]) -> bool {
    std::fs::read_to_string(path).ok() == nm_conf_text(pref, adapters)
}

/// The sysctl drop-in for a preference: only `usb-live`, where two Wi-Fi
/// interfaces are up on the same subnet. `all` keys, so an adapter plugged
/// in later is covered too (see [`SYSCTL_KEYS`]).
pub fn sysctl_text(pref: Preference) -> Option<String> {
    if !pref.is_live() {
        return None;
    }
    let mut out = String::from(
        "# Managed by Sentry USB (Settings > Network > Preferred Wi-Fi adapter: usb-live).\n\
         # Two Wi-Fi interfaces on one subnet: each address is answered and announced\n\
         # only by its own interface, and replies may come back on either.\n",
    );
    for (key, value, _) in SYSCTL_KEYS {
        out.push_str(&format!("{key}={value}\n"));
    }
    Some(out)
}

/// True when the sysctl drop-in at `path` already matches `pref`.
pub fn sysctl_current(path: &Path, pref: Preference) -> bool {
    std::fs::read_to_string(path).ok() == sysctl_text(pref)
}

/// Writes or removes the sysctl drop-in at `path`; true when it changed.
/// The caller holds the root file system writable.
pub fn apply_sysctl_at(path: &Path, pref: Preference) -> std::io::Result<bool> {
    apply_text_at(path, sysctl_text(pref))
}

/// Writes or removes the connection default at `path`. Returns true when
/// the file changed (NetworkManager then needs `nmcli general reload conf`).
/// The caller holds the root file system writable.
pub fn apply_nm_conf_at(path: &Path, pref: Preference, adapters: &[Adapter]) -> std::io::Result<bool> {
    apply_text_at(path, nm_conf_text(pref, adapters))
}

/// Writes `text` to `path` (atomically, only when it differs) or removes
/// the file for None. True when the file changed.
fn apply_text_at(path: &Path, text: Option<String>) -> std::io::Result<bool> {
    let current = std::fs::read_to_string(path).ok();
    match text {
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        },
        Some(text) if current.as_deref() == Some(text.as_str()) => Ok(false),
        Some(text) => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("sentryusb-new");
            std::fs::write(&tmp, text)?;
            std::fs::rename(&tmp, path)?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(name: &str, usb: bool, driver: &str) -> Adapter {
        Adapter { name: name.into(), usb, driver: Some(driver.into()) }
    }

    #[test]
    fn the_standby_adapter_is_read_from_the_state_file() {
        assert_eq!(standby_in_state("standby=wlan0\ndemoted_at=12\n").as_deref(), Some("wlan0"));
        assert_eq!(standby_in_state("standby=\ndemoted_at=12\n"), None);
        assert_eq!(standby_in_state("standby=wlan0; reboot\n"), None);
        assert_eq!(standby_in_state(""), None);
    }

    #[test]
    fn the_connection_default_is_checked_against_the_setting() {
        let dir = std::env::temp_dir().join(format!("sentryusb-wifi-pref-current-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pref.conf");
        let adapters = [a("wlan0", false, "brcmfmac"), a("wlan1", true, "rtw89_8922au")];
        // Automatic and no file: current. A hand-edited setting: not.
        assert!(nm_conf_current(&path, Preference::Auto, &adapters));
        assert!(!nm_conf_current(&path, Preference::Usb, &adapters));
        apply_nm_conf_at(&path, Preference::Usb, &adapters).unwrap();
        assert!(nm_conf_current(&path, Preference::Usb, &adapters));
        assert!(!nm_conf_current(&path, Preference::Builtin, &adapters));
        assert!(!nm_conf_current(&path, Preference::Auto, &adapters));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn both_prefers_usb_and_keeps_the_backup_connected() {
        assert_eq!(Preference::parse(Some("usb-live")), Preference::UsbLive);
        assert_eq!(Preference::parse(Some("USB-LIVE")), Preference::UsbLive);
        assert_eq!(Preference::parse(Some("both")), Preference::UsbLive);
        assert_eq!(Preference::UsbLive.as_str(), "usb-live");
        assert_eq!(Preference::UsbLive.base(), Preference::Usb);
        assert!(Preference::UsbLive.is_live());
        assert!(!Preference::Usb.is_live() && !Preference::Builtin.is_live() && !Preference::Auto.is_live());
        let both = [a("wlan0", false, "brcmfmac"), a("wlan1", true, "rtw89_8922au")];
        // Same route order as USB preferred, and the hotspot on the built-in adapter.
        let text = nm_conf_text(Preference::UsbLive, &both).unwrap();
        assert!(text.contains("\nmatch-device=driver:brcmfmac\n") && text.contains("\nipv4.route-metric=700\n"));
        assert_eq!(hotspot_parent(Preference::UsbLive, &both).as_deref(), Some("wlan0"));
    }

    #[test]
    fn the_same_subnet_sysctls_are_written_only_for_both() {
        for pref in [Preference::Auto, Preference::Usb, Preference::Builtin] {
            assert_eq!(sysctl_text(pref), None);
        }
        let text = sysctl_text(Preference::UsbLive).unwrap();
        for line in ["net.ipv4.conf.all.arp_ignore=1", "net.ipv4.conf.all.arp_announce=2",
                     "net.ipv4.conf.all.rp_filter=2"] {
            assert!(text.lines().any(|l| l == line), "{line}");
        }
        // No `default` keys: they would be copied onto interfaces made while
        // the mode is on, and resetting `all` would not undo those copies.
        assert!(!text.contains(".default."), "{text}");
        let dir = std::env::temp_dir().join(format!("sentryusb-wifi-pref-sysctl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sysctl.d/90-sentryusb-wifi-live-backup.conf");
        assert!(sysctl_current(&path, Preference::Usb));
        assert!(!sysctl_current(&path, Preference::UsbLive));
        assert!(apply_sysctl_at(&path, Preference::UsbLive).unwrap());
        assert!(!apply_sysctl_at(&path, Preference::UsbLive).unwrap());
        assert!(sysctl_current(&path, Preference::UsbLive));
        assert!(!sysctl_current(&path, Preference::Usb));
        assert!(apply_sysctl_at(&path, Preference::Usb).unwrap());
        assert!(!path.exists());
        assert!(!apply_sysctl_at(&path, Preference::Auto).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_setting_defaults_to_automatic() {
        assert_eq!(Preference::parse(None), Preference::Auto);
        assert_eq!(Preference::parse(Some("")), Preference::Auto);
        assert_eq!(Preference::parse(Some("bogus")), Preference::Auto);
        assert_eq!(Preference::parse(Some("USB")), Preference::Usb);
        assert_eq!(Preference::parse(Some("'builtin'")), Preference::Builtin);
        assert_eq!(Preference::parse(Some("built-in")), Preference::Builtin);
    }

    #[test]
    fn usb_paths_are_told_from_sdio_and_pcie() {
        assert!(is_usb_device_path(Path::new("/sys/devices/platform/scb/fd500000.pcie/pci0000:00/0000:01:00.0/usb1/1-1/1-1.2/1-1.2:1.0")));
        assert!(is_usb_device_path(Path::new("/sys/devices/platform/scb/xhci/usb2/2-2/2-2:1.0")));
        assert!(!is_usb_device_path(Path::new("/sys/devices/platform/soc/fe300000.mmcnr/mmc_host/mmc1/mmc1:0001/mmc1:0001:1")));
        assert!(!is_usb_device_path(Path::new("/sys/devices/platform/axi/1000120000.pcie/pci0000:00/0000:00:00.0")));
        assert!(!is_usb_device_path(Path::new("/sys/devices/platform/soc/usbphy")));
    }

    #[test]
    fn adapters_are_read_from_sysfs() {
        let dir = std::env::temp_dir().join(format!("sentryusb-wifi-pref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let class = dir.join("class/net");
        std::fs::create_dir_all(&class).unwrap();
        let mk = |name: &str, dev: &str, driver: &str| {
            let d = dir.join(dev);
            let drv = dir.join("drivers").join(driver);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::create_dir_all(&drv).unwrap();
            std::os::unix::fs::symlink(&drv, d.join("driver")).unwrap();
            let n = dir.join("net").join(name);
            std::fs::create_dir_all(n.join("wireless")).unwrap();
            std::os::unix::fs::symlink(&d, n.join("device")).unwrap();
            std::os::unix::fs::symlink(&n, class.join(name)).unwrap();
        };
        mk("wlan0", "devices/soc/mmc1/mmc1:0001:1", "brcmfmac");
        mk("wlan1", "devices/xhci/usb1/1-1/1-1.2/1-1.2:1.0", "rtw89_8922au");
        mk("ap0", "devices/soc/mmc1/mmc1:0001:2", "brcmfmac");
        std::fs::create_dir_all(dir.join("net/eth0")).unwrap();
        std::os::unix::fs::symlink(dir.join("net/eth0"), class.join("eth0")).unwrap();
        let found = adapters_in(&class);
        assert_eq!(found, vec![a("wlan0", false, "brcmfmac"), a("wlan1", true, "rtw89_8922au")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_backup_gets_the_higher_metric() {
        let both = [a("wlan0", false, "brcmfmac"), a("wlan1", true, "rtw89_8922au")];
        assert_eq!(nm_conf_text(Preference::Auto, &both), None);
        let usb = nm_conf_text(Preference::Usb, &both).unwrap();
        assert!(usb.contains("\nmatch-device=driver:brcmfmac\n"));
        assert!(usb.contains("\nipv4.route-metric=700\n") && usb.contains("\nipv6.route-metric=700\n"));
        let builtin = nm_conf_text(Preference::Builtin, &both).unwrap();
        assert!(builtin.contains("\nmatch-device=type:wifi,except:driver:brcmfmac\n"));
        // A Rockchip board's own driver; brcmfmac when nothing built-in is up.
        let rock = [a("wlan0", false, "bcmdhd")];
        assert!(nm_conf_text(Preference::Usb, &rock).unwrap().contains("match-device=driver:bcmdhd\n"));
        assert!(nm_conf_text(Preference::Usb, &[]).unwrap().contains("match-device=driver:brcmfmac\n"));
    }

    #[test]
    fn the_file_is_written_once_and_removed_for_automatic() {
        let dir = std::env::temp_dir().join(format!("sentryusb-wifi-pref-conf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("conf.d/sentryusb-wifi-preference.conf");
        let both = [a("wlan0", false, "brcmfmac"), a("wlan1", true, "rtw89_8922au")];
        assert!(apply_nm_conf_at(&path, Preference::Usb, &both).unwrap());
        assert!(!apply_nm_conf_at(&path, Preference::Usb, &both).unwrap());
        assert!(apply_nm_conf_at(&path, Preference::Builtin, &both).unwrap());
        assert!(apply_nm_conf_at(&path, Preference::Auto, &both).unwrap());
        assert!(!path.exists());
        assert!(!apply_nm_conf_at(&path, Preference::Auto, &both).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_hotspot_goes_on_the_built_in_adapter_only_with_a_preference() {
        let both = [a("wlan0", false, "brcmfmac"), a("wlan1", true, "rtw89_8922au")];
        assert_eq!(hotspot_parent(Preference::Usb, &both).as_deref(), Some("wlan0"));
        assert_eq!(hotspot_parent(Preference::Builtin, &both).as_deref(), Some("wlan0"));
        assert_eq!(hotspot_parent(Preference::Auto, &both), None);
        // One adapter: the usual choice.
        assert_eq!(hotspot_parent(Preference::Usb, &both[..1]), None);
        assert_eq!(hotspot_parent(Preference::Usb, &both[1..]), None);
    }
}
