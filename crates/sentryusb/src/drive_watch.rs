//! `sentryusb drive-watch`: the removable USB drive watcher
//! (`sentryusb-drive-watch.service`, installed only in removable-drive mode).
//!
//! The watcher **decides** which store's car drive the car gets; archiveloop
//! **carries out** every gadget change through its own, car-proven
//! disconnect/connect code (`drive_switch_watcher` in run/archiveloop), under
//! the same gadget-cycle lock. The protocol, all under `/run/sentryusb`:
//!
//! 1. the watcher writes `active-store` (`sd` or `usb`, atomically), then
//!    creates `drive-switch-request`;
//! 2. archiveloop takes the gadget lock, disconnects, lazily unmounts what
//!    sat on the USB store when leaving it, connects the active store's image,
//!    writes `drive-switch-done` (`<store> <epoch> <ok|failed> req=<id>
//!    key=ms ...`) and removes the request. Only an answer carrying the id of
//!    the newest request counts: one to an older request never does;
//! 3. if the request is still there after 15 s while the car is on a drive
//!    that vanished, the watcher unbinds the gadget itself (same lock, 30 s),
//!    so the car never keeps writing to a backing file whose device is gone.
//!
//! Safety rules (each enforced below): nothing here ever runs wipefs, mkfs,
//! parted, sfdisk, xfs_repair, or deletes or recreates an image; a drive
//! that carries our label but fails a check is left alone (unmounted) and
//! reported; the inactive image gets no car writes.
//!
//! The decision logic is [`Machine`], pure and driven by [`Obs`]ervations
//! with a caller-supplied clock, so every gate is unit-tested.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sentryusb_config::stores::{self, Store};

/// The drive's state, as the UI shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The car records on the USB drive.
    UsbActive,
    /// The car records on the SD fallback; the USB drive is gone (or parked).
    Away,
    /// The USB drive is back, mounted and checked; waiting for the stability
    /// gate and a safe moment.
    Returning,
    /// The USB drive is present but a check failed: left alone.
    NeedsAttention,
    /// Too many dropouts: staying on SD until a quiet hour passes, or (after
    /// many in a day) until the owner switches back.
    Held,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::UsbActive => "usb_active",
            State::Away => "away",
            State::Returning => "returning",
            State::NeedsAttention => "needs_attention",
            State::Held => "held",
        }
    }
}

/// One look at the world, taken by the executor once a second (or at once
/// when the kernel log reports trouble).
#[derive(Debug, Clone, Default)]
pub struct Obs {
    /// Milliseconds on a monotonic clock.
    pub now_ms: u64,
    /// `/backingfiles-usb` is mounted and its block device still exists.
    pub mounted_alive: bool,
    /// The fs-UUID link of our drive exists (the drive is plugged in).
    pub seen: bool,
    /// A hard error: the kernel log reported the drive's disconnect, XFS
    /// shutdown or an I/O error, or the read probe failed or stalled 20 s.
    pub hard_error: bool,
    /// A soft error line (a reset that may recover in place).
    pub soft_error: bool,
    /// Last good SSD temperature.
    pub temp_c: Option<i32>,
    /// No car writes for 10 s.
    pub car_idle: bool,
    /// The kernel reported undervoltage within the last minute.
    pub undervoltage: bool,
    /// archiveloop answered the newest switch request.
    pub switch_acked: bool,
    /// The car is on SD after a switch to the USB drive: its image could not
    /// be checked or presented.
    pub switch_failed: bool,
    /// A manual request from the API.
    pub manual: Option<Manual>,
    /// Another USB disk is plugged in while ours is not.
    pub foreign: bool,
    /// Just after a boot: a drive that is not there yet may still come up,
    /// so it does not count as unplugged.
    pub settling: bool,
}

/// Owner's buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manual {
    /// Switch to SD now, then unmount the USB drive cleanly to unplug it.
    ToSd,
    /// Switch back now: skip every gate except the mount checks.
    SwitchBack,
}

/// What the executor must do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Write `active-store` and ask archiveloop to move the car there.
    SwitchTo(Store),
    /// Mount the USB drive, check it, take the return snapshot; report with
    /// [`Machine::checked`].
    MountAndCheck,
    /// Unmount the USB store (lazily, after the car left it).
    Unmount,
    /// archiveloop did not take the request in time: unbind the gadget if
    /// the car is still on the vanished drive, and say so.
    FallbackDetach,
    /// A push notification.
    Notify(String),
    /// One line of the dropout log: (event, reason).
    Event(&'static str, String),
}

/// How [`Action::MountAndCheck`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// Mounted, ours, its image checked.
    Good,
    /// The drive dropped off again meanwhile.
    Gone,
    /// Could not be mounted or read now: try again, a few times.
    Retry(String),
    /// The kernel still holds the filesystem from before the dropout (a
    /// snapshot of it is in use): try again until it is gone.
    Wait(String),
    /// Its image check found damage it could not repair. That can be a bad
    /// moment of the drive's power, so it gets a few more checks later
    /// ([`LATER_MS`]) before it counts.
    Damaged(String),
    /// Not ours, or not the image it was made with: leave it alone.
    Bad(String),
}

/// How long the drive must stay stable before the car goes back to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Wait(u64),
    /// Held on SD until an hour passes with no dropout.
    HeldUntilQuiet,
    /// Held until the owner presses Switch back now.
    ManualOnly,
}

const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// archiveloop gets this long to take a switch request before the watcher
/// detaches the gadget itself.
pub const ACK_TIMEOUT_MS: u64 = 15_000;
/// Longest wait for an idle moment before switching back anyway.
pub const MAX_IDLE_WAIT_MS: u64 = 15 * 60_000;
/// Wait before a failed mount is tried again, and how many tries it gets.
pub const RETRY_MS: u64 = 30_000;
const RETRY_TRIES: u32 = 4;
/// After a failed switch to the drive, or a check that failed (not one that
/// says whose drive it is): the full check again after 2 and then 10 minutes,
/// before the drive needs the owner. A failed switch costs the car a short
/// gap, so no more than this.
pub const LATER_MS: [u64; 2] = [2 * 60_000, 10 * 60_000];
/// At most one dropout push per this long; later ones fold into the next.
pub const NOTIFY_EVERY_MS: u64 = 10 * 60_000;

/// The stability gate for `d1h` dropouts in the last hour and `d24h` in the
/// last day (both counting the latest).
pub fn gate(d1h: usize, d24h: usize) -> Gate {
    if d24h >= 6 {
        Gate::ManualOnly
    } else if d1h >= 3 {
        Gate::HeldUntilQuiet
    } else if d1h == 2 {
        Gate::Wait(10 * 60_000)
    } else {
        Gate::Wait(60_000)
    }
}

/// Whether the car may get the USB drive right at a boot. Not while the owner
/// parked it, nor while it is held after too many dropouts, nor when its last
/// check `failed` (the boot itself checks less): then the car starts on the SD
/// card and the drive returns through the normal checks and gate (or Switch
/// back now). `returned` says that the car went back to the drive after its
/// last dropout, which ended any hold.
pub fn usb_allowed_at_boot(parked: bool, failed: bool, (d1h, d24h): (usize, usize), returned: bool) -> bool {
    !parked && !failed && (returned || matches!(gate(d1h, d24h), Gate::Wait(_)))
}

/// Why the drive `uuid` failed its last check, from [`stores::USB_FAILED_FILE`].
pub fn failed_reason(text: &str, uuid: &str) -> Option<String> {
    let (id, why) = text.split_once('\n')?;
    id.trim().eq_ignore_ascii_case(uuid).then(|| why.trim().to_string())
}

/// What the note about a failed check says from now on, given what it says
/// (`noted`): a failed check is noted, and only the car being on the drive
/// again ends it, not a switch still under way (`switching`). A check that
/// passed does not: it never tests presenting the image, and a boot in
/// between must not give the car a drive that failed just that. Unplugging
/// does not either: the drive may be plugged in again while the Pi is off.
pub fn failed_note(noted: Option<String>, state: State, switching: bool, reason: &str) -> Option<String> {
    match state {
        State::NeedsAttention => Some(reason.to_string()),
        State::UsbActive if !switching => None,
        _ => noted,
    }
}

/// How long a boot waits for the drive before the car starts on the SD card:
/// `setting` seconds after power-on (a USB 3 drive shows up within the first
/// few), 2 s when it was away already the last time.
pub fn boot_wait_left(setting: Duration, uptime: Duration, was_away: bool) -> Duration {
    let short = Duration::from_secs(2).min(setting);
    if was_away { short } else { setting.saturating_sub(uptime).max(short) }
}

/// The pushes for a switch to the USB drive that worked: again, and the first
/// time since it was set up.
const USB_BACK: &str = "USB drive is back: the car records on it again.";
const USB_FIRST: &str = "USB drive ready: the car records on it now.";

const FOREIGN: &str = "another USB drive is connected; it is not your car drive";

/// The decision logic.
#[derive(Debug)]
pub struct Machine {
    pub state: State,
    pub reason: String,
    /// Dropout times (ms), newest last, the last 24 h.
    dropouts: VecDeque<u64>,
    /// When the current stable period began (Returning/Held).
    stable_since: u64,
    /// When the stability gate passed and the idle wait began.
    idle_wait_since: Option<u64>,
    /// A switch request is outstanding since (ms), and to where.
    pending: Option<(u64, Store)>,
    fallback_done: bool,
    /// MountAndCheck is running.
    checking: bool,
    /// Parked by Switch to SD now: no automatic return until the drive was
    /// unplugged (or Switch back now).
    parked: bool,
    /// Switch back now was pressed.
    manual_back: bool,
    hot_c: i32,
    /// Waiting for the drive to cool below `hot_c - 5`.
    cooling: bool,
    last_notify: Option<u64>,
    folded: usize,
    /// For the UI: switching back no earlier than (ms).
    pub earliest_back_ms: Option<u64>,
    /// Held: not before this time (a quiet hour after the last dropout).
    held_until: Option<u64>,
    /// Held: only Switch back now ends it.
    manual_only: bool,
    /// The one push for being held went out.
    held_notified: bool,
    /// Failed mounts in a row, and when the next is due.
    retries: u32,
    retry_at: u64,
    /// Failures in a row that were put off ([`LATER_MS`]).
    put_off: usize,
    /// Why the last one failed, until the car is on the drive again: a restart
    /// meanwhile must not give it the drive straight away.
    failing: Option<String>,
    /// The car recorded on the USB drive before.
    used: bool,
}

impl Machine {
    pub fn new(state: State, hot_c: i32) -> Self {
        Machine {
            state,
            reason: String::new(),
            dropouts: VecDeque::new(),
            stable_since: 0,
            idle_wait_since: None,
            pending: None,
            fallback_done: false,
            checking: false,
            parked: false,
            manual_back: false,
            hot_c,
            cooling: false,
            last_notify: None,
            folded: 0,
            earliest_back_ms: None,
            held_until: None,
            manual_only: false,
            held_notified: false,
            retries: 0,
            retry_at: 0,
            put_off: 0,
            failing: None,
            used: false,
        }
    }

    /// The car recorded on the USB drive before this start.
    pub fn restore_used(&mut self) {
        self.used = true;
    }

    /// Why the drive failed last, if it has not worked since.
    pub fn failing(&self) -> Option<&str> {
        self.failing.as_deref()
    }

    /// Dropouts restored from the log at start (ms on the same clock).
    pub fn restore_dropouts(&mut self, times: impl IntoIterator<Item = u64>) {
        self.dropouts.extend(times);
    }

    pub fn counts(&self, now: u64) -> (usize, usize) {
        let d1h = self.dropouts.iter().filter(|&&t| now.saturating_sub(t) < HOUR_MS).count();
        let d24h = self.dropouts.iter().filter(|&&t| now.saturating_sub(t) < DAY_MS).count();
        (d1h, d24h)
    }

    pub fn parked(&self) -> bool {
        self.parked
    }

    /// Parked before a restart.
    pub fn restore_parked(&mut self) {
        self.parked = true;
        self.reason = "switched to SD by you".into();
    }

