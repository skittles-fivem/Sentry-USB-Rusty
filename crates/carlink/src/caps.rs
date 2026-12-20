//! I.4 limits on Sentry Mate's commands, all off until the owner sets one on
//! the Pi's page. The counters behind them are sliding windows over the Pi's
//! clock, persisted so a reboot does not reset them. Counted for every envelope
//! that passed every I.3 check and is not exempt ([`Resolved::limited`]), with a
//! limit set or not, so a new limit also sees the commands before it.

use crate::json::{Obj, Value};
use crate::registry::Resolved;

/// The largest limit the owner can set.
pub const LIMIT_MAX: u32 = 100;
/// The smallest "all commands" limit (no command at all is the master switch).
pub const ALL_LIMIT_MIN: u32 = 1;
/// The time stamps kept of opening verbs. `access_used_hour` (D.7) counts them,
/// so it stops at this number.
pub const OPENING_KEEP: usize = 1000;

/// The owner's limits; `None` is "No limit".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    /// Opening verbs per hour, 0..=[`LIMIT_MAX`] (0: none at all).
    pub opening_per_h: Option<u32>,
    /// T2 verbs per hour, the opening ones included, 0..=[`LIMIT_MAX`].
    pub risky_per_h: Option<u32>,
    /// All verbs but the exempt ones per minute, [`ALL_LIMIT_MIN`]..=[`LIMIT_MAX`].
    pub all_per_min: Option<u32>,
}

impl Limits {
    /// Every limit that is set is in its range.
    pub fn valid(&self) -> bool {
        self.opening_per_h.is_none_or(|n| n <= LIMIT_MAX)
            && self.risky_per_h.is_none_or(|n| n <= LIMIT_MAX)
            && self.all_per_min.is_none_or(|n| (ALL_LIMIT_MIN..=LIMIT_MAX).contains(&n))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bucket {
    /// All verbs but the exempt ones, per minute.
    All,
    /// Opening verbs, per hour.
    Opening,
    /// T2 verbs, per hour.
    Tier2,
}

/// Buckets of the fixed caps up to test.61. Their counters in an older
/// `state.json` are read and dropped.
const OLD_BUCKETS: [&str; 4] = ["wake", "honk_flash", "s_edit", "warmup_test"];

impl Bucket {
    pub const ALL: [Bucket; 3] = [Bucket::All, Bucket::Opening, Bucket::Tier2];

    pub fn as_str(self) -> &'static str {
        match self {
            Bucket::All => "all",
            Bucket::Opening => "opening",
            Bucket::Tier2 => "tier2",
        }
    }

    /// The window in ms.
    pub fn window_ms(self) -> u64 {
        match self {
            Bucket::All => 60_000,
            Bucket::Opening | Bucket::Tier2 => 3_600_000,
        }
    }

    /// The owner's limit, if one is set.
    pub fn limit(self, l: &Limits) -> Option<usize> {
        match self {
            Bucket::All => l.all_per_min,
            Bucket::Opening => l.opening_per_h,
            Bucket::Tier2 => l.risky_per_h,
        }
        .map(|n| n as usize)
    }

    /// How many time stamps are kept: never fewer than the largest limit, so
    /// dropping older ones cannot loosen a limit.
    fn keep(self) -> usize {
        match self {
            Bucket::Opening => OPENING_KEEP,
            Bucket::All | Bucket::Tier2 => LIMIT_MAX as usize,
        }
    }
}

/// The buckets an envelope for `r` counts against: none for an exempt command,
/// so it neither uses up a limit nor is held back by one.
// SPEC-Q126
pub fn buckets(r: &Resolved) -> Vec<Bucket> {
    if !r.limited() {
        return Vec::new();
    }
    let mut b = vec![Bucket::All];
    if r.opening {
        b.push(Bucket::Opening);
    }
    if r.tier == 2 {
        b.push(Bucket::Tier2);
    }
    b
}

/// The persisted counters: one list of acceptance times per bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caps {
    stamps: [Vec<u64>; 3],
}

fn idx(b: Bucket) -> usize {
    Bucket::ALL.iter().position(|x| *x == b).unwrap_or(0)
}

