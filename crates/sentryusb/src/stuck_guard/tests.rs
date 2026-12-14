use super::*;

const MIN: u64 = 60_000;
const DATA: u64 = (179 << 32) | 1;
const ROOT: u64 = (8 << 32) | 1;

fn settings() -> Settings {
    Settings::from_config(&SetupConfig::new())
}

/// A made-up Pi on a fake clock, looked at every 10 seconds by the real
/// tracker and decision.
struct Pi {
    tracker: Tracker,
    s: Sample,
    /// Does the drive finish transfers, does the write probe return, ...
    data_moves: bool,
    data_probe_returns: bool,
    root_frozen: bool,
    web: bool,
    archive: bool,
}

impl Pi {
    /// Up for an hour and healthy.
    fn healthy() -> Self {
        let mut pi = Pi {
            tracker: Tracker::default(),
            s: Sample {
                now: 1,
                uptime: Duration::from_secs(3600),
                data_disk: Some(DiskReading { dev: DATA, in_flight: 1, completed: 1000 }),
                root_disk: Some(DiskReading { dev: ROOT, in_flight: 0, completed: 1000 }),
                web_running: 1,
                loop_running: 1,
                ..Sample::default()
            },
            data_moves: true,
            data_probe_returns: true,
            root_frozen: false,
            web: true,
            archive: true,
        };
        assert_eq!(pi.run(10 * MIN), None);
        pi
    }

    fn run(&mut self, ms: u64) -> Option<Cause> {
        self.run_with(ms, &settings())
    }

    /// Let time pass; the first restart asked for, if any.
    fn run_with(&mut self, ms: u64, settings: &Settings) -> Option<Cause> {
        for _ in 0..ms / 10_000 {
            self.s.now += 10_000;
            self.s.uptime += POLL;
            let now = self.s.now;
            if let Some(d) = &mut self.s.data_disk {
                d.completed += u64::from(self.data_moves);
            }
            if let Some(d) = &mut self.s.root_disk {
                d.completed += u64::from(!self.root_frozen);
                d.in_flight = u64::from(self.root_frozen);
            }
            for (probe, returns) in [(&mut self.s.data, self.data_probe_returns), (&mut self.s.root, !self.root_frozen)] {
                if returns {
                    probe.started = 0;
                } else if probe.started == 0 {
                    probe.started = now;
                }
            }
            if self.web {
                self.s.web_ok = now;
            }
            if self.archive {
                self.s.loop_beat = now;
            }
            let evidence = self.tracker.update(&self.s, settings.max_gap);
            if let Some(cause) = decide(settings, &evidence) {
                return Some(cause);
            }
        }
        None
    }

    fn freeze_data(&mut self) {
        self.data_moves = false;
        self.data_probe_returns = false;
    }
}

#[test]
fn a_frozen_drive_restarts_the_pi_after_the_window_even_if_the_services_answer_from_memory() {
    let mut pi = Pi::healthy();
    pi.freeze_data();
    assert_eq!(pi.run(5 * MIN - 10_000), None, "not before 5 minutes");
    assert_eq!(pi.run(MIN), Some(Cause::DataFrozen));

    // Nothing restarts it if the drive comes back just in time.
    let mut pi = Pi::healthy();
    pi.freeze_data();
    assert_eq!(pi.run(5 * MIN - 10_000), None);
    pi.data_moves = true;
    pi.data_probe_returns = true;
    assert_eq!(pi.run(60 * MIN), None);
}

#[test]
fn each_storage_sign_alone_never_restarts_the_pi() {
    // A write waiting while the drive finishes other work: slow, not dead
    // (long archives, snapshot copies, file checks).
    let mut pi = Pi::healthy();
    pi.data_probe_returns = false;
    assert_eq!(pi.run(600 * MIN), None);

    // Work queued and nothing finished according to the counters, but writes
    // return: the counters are wrong.
    let mut pi = Pi::healthy();
    pi.data_moves = false;
    assert_eq!(pi.run(600 * MIN), None);

    // A write waiting with nothing queued on the drive (a frozen file
    // system), while the services answer.
    let mut pi = Pi::healthy();
    pi.freeze_data();
    pi.s.data_disk = Some(DiskReading { dev: DATA, in_flight: 0, completed: 5000 });
    assert_eq!(pi.run(600 * MIN), None);
}