    /// A switch request found outstanding when the watcher started.
    pub fn resume_pending(&mut self, now: u64, to: Store) {
        self.pending = Some((now, to));
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    fn switch(&mut self, now: u64, to: Store, out: &mut Vec<Action>) {
        self.pending = Some((now, to));
        self.fallback_done = false;
        out.push(Action::SwitchTo(to));
    }

    fn lose(&mut self, now: u64, why: &str, out: &mut Vec<Action>) {
        while self.dropouts.front().is_some_and(|&t| now.saturating_sub(t) >= DAY_MS) {
            self.dropouts.pop_front();
        }
        let was_active = self.state == State::UsbActive;
        // Not while the switch to it was still under way.
        self.used |= was_active && self.pending.is_none();
        self.dropouts.push_back(now);
        self.state = State::Away;
        self.reason = why.to_string();
        self.idle_wait_since = None;
        self.earliest_back_ms = None;
        self.checking = false;
        self.manual_back = false;
        // The car first: logging can wait on a busy card.
        if was_active || self.pending.is_some_and(|(_, s)| s == Store::Usb) {
            self.switch(now, Store::Sd, out);
        }
        out.push(Action::Event("lost", why.to_string()));
        out.push(Action::Unmount);
        let (d1h, _) = self.counts(now);
        let text = if d1h > 1 {
            format!("USB drive dropped out ({why}); {d1h} times in the last hour. Recording to the SD card.")
        } else {
            format!("USB drive dropped out ({why}). Recording to the SD card.")
        };
        self.notify(now, text, out);
    }

    fn notify(&mut self, now: u64, text: String, out: &mut Vec<Action>) {
        if self.last_notify.is_some_and(|t| now.saturating_sub(t) < NOTIFY_EVERY_MS) {
            self.folded += 1;
            return;
        }
        let text = if self.folded > 0 {
            format!("{text} ({} more dropout(s) since the last message)", self.folded)
        } else {
            text
        };
        self.folded = 0;
        self.last_notify = Some(now);
        out.push(Action::Notify(text));
    }

    /// The result of a [`Action::MountAndCheck`].
    pub fn checked(&mut self, now: u64, result: Check) -> Vec<Action> {
        let mut out = Vec::new();
        self.checking = false;
        match result {
            Check::Good => {
                // `failing` stays: only a switch that works ends it.
                self.retries = 0;
                self.state = State::Returning;
                self.stable_since = now;
                self.idle_wait_since = None;
                self.reason = "back, checked".into();
                out.push(Action::Event("mounted", String::new()));
            }
            Check::Gone => self.lose(now, "the drive is gone again", &mut out),
            Check::Retry(why) if self.retries + 1 < RETRY_TRIES => {
                self.retries += 1;
                self.retry_at = now + RETRY_MS;
                self.reason = format!("{why}; trying again");
                out.push(Action::Unmount);
            }
            Check::Wait(why) => {
                self.retry_at = now + RETRY_MS;
                self.reason = format!("{why}; trying again");
                out.push(Action::Unmount);
            }
            Check::Retry(why) | Check::Damaged(why) => self.later_or_attention(now, why, &mut out),
            Check::Bad(why) => self.attention(why, &mut out),
        }
        out
    }

    /// A failure that need not be the drive's fault: check it all again
    /// later, a few times, before the owner has to look.
    fn later_or_attention(&mut self, now: u64, why: String, out: &mut Vec<Action>) {
        let Some(wait) = LATER_MS.get(self.put_off).copied() else {
            self.attention(why, out);
            return;
        };
        self.put_off += 1;
        self.retries = 0;
        self.retry_at = now + wait;
        self.state = State::Away;
        self.manual_back = false;
        self.idle_wait_since = None;
        self.earliest_back_ms = None;
        self.reason = format!("{why}; trying again in {} minutes", wait / 60_000);
        out.push(Action::Event("retry", self.reason.clone()));
        out.push(Action::Unmount);
        self.failing = Some(why);
    }

    /// The car is back on SD because the USB drive's image could not be given
    /// to it.
    fn not_presented(&mut self, now: u64, out: &mut Vec<Action>) {
        self.later_or_attention(now, "its car drive image could not be checked or presented".into(), out);
        if self.state == State::Away {
            out.push(Action::Notify("The car could not switch to the USB drive yet; trying again in a few minutes. Recording to the SD card.".into()));
        }
    }

    /// archiveloop gave up on the USB drive by itself, without a request (at
    /// the start-up, or while this watcher was not running).
    pub fn fell_back(&mut self, now: u64) -> Vec<Action> {
        let mut out = Vec::new();
        self.not_presented(now, &mut out);
        out
    }

    fn attention(&mut self, why: String, out: &mut Vec<Action>) {
        self.state = State::NeedsAttention;
        self.retries = 0;
        self.put_off = 0;
        self.failing = None;
        self.manual_back = false;
        self.reason = why.clone();
        out.push(Action::Event("needs_attention", why.clone()));
        out.push(Action::Unmount);
        out.push(Action::Notify(format!("USB drive needs attention: {why}. The car stays on the SD card.")));
    }

    /// One step.
    pub fn step(&mut self, o: &Obs) -> Vec<Action> {
        let now = o.now_ms;
        let mut out = Vec::new();

        // The outstanding switch request.
        if let Some((since, to)) = self.pending {
            if o.switch_acked {
                self.pending = None;
                if to == Store::Usb && o.switch_failed {
                    self.not_presented(now, &mut out);
                    return out;
                }
                if to == Store::Usb {
                    self.put_off = 0;
                    self.failing = None;
                    // Told only now: the switch could still have failed.
                    // Gone again already: the loss below says so.
                    if o.mounted_alive && !o.hard_error {
                        out.push(Action::Event("returned", String::new()));
                        out.push(Action::Notify(if self.used { USB_BACK } else { USB_FIRST }.into()));
                    }
                    self.used = true;
                }
                if to == Store::Sd && self.parked {
                    out.push(Action::Unmount);
                }
            } else if to == Store::Sd
                && !self.fallback_done
                && now.saturating_sub(since) >= ACK_TIMEOUT_MS
            {
                self.fallback_done = true;
                out.push(Action::FallbackDetach);
            }
        }

        match o.manual {
            Some(Manual::ToSd) => {
                self.parked = true;
                self.manual_back = false;
                if self.state == State::UsbActive || self.pending.is_some_and(|(_, s)| s == Store::Usb) {
                    self.state = State::Away;
                    self.reason = "switched to SD by you".into();
                    self.switch(now, Store::Sd, &mut out);
                    out.push(Action::Event("switch", "manual: to SD".into()));
                } else {
                    self.state = State::Away;
                    self.reason = "switched to SD by you".into();
                    out.push(Action::Unmount);
                }
                return out;
            }
            Some(Manual::SwitchBack) => {
                self.parked = false;
                self.manual_back = true;
                out.push(Action::Event("switch", "manual: switch back".into()));
                self.retry_at = 0;
                self.retries = 0;
                self.put_off = 0;
                if self.state == State::NeedsAttention {
                    // Only the mount checks: try them again.
                    self.state = State::Away;
                }
            }
            None => {}
        }

        match self.state {
            State::UsbActive => {
                let power = if o.undervoltage { ", low voltage just before: power, not heat" } else { "" };
                if !o.mounted_alive {
                    self.lose(now, &format!("the drive is gone{power}"), &mut out);
                } else if o.hard_error {
                    self.lose(now, &format!("I/O errors{power}"), &mut out);
                }
            }
            State::Away => {
                if !o.seen && !o.settling {
                    // Unplugged: a parked drive returns by itself next time.
                    self.parked = false;
                    self.manual_back = false;
                    self.retries = 0;
                    self.retry_at = 0;
                    self.put_off = 0;
                    self.failing = None;
                    if o.foreign && self.reason != FOREIGN {
                        self.reason = FOREIGN.into();
                        out.push(Action::Event("other_drive", String::new()));
                    } else if !o.foreign && self.reason == FOREIGN {
                        self.reason = "not connected".into();
                    }
                }
                let may_return = !self.parked && self.pending.is_none() && now >= self.retry_at;
                if o.seen && may_return && !self.checking {
                    self.checking = true;
                    out.push(Action::Event("seen", String::new()));
                    out.push(Action::MountAndCheck);
                }
            }
            State::Returning | State::Held => {
                if !o.mounted_alive || o.hard_error {
                    self.lose(now, if o.mounted_alive { "I/O errors" } else { "the drive is gone again" }, &mut out);
                    return out;
                }
                if o.soft_error {
                    self.stable_since = now;
                    self.idle_wait_since = None;
                }
                if self.manual_back {
                    self.manual_back = false;
                    self.go_back(now, &mut out);
                    return out;
                }
                let (d1h, d24h) = self.counts(now);
                let last = self.dropouts.back().copied().unwrap_or(0);
                match gate(d1h, d24h) {
                    Gate::ManualOnly if !self.manual_only => {
                        self.manual_only = true;
                        self.state = State::Held;
                        self.reason = format!("reset {d24h} times in 24 h; switch back by hand");
                        out.push(Action::Event("held", self.reason.clone()));
                        self.held_notified = true;
                        out.push(Action::Notify(format!(
                            "USB drive reset {d24h} times today: staying on SD until you press Switch back now."
                        )));
                    }
                    // Dropped out (or was unplugged) while held and is back:
                    // still held, whatever the counts are by now. Told before.
                    _ if self.manual_only => {
                        if self.state != State::Held {
                            self.state = State::Held;
                            self.reason = "reset too often in 24 h; switch back by hand".into();
                            out.push(Action::Event("held", self.reason.clone()));
                        }
                    }
                    Gate::HeldUntilQuiet if self.held_until.is_none_or(|t| t < last + HOUR_MS) => {
                        self.held_until = Some(last + HOUR_MS);
                        if self.state != State::Held {
                            self.state = State::Held;
                            self.reason = format!("reset {d1h} times in 1 h");
                            out.push(Action::Event("held", self.reason.clone()));
                            // One push while held, however often it drops out.
                            if !self.held_notified {
                                self.held_notified = true;
                                out.push(Action::Notify(format!(
                                    "USB drive keeps resetting ({d1h} times in 1 h{}): staying on SD.",
                                    o.temp_c.map(|t| format!(", {t} °C")).unwrap_or_default()
                                )));
                            }
                        }
                    }
                    _ => {}
                }
                let wait = if self.manual_only {
                    None
                } else if let Some(until) = self.held_until {
                    // Held: a quiet hour since the last dropout, at least 60 s stable.
                    Some(until.saturating_sub(self.stable_since).max(60_000))
                } else {
                    match gate(d1h, d24h) {
                        Gate::Wait(ms) => Some(ms),
                        _ => None,
                    }
                };
                let Some(wait) = wait else {
                    self.earliest_back_ms = None;
                    return out;
                };
                self.earliest_back_ms = Some(self.stable_since + wait);
                if now < self.stable_since + wait {
                    return out;
                }
                // Hot drive: wait until it is 5 °C below the threshold.
                if let Some(t) = o.temp_c {
                    if t >= self.hot_c {
                        self.cooling = true;
                    }
                    if self.cooling && t > self.hot_c - 5 {
                        self.reason = format!("waiting for the drive to cool ({t} °C)");
                        return out;
                    }
                    self.cooling = false;
                }
                let since = *self.idle_wait_since.get_or_insert(now);
                if o.car_idle || now.saturating_sub(since) >= MAX_IDLE_WAIT_MS {
                    self.go_back(now, &mut out);
                }
            }
            State::NeedsAttention => {
                if !o.seen {
                    // Unplugged: a re-plug is checked again from scratch.
                    self.state = State::Away;
                    self.reason = "not connected".into();
                }
            }
        }
        out
    }

    fn go_back(&mut self, now: u64, out: &mut Vec<Action>) {
        self.held_until = None;
        self.manual_only = false;
        self.held_notified = false;
        self.cooling = false;
        self.state = State::UsbActive;
        self.reason = String::new();
        self.idle_wait_since = None;
        self.earliest_back_ms = None;
        self.switch(now, Store::Usb, out);
    }
}

// ── identification ────────────────────────────────────────────────────────

/// What `blkid -o export` says about a device.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Blkid {
    pub label: String,
    pub fstype: String,
    pub uuid: String,
}

pub fn parse_blkid_export(text: &str) -> Blkid {
    let mut b = Blkid::default();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "LABEL" => b.label = v.to_string(),
                "TYPE" => b.fstype = v.to_string(),
                "UUID" => b.uuid = v.to_string(),
                _ => {}
            }
        }
    }
    b
}

/// The store marker file's content.
#[derive(Debug, Clone, PartialEq)]
pub struct Marker {
    pub store_id: String,
    pub cam_bytes: u64,
}

pub fn parse_marker(text: &str) -> Option<Marker> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v.get("format")?.as_u64()? != 1 || v.get("role")?.as_str()? != "usb" {
        return None;
    }
    Some(Marker {
        store_id: v.get("store_id")?.as_str()?.to_string(),
        cam_bytes: v.get("cam_bytes")?.as_u64()?,
    })
}

/// Device-level check before mounting: our label, XFS, our fs UUID.
pub fn check_device(b: &Blkid, want_uuid: &str) -> Result<(), String> {
    if b.label != stores::USB_LABEL {
        return Err(format!("this USB drive is not your car drive (label {:?})", b.label));
    }
    if b.fstype != "xfs" {
        return Err(format!("this USB drive is not your car drive (filesystem {:?})", b.fstype));
    }
    if !b.uuid.eq_ignore_ascii_case(want_uuid) {
        return Err("this USB drive is not your car drive (another filesystem id)".into());
    }
    Ok(())
}

/// Content-level check after mounting: marker, image size, boot sector.
pub fn check_contents(marker: Option<&Marker>, want_id: &str, image_len: Option<u64>, sector: Option<&[u8]>) -> Result<(), String> {
    let Some(m) = marker else {
        return Err("this USB drive is not your car drive (no store marker)".into());
    };
    if m.store_id != want_id {
        return Err("this USB drive is not your car drive (another store id)".into());
    }
    match image_len {
        None => return Err("drive image damaged: cam_disk.bin is missing".into()),
        Some(n) if n != m.cam_bytes => {
            return Err(format!("drive image damaged: cam_disk.bin is {n} bytes, expected {}", m.cam_bytes));
        }
        _ => {}
    }
    match sector {
        Some(s) if s.len() >= 512 && s[510] == 0x55 && s[511] == 0xaa => Ok(()),
        _ => Err("drive image damaged: its boot sector cannot be read".into()),
    }
}

/// What was read from a mounted store for [`check_contents`].
#[derive(Debug, Default)]
pub struct Contents {
    pub marker: Option<Marker>,
    pub image_len: Option<u64>,
    pub sector: Option<Vec<u8>>,
}

/// Read the marker, the image's size and its boot sector. A file that is not
/// there is an answer; a read that fails is not (`Err`): it says nothing
/// about whose drive this is.
pub fn read_contents(marker: &Path, image: &Path) -> std::io::Result<Contents> {
    use std::io::{ErrorKind, Read};
    let there = |e: std::io::Error| if e.kind() == ErrorKind::NotFound { Ok(()) } else { Err(e) };
    let mut c = Contents::default();
    match std::fs::read(marker) {
        Ok(b) => c.marker = parse_marker(&String::from_utf8_lossy(&b)),
        Err(e) => there(e)?,
    }
    match std::fs::metadata(image) {
        Ok(m) => c.image_len = m.is_file().then_some(m.len()),
        Err(e) => there(e)?,
    }
    if c.image_len.is_some() {
        let mut sector = Vec::new();
        std::fs::File::open(image)?.take(512).read_to_end(&mut sector)?;
        c.sector = Some(sector);
    }
    Ok(c)
}

// ── kernel log ────────────────────────────────────────────────────────────

/// What a kernel line says about the drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KmsgSignal {
    /// Gone or dead: disconnect, XFS shutdown, I/O error.
    Hard,
    /// A reset that may recover in place.
    Soft,
    Undervoltage,
}