fn live(t: u64, now_ms: u64, window: u64) -> bool {
    // A time ahead of `now` (the clock went back) stays counted.
    t > now_ms || now_ms - t < window
}

impl Caps {
    /// Uses of `b` in its window at `now_ms` (at most the stamps kept).
    pub fn used(&self, b: Bucket, now_ms: u64) -> usize {
        self.stamps[idx(b)].iter().filter(|&&t| live(t, now_ms, b.window_ms())).count()
    }

    /// The first of these buckets whose limit is set and reached, if any.
    pub fn full(&self, bs: &[Bucket], now_ms: u64, limits: &Limits) -> Option<Bucket> {
        bs.iter().copied().find(|&b| b.limit(limits).is_some_and(|n| self.used(b, now_ms) >= n))
    }

    /// Count one accepted envelope.
    pub fn record(&mut self, bs: &[Bucket], now_ms: u64) {
        for &b in bs {
            self.stamps[idx(b)].push(now_ms);
        }
        self.prune(now_ms);
    }

    /// Drop the stamps outside their window, and above [`Bucket::keep`] the
    /// ones that would go first. A stamp more than one window ahead of `now`
    /// (the clock stepped back) is re-stamped to `now`: it still counts, for
    /// one window from now, instead of until the clock reaches it.
    // SPEC-Q41
    pub fn prune(&mut self, now_ms: u64) {
        for b in Bucket::ALL {
            let w = b.window_ms();
            let v = &mut self.stamps[idx(b)];
            for t in v.iter_mut() {
                if *t > now_ms.saturating_add(w) {
                    *t = now_ms;
                }
            }
            v.retain(|&t| live(t, now_ms, w));
            if v.len() > b.keep() {
                v.sort_unstable();
                v.drain(..v.len() - b.keep());
            }
        }
    }

    pub fn to_obj(&self) -> Obj {
        let mut o = Obj::new();
        for b in Bucket::ALL {
            o.push(b.as_str(), Value::Arr(self.stamps[idx(b)].iter().map(|&t| Value::Int(t as i64)).collect()));
        }
        o
    }

