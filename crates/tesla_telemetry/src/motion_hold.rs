//! Holds the polls back for a few seconds after Sentry Mate set a trunk or a
//! tonneau in motion, so that a stop pressed meanwhile finds the link free.
//!
//! The API asks for a full poll (SIGUSR1) after every command that worked. That
//! poll is several reads in a row, and a lease waits until it is over: right
//! after a trunk-open it would keep the stop back while the trunk moves. The
//! daemon served the command, so it knows by itself: no word from the API is
//! needed, and an API that restarts meanwhile loses nothing.

use std::time::Duration;

use sentryusb_tesla_ble::carlink::cmd::{CarCmd, ClosureMove, ClosurePart};
use sentryusb_tesla_ble::carlink::lease::{CarReply, SendOutcome};
use tokio::time::Instant;

/// How long after the command's lease. A powered trunk or tonneau moves for
/// several seconds, and the stop is of use only then. Much longer would leave
/// the pages on old readings for nothing.
pub const HOLD: Duration = Duration::from_secs(8);

#[derive(Debug, Default)]
pub struct MotionHold {
    /// This lease set something in motion, or may have.
    moving: bool,
    until: Option<Instant>,
}

impl MotionHold {
    /// A lease's `send` and how it ended.
    pub fn sent(&mut self, cmd: &CarCmd, outcome: &SendOutcome) {
        let CarCmd::Closure { part: ClosurePart::Trunk | ClosurePart::Tonneau, mv } = cmd else { return };
        let ok = matches!(outcome, SendOutcome::Replied(CarReply::Ok | CarReply::Already(_)));
        if *mv == ClosureMove::Stop {
            // Stopped: nothing to wait for. A stop that failed is pressed again.
            if ok {
                *self = Self::default();
            }
        } else if ok || matches!(outcome, SendOutcome::Unknown { .. }) {
            self.moving = true;
        }
    }

    /// The lease is over at `now`: the hold counts from here.
    pub fn lease_ended(&mut self, now: Instant) {
        if std::mem::take(&mut self.moving) {
            self.until = Some(now + HOLD);
        }
    }

    /// When a poll wanted at `at` may run.
    pub fn not_before(&self, at: Instant) -> Instant {
        self.until.map_or(at, |u| u.max(at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentryusb_tesla_ble::carlink::lease::{NotSent, UnknownWhy};

    fn mv(part: ClosurePart, mv: ClosureMove) -> CarCmd {
        CarCmd::Closure { part, mv }
    }

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    const OK: SendOutcome = SendOutcome::Replied(CarReply::Ok);

    /// The main loop's times: one lease with one send, ended at `now`.
    fn lease(h: &mut MotionHold, next_tick: &mut Instant, now: Instant, cmd: &CarCmd, o: &SendOutcome) {
        h.sent(cmd, o);
        h.lease_ended(now);
        *next_tick = h.not_before(*next_tick);
    }

    #[test]
    fn the_full_poll_waits_while_a_trunk_or_tonneau_moves() {
        let t0 = Instant::now();
        for part in [ClosurePart::Trunk, ClosurePart::Tonneau] {
            for m in [ClosureMove::Open, ClosureMove::Close] {
                let mut h = MotionHold::default();
                // A tick that came due during the lease waits too.
                let mut next = t0;
                lease(&mut h, &mut next, t0 + s(1), &mv(part, m), &OK);
                assert_eq!(next, t0 + s(1) + HOLD);
                // The signal: the same one tick, not a second one.
                assert_eq!(h.not_before(t0 + s(1)), next);
                // Another command and its signal in between change nothing.
                lease(&mut h, &mut next, t0 + s(4), &CarCmd::Lock, &OK);
                assert_eq!((next, h.not_before(t0 + s(4))), (t0 + s(1) + HOLD, t0 + s(1) + HOLD));
                // Afterwards everything is as always.
                assert_eq!(h.not_before(t0 + s(10)), t0 + s(10));
            }
        }
    }

    #[test]
    fn a_stop_that_worked_frees_the_poll_at_once() {
        let t0 = Instant::now();
        let (open, stop) = (mv(ClosurePart::Trunk, ClosureMove::Open), mv(ClosurePart::Trunk, ClosureMove::Stop));
        let mut h = MotionHold::default();
        let mut next = t0;
        lease(&mut h, &mut next, t0, &open, &OK);
        // A stop that did not go through: the next press needs the link too.
        lease(&mut h, &mut next, t0 + s(2), &stop, &SendOutcome::NotSent(NotSent::Connect("x".into())));
        assert_eq!(h.not_before(t0 + s(2)), t0 + HOLD);
        lease(&mut h, &mut next, t0 + s(3), &stop, &OK);
        assert_eq!(h.not_before(t0 + s(3)), t0 + s(3));
    }

    #[test]
    fn only_what_may_move_holds_the_poll() {
        let t0 = Instant::now();
        let open = mv(ClosurePart::Trunk, ClosureMove::Open);
        let unknown = SendOutcome::Unknown { why: UnknownWhy::Timeout, msg: String::new() };
        for (cmd, o, held) in [
            (open.clone(), unknown, true),
            (open.clone(), SendOutcome::NotSent(NotSent::Cancelled), false),
            (open.clone(), SendOutcome::NotExecuted("BUSY".into()), false),
            (open, SendOutcome::Replied(CarReply::Refused("no".into())), false),
            (mv(ClosurePart::Frunk, ClosureMove::Open), OK, false),
            (CarCmd::Unlock, OK, false),
        ] {
            let mut h = MotionHold::default();
            let mut next = t0;
            lease(&mut h, &mut next, t0, &cmd, &o);
            assert_eq!(next > t0, held, "{cmd:?} {o:?}");
        }
    }

    /// The main loop can't run in a test: it must ask the hold in both places,
    /// and the signal must leave every sub-poll due for the one tick that runs.
    #[test]
    fn the_main_loop_asks_the_hold() {
        let main = include_str!("main.rs");
        let arm = |from: &str, to: &str| {
            let at = main.find(from).unwrap();
            &main[at..at + main[at..].find(to).unwrap()]
        };
        let signal = arm("_ = sigusr1.recv() =>", "action_rx.recv() =>");
        assert!(signal.contains("schedule.next_drive = now;"));
        assert!(signal.contains("next_tick_at = motion.not_before(tokio::time::Instant::now());"));
        let lease = arm("= lease_rx.recv() =>", "car_readings::PAUSE");
        assert!(lease.contains("motion.lease_ended("));
        assert!(lease.contains("next_tick_at = motion.not_before(next_tick_at);"));
    }
}