#[test]
fn a_silent_service_alone_never_restarts_the_pi() {
    let mut pi = Pi::healthy();
    pi.web = false;
    assert_eq!(pi.run(600 * MIN), None);

    let mut pi = Pi::healthy();
    pi.archive = false;
    assert_eq!(pi.run(600 * MIN), None);
}

#[test]
fn slow_work_with_both_services_silent_is_given_three_windows() {
    let mut pi = Pi::healthy();
    pi.web = false;
    pi.archive = false;
    pi.data_probe_returns = false;
    assert_eq!(pi.run(15 * MIN - 10_000), None);
    assert_eq!(pi.run(MIN), Some(Cause::ServicesHung));

    // One heartbeat in between starts the wait again.
    let mut pi = Pi::healthy();
    pi.web = false;
    pi.archive = false;
    assert_eq!(pi.run(14 * MIN), None);
    pi.archive = true;
    assert_eq!(pi.run(MIN), None);
    pi.archive = false;
    assert_eq!(pi.run(14 * MIN), None);
}

#[test]
fn stopped_services_and_old_scripts_are_not_hung() {
    // The owner stopped both by hand.
    let mut pi = Pi::healthy();
    pi.web = false;
    pi.archive = false;
    pi.s.web_running = 0;
    pi.s.loop_running = 0;
    assert_eq!(pi.run(600 * MIN), None);

    // An archive loop that never sent a heartbeat (scripts not updated).
    let mut pi = Pi::healthy();
    pi.web = false;
    pi.archive = false;
    pi.s.loop_beat = 0;
    assert_eq!(pi.run(600 * MIN), None);

    // A service that started again has the full time.
    let mut pi = Pi::healthy();
    pi.web = false;
    pi.archive = false;
    assert_eq!(pi.run(10 * MIN), None);
    pi.s.web_running = pi.s.now;
    assert_eq!(pi.run(15 * MIN - 10_000), None);
    assert_eq!(pi.run(MIN), Some(Cause::ServicesHung));
}

#[test]
fn a_drive_that_answers_with_errors_is_not_frozen_but_counts_with_both_services_gone() {
    let mut pi = Pi::healthy();
    pi.s.data.failing_since = pi.s.now;
    assert_eq!(pi.run(600 * MIN), None, "the web page still answers");
    pi.web = false;
    assert_eq!(pi.run(600 * MIN), None);
    pi.archive = false;
    pi.s.web_running = 0;
    pi.s.loop_running = 0;
    assert_eq!(pi.run(5 * MIN - 10_000), None);
    assert_eq!(pi.run(MIN), Some(Cause::StorageLost));
}

#[test]
fn a_probe_stuck_on_an_idle_drive_counts_with_both_services_silent() {
    let mut pi = Pi::healthy();
    pi.s.data_disk = Some(DiskReading { dev: DATA, in_flight: 0, completed: 5000 });
    pi.freeze_data();
    pi.web = false;
    pi.archive = false;
    assert_eq!(pi.run(5 * MIN - 10_000), None);
    assert_eq!(pi.run(MIN), Some(Cause::StorageLost));
}

