//! I.4 Pi caps: sliding windows over the Pi's clock, persisted so a reboot
//! does not reset them. Counted only for envelopes that passed every I.3 check.

use crate::json::{Obj, Value};
use crate::registry::{Resolved, S_EDITS};

/// The opening-verb cap's maximum (owner-adjustable within 0..=3).
pub const OPENING_MAX: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bucket {
    /// All verbs 10/min.
    All,
    /// `wake` 2/min.
    Wake,
    /// `honk`/`flash` 4 per 10 min.
    HonkFlash,
    /// Opening verbs 3/h (owner setting 0..=3).
    Opening,
    /// T2 overall 6/h.
    Tier2,
    /// S edits (`sched-*`, `warmup-set`) 30/h.
    SEdit,
    /// `warmup-test-start` 6/h.
    WarmupTest,
}

impl Bucket {
    pub const ALL: [Bucket; 7] =
        [Bucket::All, Bucket::Wake, Bucket::HonkFlash, Bucket::Opening, Bucket::Tier2, Bucket::SEdit, Bucket::WarmupTest];

    pub fn as_str(self) -> &'static str {
        match self {
            Bucket::All => "all",
            Bucket::Wake => "wake",
            Bucket::HonkFlash => "honk_flash",
            Bucket::Opening => "opening",
            Bucket::Tier2 => "tier2",
            Bucket::SEdit => "s_edit",
            Bucket::WarmupTest => "warmup_test",
        }
    }

    /// The window in ms.
    pub fn window_ms(self) -> u64 {
        match self {
            Bucket::All | Bucket::Wake => 60_000,
            Bucket::HonkFlash => 600_000,
            Bucket::Opening | Bucket::Tier2 | Bucket::SEdit | Bucket::WarmupTest => 3_600_000,
        }
    }

    /// The limit; `opening_per_h` is the owner's setting (clamped to 0..=3).
    pub fn limit(self, opening_per_h: u32) -> usize {
        match self {
            Bucket::All => 10,
            Bucket::Wake => 2,
            Bucket::HonkFlash => 4,
            Bucket::Opening => opening_per_h.min(OPENING_MAX) as usize,
            Bucket::Tier2 => 6,
            Bucket::SEdit => 30,
            Bucket::WarmupTest => 6,
        }
    }
}

/// The buckets an envelope for `r` counts against.
// SPEC-Q27: every verb counts against "all verbs", system verbs included.
pub fn buckets(r: &Resolved) -> Vec<Bucket> {
    let verb = r.row.verb;
    let mut b = vec![Bucket::All];
    if verb == "wake" {
        b.push(Bucket::Wake);
    }
    if matches!(verb, "honk" | "flash") {
        b.push(Bucket::HonkFlash);
    }
    if r.opening {
        b.push(Bucket::Opening);
    }
    if r.tier == 2 {
        b.push(Bucket::Tier2);
    }
    if S_EDITS.contains(&verb) {
        b.push(Bucket::SEdit);
    }
    if verb == "warmup-test-start" {
        b.push(Bucket::WarmupTest);
    }
    b
}

/// The persisted counters: one list of acceptance times per bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caps {
    stamps: [Vec<u64>; 7],
}

fn idx(b: Bucket) -> usize {
    Bucket::ALL.iter().position(|x| *x == b).unwrap_or(0)
}

fn live(t: u64, now_ms: u64, window: u64) -> bool {
    // A time ahead of `now` (the clock went back) stays counted.
    t > now_ms || now_ms - t < window
}

impl Caps {
    /// Uses of `b` in its window at `now_ms`.
    pub fn used(&self, b: Bucket, now_ms: u64) -> usize {
        self.stamps[idx(b)].iter().filter(|&&t| live(t, now_ms, b.window_ms())).count()
    }

    /// The first bucket that is full for these buckets, if any.
    pub fn full(&self, bs: &[Bucket], now_ms: u64, opening_per_h: u32) -> Option<Bucket> {
        bs.iter().copied().find(|&b| self.used(b, now_ms) >= b.limit(opening_per_h))
    }

    /// Count one accepted envelope.
    pub fn record(&mut self, bs: &[Bucket], now_ms: u64) {
        self.prune(now_ms);
        for &b in bs {
            self.stamps[idx(b)].push(now_ms);
        }
    }

    /// Drop the stamps outside their window. A stamp more than one window
    /// ahead of `now` (the clock stepped back) is re-stamped to `now`: it still
    /// counts, for one window from now, instead of until the clock reaches it.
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
        let names: Vec<&str> = Bucket::ALL.iter().map(|b| b.as_str()).collect();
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

    fn res(v: &str, args: &str) -> Resolved {
        let Lookup::Row(r) = lookup(v) else { panic!() };
        r.resolve(&parse_object(args.as_bytes(), &ParseOptions::PAYLOAD).unwrap()).unwrap()
    }

    #[test]
    fn bucket_sets() {
        assert_eq!(buckets(&res("unlock", "{}")), vec![Bucket::All, Bucket::Opening, Bucket::Tier2]);
        assert_eq!(buckets(&res("tonneau", r#"{"action":"close"}"#)), vec![Bucket::All]);
        assert_eq!(buckets(&res("sunroof", r#"{"action":"vent"}"#)), vec![Bucket::All, Bucket::Opening, Bucket::Tier2]);
        assert_eq!(buckets(&res("honk", "{}")), vec![Bucket::All, Bucket::HonkFlash]);
        assert_eq!(buckets(&res("wake", "{}")), vec![Bucket::All, Bucket::Wake]);
        assert_eq!(buckets(&res("ping", "{}")), vec![Bucket::All]);
        assert_eq!(buckets(&res("warmup-test-start", "{}")), vec![Bucket::All, Bucket::WarmupTest]);
        assert_eq!(buckets(&res("sentry-off", "{}")), vec![Bucket::All, Bucket::Tier2]);
    }

    #[test]
    fn sliding() {
        let mut c = Caps::default();
        let b = [Bucket::All, Bucket::Wake];
        c.record(&b, 1000);
        c.record(&b, 2000);
        assert_eq!(c.full(&b, 2500, 3), Some(Bucket::Wake));
        assert_eq!(c.full(&b, 60_999, 3), Some(Bucket::Wake));
        assert_eq!(c.full(&b, 61_000, 3), None);
        assert_eq!(c.full(&[Bucket::Opening], 0, 0), Some(Bucket::Opening));
        assert_eq!(Bucket::Opening.limit(9), 3);
        // A clock that went back keeps the counts.
        assert_eq!(c.used(Bucket::Wake, 500), 2);
        let back = Caps::from_obj(&parse_object(&c.to_obj().to_bytes(), &ParseOptions::PAYLOAD).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    /// SPEC-Q41: stamps left far ahead by a clock that stepped back count for
    /// one more window from the step, not until the clock catches up.
    #[test]
    fn clock_step_back_is_bounded() {
        let mut c = Caps::default();
        let future = 2_000_000_000_000;
        for _ in 0..10 {
            c.record(&[Bucket::All], future);
        }
        let now = 1_765_390_000_000;
        c.prune(now);
        assert_eq!(c.full(&[Bucket::All], now, 3), Some(Bucket::All));
        c.prune(now + 60_000);
        assert_eq!(c.full(&[Bucket::All], now + 60_000, 3), None);
    }
}
