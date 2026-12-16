//! `sentryusb stuck-guard`: restarts a Pi that is still powered and whose
//! systemd still runs (so the hardware watchdog stays quiet), but that has
//! stopped working for minutes: no USB drive for the car, no web page.
//!
//! What counts as stuck, each time for the whole window (`Settings::window`,
//! 5 minutes unless changed):
//!
//! 1. **The drive with the recordings is frozen**: a small write to /mutable
//!    has been waiting that long, and all that time the drive had work queued
//!    and finished none of it. This is enough by itself. The web server's
//!    health page and the archive loop's heartbeat are served from memory and
//!    can look fine for hours on a dead card, while nothing is recorded.
//! 2. **The system card is frozen** (measured the same way with a read), when
//!    it is another drive, and the web server or the archive loop is silent.
//!    While both still answer, the car still has its drive, so it stays up.
//! 3. **The drive with the recordings only gives errors**, after it worked
//!    earlier since the boot: writes to /mutable fail, and so do reads of the
//!    car's drive image on /backingfiles (or they hang while the drive does
//!    nothing). This is how most drives die: the kernel waits a few minutes,
//!    then ends every request with an error, which its counters show as
//!    finished work. Enough by itself, for the same reason as 1. A drive that
//!    never worked since the boot isn't helped by another restart. Errors on
//!    /mutable alone (a damaged file system there) are only written down, once:
//!    the car can still record. The same goes for a Pi where nothing can be
//!    said about /backingfiles: not mounted, or no drive image on it.
//! 4. **Storage is lost** in another way (the system card or /mutable only gives
//!    errors, or a probe hangs while the drive does nothing) and both the web
//!    server and the archive loop are silent.
//! 5. **Both services run but are silent**, for three windows, whatever the
//!    drive does (memory exhausted, processes stuck in the kernel). Longer,
//!    because the drive may just be very slow. Stopped services don't count.
//!
//! Someone who stops a service by hand is working on the Pi and may well
//! unmount or unplug the drive: 3 and 4 then don't count until it runs again.
//! Nor does a drive that was mounted read-only on purpose.
//!
//! A drive that is slow but finishing transfers never counts as frozen, so
//! long archives, snapshot copies and file checks don't trigger it. Nothing
//! here looks at the network, the archive server or the car. Hangs while
//! shutting down are for systemd's and the watchdog's shutdown limits.
//!
//! It must work when no program can be read from the card any more: memory is
//! locked, every file the deciding thread needs is opened at the start, the
//! restart path is rehearsed once, and that thread then never opens a file or
//! starts a program. Everything that can hang happens on other threads, which
//! leave their results in atomics. Times are monotonic, so clock changes
//! don't matter.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sentryusb_config::{SetupConfig, health_hold};

const MUTABLE: &str = "/mutable";
const PROBE_FILE: &str = ".sentryusb-alive";
const BACKINGFILES: &str = "/backingfiles";
/// The drive images the car gets, `NAME_disk.bin`. Most Pis have the first;
/// some only have media. `wraps` is from older versions.
const IMAGES: [&str; 5] = ["cam", "music", "lightshow", "boombox", "wraps"];
const LOG_FILE: &str = "/mutable/sentryusb-recovery.log";
/// The same record on the system card, for when the one on /mutable can't be
/// written: without it the hourly limit would forget those restarts.
const SYSTEM_LOG_FILE: &str = "/root/sentryusb-recovery.log";
const LOG_CAP: usize = 64 * 1024;
/// Touched every 30 s by run/archiveloop (`loop_heartbeat`).
const HEARTBEAT: &str = "/run/sentryusb-archiveloop.alive";

const POLL: Duration = Duration::from_secs(10);
const STORAGE_PROBE_EVERY: Duration = Duration::from_secs(60);
const WEB_PROBE_EVERY: Duration = Duration::from_secs(30);
const WEB_TIMEOUT: Duration = Duration::from_secs(10);

// ── Settings ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
struct Settings {
    enabled: bool,
    window: Duration,
    /// 0: never restart, only write down that it would have.
    max_per_hour: usize,
    /// No restart before this uptime: leaves room for the boot's own checks
    /// and setup, and limits a Pi that keeps failing to a few restarts an
    /// hour even when none of them can be recorded.
    arm_after: Duration,
    /// A longer pause between two looks means the guard itself didn't run
    /// (the whole system stalled): what it knows is then too old to act on.
    max_gap: Duration,
}

impl Settings {
    fn from_config(config: &SetupConfig) -> Self {
        let get = |key: &str| config.get(key).map(|v| v.trim().to_ascii_lowercase()).unwrap_or_default();
        Settings {
            enabled: !matches!(get("STUCK_RECOVERY_ENABLED").as_str(), "false" | "no" | "off" | "0"),
            window: Duration::from_secs(60 * get("STUCK_RECOVERY_MINUTES").parse::<u64>().unwrap_or(5).clamp(3, 60)),
            max_per_hour: get("STUCK_RECOVERY_MAX_PER_HOUR").parse().unwrap_or(2),
            arm_after: Duration::from_secs(600),
            max_gap: Duration::from_secs(60),
        }
    }
}

// ── The decision (pure) ─────────────────────────────────────────────────────

/// Milliseconds since the guard started, plus one: 0 means "never".
type Ms = u64;

/// One probe of a drive, as its thread last left it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Probe {
    /// When the probe now waiting was started; 0 with none waiting.
    started: Ms,
    /// Since when every finished probe got a dead drive's error; 0 if none.
    failing_since: Ms,
    /// A probe has reached the drive at least once.
    worked: bool,
}