#[test]
fn a_frozen_system_card_waits_for_a_service_to_go_silent() {
    let mut pi = Pi::healthy();
    pi.root_frozen = true;
    assert_eq!(pi.run(600 * MIN), None, "the car still has its drive");
    pi.archive = false;
    assert_eq!(pi.run(5 * MIN - 10_000), None);
    assert_eq!(pi.run(MIN), Some(Cause::RootFrozen));

    // With everything on one card, the read probe says as much as the write.
    let mut pi = Pi::healthy();
    pi.s.root_disk = None;
    let disk = DiskReading { dev: DATA, in_flight: 1, completed: 1 };
    pi.tracker.root = pi.tracker.data;
    let mut caused = None;
    pi.s.root.started = pi.s.now;
    for _ in 0..40 {
        pi.s.now += 10_000;
        pi.s.web_ok = pi.s.now;
        pi.s.loop_beat = pi.s.now;
        pi.s.data_disk = Some(disk);
        pi.s.root_disk = Some(disk);
        let e = pi.tracker.update(&pi.s, settings().max_gap);
        caused = caused.or(decide(&settings(), &e));
    }
    assert_eq!(caused, Some(Cause::DataFrozen));
}

#[test]
fn a_drive_that_disappears_is_not_frozen() {
    let mut pi = Pi::healthy();
    pi.freeze_data();
    pi.s.data_disk = None;
    assert_eq!(pi.run(600 * MIN), None);
}

#[test]
fn holds_keep_it_off_and_the_wait_starts_after_them() {
    let mut pi = Pi::healthy();
    pi.freeze_data();
    pi.web = false;
    pi.archive = false;
    pi.s.held = true;
    assert_eq!(pi.run(100 * MIN), None);
    pi.s.held = false;
    assert_eq!(pi.run(5 * MIN - 10_000), None, "only what happens after the hold counts");
    assert_eq!(pi.run(MIN), Some(Cause::DataFrozen));
}

#[test]
fn nothing_happens_in_the_first_ten_minutes_after_boot() {
    let mut pi = Pi::healthy();
    pi.s.uptime = Duration::ZERO;
    pi.freeze_data();
    assert_eq!(pi.run(9 * MIN), None);
    assert_eq!(pi.run(2 * MIN), Some(Cause::DataFrozen));
}

#[test]
fn a_guard_that_did_not_run_itself_starts_over() {
    let mut pi = Pi::healthy();
    pi.freeze_data();
    assert_eq!(pi.run(MIN), None);
    // The whole system stalled for an hour; every sign is an hour old now.
    pi.s.now += 60 * MIN;
    assert_eq!(pi.run(5 * MIN - 10_000), None);
    assert_eq!(pi.run(MIN), Some(Cause::DataFrozen));
}

#[test]
fn switched_off_it_never_restarts() {
    let off = Settings { enabled: false, ..settings() };
    let mut pi = Pi::healthy();
    pi.freeze_data();
    assert_eq!(pi.run_with(600 * MIN, &off), None);
}

#[test]
fn restarts_in_the_last_hour_count_also_from_the_future() {
    let now = 1_765_000_000;
    assert_eq!(recent_restarts(&[], now), 0);
    assert_eq!(recent_restarts(&[now - 3601, now - 3600], now), 0);
    // The clock is behind until the network is up.
    assert_eq!(recent_restarts(&[now - 3599, now, now + 900_000], now), 3);
}

#[test]
fn settings_are_read_and_kept_in_range() {
    let of = |pairs: &[(&str, &str)]| {
        Settings::from_config(&pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    };
    let default = of(&[]);
    assert!(default.enabled);
    assert_eq!((default.window, default.max_per_hour), (Duration::from_secs(300), 2));
    for off in ["false", "No", "0", "off"] {
        assert!(!of(&[("STUCK_RECOVERY_ENABLED", off)]).enabled);
    }
    assert!(of(&[("STUCK_RECOVERY_ENABLED", "true")]).enabled);
    let minutes = |v| of(&[("STUCK_RECOVERY_MINUTES", v)]).window.as_secs() / 60;
    assert_eq!([minutes("1"), minutes("3"), minutes("12"), minutes("500"), minutes("soon"), minutes("")], [3, 3, 12, 60, 5, 5]);
    assert_eq!(of(&[("STUCK_RECOVERY_MAX_PER_HOUR", "0")]).max_per_hour, 0);
    assert_eq!(of(&[("STUCK_RECOVERY_MAX_PER_HOUR", "-1")]).max_per_hour, 2);
}

#[test]
fn the_sample_config_lists_the_settings_with_their_defaults() {
    let sample = include_str!("../../../../pi-gen-sources/00-sentryusb-tweaks/files/sentryusb.conf.sample");
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), sample).unwrap();
    let (active, commented) = sentryusb_config::parse_file(&file.path().to_string_lossy()).unwrap();
    for key in ["STUCK_RECOVERY_ENABLED", "STUCK_RECOVERY_MINUTES", "STUCK_RECOVERY_MAX_PER_HOUR"] {
        assert!(commented.contains_key(key) && !active.contains_key(key), "{key}");
    }
    assert_eq!(Settings::from_config(&commented), settings());
}