/// The drive's current kernel names.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ident {
    /// `sda`
    pub disk: String,
    /// `sda1`
    pub part: String,
    pub host: Option<u32>,
    /// `2-1`
    pub port: String,
}

/// Classify one `/dev/kmsg` message (the text after `;`) for the drive.
pub fn classify_kmsg(msg: &str, id: &Ident) -> Option<KmsgSignal> {
    let msg = msg.trim_start();
    if msg.contains("Undervoltage detected") {
        return Some(KmsgSignal::Undervoltage);
    }
    if id.disk.is_empty() {
        return None;
    }
    if !id.port.is_empty() && msg.starts_with(&format!("usb {}: USB disconnect, device number", id.port)) {
        return Some(KmsgSignal::Hard);
    }
    if !id.part.is_empty()
        && msg.starts_with(&format!("XFS ({})", id.part))
        && (msg.contains("hutting down filesystem") || msg.contains("has been shut down"))
    {
        return Some(KmsgSignal::Hard);
    }
    match sentryusb_api::uas_quirk::classify_uas_line(msg, &id.disk, id.host, &id.port) {
        Some(sentryusb_api::uas_quirk::UasEvent::IoError) => Some(KmsgSignal::Hard),
        Some(_) => Some(KmsgSignal::Soft),
        None => None,
    }
}

// ── the dropout log ─────────────────────────────────────────────────────────

pub const EVENTS_HEADER: &str = "time\tevent\tstore\tdisk\treason\tssd_temp_c\tsoc_temp_c\tthrottled\tdetect_ms\tdetach_ms\treconnect_ms\tcar_gap_ms\treplay_ms\tfsck_ms";
const EVENTS_KEEP: usize = 2000;

fn events_path() -> PathBuf {
    Path::new(sentryusb_config::mutable_dir()).join("drive-events.tsv")
}

/// Append a line, keeping the last [`EVENTS_KEEP`].
pub fn append_event_line(path: &Path, line: &str) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.is_empty() && !l.starts_with("time\t")).collect();
    lines.push(line);
    let skip = lines.len().saturating_sub(EVENTS_KEEP);
    let mut out = String::with_capacity(text.len() + line.len() + EVENTS_HEADER.len() + 2);
    out.push_str(EVENTS_HEADER);
    out.push('\n');
    for l in &lines[skip..] {
        out.push_str(l);
        out.push('\n');
    }
    stores::write_atomic(path, out.as_bytes())
}

/// `lost` events of the last 24 h (unix seconds) from the dropout log. Until
/// its clock is set, a Pi can start with one that is behind the last run's:
/// a dropout up to a day ahead of it counts as one just now.
pub fn recent_losses(text: &str, now_unix: u64) -> Vec<u64> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let t = f.next()?.parse::<u64>().ok()?;
            (f.next()? == "lost" && now_unix.abs_diff(t) < 86_400).then_some(t.min(now_unix))
        })
        .collect()
}

/// Whether the car went back to the drive after its last dropout, by the
/// dropout log's own order.
pub fn returned_since_loss(text: &str) -> bool {
    text.lines()
        .rev()
        .filter_map(|l| l.split('\t').nth(1))
        .find(|e| matches!(*e, "lost" | "returned"))
        .is_some_and(|e| e == "returned")
}

/// Whether the dropout log says that the car recorded on the USB drive before:
/// it was switched there, or started on it.
pub fn used_before(text: &str) -> bool {
    text.lines().any(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        matches!((f.get(1), f.get(4)), (Some(&"returned"), _) | (Some(&"mounted"), Some(&"at boot")))
    })
}

fn clean(field: &str) -> String {
    field.replace(['\t', '\n', '\r'], " ")
}

// ── executor ───────────────────────────────────────────────────────────────

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn log(line: &str) {
    tracing::info!("[drive-watch] {line}");
    let path = Path::new(sentryusb_config::mutable_dir()).join("archiveloop.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(path) {
        let date = std::process::Command::new("date").output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        let _ = writeln!(f, "{date}: [drive-watch] {line}");
    }
}

fn run_cmd(program: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let out = std::process::Command::new("timeout")
        .arg("-k").arg("5").arg(timeout.as_secs().max(1).to_string())
        .arg(program).args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{program} {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// `(major:minor, source)` of the mount at `mountpoint` in mountinfo text.
pub fn mountinfo_source(mountinfo: &str, mountpoint: &str) -> Option<(String, String)> {
    mountinfo.lines().find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.get(4).copied() != Some(mountpoint) {
            return None;
        }
        let sep = f.iter().position(|x| *x == "-")?;
        Some((f.get(2)?.to_string(), f.get(sep + 2)?.to_string()))
    })
}

struct Settings {
    uuid: String,
    store_id: String,
    boot_wait: Duration,
    hot_c: i32,
    smart: bool,
}

fn load_settings() -> Option<Settings> {
    let (c, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path()).ok()?;
    if !stores::removable_mode(&c) {
        return None;
    }
    let get = |k: &str| c.get(k).map(|v| v.trim().trim_matches(['"', '\'']).to_string()).unwrap_or_default();
    Some(Settings {
        uuid: get(stores::KEY_USB_FS_UUID),
        store_id: get(stores::KEY_USB_STORE_ID),
        boot_wait: Duration::from_secs(get(stores::KEY_BOOT_WAIT).parse().unwrap_or(10).min(120)),
        hot_c: get(stores::KEY_HOT_C).parse().unwrap_or(65),
        smart: !matches!(get(stores::KEY_SMART).to_ascii_lowercase().as_str(), "false" | "no" | "0" | "off"),
    })
}

/// The settings were read and say the mode is off. A file that can't be read
/// just now says nothing.
fn mode_turned_off() -> bool {
    sentryusb_config::parse_file(sentryusb_config::find_config_path())
        .is_ok_and(|(c, _)| !stores::removable_mode(&c))
}

fn by_uuid(uuid: &str) -> PathBuf {
    Path::new("/dev/disk/by-uuid").join(uuid)
}

/// Our drive's partition as the kernel names it now (`sda1`).
fn part_name(dev: &Path) -> Option<String> {
    std::fs::canonicalize(dev).ok()?.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// A mounted XFS filesystem on that partition is alive in the kernel.
fn xfs_alive(part: &str) -> bool {
    !part.is_empty() && Path::new("/sys/fs/xfs").join(part).exists()
}

/// A USB disk with a medium that nothing on the Pi uses. Only looked at, never
/// opened. `sys_block` is /sys/block, `mounts` the mount table.
pub fn unused_usb_disk(sys_block: &Path, mounts: &str) -> Option<String> {
    std::fs::read_dir(sys_block).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        let usb = std::fs::read_link(e.path()).is_ok_and(|t| t.to_string_lossy().contains("/usb"));
        let size = std::fs::read_to_string(e.path().join("size")).ok()?.trim().parse::<u64>().unwrap_or(0);
        let used = mounts.lines().any(|l| l.starts_with(&format!("/dev/{name}")));
        (usb && size > 0 && !used).then_some(name)
    })
}

fn mutable_file(name: &str) -> PathBuf {
    Path::new(sentryusb_config::mutable_dir()).join(name)
}

/// Make or remove a flag file on /mutable, only when that changes something.
fn set_flag(name: &str, on: bool) {
    let path = mutable_file(name);
    if path.exists() == on {
        return;
    }
    let done = if on { std::fs::write(&path, b"") } else { std::fs::remove_file(&path) };
    if let Err(e) = done {
        log(&format!("could not {} {}: {e}", if on { "write" } else { "remove" }, path.display()));
    }
}

fn uptime() -> Duration {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
        .map(Duration::from_secs_f64)
        .unwrap_or_default()
}

/// The Pi is working on the car's drive (an archive cycle, or anything that
/// holds the gadget lock): the car having no drive is then no quiet moment.
fn drive_work_running() -> bool {
    Path::new("/tmp/archive-cycle").exists() || sentryusb_gadget::cycle_lock::acquire(Duration::ZERO).is_err()
}

/// The block device behind `/backingfiles-usb` still exists.
fn mounted_alive() -> Option<Ident> {
    let mi = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let (majmin, source) = mountinfo_source(&mi, stores::USB_ROOT)?;
    if !Path::new("/sys/dev/block").join(&majmin).exists() {
        return None;
    }
    let part = source.rsplit('/').next().unwrap_or("").to_string();
    let disk = sentryusb_api::storage_repair::disk_of(&part);
    let (host, port) = match sentryusb_api::uas_quirk::resolve_usb_drive(Path::new("/sys"), &disk) {
        Ok(d) => (d.host, d.port),
        Err(_) => (None, String::new()),
    };
    Some(Ident { disk, part, host, port })
}

fn soc_temp_c() -> Option<i32> {
    std::fs::read_to_string("/sys/class/thermal/thermal_zone0/temp").ok()?.trim().parse::<i32>().ok().map(|m| m / 1000)
}

fn throttled() -> String {
    run_cmd("vcgencmd", &["get_throttled"], Duration::from_secs(2))
        .map(|s| s.trim().trim_start_matches("throttled=").to_string())
        .unwrap_or_default()
}

/// The SSD's temperature through smartctl (`-d sat` tried after the default;
/// a drive with a known type of its own is asked with that alone).
fn smart_temp(disk: &str) -> Option<i32> {
    let dev = format!("/dev/{disk}");
    let known = sentryusb_api::storage_health::disk_wear::usb_smart_type(disk).map(|t| ["-d", t]);
    let tries: &[&[&str]] = match &known {
        Some(t) => &[t],
        None => &[&[], &["-d", "sat"]],
    };
    for extra in tries {
        // smartctl's exit status carries bits for findings: read the output
        // whatever it is.
        let out = std::process::Command::new("timeout")
            .args(["-k", "2", "10", "smartctl", "-j", "-A"]).args(*extra).arg(&dev)
            .stdin(std::process::Stdio::null())
            .output();
        if let Some(t) = out.ok().and_then(|o| parse_smart_temp(&o.stdout)) {
            return Some(t);
        }
    }
    None
}

fn parse_smart_temp(json: &[u8]) -> Option<i32> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let t = v.pointer("/temperature/current")?.as_i64()? as i32;
    (1..=120).contains(&t).then_some(t)
}

/// A drive that answered before gets this many failed reads in a row before it
/// is not asked again.
const TEMP_TRIES: u32 = 5;

/// How the temperature reads went. Some USB bridges misbehave on SMART
/// passthrough and are asked only once; one that worked before may just have
/// dropped out or been reset.
#[derive(Default)]
struct TempReads {
    worked: bool,
    failed: u32,
}

impl TempReads {
    /// Note a read. When to ask again, or None: never.
    fn next(&mut self, got: Option<i32>, present: bool) -> Option<Duration> {
        if got.is_some() {
            *self = TempReads { worked: true, failed: 0 };
            return Some(Duration::from_secs(300));
        }
        // The drive went away under the read: that says nothing about it.
        if present {
            self.failed += 1;
        }
        let tries = if self.worked { TEMP_TRIES } else { 1 };
        (self.failed < tries).then_some(Duration::from_secs(60))
    }
}

/// The last good SSD temperature, read by a thread of its own: a bridge that
/// hangs on SMART must never keep the main loop from seeing a dropout.
#[derive(Default)]
struct Temp {
    /// 0: unknown.
    c: AtomicI32,
    /// Read now (just after a return) instead of at the next 5 minutes.
    now: AtomicBool,
    /// `USB_DRIVE_SMART=false`: don't ask the drive.
    off: AtomicBool,
}

fn spawn_temp(temp: Arc<Temp>, ident: Arc<Mutex<Ident>>) {
    std::thread::spawn(move || {
        let mut next = Instant::now();
        let mut reads = TempReads::default();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if temp.off.load(Ordering::SeqCst) {
                temp.c.store(0, Ordering::SeqCst);
                continue;
            }
            if !temp.now.swap(false, Ordering::SeqCst) && Instant::now() < next {
                continue;
            }
            let disk = ident.lock().map(|g| g.disk.clone()).unwrap_or_default();
            if disk.is_empty() || !Path::new("/sys/block").join(&disk).exists() {
                continue;
            }
            let got = smart_temp(&disk);
            // Unknown after a failed read: an old value would keep the car off
            // a drive that has long cooled down.
            temp.c.store(got.unwrap_or(0), Ordering::SeqCst);
            match reads.next(got, Path::new("/sys/block").join(&disk).exists()) {
                Some(wait) => next = Instant::now() + wait,
                None => {
                    log("SSD temperature unreadable through this USB bridge; not asking again");
                    return;
                }
            }
        }
    });
}

/// Bytes the gadget's `file-storage` kernel thread has written, if it runs.
fn file_storage_written() -> Option<u64> {
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())) else { continue };
        if std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "file-storage") {
            let io = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
            return io.lines().find_map(|l| l.strip_prefix("write_bytes:").and_then(|v| v.trim().parse().ok()));
        }
    }
    None
}

/// The executor's view of the read probe.
#[derive(Default)]
struct Probe {
    in_flight_since: AtomicU64,
    failed: AtomicBool,
    enabled: AtomicBool,
}

/// Milliseconds on the watcher's clock. It starts at one day, so dropouts of
/// the last 24 h restored from the log keep their real age.
fn now_ms(start: Instant) -> u64 {
    DAY_MS + start.elapsed().as_millis() as u64
}

/// O_DIRECT 4 KiB read at a random aligned offset of the USB car drive, every
/// 5 s while enabled. EIO marks the probe failed; a read stuck for 20 s is
/// seen by the main loop through `in_flight_since`.
fn spawn_probe(probe: Arc<Probe>, start: Instant) {
    std::thread::spawn(move || {
        let mut seed = unix_now() ^ 0x9e37_79b9_7f4a_7c15;
        loop {
            std::thread::sleep(Duration::from_secs(5));
            if !probe.enabled.load(Ordering::SeqCst) {
                continue;
            }
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            probe.in_flight_since.store(now_ms(start).max(1), Ordering::SeqCst);
            let ok = direct_read(stores::cam_image(Store::Usb), seed);
            probe.in_flight_since.store(0, Ordering::SeqCst);
            if !ok && probe.enabled.load(Ordering::SeqCst) {
                probe.failed.store(true, Ordering::SeqCst);
            }
        }
    });
}