/// A whole drive's line in /proc/diskstats.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DiskReading {
    dev: u64,
    in_flight: u64,
    completed: u64,
}

/// Everything known at one moment.
#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    now: Ms,
    uptime: Duration,
    held: bool,
    /// Writes to /mutable, reads from /backingfiles and from the system card.
    data: Probe,
    footage: Probe,
    root: Probe,
    data_disk: Option<DiskReading>,
    footage_disk: Option<DiskReading>,
    root_disk: Option<DiskReading>,
    /// Last answer from the web server, last heartbeat of the archive loop.
    web_ok: Ms,
    loop_beat: Ms,
    /// Since when the service has had a process, without a pause; 0 if stopped.
    web_running: Ms,
    loop_running: Ms,
    /// Someone stopped the web server or the archive loop on purpose.
    stopped_by_hand: bool,
}

/// For how long each sign has held without a break.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Evidence {
    uptime: Duration,
    held: bool,
    data_frozen: Duration,
    root_frozen: Duration,
    /// /mutable worked, and now only gives errors.
    data_failing: Duration,
    /// /backingfiles worked, and now only gives errors or doesn't answer.
    footage_failing: Duration,
    /// The last read from /backingfiles is done and wasn't an error.
    footage_fine: bool,
    storage_lost: Duration,
    web_silent: Duration,
    loop_silent: Duration,
    /// Both services running, and neither heard from.
    both_hung: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cause {
    DataFrozen,
    RootFrozen,
    DataFailing,
    StorageLost,
    ServicesHung,
}

impl Cause {
    const ALL: [Cause; 5] = [Cause::DataFrozen, Cause::RootFrozen, Cause::DataFailing, Cause::StorageLost, Cause::ServicesHung];

    fn text(self) -> &'static str {
        match self {
            Cause::DataFrozen => "the drive with the recordings stopped answering",
            Cause::RootFrozen => "the system card stopped answering",
            Cause::DataFailing => "the drive with the recordings only gives errors",
            Cause::StorageLost => "storage is lost and neither the web page nor the archive loop answers",
            Cause::ServicesHung => "neither the web page nor the archive loop answers, although both are running",
        }
    }
}

/// Whether this Pi is stuck and should be restarted now. See the module text
/// for the five cases.
fn decide(s: &Settings, e: &Evidence) -> Option<Cause> {
    if !s.enabled || e.held || e.uptime < s.arm_after {
        return None;
    }
    let (web, archive) = (e.web_silent >= s.window, e.loop_silent >= s.window);
    if e.data_frozen >= s.window {
        Some(Cause::DataFrozen)
    } else if e.root_frozen >= s.window && (web || archive) {
        Some(Cause::RootFrozen)
    } else if e.data_failing.min(e.footage_failing) >= s.window {
        Some(Cause::DataFailing)
    } else if e.storage_lost >= s.window && web && archive {
        Some(Cause::StorageLost)
    } else if e.both_hung >= s.window * 3 {
        Some(Cause::ServicesHung)
    } else {
        None
    }
}

/// Whether only /mutable is broken: worth a note, but the car can still record.
fn only_mutable_fails(s: &Settings, e: &Evidence) -> bool {
    !e.held && e.data_failing >= s.window && e.footage_fine
}

/// Restarts recorded in the last hour. One dated in the future counts too:
/// the clock is often behind until the network is up.
fn recent_restarts(restarts: &[i64], now_unix: i64) -> usize {
    restarts.iter().filter(|t| **t > now_unix - 3600).count()
}

/// Follows one drive's counters from look to look.
#[derive(Clone, Copy, Default)]
struct Disk {
    dev: u64,
    completed: u64,
    /// Last time a transfer finished (or the drive was first seen).
    moved: Ms,
    /// Since when every look found unfinished work; 0 with none now.
    busy: Ms,
}

impl Disk {
    fn update(&mut self, reading: Option<DiskReading>, now: Ms) {
        let Some(r) = reading else {
            *self = Disk::default();
            return;
        };
        if r.dev != self.dev {
            *self = Disk { dev: r.dev, completed: r.completed, moved: now, busy: 0 };
        } else if r.completed != self.completed {
            self.completed = r.completed;
            self.moved = now;
        }
        if r.in_flight == 0 {
            self.busy = 0;
        } else if self.busy == 0 {
            self.busy = now;
        }
    }
}

/// Turns samples into [`Evidence`]. No input but the samples.
#[derive(Default)]
struct Tracker {
    /// Nothing before this moment counts: the guard's start, the last hold,
    /// or the last time the guard itself didn't run.
    since: Ms,
    last: Ms,
    /// Last look at which a service was stopped on purpose.
    by_hand: Ms,
    data: Disk,
    footage: Disk,
    root: Disk,
}