#[test]
fn kernel_files_are_read_right() {
    let stats = b"   7       0 loop0 1 0 2 3 0 0 0 0 0 1 3\n 179       0 mmcblk0 100 1 2 3 50 4 5 6 2 7 8 10 0 0 0 5 9\n 179       1 mmcblk0p1 9 0 0 0 9 0 0 0 0 0 0 0 0 0 0\n   8       0 sda 7 0 0 0 8 0 0 0 1 0 0\n";
    assert_eq!(disk_reading(stats, dev_key((179, 0))), Some(DiskReading { dev: dev_key((179, 0)), in_flight: 2, completed: 165 }));
    // Kernels that list neither discards nor flushes.
    assert_eq!(disk_reading(stats, dev_key((8, 0))), Some(DiskReading { dev: dev_key((8, 0)), in_flight: 1, completed: 15 }));
    assert_eq!(disk_reading(stats, dev_key((8, 16))), None);
    assert_eq!(disk_reading(stats, 0), None);

    let mounts = "22 1 179:2 / / ro,noatime shared:1 - ext4 /dev/root ro\n30 22 179:3 / /mutable rw - ext4 /dev/mmcblk0p3 rw\n31 22 8:2 / /mutable rw - ext4 /dev/sda2 rw\n32 22 179:3 /x /mutable/x rw - ext4 /dev/mmcblk0p3 rw\n";
    assert_eq!(mounted_device(mounts, "/"), Some((179, 2)));
    assert_eq!(mounted_device(mounts, "/mutable"), Some((8, 2)), "the last mount is the visible one");
    assert_eq!(mounted_device(mounts, "/backingfiles"), None);

    let sys = tempfile::tempdir().unwrap();
    let part = sys.path().join("devices/mmcblk0/mmcblk0p3");
    std::fs::create_dir_all(&part).unwrap();
    std::fs::create_dir_all(sys.path().join("dev/block")).unwrap();
    std::fs::write(part.join("partition"), "3\n").unwrap();
    std::fs::write(sys.path().join("devices/mmcblk0/dev"), "179:0\n").unwrap();
    std::os::unix::fs::symlink(&part, sys.path().join("dev/block/179:3")).unwrap();
    assert_eq!(whole_disk(sys.path(), (179, 3)), (179, 0));
    assert_eq!(whole_disk(sys.path(), (0, 41)), (0, 41), "not a partition: as it is");

    let group = sys.path().join("system.slice/sentryusb.service");
    std::fs::create_dir_all(&group).unwrap();
    assert!(!service_running(sys.path(), "sentryusb.service"));
    std::fs::write(group.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
    assert!(service_running(sys.path(), "sentryusb.service"));
    std::fs::write(group.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
    assert!(!service_running(sys.path(), "sentryusb.service"));
}

#[test]
fn dates_in_the_record_are_right() {
    assert_eq!(utc(0), "1970-01-01 00:00:00");
    assert_eq!(utc(951_782_399), "2000-02-28 23:59:59");
    assert_eq!(utc(951_782_400), "2000-02-29 00:00:00");
    assert_eq!(utc(1_767_225_599), "2025-12-31 23:59:59");
}

#[test]
fn the_record_is_shortened_and_only_restarts_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sentryusb-recovery.log");
    assert_eq!(load_log(&path).unwrap(), Vec::<i64>::new());
    append_log(&path, "2026-01-01 00:00:00 UTC unix=100 restart: x unix=7 y\n").unwrap();
    append_log(&path, "2026-01-01 00:00:00 UTC unix=200 no restart: x\nhalf a li").unwrap();
    assert_eq!(load_log(&path).unwrap(), vec![100]);

    let line = "2026-01-01 00:00:00 UTC unix=300 restart: a fairly ordinary reason\n";
    std::fs::write(&path, line.repeat(2000)).unwrap();
    assert_eq!(load_log(&path).unwrap().len(), 2000);
    let kept = std::fs::read_to_string(&path).unwrap();
    assert!(kept.len() <= LOG_CAP && kept.len() > LOG_CAP / 4);
    assert!(kept.lines().all(|l| l == line.trim_end()), "whole lines only");
}

#[test]
fn only_errors_of_a_dead_drive_count_as_lost() {
    for code in [libc::EIO, libc::EROFS, libc::EUCLEAN, libc::ENODEV] {
        assert!(dead_drive_error(&std::io::Error::from_raw_os_error(code)));
    }
    for code in [libc::ENOENT, libc::ENOSPC, libc::EINVAL, libc::EACCES] {
        assert!(!dead_drive_error(&std::io::Error::from_raw_os_error(code)));
    }
    // /mutable not mounted: nothing is written to the system card, all is well.
    let here = Path::new("/usr");
    if !is_mounted(here).unwrap() {
        assert!(write_probe(here));
        assert!(!here.join(PROBE_FILE).exists());
    }
    assert!(write_probe(Path::new("/no/such/folder")));
    assert!(read_probe(3));
}

#[test]
fn the_write_probe_reaches_its_file_and_never_grows() {
    let dir = tempfile::tempdir_in("/dev/shm").unwrap();
    if is_mounted(dir.path()).unwrap() {
        assert!(write_probe(dir.path()) && write_probe(dir.path()));
        assert_eq!(std::fs::metadata(dir.path().join(PROBE_FILE)).unwrap().len(), 21);
    }
}

#[test]
fn any_http_answer_means_the_web_server_lives() {
    let serve = |answer: &'static [u8]| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 512];
            let n = stream.read(&mut request).unwrap();
            assert!(request[..n].starts_with(b"GET /api/health "));
            stream.write_all(answer).unwrap();
        });
        let alive = web_answers(port);
        server.join().unwrap();
        (alive, port)
    };
    assert!(serve(b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n{\"ok\":true}").0);
    assert!(serve(b"HTTP/1.1 503 Service Unavailable\r\n\r\n").0);
    let (alive, port) = serve(b"HTTP/1.1 200 OK\r\n");
    assert!(!alive, "cut off halfway");
    assert!(!web_answers(port), "nobody listens any more");
}

