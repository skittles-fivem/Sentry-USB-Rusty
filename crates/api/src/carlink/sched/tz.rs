//! The Pi's IANA zone name for `sched` `tz` (S.2, P4.6): `bh` and `wu` times
//! are wall-clock minutes in this zone. Only a name that looks like an IANA
//! name is used (no POSIX `<…>` or offset strings); `UTC`/`Etc/UTC` only when
//! that is what the system says.

use std::path::Path;

/// An IANA-looking zone name: the S.2 `tz` pattern, at least one letter, no
/// leading `/` or `-`, no `..`, and no POSIX offset forms such as `EST5EDT`'s
/// relatives `UTC+3` / `GMT-2` (the `Etc/GMT±N` names are IANA's and allowed).
pub(crate) fn is_iana(s: &str) -> bool {
    if !sentryusb_carlink::payload::is_tz(s) || s.starts_with(['/', '-', '+']) || s.contains("..") || s.ends_with('/') {
        return false;
    }
    if !s.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    // A bare offset ("UTC+3", "GMT-2") is not a zone name; "Etc/GMT-2" is.
    let bare_offset = !s.contains('/') && s.contains(['+', '-']) && s.bytes().any(|b| b.is_ascii_digit());
    !bare_offset
}

/// The zone from `/etc/timezone` text.
fn from_timezone_file(text: &str) -> Option<String> {
    let name = text.lines().next()?.trim();
    is_iana(name).then(|| name.to_string())
}

/// The zone from the `/etc/localtime` symlink target (`…/zoneinfo/<name>`).
fn from_localtime_target(target: &Path) -> Option<String> {
    let s = target.to_str()?;
    let name = s.rsplit_once("zoneinfo/")?.1;
    let name = name.strip_prefix("posix/").or_else(|| name.strip_prefix("right/")).unwrap_or(name);
    is_iana(name).then(|| name.to_string())
}

/// The Pi's zone now: `timedatectl show -p Timezone --value`, else
/// `/etc/timezone`, else the `/etc/localtime` symlink. None when none of them
/// names a zone (the `schedules` group then counts as off).
#[cfg_attr(test, allow(dead_code))] // the tests use FakeSources
pub(crate) fn name() -> Option<String> {
    if let Ok(out) = std::process::Command::new("timedatectl").args(["show", "-p", "Timezone", "--value"]).output() {
        if out.status.success() {
            if let Some(n) = std::str::from_utf8(&out.stdout).ok().and_then(from_timezone_file) {
                return Some(n);
            }
        }
    }
    if let Some(n) = std::fs::read_to_string("/etc/timezone").ok().as_deref().and_then(from_timezone_file) {
        return Some(n);
    }
    std::fs::read_link("/etc/localtime").ok().as_deref().and_then(from_localtime_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_iana_looking_names() {
        for ok in ["Europe/Amsterdam", "America/Argentina/Buenos_Aires", "UTC", "Etc/UTC", "Etc/GMT-2", "America/Port-au-Prince"] {
            assert!(is_iana(ok), "{ok}");
        }
        for bad in ["", "<+03>-3", "UTC+3", "GMT-2", "/etc/x", "../x", "Europe/", "123", "EST 5", &"a".repeat(65)] {
            assert!(!is_iana(bad), "{bad}");
        }
        assert_eq!(from_timezone_file("Europe/Berlin\n").as_deref(), Some("Europe/Berlin"));
        assert_eq!(from_localtime_target(Path::new("/usr/share/zoneinfo/Europe/Paris")).as_deref(), Some("Europe/Paris"));
        assert_eq!(from_localtime_target(Path::new("../usr/share/zoneinfo/posix/Asia/Tokyo")).as_deref(), Some("Asia/Tokyo"));
        assert_eq!(from_localtime_target(Path::new("/etc/x")), None);
    }
}