    pub fn from_obj(o: &Obj) -> Option<Caps> {
        let names: Vec<&str> = Bucket::ALL.iter().map(|b| b.as_str()).chain(OLD_BUCKETS).collect();
        o.only_keys(&names).ok()?;
        let mut c = Caps::default();
        for b in Bucket::ALL {
            if let Some(v) = o.get_opt(b.as_str()) {
                c.stamps[idx(b)] = v.as_arr()?.iter().map(Value::as_u64).collect::<Option<_>>()?;
            }
        }
        Some(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{ParseOptions, parse_object};
    use crate::registry::{Lookup, lookup};

    const NONE: Limits = Limits { opening_per_h: None, risky_per_h: None, all_per_min: None };

    fn res(v: &str, args: &str) -> Resolved {
        let Lookup::Row(r) = lookup(v) else { panic!() };
        r.resolve(&parse_object(args.as_bytes(), &ParseOptions::PAYLOAD).unwrap()).unwrap()
    }

    #[test]
    fn bucket_sets() {
        assert_eq!(buckets(&res("unlock", "{}")), vec![Bucket::All, Bucket::Opening, Bucket::Tier2]);
        assert_eq!(buckets(&res("tonneau", r#"{"action":"close"}"#)), vec![Bucket::All]);
        assert_eq!(buckets(&res("sunroof", r#"{"action":"vent"}"#)), vec![Bucket::All, Bucket::Opening, Bucket::Tier2]);
        for v in ["honk", "wake", "auto-secure", "warmup-test-start"] {
            assert_eq!(buckets(&res(v, "{}")), vec![Bucket::All], "{v}");
        }
        for (v, a) in [
            ("ping", "{}"),
            ("cancel", r#"{"all":true}"#),
            ("log-sync", r#"{"from_n":1}"#),
            ("log-push-now", "{}"),
            ("lock", "{}"),
            ("trunk-stop", "{}"),
            ("tonneau", r#"{"action":"stop"}"#),
            ("warmup-test-stop", "{}"),
        ] {
            assert_eq!(buckets(&res(v, a)), vec![], "{v}");
        }
        assert_eq!(buckets(&res("sentry-off", "{}")), vec![Bucket::All, Bucket::Tier2]);
    }

    #[test]
    fn sliding() {
        let mut c = Caps::default();
        let b = [Bucket::All];
        let two = Limits { all_per_min: Some(2), ..NONE };
        c.record(&b, 1000);
        c.record(&b, 2000);
        assert_eq!(c.full(&b, 2500, &NONE), None);
        assert_eq!(c.full(&b, 2500, &two), Some(Bucket::All));
        assert_eq!(c.full(&b, 60_999, &two), Some(Bucket::All));
        assert_eq!(c.full(&b, 61_000, &two), None);
        // 0 is a limit, not "none set".
        assert_eq!(c.full(&[Bucket::Opening], 0, &Limits { opening_per_h: Some(0), ..NONE }), Some(Bucket::Opening));
        assert_eq!(c.full(&[Bucket::Tier2], 0, &Limits { risky_per_h: Some(0), ..NONE }), Some(Bucket::Tier2));
        // A clock that went back keeps the counts.
        assert_eq!(c.used(Bucket::All, 500), 2);
        let back = Caps::from_obj(&parse_object(&c.to_obj().to_bytes(), &ParseOptions::PAYLOAD).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn limit_ranges() {
        assert!(NONE.valid());
        for (n, opening, all) in [(0, true, false), (1, true, true), (100, true, true), (101, false, false)] {
            assert_eq!(Limits { opening_per_h: Some(n), ..NONE }.valid(), opening, "{n}");
            assert_eq!(Limits { risky_per_h: Some(n), ..NONE }.valid(), opening, "{n}");
            assert_eq!(Limits { all_per_min: Some(n), ..NONE }.valid(), all, "{n}");
        }
    }

    /// Counters written by test.59 to test.61, with the buckets that went away.
    #[test]
    fn counters_of_an_older_version_are_read() {
        let old = r#"{"all":[5],"wake":[5],"honk_flash":[],"opening":[1,2],"tier2":[1,2,3],"s_edit":[4],"warmup_test":[]}"#;
        let c = Caps::from_obj(&parse_object(old.as_bytes(), &ParseOptions::PAYLOAD).unwrap()).unwrap();
        assert_eq!((c.used(Bucket::All, 5), c.used(Bucket::Opening, 5), c.used(Bucket::Tier2, 5)), (1, 2, 3));
        let other = parse_object(br#"{"all":[],"other":[]}"#, &ParseOptions::PAYLOAD).unwrap();
        assert!(Caps::from_obj(&other).is_none());
    }

    /// Without a limit a flood cannot grow the counters, and what is kept is
    /// enough for the largest limit.
    #[test]
    fn a_flood_keeps_the_counters_small() {
        let mut c = Caps::default();
        let b = [Bucket::All, Bucket::Opening, Bucket::Tier2];
        let max = Limits { opening_per_h: Some(LIMIT_MAX), risky_per_h: Some(LIMIT_MAX), all_per_min: Some(LIMIT_MAX) };
        for i in 0..5000 {
            c.record(&b, 1_765_390_000_000 + i);
        }
        let now = 1_765_390_005_000;
        assert_eq!(c.used(Bucket::Opening, now), OPENING_KEEP);
        assert!(c.to_obj().to_bytes().len() < 20_000);
        for x in b {
            assert_eq!(c.full(&[x], now, &max), Some(x));
            // The newest ones are kept: still full just before the last ones end.
            assert_eq!(c.full(&[x], now - 101 + x.window_ms(), &max), Some(x));
        }
    }

    /// SPEC-Q41: stamps left far ahead by a clock that stepped back count for
    /// one more window from the step, not until the clock catches up.
    #[test]
    fn clock_step_back_is_bounded() {
        let mut c = Caps::default();
        let ten = Limits { all_per_min: Some(10), ..NONE };
        let future = 2_000_000_000_000;
        for _ in 0..10 {
            c.record(&[Bucket::All], future);
        }
        let now = 1_765_390_000_000;
        c.prune(now);
        assert_eq!(c.full(&[Bucket::All], now, &ten), Some(Bucket::All));
        c.prune(now + 60_000);
        assert_eq!(c.full(&[Bucket::All], now + 60_000, &ten), None);
    }
}