#[cfg(target_os = "linux")]
fn direct_read(path: &str, seed: u64) -> bool {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    let Ok(f) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECT).open(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return false };
    if len < 8192 {
        return true;
    }
    let blocks = len / 4096;
    let off = (seed % blocks) * 4096;
    let mut raw = vec![0u8; 8192];
    let shift = raw.as_ptr().align_offset(4096);
    let buf = &mut raw[shift..shift + 4096];
    match f.read_at(buf, off) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() != Some(libc::EIO) && e.raw_os_error() != Some(libc::ENODEV),
    }
}

#[cfg(not(target_os = "linux"))]
fn direct_read(_path: &str, _seed: u64) -> bool {
    true
}

fn spawn_kmsg(tx: mpsc::Sender<KmsgSignal>, ident: Arc<Mutex<Ident>>) {
    std::thread::spawn(move || {
        let Ok(f) = std::fs::File::open("/dev/kmsg") else { return };
        // Only new records: older ones were before this watcher looked.
        #[cfg(unix)]
        unsafe {
            use std::os::unix::io::AsRawFd;
            libc::lseek(f.as_raw_fd(), 0, libc::SEEK_END);
        }
        let mut r = std::io::BufReader::new(f);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) => std::thread::sleep(Duration::from_millis(200)),
                Ok(_) => {
                    let msg = line.split_once(';').map(|(_, m)| m).unwrap_or(&line);
                    let id = ident.lock().map(|g| g.clone()).unwrap_or_default();
                    if let Some(sig) = classify_kmsg(msg, &id) {
                        if tx.send(sig).is_err() {
                            return;
                        }
                    }
                }
                // EPIPE: records were overwritten; keep reading.
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    });
}

fn mkdir_root(dir: &str) -> Result<(), String> {
    if Path::new(dir).is_dir() {
        return Ok(());
    }
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {dir}: {e}"))
}

/// Exit status of a command, None when it could not run.
fn run_status(program: &str, args: &[&str], timeout: Duration) -> Option<i32> {
    std::process::Command::new("timeout")
        .arg("-k").arg("5").arg(timeout.as_secs().max(1).to_string())
        .arg(program).args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status().ok()?.code()
}

/// Check (and repair, `-p`) the filesystem inside the USB car drive image
/// while the car is still on the SD card, so the switch itself has nothing
/// left to check.
fn check_image() -> Result<(), Check> {
    let image = stores::cam_image(Store::Usb);
    let offset = stores::image_partition_offset(Path::new(image))
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidData => Check::Damaged(format!("drive image damaged: {e}")),
            _ => Check::Retry(format!("the drive could not be read ({e})")),
        })?
        .to_string();
    let not_run = |e: String| Check::Retry(format!("its image check could not run ({e})"));
    let looped = run_cmd("losetup", &["-f", "--show", "-o", &offset, image], Duration::from_secs(30)).map_err(not_run)?;
    let looped = looped.trim();
    let status = run_status("/sbin/fsck", &[looped, "--", "-p"], Duration::from_secs(1800));
    let detached = run_cmd("losetup", &["-d", looped], Duration::from_secs(30));
    fsck_verdict(status)?;
    detached.map(|_| ()).map_err(not_run)
}

/// What the image check's exit status says. Only "errors left" (4) is about
/// the image; a check that could not run (8), was cut off (124, 137) or never
/// started says nothing about it.
fn fsck_verdict(status: Option<i32>) -> Result<(), Check> {
    match status {
        Some(0 | 1) => Ok(()),
        Some(c) if c < 64 && c & 4 != 0 => {
            Err(Check::Damaged(format!("drive image damaged: its check could not repair it (exit {c})")))
        }
        other => Err(Check::Retry(format!(
            "its image check could not run (exit {})",
            other.map(|c| c.to_string()).unwrap_or_else(|| "none".into())
        ))),
    }
}

/// The drive is still the one that was mounted (not unplugged meanwhile).
fn still_there(uuid: &str) -> bool {
    by_uuid(uuid).exists() && mounted_alive().is_some()
}

/// Mount and check the USB drive. `at_boot` leaves out the return snapshot
/// and the image check: archiveloop checks the image itself before the car
/// gets it, and nothing may hold the boot up. `mounted` runs right after the
/// mount (the drive may have a new name).
///
/// Not for a drive whose last check failed: that one gets the full check.
fn mount_and_check(s: &Settings, at_boot: bool, mut mounted: impl FnMut()) -> Check {
    // Scripts from before this mode would snapshot the SD drive instead, and
    // nothing the car records on this one would be archived.
    match sentryusb_setup::scripts::ensure_store_scripts() {
        Ok(names) if names.is_empty() => {}
        Ok(names) => log(&format!("updated {}: the installed ones did not know the USB drive", names.join(", "))),
        Err(e) => {
            log(&format!("the snapshot scripts do not know the USB drive and could not be updated: {e:#}"));
            return Check::Retry("the snapshot scripts could not be updated for it".into());
        }
    }
    let dev = by_uuid(&s.uuid);
    let dev_s = dev.to_string_lossy().into_owned();
    let b = match run_cmd("blkid", &["-p", "-o", "export", &dev_s], Duration::from_secs(10)) {
        Ok(t) => parse_blkid_export(&t),
        Err(_) if !dev.exists() => return Check::Gone,
        Err(e) => return Check::Retry(format!("the drive cannot be read ({e})")),
    };
    if let Err(why) = check_device(&b, &s.uuid) {
        return Check::Bad(why);
    }
    if stores::is_mounted(Store::Usb) {
        // Left from before the dropout: never trust an old mount.
        unmount_usb();
    }
    if let Some(p) = part_name(&dev).filter(|p| xfs_alive(p)) {
        // The mount is gone, but a loop device on it may hold it.
        if let Ok(n) = std::fs::read_to_string(Path::new("/sys/class/block").join(&p).join("dev")) {
            detach_loops_on(n.trim());
        }
    }
    if part_name(&dev).is_some_and(|p| xfs_alive(&p)) {
        // Mounting it now would only bring back the old, shut down mount.
        return Check::Wait("the drive's old connection is still ending".into());
    }
    if let Err(e) = mkdir_root(stores::USB_ROOT) {
        return Check::Retry(e);
    }
    // nouuid: the old superblock of a drive that dropped off can still be
    // alive in the kernel under the same UUID. Mounting replays the XFS log
    // (non-destructive).
    if let Err(e) = run_cmd("mount", &["-t", "xfs", "-o", "rw,noatime,nouuid", &dev_s, stores::USB_ROOT], Duration::from_secs(120)) {
        return if dev.exists() { Check::Retry(format!("the drive could not be mounted ({e})")) } else { Check::Gone };
    }
    log(&format!("mounted {} at {}", dev_s, stores::USB_ROOT));
    mounted();
    let c = match read_contents(Path::new(stores::USB_MARKER), Path::new(stores::cam_image(Store::Usb))) {
        Ok(c) => c,
        Err(_) if !still_there(&s.uuid) => return Check::Gone,
        Err(e) => {
            log(&format!("the USB drive could not be read: {e}; unmounting it and trying again"));
            return Check::Retry(format!("the drive could not be read ({e})"));
        }
    };
    if let Err(why) = check_contents(c.marker.as_ref(), &s.store_id, c.image_len, c.sector.as_deref()) {
        if !still_there(&s.uuid) {
            return Check::Gone;
        }
        // Left alone, unmounted: never repaired or written.
        log(&format!("USB drive check failed: {why}; unmounting it and leaving it as it is"));
        return Check::Bad(why);
    }
    if at_boot {
        return Check::Good;
    }
    // Return snapshot: the minutes before the dropout, before the check
    // writes to the image and the car rotates RecentClips. Never fatal.
    let t = Instant::now();
    match run_cmd("/root/bin/make_snapshot.sh", &["--store=usb", "nofsck"], Duration::from_secs(900)) {
        Ok(out) => log(&format!("return snapshot of the USB drive: {} ({} ms)", out.trim(), t.elapsed().as_millis())),
        Err(e) => log(&format!("return snapshot of the USB drive failed (going on): {e}")),
    }
    if !still_there(&s.uuid) {
        return Check::Gone;
    }
    if !stores::image_checked(Store::Usb) {
        let t = Instant::now();
        if let Err(failed) = check_image() {
            return if still_there(&s.uuid) { failed } else { Check::Gone };
        }
        stores::record_image_checked(Store::Usb);
        log(&format!("checked the USB car drive image in {} ms", t.elapsed().as_millis()));
    }
    if still_there(&s.uuid) { Check::Good } else { Check::Gone }
}

/// The loop devices whose file is on the filesystem `majmin` (`8:1`), from
/// `losetup -l -n -O NAME,BACK-MAJ:MIN,AUTOCLEAR`. Not those that go by
/// themselves with their last user (a snapshot's mount).
pub fn loops_on(list: &str, majmin: &str) -> Vec<String> {
    list.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let name = f.next()?;
            (f.next() == Some(majmin) && f.next() == Some("0")).then(|| name.to_string())
        })
        .collect()
}

/// Detach what a check that was cut off (this service restarted) left on the
/// USB store. A loop that is still mounted or read goes once it no longer is.
fn detach_loops_on(majmin: &str) {
    let list = run_cmd("losetup", &["-l", "-n", "-O", "NAME,BACK-MAJ:MIN,AUTOCLEAR"], Duration::from_secs(10)).unwrap_or_default();
    for dev in loops_on(&list, majmin) {
        match run_cmd("losetup", &["-d", &dev], Duration::from_secs(10)) {
            Ok(_) => log(&format!("detached {dev}, left on the USB drive")),
            Err(e) => log(&format!("could not detach {dev}, left on the USB drive: {e}")),
        }
    }
}

fn unmount_usb() {
    // autofs snapshot mounts of the store first, then a loop on it, then it.
    if let Ok(m) = std::fs::read_to_string("/proc/self/mounts") {
        for line in m.lines() {
            let mp = line.split_whitespace().nth(1).unwrap_or("");
            if mp.starts_with("/tmp/snapshots-usb/") {
                let _ = run_cmd("umount", &["-l", mp], Duration::from_secs(10));
            }
        }
    }
    if stores::is_mounted(Store::Usb) {
        let mi = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        if let Some((majmin, _)) = mountinfo_source(&mi, stores::USB_ROOT) {
            detach_loops_on(&majmin);
        }
        if run_cmd("umount", &[stores::USB_ROOT], Duration::from_secs(30)).is_err() {
            let _ = run_cmd("umount", &["-l", stores::USB_ROOT], Duration::from_secs(10));
        }
        log("unmounted the USB drive store");
    }
}

/// The car's drive is plugged in (whichever image it has).
fn gadget_bound() -> bool {
    std::fs::read_to_string("/sys/kernel/config/usb_gadget/sentryusb/UDC").is_ok_and(|s| !s.trim().is_empty())
}

/// The gadget is bound with the USB store's image on LUN 0.
fn gadget_on_usb() -> bool {
    let root = Path::new("/sys/kernel/config/usb_gadget/sentryusb");
    let lun0 = std::fs::read_to_string(root.join("functions/mass_storage.0/lun.0/file")).unwrap_or_default();
    let bound = std::fs::read_to_string(root.join("UDC")).is_ok_and(|s| !s.trim().is_empty());
    // The path of a file on a lazily unmounted store loses its mount point,
    // so anything that is not on the SD store counts.
    bound && !lun0.trim().is_empty() && !lun0.trim().starts_with("/backingfiles/")
}

fn fallback_detach() {
    if !gadget_on_usb() {
        log("archive loop did not take the switch request yet, but the car is not on the USB drive; nothing to unplug");
        return;
    }
    let t = Instant::now();
    let guard = sentryusb_gadget::cycle_lock::acquire(Duration::from_secs(30));
    if guard.is_err() {
        log("gadget lock still held after 30 s; unplugging the car's drive anyway (the car must not write to a vanished drive)");
    }
    if !gadget_on_usb() {
        log("the archive loop took the car off the USB drive meanwhile");
        return;
    }
    match sentryusb_gadget::disable() {
        Ok(()) => log(&format!("unplugged the car's drive (it was on the vanished USB drive) in {} ms", t.elapsed().as_millis())),
        Err(e) => log(&format!("could not unplug the car's drive: {e:#}")),
    }
    drop(guard);
    notify("USB drive dropped out and the archive loop did not answer: the Pi unplugged the car's drive itself.");
}