/// A guard on temporary files: the kernel's are `kmsg` and `sysrq` in `dir`.
fn test_guard(dir: &Path, settings: Settings) -> Guard {
    let shared = Arc::new(Shared::new(Duration::from_secs(7200)));
    let log_path = dir.join("recovery.log");
    let (log, lines) = sync_channel(1);
    let (done, logged) = sync_channel(1);
    let sh = shared.clone();
    std::thread::spawn(move || log_thread(&sh, &log_path, || true, &lines, &done));
    shared.data_dev.store(dev_key((8, 0)), SeqCst);
    // Work queued, and the numbers never change.
    std::fs::write(dir.join("diskstats"), "   8       0 sda 7 0 0 0 8 0 0 0 1 0 0\n").unwrap();
    let write = |name: &str| File::create(dir.join(name)).ok();
    Guard {
        shared,
        settings,
        tracker: Tracker::default(),
        diskstats: File::open(dir.join("diskstats")).ok(),
        outlets: Outlets {
            kmsg: write("kmsg"),
            sysrq: write("sysrq"),
            log_wait: Duration::from_secs(5),
            sync_wait: Duration::ZERO,
            last_resort: || {},
        },
        log,
        logged,
        reported: false,
        stats: Vec::new(),
        line: String::new(),
    }
}