impl Tracker {
    fn update(&mut self, s: &Sample, max_gap: Duration) -> Evidence {
        if self.last == 0 || s.held || s.now.saturating_sub(self.last) > max_gap.as_millis() as u64 {
            self.since = s.now;
        }
        self.last = s.now;
        if s.stopped_by_hand {
            self.by_hand = s.now;
        }
        self.data.update(s.data_disk, s.now);
        self.footage.update(s.footage_disk, s.now);
        self.root.update(s.root_disk, s.now);

        // Time since `t`, counting from `self.since` at the earliest.
        let silent = |t: Ms| s.now.saturating_sub(t.max(self.since));
        // The same for something that must have begun at `t`.
        let held_for = |t: Ms| if t == 0 { 0 } else { silent(t) };
        // A probe waiting, work queued on the drive, none of it finishing.
        let frozen = |p: &Probe, d: &Disk| held_for(p.started).min(held_for(d.busy)).min(held_for(d.moved));
        // Only errors, or a probe waiting while the drive finishes nothing.
        let lost = |p: &Probe, d: &Disk| held_for(p.failing_since).max(held_for(p.started).min(held_for(d.moved)));

        // Work by hand explains these, until a full window after it.
        let hands_off = silent(self.by_hand);
        let data_failing = if s.data.worked { held_for(s.data.failing_since).min(hands_off) } else { 0 };
        let footage_failing = if s.footage.worked { lost(&s.footage, &self.footage) } else { 0 };
        let storage_lost = lost(&s.data, &self.data).max(lost(&s.root, &self.root)).min(hands_off);

        let mut data_frozen = frozen(&s.data, &self.data);
        let root_frozen = frozen(&s.root, &self.root);
        if self.data.dev != 0 && self.data.dev == self.root.dev {
            data_frozen = data_frozen.max(root_frozen);
        }
        // A loop that never sent a heartbeat this boot is not called hung.
        let both_running = if s.web_running == 0 || s.loop_running == 0 || s.loop_beat == 0 {
            0
        } else {
            held_for(s.web_running.max(s.loop_running))
        };
        let ms = Duration::from_millis;
        Evidence {
            uptime: s.uptime,
            held: s.held,
            data_frozen: ms(data_frozen),
            root_frozen: ms(root_frozen),
            data_failing: ms(data_failing),
            footage_failing: ms(footage_failing),
            footage_fine: s.footage.started == 0 && s.footage.failing_since == 0,
            storage_lost: ms(storage_lost),
            web_silent: ms(silent(s.web_ok)),
            loop_silent: ms(silent(s.loop_beat)),
            both_hung: ms(both_running.min(silent(s.web_ok)).min(silent(s.loop_beat))),
        }
    }
}

// ── What the other threads report ───────────────────────────────────────────

struct Clock(Instant);

impl Clock {
    fn now(&self) -> Ms {
        self.0.elapsed().as_millis() as u64 + 1
    }
}

/// What one finished probe found.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    /// The transfer reached the drive.
    Worked,
    /// Nothing wrong with the drive, but nothing proven: not mounted, full,
    /// read-only on purpose.
    Nothing,
    /// A dead drive's error.
    Dead,
}

#[derive(Default)]
struct ProbeSlot {
    started: AtomicU64,
    failing_since: AtomicU64,
    worked: AtomicBool,
}

impl ProbeSlot {
    /// Run `probe`, which may never return.
    fn run(&self, clock: &Clock, probe: impl FnOnce() -> Answer) {
        self.started.store(clock.now(), SeqCst);
        let answer = probe();
        if answer == Answer::Dead {
            let _ = self.failing_since.compare_exchange(0, clock.now(), SeqCst, SeqCst);
        } else {
            self.failing_since.store(0, SeqCst);
        }
        if answer == Answer::Worked {
            self.worked.store(true, SeqCst);
        }
        self.started.store(0, SeqCst);
    }

    fn read(&self) -> Probe {
        Probe {
            started: self.started.load(SeqCst),
            failing_since: self.failing_since.load(SeqCst),
            worked: self.worked.load(SeqCst),
        }
    }
}

struct Shared {
    clock: Clock,
    uptime_at_start: Duration,
    data: ProbeSlot,
    footage: ProbeSlot,
    root: ProbeSlot,
    data_dev: AtomicU64,
    footage_dev: AtomicU64,
    root_dev: AtomicU64,
    web_ok: AtomicU64,
    loop_beat: AtomicU64,
    web_running: AtomicU64,
    loop_running: AtomicU64,
    web_by_hand: AtomicBool,
    loop_by_hand: AtomicBool,
    /// When the services were last looked at; their state is unknown if old.
    observed: AtomicU64,
    /// The holds known about end at this moment.
    held_until: AtomicU64,
    /// Restarts in either record, each once.
    restarts: Mutex<Vec<i64>>,
}

impl Shared {
    fn new(uptime_at_start: Duration) -> Self {
        Shared {
            clock: Clock(Instant::now()),
            uptime_at_start,
            data: ProbeSlot::default(),
            footage: ProbeSlot::default(),
            root: ProbeSlot::default(),
            data_dev: AtomicU64::new(0),
            footage_dev: AtomicU64::new(0),
            root_dev: AtomicU64::new(0),
            web_ok: AtomicU64::new(0),
            loop_beat: AtomicU64::new(0),
            web_running: AtomicU64::new(0),
            loop_running: AtomicU64::new(0),
            web_by_hand: AtomicBool::new(false),
            loop_by_hand: AtomicBool::new(false),
            observed: AtomicU64::new(0),
            held_until: AtomicU64::new(0),
            restarts: Mutex::new(Vec::new()),
        }
    }

    fn uptime(&self) -> Duration {
        self.uptime_at_start + self.clock.0.elapsed()
    }
}

/// Is this what a dead or shut-down drive answers with? Anything else (not
/// mounted, full) means the drive is alive. EROFS is what ext4 answers once
/// it has gone read-only after errors; see [`answer`] for the other reason.
fn dead_drive_error(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EIO | libc::ENXIO | libc::ENODEV | libc::EROFS | libc::EBADMSG | libc::EUCLEAN | libc::ESHUTDOWN)
    )
}

/// Is `dir` its own mount? If not, writing there would go to the system card.
fn is_mounted(dir: &Path) -> std::io::Result<bool> {
    Ok(std::fs::metadata(dir)?.dev() != std::fs::metadata("/")?.dev())
}