fn notify(text: &str) {
    log(&format!("notify: {text}"));
    let title = std::env::var("NOTIFICATION_TITLE").unwrap_or_else(|_| "SentryUSB".into());
    let _ = std::process::Command::new("/root/bin/send-push-message")
        .arg(format!("{title}:"))
        .arg(text)
        .arg(if text == USB_BACK || text == USB_FIRST { "info" } else { "warning" })
        .arg("usb_drive")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Where the car went, whether it worked, and the timings (`detach_ms`, ...).
type Done = (Store, bool, Vec<(String, String)>);

/// archiveloop's answer to the request `req`, if it is the last one:
/// `<store> <epoch> <ok|failed> req=<id> key=ms ...`.
fn parse_done(text: &str, req: &str) -> Option<Done> {
    let mut f = text.split_whitespace();
    let store = Store::parse(f.next()?)?;
    let _epoch = f.next()?;
    let ok = f.next()? == "ok";
    let kv: Vec<(String, String)> =
        f.filter_map(|x| x.split_once('=').map(|(a, b)| (a.to_string(), b.to_string()))).collect();
    kv.iter().any(|(k, v)| k == "req" && v == req).then_some((store, ok, kv))
}

struct Exec {
    settings: Settings,
    ident: Arc<Mutex<Ident>>,
    temp: Arc<Temp>,
    last_written: Option<u64>,
    idle_since: Option<Instant>,
}

impl Exec {
    fn ident_now(&self) -> Ident {
        self.ident.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn temp_c(&self) -> Option<i32> {
        Some(self.temp.c.load(Ordering::SeqCst)).filter(|t| *t > 0)
    }

    fn event(&self, event: &str, reason: &str, timings: &[(String, String)]) {
        let id = self.ident.lock().map(|g| g.clone()).unwrap_or_default();
        let t = |k: &str| timings.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone()).unwrap_or_default();
        let line = [
            unix_now().to_string(),
            event.to_string(),
            "usb".into(),
            id.disk.clone(),
            clean(reason),
            self.temp_c().map(|t| t.to_string()).unwrap_or_default(),
            soc_temp_c().map(|t| t.to_string()).unwrap_or_default(),
            if event == "lost" { throttled() } else { String::new() },
            t("detect_ms"),
            t("detach_ms"),
            t("reconnect_ms"),
            t("car_gap_ms"),
            t("replay_ms"),
            t("fsck_ms"),
        ]
        .join("\t");
        if let Err(e) = append_event_line(&events_path(), &line) {
            log(&format!("could not write the dropout log: {e}"));
        }
        log(&format!("{event}{}{}", if reason.is_empty() { "" } else { ": " }, reason));
    }

    fn car_idle(&mut self) -> bool {
        let w = file_storage_written();
        let now = Instant::now();
        let idle = match (w, self.last_written) {
            // No drive: the car is not there, or the Pi is working on it.
            (None, _) => !drive_work_running(),
            (Some(a), Some(b)) if a.saturating_sub(b) < 500_000 => true,
            _ => false,
        };
        self.last_written = w;
        if !idle {
            self.idle_since = None;
            return false;
        }
        let since = *self.idle_since.get_or_insert(now);
        now.duration_since(since) >= Duration::from_secs(10)
    }
}

fn write_state(m: &Machine, now: u64, seen: bool, temp: Option<i32>, ident: &Ident, last: &mut String) {
    let (d1h, d24h) = m.counts(now);
    let mounted = stores::is_mounted(Store::Usb);
    let back_in = m.earliest_back_ms.map(|t| t.saturating_sub(now) / 1000);
    let v = serde_json::json!({
        "state": m.state.as_str(),
        "active": stores::active_store().as_str(),
        "reason": m.reason,
        "since": unix_now(),
        "dropouts_1h": d1h,
        "dropouts_24h": d24h,
        "temp_c": temp,
        "disk": ident.disk,
        "switching": m.pending(),
        "switch_back_in_s": back_in,
        "parked": m.parked(),
        "present": seen,
        "mounted": mounted,
        // The filesystem is really let go, not only lazily unmounted.
        "safe_to_unplug": !mounted && !xfs_alive(&ident.part),
        "sd_ready": stores::image_checked(Store::Sd),
    });
    let path = Path::new(stores::DRIVE_STATE_FILE);
    // "since" is when the state began: keep it while the state stays.
    let mut v = v;
    if let Ok(old) = std::fs::read_to_string(path).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).map_err(std::io::Error::other)) {
        if old.get("state") == v.get("state") {
            if let Some(s) = old.get("since") {
                v["since"] = s.clone();
            }
        }
    }
    let text = v.to_string();
    if text != *last && stores::write_atomic(path, text.as_bytes()).is_ok() {
        *last = text;
    }
}

/// Write the request file for `to`; its id is what archiveloop answers with.
fn write_request(to: Store, req: &str) {
    if let Err(e) = stores::write_atomic(Path::new(stores::DRIVE_SWITCH_REQUEST), format!("{} {req}\n", to.as_str()).as_bytes()) {
        log(&format!("could not ask the archive loop to switch: {e}"));
    }
}

fn request_switch(to: Store) -> String {
    if let Err(e) = stores::write_active_store(to) {
        log(&format!("could not write {}: {e}", stores::ACTIVE_STORE_FILE));
    }
    let req = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0).to_string();
    write_request(to, &req);
    log(&format!("asked the archive loop to move the car to the {} drive", to.as_str()));
    req
}

/// The outstanding request, `(store, id)`.
fn read_request() -> Option<(Store, String)> {
    let t = std::fs::read_to_string(stores::DRIVE_SWITCH_REQUEST).ok()?;
    let (store, id) = t.trim().split_once(' ')?;
    Some((Store::parse(store)?, id.to_string()))
}

fn take_manual() -> Option<Manual> {
    let t = std::fs::read_to_string(stores::DRIVE_MANUAL_REQUEST).ok()?;
    let _ = std::fs::remove_file(stores::DRIVE_MANUAL_REQUEST);
    match t.trim() {
        "sd" => Some(Manual::ToSd),
        "usb" => Some(Manual::SwitchBack),
        _ => None,
    }
}

/// Removable mode's own pieces on the system disk (snapshot map for the USB
/// store) follow the installed version, once the boot is over.
fn refresh_installed_files() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(90));
        // Also when the car was on the drive already as this service started.
        match sentryusb_setup::scripts::ensure_store_scripts() {
            Ok(names) if names.is_empty() => {}
            Ok(names) => log(&format!("updated {}: the installed ones did not know the USB drive", names.join(", "))),
            Err(e) => log(&format!("the snapshot scripts do not know the USB drive and could not be updated: {e:#}")),
        }
        if sentryusb_setup::automount::usb_snapshot_map_current() && sentryusb_setup::system::drive_watch_unit_current() {
            return;
        }
        let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
        if let Err(e) = sentryusb_setup::system::write_drive_watch_unit() {
            log(&format!("could not update this service's unit: {e:#}"));
        }
        match sentryusb_setup::automount::ensure_usb_snapshot_map() {
            Ok(_) => log("updated the USB drive's snapshot map"),
            Err(e) => log(&format!("could not update the USB drive's snapshot map: {e:#}")),
        }
    });
}