/// A probe blocked for good on a pipe nobody writes to, like one on a dead
/// card. Returns the pipe's other end, which keeps it blocked.
fn hang_a_probe(guard: &Guard) -> std::io::PipeWriter {
    let (mut never, keep) = std::io::pipe().unwrap();
    let sh = guard.shared.clone();
    std::thread::spawn(move || sh.data.run(&sh.clock, || never.read(&mut [0u8]).is_ok()));
    while guard.shared.data.read().started == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    keep
}

#[test]
fn a_hung_probe_does_not_stop_the_guard_and_the_pi_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let short = Settings { window: Duration::from_millis(300), ..settings() };
    let mut guard = test_guard(dir.path(), short);
    guard.rehearse();
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap_or_default();
    assert_eq!((read("kmsg"), read("sysrq"), read("recovery.log")), Default::default(), "a rehearsal does nothing");

    let keep = hang_a_probe(&guard);
    let begin = Instant::now();
    let mut ticks = 0;
    let cause = loop {
        assert!(begin.elapsed() < Duration::from_secs(20), "never restarted");
        if let Some(cause) = guard.tick() {
            break cause;
        }
        ticks += 1;
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(cause, Cause::DataFrozen);
    assert!(ticks >= 2, "it kept looking while the probe hung");
    assert!(begin.elapsed() >= Duration::from_millis(300));
    assert_eq!(read("sysrq"), "sb", "sync first, then restart");
    assert!(read("kmsg").starts_with("<2>sentryusb-stuck-guard: 20"));
    let record = read("recovery.log");
    assert_eq!(record.lines().count(), 1);
    assert!(record.contains("stopped answering"));
    assert_eq!(parse_restarts(&record).len(), 1, "counted after the restart: {record}");
    drop(keep);
}

#[test]
fn at_the_limit_it_notes_the_trouble_once_and_stays_up() {
    for (limit, past) in [(2, vec![unix_now() - 60, unix_now() + 86_400]), (0, vec![])] {
        let dir = tempfile::tempdir().unwrap();
        let log: String = past.iter().map(|t| format!("{} UTC unix={t} restart: earlier\n", utc(*t))).collect();
        std::fs::write(dir.path().join("recovery.log"), &log).unwrap();
        let short = Settings { window: Duration::from_millis(50), max_per_hour: limit, ..settings() };
        let mut guard = test_guard(dir.path(), short);
        // Answers once the record has been loaded.
        guard.hand_to_log(String::new());
        let keep = hang_a_probe(&guard);
        for _ in 0..30 {
            assert_eq!(guard.tick(), None);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guard.reported);
        assert_eq!(std::fs::read_to_string(dir.path().join("sysrq")).unwrap(), "");
        let record = std::fs::read_to_string(dir.path().join("recovery.log")).unwrap();
        assert_eq!(record.lines().count(), past.len() + 1, "{record}");
        assert!(record.contains(" no restart: "));
        assert_eq!(parse_restarts(&record).len(), past.len());
        drop(keep);
    }
}

#[test]
fn a_record_that_cannot_be_written_does_not_hold_up_the_restart() {
    let dir = tempfile::tempdir().unwrap();
    let short = Settings { window: Duration::from_millis(50), ..settings() };
    let mut guard = test_guard(dir.path(), short);
    guard.outlets.log_wait = Duration::from_millis(50);
    // The log thread is stuck on the card with an earlier line.
    guard.shared.log_busy.store(true, SeqCst);
    let keep = hang_a_probe(&guard);
    let begin = Instant::now();
    while guard.tick().is_none() {
        assert!(begin.elapsed() < Duration::from_secs(20), "never restarted");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(std::fs::read_to_string(dir.path().join("sysrq")).unwrap(), "sb");
    drop(keep);
}