/// Was the last mount at `target` asked to be read-only (`mount -o ro`, also
/// as a remount)? When ext4 goes read-only by itself after errors, only the
/// file system's own options say so, not the mount's.
fn read_only_on_purpose(mountinfo: &str, target: &Path) -> bool {
    mountinfo
        .lines()
        .filter_map(|l| {
            let mut fields = l.split(' ').skip(4);
            (Path::new(fields.next()?) == target).then_some(fields.next()?)
        })
        .next_back()
        .is_some_and(|options| options.split(',').any(|o| o == "ro"))
}

/// What a write to `dir` that ended with `result` says about the drive.
fn answer(result: std::io::Result<Answer>, mountinfo: &str, dir: &Path) -> Answer {
    match result {
        Ok(answer) => answer,
        Err(e) if e.raw_os_error() == Some(libc::EROFS) && read_only_on_purpose(mountinfo, dir) => Answer::Nothing,
        Err(e) if dead_drive_error(&e) => Answer::Dead,
        Err(_) => Answer::Nothing,
    }
}

/// The answer if `dir` isn't mounted. systemd unmounts a drive that fell off
/// the bus; someone who only unmounted it left the drive itself there.
/// `last_dev` is the partition last seen working there (0: none yet).
fn unmounted(sys: &Path, dir: &Path, last_dev: u64) -> std::io::Result<Option<Answer>> {
    if is_mounted(dir)? {
        return Ok(None);
    }
    let node = format!("dev/block/{}:{}", libc::major(last_dev as libc::dev_t), libc::minor(last_dev as libc::dev_t));
    let gone = last_dev != 0 && !sys.join(node).try_exists().unwrap_or(true);
    Ok(Some(if gone { Answer::Dead } else { Answer::Nothing }))
}

/// One small write to `dir` that must reach the drive. Only its own file is
/// flushed, so an archive share that stopped answering can't hold it up.
/// `last_dev` is the partition the last good write went to (0: none yet).
fn write_probe(sys: &Path, dir: &Path, last_dev: &mut u64) -> Answer {
    let mut write = || -> std::io::Result<Answer> {
        if let Some(answer) = unmounted(sys, dir, *last_dev)? {
            return Ok(answer);
        }
        // Rewritten in place: it never grows.
        let file = File::options().write(true).create(true).truncate(false).open(dir.join(PROBE_FILE))?;
        file.write_all_at(format!("{:<20}\n", unix_now()).as_bytes(), 0)?;
        file.sync_data()?;
        *last_dev = file.metadata()?.dev();
        Ok(Answer::Worked)
    };
    let result = write();
    let mounts = if result.is_err() { std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default() } else { String::new() };
    answer(result, &mounts, dir)
}

/// One small read of `path`, at another place each `round`, that bypasses the
/// page cache. Safe on an image the car is writing to: it changes nothing.
fn read_block(path: &Path, round: u64) -> std::io::Result<Answer> {
    const BLOCK: u64 = 4096;
    let file = File::options().read(true).custom_flags(libc::O_DIRECT).open(path)?;
    let blocks = file.metadata()?.len() / BLOCK;
    if blocks == 0 {
        return Ok(Answer::Nothing);
    }
    // Holes in a sparse image are answered without the drive: on to the next
    // data, or else the first.
    let data_from = |at: u64| {
        // SAFETY: the descriptor is open, and no pointers are passed.
        match unsafe { libc::lseek64(file.as_raw_fd(), at as libc::off64_t, libc::SEEK_DATA) } {
            -1 => Err(std::io::Error::last_os_error()),
            at => Ok(at as u64),
        }
    };
    let no_data = |e: &std::io::Error| e.raw_os_error() == Some(libc::ENXIO);
    // A large prime step, to get around the whole image.
    let start = round.wrapping_mul(1_000_003) % blocks * BLOCK;
    let at = match data_from(start).or_else(|e| if no_data(&e) { data_from(0) } else { Err(e) }) {
        Ok(at) => at / BLOCK * BLOCK,
        // Nothing but holes.
        Err(e) if no_data(&e) => return Ok(Answer::Nothing),
        Err(e) => return Err(e),
    };
    // Direct reads need an aligned buffer.
    let mut buffer = vec![0u8; 2 * BLOCK as usize];
    let aligned = buffer.as_ptr().align_offset(BLOCK as usize);
    let Some(block) = buffer.get_mut(aligned..aligned.saturating_add(BLOCK as usize)) else {
        return Ok(Answer::Nothing);
    };
    let read = file.read_at(block, at)?;
    Ok(if read == 0 { Answer::Nothing } else { Answer::Worked })
}

fn read_answer(result: std::io::Result<Answer>) -> Answer {
    match result {
        Ok(answer) => answer,
        Err(e) if dead_drive_error(&e) => Answer::Dead,
        Err(_) => Answer::Nothing,
    }
}

/// One small read of this program, so from the system card.
fn read_probe(round: u64) -> Answer {
    read_answer(read_block(Path::new("/proc/self/exe"), round))
}

/// One small read of the first drive image in `dir` (/backingfiles) that has
/// any data. `last_dev` as for [`write_probe`].
fn footage_probe(sys: &Path, dir: &Path, round: u64, last_dev: &mut u64) -> Answer {
    let mut read = || -> std::io::Result<Answer> {
        if let Some(answer) = unmounted(sys, dir, *last_dev)? {
            return Ok(answer);
        }
        for image in IMAGES {
            let answer = match read_block(&dir.join(format!("{image}_disk.bin")), round) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                answer => answer?,
            };
            if answer == Answer::Worked {
                *last_dev = std::fs::metadata(dir)?.dev();
                return Ok(answer);
            }
        }
        Ok(Answer::Nothing)
    };
    read_answer(read())
}