/// The service's entry point.
pub fn run() -> i32 {
    let mut waited = false;
    let settings = loop {
        match load_settings() {
            Some(s) if !s.uuid.is_empty() && !s.store_id.is_empty() => break s,
            // Mode off, or no drive prepared yet: nothing to do. The prepare
            // action restarts the service.
            _ => {
                waited = true;
                std::thread::sleep(Duration::from_secs(60));
            }
        }
    };
    let _ = std::fs::create_dir_all(stores::RUN_DIR);
    let start = Instant::now();
    let ident = Arc::new(Mutex::new(Ident::default()));
    let probe = Arc::new(Probe::default());
    let temp = Arc::new(Temp::default());
    spawn_probe(probe.clone(), start);
    temp.off.store(!settings.smart, Ordering::SeqCst);
    spawn_temp(temp.clone(), ident.clone());
    let (tx, rx) = mpsc::channel();
    spawn_kmsg(tx, ident.clone());
    refresh_installed_files();

    let mut ex = Exec { settings, ident: ident.clone(), temp, last_written: None, idle_since: None };
    // Right after a mount the drive may have a new kernel name. What the
    // kernel said about the old name (its last writes failing) is not about
    // the drive that is mounted now.
    let after_mount = |rx: &mpsc::Receiver<KmsgSignal>| {
        if let (Some(id), Ok(mut g)) = (mounted_alive(), ident.lock()) {
            *g = id;
        }
        while rx.try_recv().is_ok() {}
    };

    // Turned on while the car already has a drive: that is the SD one. Only
    // before archiveloop's first connect may this watcher name the USB drive
    // without a real switch.
    if waited || gadget_bound() {
        if let Ok(true) = stores::write_active_store_if_unset(Path::new(stores::ACTIVE_STORE_FILE), Store::Sd) {
            log("turned on while running: the car is on the SD drive");
        }
    }

    // Restore: a restart of the watcher, or a boot.
    let resumed = std::fs::read_to_string(stores::ACTIVE_STORE_FILE).ok().map(|t| stores::parse_active_store(Some(&t)));
    let mut m = Machine::new(State::Away, ex.settings.hot_c);
    let now_unix = unix_now();
    let base = now_ms(start);
    let history = std::fs::read_to_string(events_path()).unwrap_or_default();
    m.restore_dropouts(
        recent_losses(&history, now_unix)
            .into_iter()
            .map(|t| base.saturating_sub((now_unix - t) * 1000)),
    );

    if used_before(&history) {
        m.restore_used();
    }

    // The first word stands: archiveloop writes "sd" itself when it stopped
    // waiting for this watcher, and then the car is (about to be) on SD.
    let first_word = |store: Store| {
        stores::write_active_store_if_unset(Path::new(stores::ACTIVE_STORE_FILE), store).unwrap_or_else(|e| {
            log(&format!("could not write {}: {e}", stores::ACTIVE_STORE_FILE));
            false
        })
    };
    let parked = mutable_file(stores::USB_PARKED_FILE).exists();
    if parked {
        m.restore_parked();
    }
    let mut failed = std::fs::read_to_string(mutable_file(stores::USB_FAILED_FILE))
        .ok()
        .and_then(|t| failed_reason(&t, &ex.settings.uuid));
    let mut boot = false;
    match resumed {
        None if !usb_allowed_at_boot(parked, failed.is_some(), m.counts(base), returned_since_loss(&history)) => {
            // At once: the car need not wait for a drive it won't get.
            boot = true;
            first_word(Store::Sd);
            let why = match &failed {
                _ if parked => "switched to SD by you".to_string(),
                Some(why) => format!("its last check failed: {why}"),
                None => "held after too many dropouts".to_string(),
            };
            m.reason = why.clone();
            log(&format!("boot: the car starts on the SD card ({why})"));
        }
        None => {
            boot = true;
            // Wait a little for the drive (usually already there).
            let was_away = mutable_file(stores::USB_AWAY_FILE).exists();
            let deadline = Instant::now() + boot_wait_left(ex.settings.boot_wait, uptime(), was_away);
            while !by_uuid(&ex.settings.uuid).exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(250));
            }
            if by_uuid(&ex.settings.uuid).exists() {
                match mount_and_check(&ex.settings, true, || after_mount(&rx)) {
                    Check::Good if first_word(Store::Usb) => {
                        m.state = State::UsbActive;
                        ex.event("mounted", "at boot", &[]);
                    }
                    // The car is on the SD drive already, and this check left
                    // out the snapshot and the image check: the first steps
                    // below do the full one.
                    Check::Good => {
                        log("the USB drive was ready too late for this boot; the car goes to it after the full check");
                        first_word(Store::Sd);
                    }
                    Check::Bad(why) => {
                        first_word(Store::Sd);
                        unmount_usb();
                        m.state = State::NeedsAttention;
                        m.reason = why.clone();
                        ex.event("needs_attention", &why, &[]);
                        notify(&format!("USB drive needs attention: {why}. The car records on the SD card."));
                    }
                    // Tried again by the first steps below.
                    Check::Gone | Check::Retry(_) | Check::Wait(_) | Check::Damaged(_) => {
                        first_word(Store::Sd);
                    }
                }
            } else {
                first_word(Store::Sd);
                m.reason = "not connected at boot".into();
                ex.event("away", "not connected at boot", &[]);
            }
        }
        // The car is (or is about to be) on the USB drive. If it vanished
        // meanwhile, the first step below treats it as lost.
        Some(Store::Usb) => m.state = State::UsbActive,
        Some(Store::Sd) if parked => {}
        Some(Store::Sd) => m.reason = "not connected".into(),
    }
    // A request from before a restart of the watcher is still outstanding.
    let mut req = String::new();
    if let Some((store, id)) = read_request() {
        m.resume_pending(now_ms(start), store);
        req = id;
    }
    log(&format!("watching the removable USB drive (state {}, car on {})", m.state.as_str(), stores::active_store()));

    let mut hard = false;
    let mut soft = false;
    let mut undervolt_at: Option<Instant> = None;
    let mut last_state = m.state;
    let mut last_written_state = String::new();
    let mut mode_checked = Instant::now();
    let mut mode_off = false;
    let mut foreign = false;
    let mut absent_since: Option<Instant> = None;
    let mut looked: Option<Instant> = None;
    loop {
        // Wait up to 1 s; a kernel signal wakes the loop at once.
        let mut signal = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(sig) => Some(sig),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_secs(1));
                None
            }
        };
        while let Some(sig) = signal {
            match sig {
                KmsgSignal::Hard => hard = true,
                KmsgSignal::Soft => soft = true,
                KmsgSignal::Undervoltage => {
                    if undervolt_at.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                        log("undervoltage detected (power, not heat)");
                    }
                    undervolt_at = Some(Instant::now());
                }
            }
            signal = rx.try_recv().ok();
        }
        let now = now_ms(start);
        let alive = mounted_alive();
        if let (Some(id), Ok(mut g)) = (&alive, ident.lock()) {
            if *g != *id {
                *g = id.clone();
            }
        }
        let watched = matches!(m.state, State::UsbActive | State::Returning | State::Held);
        probe.enabled.store(watched && alive.is_some(), Ordering::SeqCst);
        let stalled = {
            let since = probe.in_flight_since.load(Ordering::SeqCst);
            since != 0 && now.saturating_sub(since) >= 20_000
        };
        let probe_failed = probe.failed.swap(false, Ordering::SeqCst);

        // archiveloop's answer to the newest request. A request that went
        // away unanswered (cleared by the end of an older one) is asked again.
        let done = if m.pending() {
            std::fs::read_to_string(stores::DRIVE_SWITCH_DONE).ok().and_then(|t| parse_done(&t, &req))
        } else {
            None
        };
        if m.pending() && done.is_none() && !Path::new(stores::DRIVE_SWITCH_REQUEST).exists() {
            write_request(stores::active_store(), &req);
        }
        // Not on the USB drive although this watcher thought so: archiveloop
        // gave up on it at the start-up, or while the watcher was restarting.
        let fell_back = m.state == State::UsbActive && !m.pending() && stores::active_store() == Store::Sd;
        let mut actions: VecDeque<Action> = if fell_back { m.fell_back(now).into() } else { VecDeque::new() };
        if fell_back || done.as_ref().is_some_and(|(_, ok, _)| !ok) {
            // The next check looks at the whole image again, though nothing
            // was written to it.
            stores::forget_image_checked(Store::Usb);
        }
        let mut manual = take_manual();
        if !mode_off && mode_checked.elapsed() >= Duration::from_secs(20) {
            mode_checked = Instant::now();
            match load_settings() {
                None if !mode_turned_off() => {}
                None => {
                    log("removable USB drive mode was turned off: the car goes to the SD drive");
                    mode_off = true;
                }
                Some(s) => {
                    m.hot_c = s.hot_c;
                    ex.temp.off.store(!s.smart, Ordering::SeqCst);
                }
            }
        }
        if mode_off {
            // Turned off: to SD once, and never back.
            manual = (m.state != State::Away || !m.parked()).then_some(Manual::ToSd);
        }
        let seen = by_uuid(&ex.settings.uuid).exists();
        if seen {
            absent_since = None;
            foreign = false;
            set_flag(stores::USB_AWAY_FILE, false);
        } else {
            let since = *absent_since.get_or_insert_with(Instant::now);
            // Not for a short dropout.
            if since.elapsed() >= Duration::from_secs(10) && looked.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                looked = Some(Instant::now());
                set_flag(stores::USB_AWAY_FILE, true);
                foreign = std::fs::read_to_string("/proc/self/mounts")
                    .is_ok_and(|t| unused_usb_disk(Path::new("/sys/block"), &t).is_some());
            }
        }
        let o = Obs {
            now_ms: now,
            mounted_alive: alive.is_some(),
            seen,
            hard_error: hard || probe_failed || stalled,
            soft_error: soft,
            undervoltage: undervolt_at.is_some_and(|t| t.elapsed() <= Duration::from_secs(60)),
            temp_c: ex.temp_c(),
            car_idle: if matches!(m.state, State::Returning | State::Held) { ex.car_idle() } else { false },
            switch_acked: done.is_some(),
            switch_failed: done.as_ref().is_some_and(|(s, _, _)| *s == Store::Sd),
            manual,
            foreign,
            settling: boot && start.elapsed() < Duration::from_secs(30),
        };
        if stalled && m.state == State::UsbActive {
            log("the USB drive did not answer a read for 20 s");
        }
        hard = false;
        soft = false;
        actions.extend(m.step(&o));
        while let Some(a) = actions.pop_front() {
            match a {
                Action::SwitchTo(s) => req = request_switch(s),
                Action::MountAndCheck => {
                    write_state(&m, now, seen, ex.temp_c(), &ex.ident_now(), &mut last_written_state);
                    let r = mount_and_check(&ex.settings, false, || after_mount(&rx));
                    if r == Check::Good {
                        ex.temp.now.store(true, Ordering::SeqCst);
                    }
                    actions.extend(m.checked(now_ms(start), r));
                }
                Action::Unmount => {
                    // Only once the car is off the USB drive.
                    if stores::active_store() == Store::Sd && !gadget_on_usb() {
                        probe.enabled.store(false, Ordering::SeqCst);
                        unmount_usb();
                    }
                }
                Action::FallbackDetach => {
                    fallback_detach();
                    unmount_usb();
                }
                Action::Notify(t) => notify(&t),
                Action::Event(e, r) => ex.event(e, &r, &[]),
            }
        }
        if let Some((store, ok, kv)) = &done {
            ex.event("switch", &format!("car now on {} ({})", store, if *ok { "ok" } else { "the USB drive's image failed; back on SD" }), kv);
            // Whatever is left of the store the car is off now.
            if stores::active_store() == Store::Sd && stores::is_mounted(Store::Usb) && !gadget_on_usb() {
                unmount_usb();
            }
        }
        // Turning the mode off parks the drive too, but only for that.
        if !mode_off {
            set_flag(stores::USB_PARKED_FILE, m.parked());
        }
        let note = m.failing().map(str::to_string).or_else(|| failed_note(failed.clone(), m.state, m.pending(), &m.reason));
        if note != failed {
            let path = mutable_file(stores::USB_FAILED_FILE);
            let done = match &note {
                Some(why) => stores::write_atomic(&path, format!("{}\n{}\n", ex.settings.uuid, clean(why)).as_bytes()),
                None => std::fs::remove_file(&path),
            };
            match done {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => log(&format!("could not update {}: {e}", path.display())),
                _ => {}
            }
            failed = note;
        }
        // Gone: what it measured last says nothing about the drive when it is back.
        if m.state == State::Away && !seen {
            ex.temp.c.store(0, Ordering::SeqCst);
        }
        if m.state != last_state {
            log(&format!("state {} -> {} {}", last_state.as_str(), m.state.as_str(), m.reason));
            last_state = m.state;
        }
        write_state(&m, now, seen, ex.temp_c(), &ex.ident_now(), &mut last_written_state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(now_s: u64) -> Obs {
        Obs { now_ms: now_s * 1000, mounted_alive: true, seen: true, ..Default::default() }
    }

    #[test]
    fn a_boot_respects_the_hold_and_the_parked_drive() {
        let n = 200_000;
        let history = |k: u64| (0..k).map(|i| format!("{}\tlost\tusb\n", n - 60 * (i + 1))).collect::<String>();
        let allowed = |parked: bool, text: &str| {
            let mut m = Machine::new(State::Away, 65);
            m.restore_dropouts(recent_losses(text, n).into_iter().map(|t| t * 1000));
            usb_allowed_at_boot(parked, false, m.counts(n * 1000), returned_since_loss(text))
        };
        assert!(!usb_allowed_at_boot(false, true, (0, 0), true));
        assert!(allowed(false, ""));
        assert!(allowed(false, &history(2)));
        assert!(!allowed(false, &history(3)));
        assert!(!allowed(false, &history(6)));
        assert!(!allowed(true, ""));
        // Switch back now (or the quiet hour) ended the hold; a new dropout
        // brings it back.
        let back = history(6) + &format!("{n}\treturned\tusb\n");
        assert!(allowed(false, &back));
        assert!(!allowed(false, &format!("{back}{n}\tlost\tusb\n")));

        // The drive then comes in as usual, and stays held.
        let mut m = Machine::new(State::Away, 65);
        m.restore_dropouts([n - 300, n - 200, n - 100].map(|t| t * 1000));
        assert!(has(&m.step(&obs(n)), &Action::MountAndCheck));
        m.checked((n + 1) * 1000, Check::Good);
        assert!(!has(&m.step(&Obs { car_idle: true, ..obs(n + 90) }), &Action::SwitchTo(Store::Usb)));
        assert_eq!(m.state, State::Held);
    }

    #[test]
    fn a_parked_drive_stays_parked_over_a_restart_until_it_is_unplugged() {
        let mut m = Machine::new(State::Away, 65);
        m.restore_parked();
        // Not up yet just after power-on: not unplugged.
        m.step(&Obs { seen: false, mounted_alive: false, settling: true, ..obs(100) });
        assert!(m.parked());
        assert!(m.step(&Obs { mounted_alive: false, ..obs(110) }).is_empty());
        m.step(&Obs { seen: false, mounted_alive: false, ..obs(200) });
        assert!(!m.parked());
        assert!(has(&m.step(&Obs { mounted_alive: false, ..obs(210) }), &Action::MountAndCheck));
    }

    #[test]
    fn a_failed_check_is_remembered_until_the_car_is_on_the_drive_again() {
        let mut m = Machine::new(State::Away, 65);
        let mut note = None;
        let mut look = |m: &Machine| {
            note = failed_note(note.clone(), m.state, m.pending(), &m.reason);
            note.clone()
        };
        m.step(&Obs { mounted_alive: false, ..obs(100) });
        assert_eq!(look(&m), None);
        m.checked(101_000, Check::Bad("image damaged".into()));
        assert_eq!(look(&m).as_deref(), Some("image damaged"));
        // Unplugged, and plugged in again: still.
        m.step(&Obs { seen: false, mounted_alive: false, ..obs(110) });
        assert_eq!(m.state, State::Away);
        assert_eq!(look(&m).as_deref(), Some("image damaged"));
        m.step(&Obs { mounted_alive: false, ..obs(120) });
        // A check that passed is not enough, nor is asking for the switch.
        m.checked(121_000, Check::Good);
        assert_eq!(m.state, State::Returning);
        assert_eq!(look(&m).as_deref(), Some("image damaged"));
        m.step(&Obs { manual: Some(Manual::SwitchBack), ..obs(122) });
        assert!(m.state == State::UsbActive && m.pending());
        assert_eq!(look(&m).as_deref(), Some("image damaged"));
        m.step(&Obs { switch_acked: true, ..obs(123) });
        assert_eq!(look(&m), None);
        // Only for the drive it is about.
        assert_eq!(failed_reason("AB-1\nimage damaged\n", "ab-1").as_deref(), Some("image damaged"));
        assert_eq!(failed_reason("AB-1\nimage damaged\n", "cd-2"), None);
        assert_eq!(failed_reason("", "ab-1"), None);
    }

    #[test]
    fn a_failed_temperature_read_does_not_end_the_reads_of_a_drive_that_answered() {
        // A bridge that never answers is asked once.
        assert_eq!(TempReads::default().next(None, true), None);
        let mut r = TempReads::default();
        // Gone under the read: not its fault.
        assert!(r.next(None, false).is_some());
        assert!(r.next(Some(66), true).is_some());
        for _ in 1..TEMP_TRIES {
            assert!(r.next(None, true).is_some());
        }
        assert_eq!(r.next(None, true), None);
        let mut r = TempReads { worked: true, failed: TEMP_TRIES - 1 };
        r.next(Some(40), true);
        assert!(r.next(None, true).is_some());
    }

    #[test]
    fn loops_left_on_the_usb_store_are_found_by_its_device() {
        let list = "/dev/loop0   179:3         0\n/dev/loop1     8:1         0\n/dev/loop12    8:17         0\n\
                    /dev/loop3\n/dev/loop4     8:1         0\n/dev/loop5     8:1         1\n";
        assert_eq!(loops_on(list, "8:1"), ["/dev/loop1", "/dev/loop4"]);
        assert!(loops_on("", "8:1").is_empty());
    }

    #[test]
    fn a_boot_waits_from_power_on_and_briefly_for_a_drive_that_was_away() {
        let s = Duration::from_secs;
        assert_eq!(boot_wait_left(s(10), s(6), false), s(4));
        assert_eq!(boot_wait_left(s(10), s(30), false), s(2));
        assert_eq!(boot_wait_left(s(40), s(6), false), s(34));
        assert_eq!(boot_wait_left(s(10), s(3), true), s(2));
        assert_eq!(boot_wait_left(s(0), s(3), false), s(0));
    }

    #[test]
    fn a_drive_whose_old_mount_still_ends_is_waited_for() {
        let mut m = Machine::new(State::Away, 65);
        let mut t = 100;
        // Longer than failed mounts are tried.
        for _ in 0..20 {
            assert!(has(&m.step(&Obs { mounted_alive: false, ..obs(t) }), &Action::MountAndCheck));
            let a = m.checked(t * 1000, Check::Wait("old".into()));
            assert_eq!(m.state, State::Away);
            assert!(!a.iter().any(|x| matches!(x, Action::Notify(_))));
            t += 31;
        }
        m.step(&Obs { mounted_alive: false, ..obs(t) });
        m.checked(t * 1000, Check::Good);
        assert_eq!(m.state, State::Returning);
    }

    #[test]
    fn only_a_marker_that_was_read_tells_whose_drive_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, image) = (dir.path().join("marker"), dir.path().join("cam_disk.bin"));
        // Nothing there: not ours.
        let c = read_contents(&marker, &image).unwrap();
        assert!(check_contents(c.marker.as_ref(), "id", c.image_len, c.sector.as_deref()).is_err());
        // Ours.
        let mut boot = vec![0u8; 4096];
        boot[510] = 0x55;
        boot[511] = 0xaa;
        std::fs::write(&image, &boot).unwrap();
        std::fs::write(&marker, r#"{"format":1,"role":"usb","store_id":"id","cam_bytes":4096}"#).unwrap();
        let c = read_contents(&marker, &image).unwrap();
        assert_eq!(check_contents(c.marker.as_ref(), "id", c.image_len, c.sector.as_deref()), Ok(()));
        // A read that fails (here a directory, on a dead drive EIO) says nothing.
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        assert!(read_contents(&marker, &image).is_err());
    }

    #[test]
    fn another_usb_drive_is_named_while_ours_is_away() {
        let dir = tempfile::tempdir().unwrap();
        let block = dir.path().join("block");
        std::fs::create_dir(&block).unwrap();
        let disk = |name: &str, bus: &str, size: &str| {
            let real = dir.path().join("devices").join(bus).join(name);
            std::fs::create_dir_all(&real).unwrap();
            std::fs::write(real.join("size"), size).unwrap();
            std::os::unix::fs::symlink(&real, block.join(name)).unwrap();
        };
        disk("mmcblk0", "mmc0", "900000");
        disk("sdb", "usb1/1-1", "0\n");
        assert_eq!(unused_usb_disk(&block, ""), None);
        disk("sda", "usb2/2-1", "400000\n");
        assert_eq!(unused_usb_disk(&block, "/dev/mmcblk0p2 / ext4 rw 0 0\n").as_deref(), Some("sda"));
        assert_eq!(unused_usb_disk(&block, "/dev/sda1 /media/x vfat rw 0 0\n"), None);

        let mut m = Machine::new(State::Away, 65);
        let away = |t| Obs { seen: false, mounted_alive: false, ..obs(t) };
        assert_eq!(m.step(&Obs { foreign: true, ..away(100) }), vec![Action::Event("other_drive", String::new())]);
        assert!(m.reason.contains("not your car drive"));
        assert!(m.step(&Obs { foreign: true, ..away(101) }).is_empty());
        m.step(&away(102));
        assert_eq!(m.reason, "not connected");
    }

    fn has(a: &[Action], want: &Action) -> bool {
        a.contains(want)
    }

    /// Run a loss at `t` from usb_active, acked, then a successful return.
    fn lose_and_return(m: &mut Machine, t: u64) {
        let a = m.step(&Obs { mounted_alive: false, seen: false, ..obs(t) });
        assert!(has(&a, &Action::SwitchTo(Store::Sd)), "{a:?}");
        assert_eq!(m.state, State::Away);
        m.step(&Obs { mounted_alive: false, seen: false, switch_acked: true, ..obs(t + 1) });
        let a = m.step(&Obs { mounted_alive: false, seen: true, ..obs(t + 2) });
        assert!(has(&a, &Action::MountAndCheck));
        m.checked((t + 3) * 1000, Check::Good);
        assert_eq!(m.state, State::Returning);
    }

    #[test]
    fn a_lost_drive_moves_the_car_to_sd() {
        let mut m = Machine::new(State::UsbActive, 65);
        let a = m.step(&Obs { mounted_alive: false, seen: false, ..obs(100) });
        assert_eq!(m.state, State::Away);
        assert!(has(&a, &Action::SwitchTo(Store::Sd)));
        assert!(a.iter().any(|x| matches!(x, Action::Notify(_))));
        // An I/O error counts the same.
        let mut m = Machine::new(State::UsbActive, 65);
        let a = m.step(&Obs { hard_error: true, ..obs(100) });
        assert_eq!(m.state, State::Away);
        assert!(has(&a, &Action::SwitchTo(Store::Sd)));
        // A soft error alone (a reset that recovers in place) does not.
        let mut m = Machine::new(State::UsbActive, 65);
        assert!(m.step(&Obs { soft_error: true, ..obs(100) }).is_empty());
        assert_eq!(m.state, State::UsbActive);
    }

    #[test]
    fn a_seen_and_valid_drive_returns_after_60_s_and_an_idle_moment() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        // Not before 60 s of stability.
        assert!(!has(&m.step(&Obs { car_idle: true, ..obs(150) }), &Action::SwitchTo(Store::Usb)));
        // After 60 s, waits for an idle moment...
        assert!(!has(&m.step(&obs(170)), &Action::SwitchTo(Store::Usb)));
        // ...and takes it.
        let a = m.step(&Obs { car_idle: true, ..obs(175) });
        assert!(has(&a, &Action::SwitchTo(Store::Usb)), "{a:?}");
        assert_eq!(m.state, State::UsbActive);
    }

    #[test]
    fn without_an_idle_moment_it_switches_after_15_minutes() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        m.step(&obs(170)); // gate passed, idle wait starts
        assert!(!has(&m.step(&obs(170 + 899)), &Action::SwitchTo(Store::Usb)));
        assert!(has(&m.step(&obs(170 + 900)), &Action::SwitchTo(Store::Usb)));
    }

    #[test]
    fn a_soft_error_restarts_the_stable_time() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        m.step(&Obs { soft_error: true, ..obs(150) });
        assert!(!has(&m.step(&Obs { car_idle: true, ..obs(170) }), &Action::SwitchTo(Store::Usb)));
        assert!(has(&m.step(&Obs { car_idle: true, ..obs(211) }), &Action::SwitchTo(Store::Usb)));
    }

    #[test]
    fn gates_grow_with_dropouts() {
        assert_eq!(gate(1, 1), Gate::Wait(60_000));
        assert_eq!(gate(2, 2), Gate::Wait(600_000));
        assert_eq!(gate(3, 3), Gate::HeldUntilQuiet);
        assert_eq!(gate(1, 6), Gate::ManualOnly);
        // The second dropout in an hour waits 10 minutes.
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        m.step(&Obs { car_idle: true, ..obs(170) });
        assert_eq!(m.state, State::UsbActive);
        m.step(&Obs { switch_acked: true, ..obs(171) });
        lose_and_return(&mut m, 200);
        assert!(!has(&m.step(&Obs { car_idle: true, ..obs(203 + 599) }), &Action::SwitchTo(Store::Usb)));
        assert!(has(&m.step(&Obs { car_idle: true, ..obs(203 + 600) }), &Action::SwitchTo(Store::Usb)));
    }

    #[test]
    fn three_dropouts_in_an_hour_hold_until_a_quiet_hour() {
        let mut m = Machine::new(State::Away, 65);
        m.restore_dropouts([10_000, 20_000]);
        m.state = State::UsbActive;
        lose_and_return(&mut m, 100);
        let a = m.step(&Obs { car_idle: true, ..obs(200) });
        assert_eq!(m.state, State::Held);
        assert!(a.iter().any(|x| matches!(x, Action::Notify(t) if t.contains("3 times in 1 h"))));
        assert!(!has(&m.step(&Obs { car_idle: true, ..obs(100 + 3599) }), &Action::SwitchTo(Store::Usb)));
        assert!(has(&m.step(&Obs { car_idle: true, ..obs(100 + 3600) }), &Action::SwitchTo(Store::Usb)));
    }

    #[test]
    fn six_dropouts_in_a_day_need_the_owner() {
        let mut m = Machine::new(State::Away, 65);
        let h = 3_600_000;
        m.restore_dropouts([h, 3 * h, 5 * h, 7 * h, 9 * h]);
        m.state = State::UsbActive;
        lose_and_return(&mut m, 11 * 3600);
        m.step(&Obs { car_idle: true, ..obs(11 * 3600 + 10) });
        assert_eq!(m.state, State::Held);
        // Never by itself, even much later.
        assert!(!has(&m.step(&Obs { car_idle: true, ..obs(14 * 3600) }), &Action::SwitchTo(Store::Usb)));
        // One more dropout while held: held again once it is back, also when
        // the old ones no longer count, and not announced as coming back.
        for t in [14 * 3600 + 1, 60 * 3600] {
            m.step(&Obs { mounted_alive: false, seen: false, ..obs(t) });
            assert_eq!(m.state, State::Away);
            m.step(&Obs { mounted_alive: false, ..obs(t + 1) });
            m.checked((t + 2) * 1000, Check::Good);
            let a = m.step(&Obs { car_idle: true, ..obs(t + 3) });
            assert_eq!(m.state, State::Held);
            assert!(a.iter().any(|x| matches!(x, Action::Event("held", _))), "{a:?}");
            assert!(!a.iter().any(|x| matches!(x, Action::Notify(_))), "{a:?}");
            assert_eq!(m.earliest_back_ms, None);
            assert!(m.step(&Obs { car_idle: true, ..obs(t + 7200) }).is_empty());
        }
        // Switch back now does it.
        let a = m.step(&Obs { manual: Some(Manual::SwitchBack), ..obs(70 * 3600) });
        assert!(has(&a, &Action::SwitchTo(Store::Usb)), "{a:?}");
    }

    #[test]
    fn a_hot_drive_waits_until_5_degrees_cooler() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        assert!(!has(&m.step(&Obs { car_idle: true, temp_c: Some(66), ..obs(200) }), &Action::SwitchTo(Store::Usb)));
        assert!(!has(&m.step(&Obs { car_idle: true, temp_c: Some(62), ..obs(210) }), &Action::SwitchTo(Store::Usb)));
        assert!(has(&m.step(&Obs { car_idle: true, temp_c: Some(60), ..obs(220) }), &Action::SwitchTo(Store::Usb)));
    }

    #[test]
    fn lost_again_while_returning_goes_back_to_away() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        let a = m.step(&Obs { mounted_alive: false, seen: false, ..obs(130) });
        assert_eq!(m.state, State::Away);
        // The car is already on SD: no second switch request.
        assert!(!has(&a, &Action::SwitchTo(Store::Sd)));
        assert!(has(&a, &Action::Unmount));
        assert_eq!(m.counts(130_000), (2, 2));
    }

    #[test]
    fn an_unacknowledged_request_detaches_the_gadget_once() {
        let mut m = Machine::new(State::UsbActive, 65);
        m.step(&Obs { mounted_alive: false, seen: false, ..obs(100) });
        assert!(!has(&m.step(&Obs { mounted_alive: false, seen: false, ..obs(114) }), &Action::FallbackDetach));
        assert!(has(&m.step(&Obs { mounted_alive: false, seen: false, ..obs(115) }), &Action::FallbackDetach));
        assert!(!has(&m.step(&Obs { mounted_alive: false, seen: false, ..obs(130) }), &Action::FallbackDetach));
        // No return attempt while the request is outstanding.
        assert!(!has(&m.step(&Obs { mounted_alive: false, seen: true, ..obs(131) }), &Action::MountAndCheck));
        let a = m.step(&Obs { mounted_alive: false, seen: true, switch_acked: true, ..obs(132) });
        assert!(has(&a, &Action::MountAndCheck));
    }

    #[test]
    fn a_failed_check_needs_attention_and_never_switches() {
        let mut m = Machine::new(State::Away, 65);
        let a = m.step(&Obs { mounted_alive: false, ..obs(10) });
        assert!(has(&a, &Action::MountAndCheck));
        let a = m.checked(11_000, Check::Bad("this USB drive is not your car drive (label \"x\")".into()));
        assert_eq!(m.state, State::NeedsAttention);
        assert!(has(&a, &Action::Unmount));
        assert!(!a.iter().any(|x| matches!(x, Action::SwitchTo(_))));
        // Stays put while plugged in...
        assert!(m.step(&Obs { mounted_alive: false, ..obs(20) }).is_empty());
        // ...and is checked again after a re-plug.
        m.step(&Obs { mounted_alive: false, seen: false, ..obs(30) });
        assert!(has(&m.step(&Obs { mounted_alive: false, ..obs(31) }), &Action::MountAndCheck));
    }

    #[test]
    fn a_failed_switch_is_tried_twice_more_then_needs_attention() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        let away = |t| Obs { mounted_alive: false, ..obs(t) };
        let mut switches = 0;
        // From the return at `t` to the failed switch.
        let mut fail = |m: &mut Machine, t: u64| {
            let mut a = Vec::new();
            for s in t..t + 700 {
                a = m.step(&Obs { car_idle: true, ..obs(s) });
                if has(&a, &Action::SwitchTo(Store::Usb)) {
                    switches += 1;
                    a = m.step(&Obs { switch_acked: true, switch_failed: true, ..obs(s + 5) });
                    return (a, s + 5);
                }
            }
            panic!("no switch: {a:?}");
        };
        let mut t = 104;
        for wait in LATER_MS {
            let (a, failed) = fail(&mut m, t);
            assert_eq!(m.state, State::Away);
            assert!(m.failing().is_some());
            assert!(has(&a, &Action::Unmount), "{a:?}");
            assert!(!a.iter().any(|x| matches!(x, Action::Notify(t) if t.contains("needs attention"))), "{a:?}");
            // Left alone until then, and all checks again after.
            let due = failed + wait / 1000;
            assert!(m.step(&away(due - 1)).is_empty());
            assert!(has(&m.step(&away(due)), &Action::MountAndCheck));
            m.checked((due + 1) * 1000, Check::Good);
            // A power cut now must not start the car on this drive.
            assert_eq!(m.state, State::Returning);
            assert!(m.failing().is_some());
            t = due + 2;
        }
        let (a, failed) = fail(&mut m, t);
        assert_eq!(m.state, State::NeedsAttention);
        assert!(a.iter().any(|x| matches!(x, Action::Notify(t) if t.contains("needs attention"))), "{a:?}");
        assert!(m.step(&away(failed + 86_400)).is_empty());
        assert_eq!(switches, 3);
        // Switch back now starts over.
        assert!(has(&m.step(&Obs { manual: Some(Manual::SwitchBack), ..away(failed + 86_401) }), &Action::MountAndCheck));
        m.checked((failed + 86_402) * 1000, Check::Damaged("x".into()));
        assert_eq!(m.state, State::Away);
    }

    #[test]
    fn a_failed_switch_is_noted_until_one_worked() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        m.step(&Obs { manual: Some(Manual::SwitchBack), ..obs(110) });
        m.step(&Obs { switch_acked: true, switch_failed: true, ..obs(111) });
        assert!(m.failing().is_some());
        let due = 111 + LATER_MS[0] / 1000;
        assert!(has(&m.step(&Obs { mounted_alive: false, ..obs(due) }), &Action::MountAndCheck));
        m.checked((due + 1) * 1000, Check::Good);
        assert!(m.failing().is_some());
        let a = m.step(&Obs { manual: Some(Manual::SwitchBack), ..obs(due + 2) });
        assert!(has(&a, &Action::SwitchTo(Store::Usb)));
        // Asked for, not answered yet.
        m.step(&obs(due + 3));
        assert!(m.pending() && m.failing().is_some());
        m.step(&Obs { switch_acked: true, ..obs(due + 4) });
        assert_eq!((m.state, m.failing()), (State::UsbActive, None));
    }

    fn told_back(a: &[Action]) -> Vec<&str> {
        a.iter()
            .filter_map(|x| match x {
                Action::Notify(t) if t == USB_BACK || t == USB_FIRST => Some(t.as_str()),
                Action::Event("returned", _) => Some("returned"),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_car_being_back_is_told_once_the_switch_worked() {
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        let a = m.step(&Obs { car_idle: true, ..obs(170) });
        assert!(has(&a, &Action::SwitchTo(Store::Usb)));
        assert!(told_back(&a).is_empty(), "{a:?}");
        assert!(told_back(&m.step(&obs(171))).is_empty());
        let a = m.step(&Obs { switch_acked: true, ..obs(172) });
        assert_eq!(told_back(&a), ["returned", USB_BACK]);
        assert!(m.step(&obs(173)).is_empty());

        // It failed: only that is told.
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        m.step(&Obs { manual: Some(Manual::SwitchBack), ..obs(110) });
        let a = m.step(&Obs { switch_acked: true, switch_failed: true, ..obs(111) });
        assert!(told_back(&a).is_empty(), "{a:?}");
        assert!(a.iter().any(|x| matches!(x, Action::Notify(t) if t.contains("could not switch"))), "{a:?}");

        // Gone by the time the answer comes: only the loss is told.
        let mut m = Machine::new(State::UsbActive, 65);
        lose_and_return(&mut m, 100);
        m.step(&Obs { manual: Some(Manual::SwitchBack), ..obs(110) });
        let a = m.step(&Obs { switch_acked: true, mounted_alive: false, seen: false, ..obs(111) });
        assert!(told_back(&a).is_empty(), "{a:?}");
        assert!(has(&a, &Action::SwitchTo(Store::Sd)));

        // The car going to the SD card is no return.
        let mut m = Machine::new(State::UsbActive, 65);
        m.step(&Obs { manual: Some(Manual::ToSd), ..obs(10) });
        assert!(told_back(&m.step(&Obs { switch_acked: true, ..obs(11) })).is_empty());
    }

    #[test]
    fn the_first_switch_after_setup_is_not_called_a_return() {
        let first = |history: &str| {
            let mut m = Machine::new(State::Away, 65);
            if used_before(history) {
                m.restore_used();
            }
            m.step(&Obs { mounted_alive: false, ..obs(100) });
            m.checked(101_000, Check::Good);
            m.step(&Obs { car_idle: true, ..obs(170) });
            let a = m.step(&Obs { switch_acked: true, ..obs(171) });
            told_back(&a).last().map(|t| t.to_string()).unwrap()
        };
        assert_eq!(first(""), USB_FIRST);
        assert_eq!(first(&format!("{EVENTS_HEADER}\n1\tseen\tusb\tsda\t\n2\tmounted\tusb\tsda\t\n")), USB_FIRST);
        assert_eq!(first("1\tmounted\tusb\tsda\tat boot\n"), USB_BACK);
        assert_eq!(first("1\treturned\tusb\tsda\t\n"), USB_BACK);
    }

    #[test]
    fn a_boot_that_fell_back_to_sd_counts_as_a_failed_switch() {
        let mut m = Machine::new(State::UsbActive, 65);
        let a = m.fell_back(100_000);
        assert_eq!(m.state, State::Away);
        assert!(m.failing().is_some());
        assert!(has(&a, &Action::Unmount));
        let away = |t| Obs { mounted_alive: false, ..obs(t) };
        let due = 100 + LATER_MS[0] / 1000;
        assert!(m.step(&away(due - 1)).is_empty());
        assert!(has(&m.step(&away(due)), &Action::MountAndCheck));
    }

    #[test]
    fn a_switch_that_worked_ends_the_count_of_failures() {
        let mut m = Machine::new(State::Away, 65);
        for t in [1000, 2000, 3000, 4000] {
            assert!(has(&m.step(&Obs { mounted_alive: false, ..obs(t) }), &Action::MountAndCheck));
            m.checked(t * 1000, Check::Damaged("errors left".into()));
            assert_eq!(m.state, State::Away, "at {t}");
            assert!(has(&m.step(&Obs { mounted_alive: false, ..obs(t + 120) }), &Action::MountAndCheck));
            m.checked((t + 121) * 1000, Check::Good);
            m.step(&Obs { manual: Some(Manual::SwitchBack), ..obs(t + 122) });
            m.step(&Obs { switch_acked: true, ..obs(t + 123) });
            assert_eq!(m.state, State::UsbActive);
            m.state = State::Away;
        }
    }

    #[test]
    fn only_errors_left_in_the_image_count_as_damage() {
        assert_eq!(fsck_verdict(Some(0)), Ok(()));
        assert_eq!(fsck_verdict(Some(1)), Ok(()));
        for damaged in [4, 5, 12] {
            assert!(matches!(fsck_verdict(Some(damaged)), Err(Check::Damaged(_))), "{damaged}");
        }
        // Could not run, bad usage, cut off by its time limit, never started.
        for unknown in [Some(2), Some(8), Some(16), Some(124), Some(127), Some(137), None] {
            assert!(matches!(fsck_verdict(unknown), Err(Check::Retry(_))), "{unknown:?}");
        }
    }

    #[test]
    fn switch_to_sd_now_parks_the_drive_until_it_is_unplugged() {
        let mut m = Machine::new(State::UsbActive, 65);
        let a = m.step(&Obs { manual: Some(Manual::ToSd), ..obs(10) });
        assert!(has(&a, &Action::SwitchTo(Store::Sd)));
        let a = m.step(&Obs { switch_acked: true, ..obs(11) });
        assert!(has(&a, &Action::Unmount));
        // Still plugged in: not mounted again.
        assert!(!has(&m.step(&Obs { mounted_alive: false, ..obs(12) }), &Action::MountAndCheck));
        // Unplugged and plugged back: returns as usual.
        m.step(&Obs { mounted_alive: false, seen: false, ..obs(20) });
        assert!(has(&m.step(&Obs { mounted_alive: false, ..obs(21) }), &Action::MountAndCheck));
    }

    #[test]
    fn a_mount_that_fails_for_now_is_tried_again_then_needs_attention() {
        let mut m = Machine::new(State::Away, 65);
        let away = |t| Obs { mounted_alive: false, ..obs(t) };
        let mut t = 100;
        // Four tries 30 s apart, then the same again 2 and 10 minutes later.
        for wait in [30, 30, 30, 120, 30, 30, 30, 600, 30, 30, 30] {
            assert!(has(&m.step(&away(t)), &Action::MountAndCheck), "try at {t}");
            m.checked(t * 1000, Check::Retry("busy".into()));
            assert_eq!(m.state, State::Away);
            assert!(!has(&m.step(&away(t + wait - 1)), &Action::MountAndCheck));
            t += wait;
        }
        m.step(&away(t));
        m.checked(t * 1000, Check::Retry("busy".into()));
        assert_eq!(m.state, State::NeedsAttention);
    }

    #[test]
    fn a_drive_lost_during_its_check_is_a_dropout_not_a_bad_drive() {
        let mut m = Machine::new(State::UsbActive, 65);
        m.step(&Obs { mounted_alive: false, seen: false, ..obs(100) });
        m.step(&Obs { mounted_alive: false, seen: true, switch_acked: true, ..obs(101) });
        m.checked(102_000, Check::Gone);
        assert_eq!(m.state, State::Away);
        assert_eq!(m.counts(102_000), (2, 2));
    }

    #[test]
    fn being_held_is_told_once_however_often_it_drops_out() {
        let mut m = Machine::new(State::UsbActive, 65);
        m.restore_dropouts([10_000, 20_000]);
        let held = |a: &[Action]| a.iter().filter(|x| matches!(x, Action::Notify(t) if t.contains("keeps resetting"))).count();
        lose_and_return(&mut m, 100);
        assert_eq!(held(&m.step(&obs(110))), 1);
        m.step(&Obs { mounted_alive: false, seen: false, ..obs(120) });
        m.step(&Obs { mounted_alive: false, ..obs(121) });
        m.checked(122_000, Check::Good);
        assert_eq!(held(&m.step(&obs(123))), 0);
        assert_eq!(m.state, State::Held);
    }

    #[test]
    fn only_the_answer_to_the_newest_request_counts() {
        let done = "sd 1700000000 ok req=42 detach_ms=5 reconnect_ms=6 car_gap_ms=11\n";
        let (store, ok, kv) = parse_done(done, "42").unwrap();
        assert!(store == Store::Sd && ok);
        assert!(kv.iter().any(|(k, v)| k == "car_gap_ms" && v == "11"));
        assert_eq!(parse_done(done, "43"), None);
        assert_eq!(parse_done("sd 1700000000 ok", ""), None);
    }

    #[test]
    fn smart_temperature_is_read_and_nonsense_refused() {
        assert_eq!(parse_smart_temp(br#"{"temperature":{"current":48}}"#), Some(48));
        assert_eq!(parse_smart_temp(br#"{"temperature":{"current":0}}"#), None);
        assert_eq!(parse_smart_temp(b"{}"), None);
        assert_eq!(parse_smart_temp(b""), None);
    }

    #[test]
    fn low_voltage_before_a_dropout_is_named() {
        let mut m = Machine::new(State::UsbActive, 65);
        let a = m.step(&Obs { mounted_alive: false, seen: false, undervoltage: true, ..obs(100) });
        assert!(a.iter().any(|x| matches!(x, Action::Notify(t) if t.contains("power, not heat"))));
        // The car is moved before anything is written to the log.
        assert_eq!(a.first(), Some(&Action::SwitchTo(Store::Sd)));
    }

    #[test]
    fn pushes_are_rate_limited() {
        let mut m = Machine::new(State::UsbActive, 65);
        let n = |a: &[Action]| a.iter().filter(|x| matches!(x, Action::Notify(_))).count();
        assert_eq!(n(&m.step(&Obs { mounted_alive: false, seen: false, ..obs(100) })), 1);
        m.step(&Obs { mounted_alive: false, seen: false, switch_acked: true, ..obs(101) });
        m.step(&Obs { mounted_alive: false, seen: true, ..obs(102) });
        m.checked(103_000, Check::Good);
        assert_eq!(n(&m.step(&Obs { mounted_alive: false, seen: false, ..obs(110) })), 0);
    }

    #[test]
    fn device_identification_never_accepts_a_mismatch() {
        let good = Blkid { label: "backingusb".into(), fstype: "xfs".into(), uuid: "AB-12".into() };
        assert!(check_device(&good, "ab-12").is_ok());
        assert!(check_device(&Blkid { label: "backingfiles".into(), ..good.clone() }, "ab-12").is_err());
        assert!(check_device(&Blkid { fstype: "exfat".into(), ..good.clone() }, "ab-12").is_err());
        assert!(check_device(&good, "cd-34").is_err());
        let m = Marker { store_id: "s1".into(), cam_bytes: 1024 };
        let mut sector = vec![0u8; 512];
        sector[510] = 0x55;
        sector[511] = 0xaa;
        assert!(check_contents(Some(&m), "s1", Some(1024), Some(&sector)).is_ok());
        assert!(check_contents(None, "s1", Some(1024), Some(&sector)).is_err());
        assert!(check_contents(Some(&m), "s2", Some(1024), Some(&sector)).unwrap_err().contains("not your car drive"));
        assert!(check_contents(Some(&m), "s1", Some(2048), Some(&sector)).unwrap_err().contains("damaged"));
        assert!(check_contents(Some(&m), "s1", None, Some(&sector)).is_err());
        assert!(check_contents(Some(&m), "s1", Some(1024), Some(&[0u8; 512])).is_err());
        assert_eq!(
            parse_marker(r#"{"format":1,"store_id":"s1","role":"usb","cam_bytes":1024,"created":"x"}"#),
            Some(m)
        );
        assert_eq!(parse_marker(r#"{"format":2,"store_id":"s1","role":"usb","cam_bytes":1}"#), None);
        assert_eq!(
            parse_blkid_export("DEVNAME=/dev/sdb1\nLABEL=backingusb\nUUID=AB-12\nBLOCK_SIZE=512\nTYPE=xfs\n"),
            good
        );
    }

    #[test]
    fn kernel_lines_follow_the_drive_across_names() {
        let sda = Ident { disk: "sda".into(), part: "sda1".into(), host: Some(0), port: "2-1".into() };
        assert_eq!(classify_kmsg("usb 2-1: USB disconnect, device number 2", &sda), Some(KmsgSignal::Hard));
        assert_eq!(classify_kmsg("XFS (sda1): Filesystem has been shut down due to log error (0x2).", &sda), Some(KmsgSignal::Hard));
        assert_eq!(classify_kmsg("XFS (sdb1): Filesystem has been shut down due to log error (0x2).", &sda), None);
        assert_eq!(classify_kmsg("XFS (sda1): Corruption of in-memory data detected.  Shutting down filesystem", &sda), Some(KmsgSignal::Hard));
        assert_eq!(classify_kmsg("I/O error, dev sda, sector 2048 op 0x1:(WRITE) flags 0x0 phys_seg 1 prio class 2", &sda), Some(KmsgSignal::Hard));
        assert_eq!(classify_kmsg("usb 2-1: reset SuperSpeed USB device number 2 using xhci_hcd", &sda), Some(KmsgSignal::Soft));
        assert_eq!(classify_kmsg("hwmon hwmon1: Undervoltage detected!", &sda), Some(KmsgSignal::Undervoltage));
        // After re-enumeration the drive is sdb on host1: lines about the
        // old names no longer match, the new ones do.
        let sdb = Ident { disk: "sdb".into(), part: "sdb1".into(), host: Some(1), port: "2-1".into() };
        assert_eq!(classify_kmsg("I/O error, dev sda, sector 1 op 0x0:(READ)", &sdb), None);
        assert_eq!(classify_kmsg("I/O error, dev sdb, sector 1 op 0x0:(READ)", &sdb), Some(KmsgSignal::Hard));
        assert_eq!(classify_kmsg("sd 1:0:0:0: [sdb] tag#3 uas_eh_abort_handler 0 uas-tag 1 inflight: CMD", &sdb), Some(KmsgSignal::Soft));
        // Nothing known yet: only undervoltage.
        assert_eq!(classify_kmsg("I/O error, dev sda, sector 1", &Ident::default()), None);
    }

    #[test]
    fn the_dropout_log_keeps_its_header_and_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("drive-events.tsv");
        for i in 0..2005 {
            append_event_line(&p, &format!("{i}\tlost\tusb\tsda\tx\t\t\t\t\t\t\t\t\t")).unwrap();
        }
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.starts_with(EVENTS_HEADER));
        assert_eq!(t.lines().count(), 2001);
        assert!(t.lines().nth(1).unwrap().starts_with("5\t"));
        assert_eq!(recent_losses("100000\tlost\tusb\n100050\tseen\tusb\n1\tlost\tusb\n", 100_100), vec![100_000]);
    }

    #[test]
    fn mountinfo_names_the_store_device() {
        let mi = "36 25 8:1 / /backingfiles-usb rw,noatime shared:1 - xfs /dev/sda1 rw,nouuid\n35 25 179:3 / /backingfiles rw - xfs /dev/mmcblk0p3 rw\n";
        assert_eq!(mountinfo_source(mi, "/backingfiles-usb"), Some(("8:1".into(), "/dev/sda1".into())));
        assert_eq!(mountinfo_source(mi, "/nope"), None);
    }
}
