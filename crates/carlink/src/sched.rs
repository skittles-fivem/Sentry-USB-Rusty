//! Small S/B.1a helpers with shared vectors (`sched.json`): the `days` mapping,
//! clock-of-day windows, the `lat`/`lon` normalisation and tolerance, and the
//! S.4 mirror acceptance rule (SM's rule, kept here so both sides test the same
//! cases).

/// B.1a `days` → the protocol's `days_of_week`. Both are bit 0 = Sunday …
/// bit 6 = Saturday (`crates/tesla_ble/src/schedules.rs`), so the map is the
/// identity on 1..=127.
pub fn days_to_protocol(days: u8) -> Option<i32> {
    (1..=127).contains(&days).then_some(i32::from(days))
}

pub fn days_from_protocol(d: i32) -> Option<u8> {
    u8::try_from(d).ok().filter(|d| (1..=127).contains(d))
}

/// Is local minute `minute` (0..=1439) of weekday `weekday` (0 = Sunday) inside
/// the window `start`..`end` on `days`? A window with `end < start` crosses
/// midnight and its bit names the day it **starts** (B.1a).
// SPEC-Q40: `start` is inclusive and `end` exclusive; `start == end` never occurs (S.3 refuses it).
pub fn in_window(start: u16, end: u16, days: u8, weekday: u8, minute: u16) -> bool {
    let bit = |d: u8| days & (1 << (d % 7)) != 0;
    if start <= end {
        bit(weekday) && minute >= start && minute < end
    } else {
        (bit(weekday) && minute >= start) || (bit((weekday + 6) % 7) && minute < end)
    }
}

/// A car schedule's `name` as the Pi publishes it (S.2 "Car field values"):
/// every Cc, Cf, U+2028 and U+2029 removed, then cut to 40 scalar values;
/// `None` ("Unnamed", no `name` key) when nothing or only White_Space is left.
pub fn car_name(name: &str) -> Option<String> {
    crate::encoding::sanitise_name(name, crate::payload::NAME_MAX)
}

/// S.2: the car's float degrees × 10^6, rounded half away from zero.
// SPEC-Q40: the product is taken in f64 from the exact f32 value.
pub fn micro_degrees(deg: f32) -> i64 {
    (f64::from(deg) * 1e6).round() as i64
}

/// S.2: `lat`/`lon` are equal when within 20 micro-degrees.
// SPEC-Q40: "within" is inclusive (a difference of exactly 20 is equal).
pub fn latlon_equal(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= 20
}

/// The S.4 decision for one verified `sched` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mirror {
    Accept,
    /// Silent drop (an old retained copy or a duplicate).
    Drop,
    /// Ignore and write `car-sched-version-conflict`.
    Conflict,
}

impl Mirror {
    pub fn as_str(self) -> &'static str {
        match self {
            Mirror::Accept => "accept",
            Mirror::Drop => "drop",
            Mirror::Conflict => "conflict",
        }
    }
}

/// S.4 "Accepting a `sched`". `same_content`: `shared`, `tz` and `items` equal
/// field for field to the stored mirror's.
pub fn mirror_decision(stored: bool, last_n: u64, last_ver: u64, n: u64, ver: u64, same_content: bool) -> Mirror {
    if stored {
        if n <= last_n {
            Mirror::Drop
        } else if ver > last_ver || (ver == last_ver && same_content) {
            Mirror::Accept
        } else {
            Mirror::Conflict
        }
    } else if n < last_n {
        Mirror::Drop
    } else if ver < last_ver {
        Mirror::Conflict
    } else {
        Mirror::Accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_windows() {
        assert_eq!(days_to_protocol(62), Some(62));
        assert_eq!(days_to_protocol(0), None);
        assert_eq!(days_to_protocol(128), None);
        assert_eq!(days_from_protocol(64), Some(64));
        // 22:00–02:00 on Monday (bit 1): Monday 23:00 and Tuesday 01:00 are in.
        assert!(in_window(1320, 120, 2, 1, 1380));
        assert!(in_window(1320, 120, 2, 2, 60));
        assert!(!in_window(1320, 120, 2, 1, 60));
        assert!(!in_window(1320, 120, 2, 2, 1380));
        // Saturday night into Sunday.
        assert!(in_window(1320, 120, 64, 0, 0));
        assert!(in_window(240, 420, 127, 3, 240));
        assert!(!in_window(240, 420, 127, 3, 420));
    }

    #[test]
    fn latlon() {
        assert_eq!(micro_degrees(52.370216), 52_370_216);
        assert_eq!(micro_degrees(-33.86882), -33_868_820);
        assert!(latlon_equal(52_370_216, 52_370_236));
        assert!(!latlon_equal(52_370_216, 52_370_237));
    }

    #[test]
    fn mirror() {
        assert_eq!(mirror_decision(true, 5, 10, 5, 11, false), Mirror::Drop);
        assert_eq!(mirror_decision(true, 5, 10, 6, 11, false), Mirror::Accept);
        assert_eq!(mirror_decision(true, 5, 10, 6, 10, true), Mirror::Accept);
        assert_eq!(mirror_decision(true, 5, 10, 6, 10, false), Mirror::Conflict);
        assert_eq!(mirror_decision(true, 5, 10, 6, 9, true), Mirror::Conflict);
        assert_eq!(mirror_decision(false, 5, 10, 5, 10, true), Mirror::Accept);
        assert_eq!(mirror_decision(false, 5, 10, 4, 10, true), Mirror::Drop);
        assert_eq!(mirror_decision(false, 5, 10, 5, 9, true), Mirror::Conflict);
    }
}