/// Any HTTP answer from the web server counts, also an error page.
fn web_answers(port: u16) -> bool {
    let deadline = Instant::now() + WEB_TIMEOUT;
    let ask = || -> std::io::Result<bool> {
        let mut stream = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), WEB_TIMEOUT)?;
        stream.set_write_timeout(Some(WEB_TIMEOUT))?;
        stream.write_all(b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        let mut answer = [0u8; 2048];
        let mut len = 0;
        while len < answer.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            stream.set_read_timeout(Some(left))?;
            let n = stream.read(&mut answer[len..])?;
            len += n;
            if answer[..len].windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(answer.starts_with(b"HTTP/1."));
            }
            if n == 0 {
                break;
            }
        }
        Ok(false)
    };
    ask().unwrap_or(false)
}

/// The block device (major, minor) mounted at `target`; the last mount wins.
fn mounted_device(mountinfo: &str, target: &str) -> Option<(u32, u32)> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let mut fields = l.split(' ').skip(2);
            let dev = fields.next()?;
            if fields.nth(1)? == target { parse_dev(dev) } else { None }
        })
        .next_back()
}

fn parse_dev(text: &str) -> Option<(u32, u32)> {
    let (major, minor) = text.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// The whole drive a partition is on: a drive where any partition still makes
/// progress isn't frozen.
fn whole_disk(sys: &Path, dev: (u32, u32)) -> (u32, u32) {
    let parent = || {
        let node = std::fs::canonicalize(sys.join(format!("dev/block/{}:{}", dev.0, dev.1))).ok()?;
        if !node.join("partition").exists() {
            return None;
        }
        parse_dev(&std::fs::read_to_string(node.parent()?.join("dev")).ok()?)
    };
    parent().unwrap_or(dev)
}

fn dev_key(dev: (u32, u32)) -> u64 {
    (u64::from(dev.0) << 32) | u64::from(dev.1)
}

/// One drive's line in /proc/diskstats. Discards and flushes count as
/// finished work where the kernel lists them.
fn disk_reading(stats: &[u8], dev: u64) -> Option<DiskReading> {
    if dev == 0 {
        return None;
    }
    stats.split(|b| *b == b'\n').find_map(|line| {
        let mut fields = [0u64; 20];
        let mut count = 0;
        for (i, word) in line.split(|b| *b == b' ').filter(|w| !w.is_empty()).take(20).enumerate() {
            // The third column is the name.
            if i != 2 {
                fields[i] = std::str::from_utf8(word).ok()?.parse().ok()?;
            }
            count = i + 1;
        }
        (count >= 12 && ((fields[0] << 32) | fields[1]) == dev).then(|| DiskReading {
            dev,
            in_flight: fields[11],
            completed: fields[3].wrapping_add(fields[7]).wrapping_add(fields[14]).wrapping_add(fields[18]),
        })
    })
}

/// Does the service have a process? `systemctl stop` removes its group.
fn service_running(cgroup: &Path, unit: &str) -> bool {
    ["", "unified"].iter().any(|root| {
        std::fs::read_to_string(cgroup.join(root).join("system.slice").join(unit).join("cgroup.events"))
            .is_ok_and(|t| t.lines().any(|l| l == "populated 1"))
    })
}

/// Did someone stop this service, from `systemctl show`? Both are restarted
/// for ever when they end by themselves, so one that crashes is "activating",
/// or "failed" if systemd gave up. A stop by hand ends as "inactive", or with
/// a timeout when a child had to be killed. `None`: no answer.
fn stopped_by_hand(shown: &str) -> Option<bool> {
    let value = |key: &str| shown.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    let state = value("ActiveState")?;
    Some(state == "inactive" || (state == "failed" && value("Result") == Some("timeout")))
}

/// Ask systemd about a service without a process. Starts a program, which can
/// hang on a dead card, so it has its own thread; without an answer the last
/// one stays.
fn ask_about_stopped(shared: &Shared) {
    for (unit, running, by_hand) in [
        ("sentryusb.service", &shared.web_running, &shared.web_by_hand),
        ("sentryusb-archive.service", &shared.loop_running, &shared.loop_by_hand),
    ] {
        if shared.observed.load(SeqCst) == 0 {
            return;
        }
        if running.load(SeqCst) != 0 {
            by_hand.store(false, SeqCst);
            continue;
        }
        let shown = std::process::Command::new("systemctl").args(["show", "-p", "ActiveState", "-p", "Result", unit]).output();
        if let Some(answer) = shown.ok().and_then(|o| stopped_by_hand(&String::from_utf8_lossy(&o.stdout))) {
            by_hand.store(answer, SeqCst);
        }
    }
}

/// Look at the holds, the archive loop's heartbeat, the services and which
/// drives are mounted. `last_beat` is the heartbeat file's time last seen.
fn observe(shared: &Shared, last_beat: &mut Option<(i64, i64)>) {
    let held = health_hold::remaining(Path::new(health_hold::DIR), shared.uptime().as_secs());
    let now = shared.clock.now();
    shared.held_until.store(held.map_or(0, |d| now + d.as_millis() as u64), SeqCst);

    // Only that the time changed matters, not what it says: the clock jumps.
    let beat = std::fs::metadata(HEARTBEAT).ok().map(|m| (m.mtime(), m.mtime_nsec()));
    if beat.is_some() && beat != *last_beat {
        *last_beat = beat;
        shared.loop_beat.store(now, SeqCst);
    }

    let cgroup = Path::new("/sys/fs/cgroup");
    for (unit, since) in [("sentryusb.service", &shared.web_running), ("sentryusb-archive.service", &shared.loop_running)] {
        if service_running(cgroup, unit) {
            let _ = since.compare_exchange(0, now, SeqCst, SeqCst);
        } else {
            since.store(0, SeqCst);
        }
    }
    shared.observed.store(now, SeqCst);

    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") {
        for (target, slot) in [(MUTABLE, &shared.data_dev), (BACKINGFILES, &shared.footage_dev), ("/", &shared.root_dev)] {
            let dev = mounted_device(&mounts, target).map(|d| dev_key(whole_disk(Path::new("/sys"), d)));
            slot.store(dev.unwrap_or(0), SeqCst);
        }
    }
}

// ── The records of restarts ──────────────────────────────────────────────────

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// `2026-12-14 19:20:00` in UTC. Worked out here: the C library would read
/// the time zone from the card.
fn utc(unix: i64) -> String {
    let (days, secs) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days; its years start in March.
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// The times of the restarts in the record; a "no restart" doesn't count.
fn parse_restarts(log: &str) -> Vec<i64> {
    log.lines()
        .filter_map(|l| {
            let mut words = l.split_once(" unix=")?.1.split(' ');
            let unix = words.next()?.parse().ok()?;
            (words.next()? == "restart:").then_some(unix)
        })
        .collect()
}

/// Read the record, shortening it when it has grown past the cap.
fn load_log(path: &Path) -> std::io::Result<Vec<i64>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    if bytes.len() > LOG_CAP {
        let tail = &bytes[bytes.len() - LOG_CAP / 2..];
        let start = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        let staged = path.with_extension("log.new");
        // Not possible on the read-only system card; the next write does it.
        let _ = std::fs::write(&staged, &tail[start..])
            .and_then(|()| File::open(&staged)?.sync_all())
            .and_then(|()| std::fs::rename(&staged, path));
    }
    Ok(parse_restarts(&String::from_utf8_lossy(&bytes)))
}

fn append_log(path: &Path, line: &str) -> std::io::Result<()> {
    let mut file = File::options().append(true).create(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.sync_all()
}

/// Add a line to the record on the system card, which is read-only otherwise.
fn append_system_log(path: &Path, line: &str) -> std::io::Result<()> {
    let _writable = sentryusb_config::rootfs::WritableRoot::acquire();
    load_log(path)?;
    append_log(path, line)
}

/// The deciding thread's side of one record, kept by its own thread.
struct Record {
    lines: SyncSender<String>,
    /// For each line, whether it was written.
    done: Receiver<bool>,
    /// The thread still has a line to write.
    busy: Arc<AtomicBool>,
}

impl Record {
    /// Loads the record at `path` once it is there (`ready`), then adds the
    /// lines it is handed with `append`. Either may hang.
    fn start(
        shared: Arc<Shared>,
        path: PathBuf,
        ready: impl Fn() -> bool + Send + 'static,
        append: impl Fn(&Path, &str) -> std::io::Result<()> + Send + 'static,
    ) -> std::io::Result<Record> {
        let (lines, to_write) = sync_channel::<String>(1);
        let (written, done) = sync_channel(1);
        let busy = Arc::new(AtomicBool::new(false));
        let still = busy.clone();
        spawn("guard-log", move || {
            let mut loaded = false;
            loop {
                if !loaded && ready() {
                    if let Ok(restarts) = load_log(&path) {
                        loaded = true;
                        if let Ok(mut known) = shared.restarts.lock() {
                            known.extend(restarts);
                            // One that reached both records is one restart.
                            known.sort_unstable();
                            known.dedup();
                        }
                    }
                }
                match to_write.recv_timeout(Duration::from_secs(30)) {
                    Ok(line) => {
                        let ok = line.is_empty() || (ready() && append(&path, &line).is_ok());
                        still.store(false, SeqCst);
                        let _ = written.try_send(ok);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        })?;
        Ok(Record { lines, done, busy })
    }

    /// True if `text` is safely on the drive within `wait`. An empty text is
    /// answered but not written.
    fn write(&self, text: &str, wait: Duration) -> bool {
        while self.done.try_recv().is_ok() {}
        !self.busy.swap(true, SeqCst)
            && self.lines.try_send(text.to_string()).is_ok()
            && self.done.recv_timeout(wait).unwrap_or(false)
    }
}

// ── The deciding thread ─────────────────────────────────────────────────────

/// Where a restart goes. Opened at the start; the rehearsal uses /dev/null.
struct Outlets {
    kmsg: Option<File>,
    sysrq: Option<File>,
    log_wait: Duration,
    sync_wait: Duration,
    /// If the kernel ignored the request: ask it another way.
    last_resort: fn(),
}

struct Guard {
    shared: Arc<Shared>,
    settings: Settings,
    tracker: Tracker,
    diskstats: Option<File>,
    outlets: Outlets,
    record: Record,
    system_record: Record,
    /// The present trouble has been written down, without a restart.
    reported: bool,
    /// Errors on /mutable alone have been written down. Once is enough: the
    /// record on the system card makes that card writable for a moment.
    noted_mutable: bool,
    stats: Vec<u8>,
    line: String,
}

impl Guard {
    fn sample(&mut self) -> Sample {
        self.stats.clear();
        if let Some(file) = &self.diskstats {
            let mut part = [0u8; 4096];
            while let Ok(n) = file.read_at(&mut part, self.stats.len() as u64) {
                if n == 0 {
                    break;
                }
                self.stats.extend_from_slice(&part[..n]);
            }
        }
        let sh = &self.shared;
        let now = sh.clock.now();
        let (observed, held_until) = (sh.observed.load(SeqCst), sh.held_until.load(SeqCst));
        // Not looked at for a minute: nothing can be said about the services.
        let current = observed != 0 && now.saturating_sub(observed) < 60_000;
        let running = |since: &AtomicU64| if current { since.load(SeqCst) } else { 0 };
        Sample {
            now,
            uptime: sh.uptime(),
            held: held_until > now,
            data: sh.data.read(),
            footage: sh.footage.read(),
            root: sh.root.read(),
            data_disk: disk_reading(&self.stats, sh.data_dev.load(SeqCst)),
            footage_disk: disk_reading(&self.stats, sh.footage_dev.load(SeqCst)),
            root_disk: disk_reading(&self.stats, sh.root_dev.load(SeqCst)),
            web_ok: sh.web_ok.load(SeqCst),
            loop_beat: sh.loop_beat.load(SeqCst),
            web_running: running(&sh.web_running),
            loop_running: running(&sh.loop_running),
            stopped_by_hand: sh.web_by_hand.load(SeqCst) || sh.loop_by_hand.load(SeqCst),
        }
    }

    /// One look. Returns the cause if it asked the kernel for a restart.
    fn tick(&mut self) -> Option<Cause> {
        let sample = self.sample();
        let evidence = self.tracker.update(&sample, self.settings.max_gap);
        let Some(cause) = decide(&self.settings, &evidence) else {
            self.reported = false;
            if !self.noted_mutable && only_mutable_fails(&self.settings, &evidence) {
                self.noted_mutable = true;
                self.write_down(unix_now(), "/mutable only gives errors", Some("/backingfiles with the recordings gives none"), &evidence);
            }
            return None;
        };
        let unix = unix_now();
        // The log thread only holds this lock for a moment, but never wait.
        let recent = self.shared.restarts.try_lock().map_or(0, |r| recent_restarts(&r, unix));
        if recent >= self.settings.max_per_hour {
            if !self.reported {
                self.reported = true;
                self.write_down(unix, cause.text(), Some("STUCK_RECOVERY_MAX_PER_HOUR reached"), &evidence);
            }
            return None;
        }
        self.write_down(unix, cause.text(), None, &evidence);
        // Counts as well if the kernel refuses.
        if let Ok(mut known) = self.shared.restarts.try_lock() {
            known.push(unix);
        }
        restart(&mut self.outlets);
        // Only reached if the kernel refused: start over, don't hammer it.
        self.tracker = Tracker::default();
        Some(cause)
    }

    /// Put the reason in the kernel log (memory), then in the record on
    /// /mutable, which may hang and gets a few seconds. If that fails, in the
    /// one on the system card, unless that card is frozen too: then nothing
    /// can keep count, and only the wait after each boot limits the restarts.
    fn write_down(&mut self, unix: i64, trouble: &str, staying_up: Option<&str>, e: &Evidence) {
        self.compose(unix, trouble, staying_up, e);
        if let Some(kmsg) = &mut self.outlets.kmsg {
            let _ = kmsg.write_all(self.line.as_bytes());
        }
        let text = self.line.split_once(": ").map_or("", |(_, text)| text).to_string();
        let wait = self.outlets.log_wait;
        let frozen = |d: Duration| d >= self.settings.window;
        let system_frozen = frozen(e.root_frozen) || (frozen(e.data_frozen) && self.tracker.data.dev == self.tracker.root.dev);
        if !self.record.write(&text, wait) && !system_frozen {
            // Longer: the card has to be made writable and read-only again.
            self.system_record.write(&text, wait * 3);
        }
    }

    /// The line about `trouble`; `staying_up` is why there is no restart.
    fn compose(&mut self, unix: i64, trouble: &str, staying_up: Option<&str>, e: &Evidence) {
        self.line.clear();
        let _ = writeln!(
            self.line,
            "<2>sentryusb-stuck-guard: {} UTC unix={unix} {}: {trouble}{}{} (recordings drive frozen {} s, system card frozen {} s, /mutable failing {} s, /backingfiles failing {} s, storage lost {} s, web page silent {} s, archive loop silent {} s)",
            utc(unix),
            if staying_up.is_none() { "restart" } else { "no restart" },
            if staying_up.is_none() { "" } else { "; staying up, " },
            staying_up.unwrap_or_default(),
            e.data_frozen.as_secs(), e.root_frozen.as_secs(), e.data_failing.as_secs(), e.footage_failing.as_secs(), e.storage_lost.as_secs(),
            e.web_silent.as_secs(), e.loop_silent.as_secs(),
        );
    }

    /// Run everything a real restart runs, with /dev/null for the kernel, so
    /// its code is in (locked) memory before the card can fail.
    fn rehearse(&mut self) {
        let null = || File::options().write(true).open("/dev/null").ok();
        let rehearsal = Outlets {
            kmsg: null(),
            sysrq: null(),
            log_wait: Duration::from_secs(1),
            sync_wait: Duration::from_millis(1),
            last_resort: || {},
        };
        let real = std::mem::replace(&mut self.outlets, rehearsal);
        let sample = self.sample();
        let mut evidence = Tracker::default().update(&sample, self.settings.max_gap);
        for cause in Cause::ALL {
            evidence.data_frozen = self.settings.window;
            std::hint::black_box((decide(&self.settings, &evidence), only_mutable_fails(&self.settings, &evidence), recent_restarts(&[0], 0)));
            self.compose(unix_now(), cause.text(), None, &evidence);
            if let Some(kmsg) = &mut self.outlets.kmsg {
                let _ = kmsg.write_all(self.line.as_bytes());
            }
        }
        // An empty line: answered, but nothing is written.
        self.record.write("", self.outlets.log_wait);
        self.system_record.write("", self.outlets.log_wait);
        restart(&mut self.outlets);
        self.outlets = real;
    }
}

/// Restart now, through the kernel's own emergency path. `reboot` would first
/// stop services and unmount drives, which is what hangs on a dead card. The
/// emergency sync runs in the background: a healthy drive gets its data.
fn restart(out: &mut Outlets) {
    if let Some(sysrq) = &mut out.sysrq {
        let _ = sysrq.write_all(b"s");
        std::thread::sleep(out.sync_wait);
        let _ = sysrq.write_all(b"b");
        std::thread::sleep(out.sync_wait);
    }
    (out.last_resort)();
}

fn kernel_reboot() {
    // SAFETY: takes no pointers. Restarts at once, without unmounting.
    unsafe { libc::reboot(libc::RB_AUTOBOOT) };
}

/// Keep the pages the guard uses in memory, also those it touches later; only
/// pages really used are locked, so this stays small.
fn lock_memory() -> std::io::Result<()> {
    // SAFETY: takes no pointers.
    match unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new().name(name.into()).stack_size(256 * 1024).spawn(body).map(|_| ())
}

/// The subcommand. Returns only if it is switched off or can't start.
pub fn run() -> i32 {
    let config = sentryusb_config::parse_file(sentryusb_config::find_config_path()).map(|(active, _)| active).unwrap_or_default();
    let settings = Settings::from_config(&config);
    if !settings.enabled {
        println!("stuck-guard: switched off (STUCK_RECOVERY_ENABLED)");
        return 0;
    }
    let port = config.get("SENTRYUSB_PORT").cloned().or_else(|| std::env::var("SENTRYUSB_PORT").ok())
        .and_then(|p| p.trim().parse().ok()).unwrap_or(80);
    match start(settings, port) {
        Ok(mut guard) => {
            println!("stuck-guard: watching; restarts after {} min stuck, at most {} times an hour", settings.window.as_secs() / 60, settings.max_per_hour);
            // From here on nothing on this thread may print (the journal can
            // hang with the card), open a file or start a program.
            loop {
                std::thread::sleep(POLL);
                guard.tick();
            }
        }
        Err(e) => {
            eprintln!("stuck-guard: could not start: {e}");
            1
        }
    }
}

fn start(settings: Settings, port: u16) -> std::io::Result<Guard> {
    if let Err(e) = lock_memory() {
        eprintln!("stuck-guard: memory not locked ({e}); it may not survive a dead card");
    }
    let shared = Arc::new(Shared::new(Duration::from_secs(health_hold::uptime_secs().unwrap_or(0))));

    let mounted = || is_mounted(Path::new(MUTABLE)).unwrap_or(false);
    let record = Record::start(shared.clone(), LOG_FILE.into(), mounted, append_log)?;
    let system_record = Record::start(shared.clone(), SYSTEM_LOG_FILE.into(), || true, append_system_log)?;
    let sh = shared.clone();
    spawn("guard-observe", move || {
        let mut last_beat = None;
        loop {
            observe(&sh, &mut last_beat);
            std::thread::sleep(POLL);
        }
    })?;
    let sh = shared.clone();
    spawn("guard-ask", move || loop {
        ask_about_stopped(&sh);
        std::thread::sleep(POLL);
    })?;
    let sh = shared.clone();
    let mut last_dev = 0;
    spawn("guard-write", move || loop {
        // Not during a hold: setup and repairs may want to unmount the drive.
        if sh.held_until.load(SeqCst) <= sh.clock.now() {
            sh.data.run(&sh.clock, || write_probe(Path::new("/sys"), Path::new(MUTABLE), &mut last_dev));
        }
        std::thread::sleep(STORAGE_PROBE_EVERY);
    })?;
    let sh = shared.clone();
    let (mut round, mut last_dev) = (0, 0);
    spawn("guard-footage", move || loop {
        // Not during a hold, as above.
        if sh.held_until.load(SeqCst) <= sh.clock.now() {
            sh.footage.run(&sh.clock, || footage_probe(Path::new("/sys"), Path::new(BACKINGFILES), round, &mut last_dev));
            round += 1;
        }
        std::thread::sleep(STORAGE_PROBE_EVERY);
    })?;
    let sh = shared.clone();
    spawn("guard-read", move || {
        let mut round = 0;
        loop {
            sh.root.run(&sh.clock, || read_probe(round));
            round += 1;
            std::thread::sleep(STORAGE_PROBE_EVERY);
        }
    })?;
    let sh = shared.clone();
    spawn("guard-web", move || loop {
        if web_answers(port) {
            sh.web_ok.store(sh.clock.now(), SeqCst);
        }
        std::thread::sleep(WEB_PROBE_EVERY);
    })?;

    let open = |path: &str, write: bool| {
        let file = File::options().read(!write).write(write).open(path);
        if let Err(e) = &file {
            eprintln!("stuck-guard: {path}: {e}");
        }
        file.ok()
    };
    let mut guard = Guard {
        shared,
        settings,
        tracker: Tracker::default(),
        diskstats: open("/proc/diskstats", false),
        outlets: Outlets {
            kmsg: open("/dev/kmsg", true),
            // Root may always write here, whatever kernel.sysrq says.
            sysrq: open("/proc/sysrq-trigger", true),
            log_wait: Duration::from_secs(5),
            sync_wait: Duration::from_secs(5),
            last_resort: kernel_reboot,
        },
        record,
        system_record,
        reported: false,
        noted_mutable: false,
        stats: Vec::with_capacity(32 * 1024),
        line: String::with_capacity(1024),
    };
    guard.rehearse();
    Ok(guard)
}

#[cfg(test)]
mod tests;
