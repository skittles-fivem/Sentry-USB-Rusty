//! D.8 append-only, hash-chained command log.
//!
//! Two files in one directory: `cmd.log` (current) and `cmd.log.1` (previous).
//! Each line is one entry's exact bytes plus `\n`; `prev` of entry `n` is the
//! lowercase hex SHA-256 of entry `n − 1`'s bytes (64 zeros for entry 1). When
//! `cmd.log` would pass the size limit it becomes `cmd.log.1` (the old `.1` is
//! deleted) and the chain continues in a new `cmd.log`.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::encoding::hex_lower;
use crate::envelope::{self, Topic};
use crate::fsutil;
use crate::keys::sha256;
use crate::payload::{LOG_BATCH_MAX, LogBatch, LogEntry, LogKind, PayloadError};

/// I.7: rotate at 10 MB.
pub const ROTATE_BYTES: u64 = 10 * 1024 * 1024;
pub const CURRENT: &str = "cmd.log";
pub const PREVIOUS: &str = "cmd.log.1";
/// `prev` of entry 1.
pub const ZERO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, thiserror::Error)]
pub enum LogError {
    #[error("log I/O: {0}")]
    Io(#[from] io::Error),
    #[error("log entry: {0}")]
    Entry(#[from] PayloadError),
    #[error("log chain broken at entry {0}")]
    ChainBreak(u64),
}

/// The newest entry's number and the hash the next entry must carry as `prev`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub n: u64,
    pub hash: String,
}

/// An open log.
#[derive(Debug)]
pub struct CmdLog {
    dir: PathBuf,
    max_bytes: u64,
    head: Head,
    /// A failed append whose bytes could not be cut off: `cmd.log` must be cut
    /// back to this length before anything else is read or written.
    cut_to: Option<u64>,
    #[cfg(test)]
    fault: Option<Fault>,
    #[cfg(test)]
    fail_undo: bool,
    #[cfg(test)]
    dir_syncs: usize,
}

/// Injected I/O failures (tests).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// Half the line is written, then the write fails (ENOSPC).
    ShortWrite,
    /// The whole line is written, then fsync fails.
    SyncFail,
}

/// `h(entry)` = SHA-256 of the exact line bytes, lowercase hex.
pub fn entry_hash(line: &[u8]) -> String {
    hex_lower(&sha256(&[line]))
}

impl CmdLog {
    /// Open (creating the directory 0700 if needed) with the D.8 10 MB limit.
    pub fn open(dir: &Path) -> Result<Self, LogError> {
        Self::open_with_limit(dir, ROTATE_BYTES)
    }

    /// Open with another rotation size (tests).
    pub fn open_with_limit(dir: &Path, max_bytes: u64) -> Result<Self, LogError> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let cur = dir.join(CURRENT);
        repair_partial_tail(&cur)?;
        repair_partial_tail(&dir.join(PREVIOUS))?;
        let head = match last_line(&cur)? {
            Some(l) => head_of(&l)?,
            None => match last_line(&dir.join(PREVIOUS))? {
                Some(l) => head_of(&l)?,
                None => Head { n: 0, hash: ZERO_HASH.to_string() },
            },
        };
        Ok(CmdLog {
            dir: dir.to_path_buf(),
            max_bytes,
            head,
            cut_to: None,
            #[cfg(test)]
            fault: None,
            #[cfg(test)]
            fail_undo: false,
            #[cfg(test)]
            dir_syncs: 0,
        })
    }

    pub fn head(&self) -> &Head {
        &self.head
    }

    /// The `n` the next append will get (the "reserve" step before a final is signed).
    pub fn next_n(&self) -> u64 {
        self.head.n + 1
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        #[cfg(test)]
        {
            self.dir_syncs += 1;
        }
        fsync_dir(&self.dir)
    }

    /// Cut `cmd.log` back after an append that failed and could not undo itself.
    fn finish_cut(&mut self) -> Result<(), LogError> {
        if let Some(len) = self.cut_to {
            let f = OpenOptions::new().write(true).open(self.dir.join(CURRENT))?;
            f.set_len(len)?;
            f.sync_all()?;
            self.cut_to = None;
        }
        Ok(())
    }

    fn write_durable(&mut self, f: &mut File, buf: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        match self.fault.take() {
            Some(Fault::ShortWrite) => {
                f.write_all(&buf[..buf.len() / 2])?;
                return Err(io::Error::other("injected short write"));
            }
            Some(Fault::SyncFail) => {
                f.write_all(buf)?;
                return Err(io::Error::other("injected fsync failure"));
            }
            None => {}
        }
        f.write_all(buf)?;
        f.sync_all()
    }

    fn undo(&mut self, f: &File, len: u64) -> io::Result<()> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_undo) {
            return Err(io::Error::other("injected truncate failure"));
        }
        f.set_len(len)?;
        f.sync_all()
    }

    /// Append one entry: line + `\n`, fsync (and fsync the folder when the file
    /// is new). Returns the entry and its exact bytes. The head moves only once
    /// the line is durable; on any failure the bytes this call wrote are cut off
    /// again (or, if even that fails, before the next read or write), so the
    /// file only ever holds whole published-or-publishable lines.
    pub fn append(&mut self, at_ms: u64, kind: LogKind) -> Result<(LogEntry, Vec<u8>), LogError> {
        self.finish_cut()?;
        let entry = LogEntry { n: self.head.n + 1, prev: self.head.hash.clone(), at_ms, kind };
        let line = entry.to_line()?;
        let cur = self.dir.join(CURRENT);
        let mut size = match std::fs::metadata(&cur) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        if size > 0 && size + line.len() as u64 + 1 > self.max_bytes {
            std::fs::rename(&cur, self.dir.join(PREVIOUS))?;
            self.sync_dir()?;
            size = 0;
        }
        // A new cmd.log (first entry or after a rotation): its folder entry
        // must be made durable too, or a power cut could lose a published entry.
        let created = size == 0;
        let mut f = OpenOptions::new().append(true).create(true).mode(0o600).open(&cur)?;
        let mut buf = line.clone();
        buf.push(b'\n');
        let res = match self.write_durable(&mut f, &buf) {
            Ok(()) if created => self.sync_dir(),
            r => r,
        };
        if let Err(e) = res {
            if self.undo(&f, size).is_err() {
                self.cut_to = Some(size);
            }
            return Err(e.into());
        }
        self.head = Head { n: entry.n, hash: entry_hash(&line) };
        Ok((entry, line))
    }

    /// Call `each` for every kept line, oldest first, without newlines, until
    /// it returns `false`. Reads one line at a time.
    fn scan(&self, mut each: impl FnMut(Vec<u8>) -> Result<bool, LogError>) -> Result<(), LogError> {
        for (name, limit) in [(PREVIOUS, None), (CURRENT, self.cut_to)] {
            let f = match File::open(self.dir.join(name)) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let r = BufReader::new(f.take(limit.unwrap_or(u64::MAX)));
            for l in r.split(b'\n') {
                let l = l?;
                if !l.is_empty() && !each(l)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Every kept line, oldest first, without newlines (the local UI, tests).
    pub fn lines(&self) -> Result<Vec<Vec<u8>>, LogError> {
        let mut out = Vec::new();
        self.scan(|l| {
            out.push(l);
            Ok(true)
        })?;
        Ok(out)
    }

    /// The `n` of the oldest kept entry. Reads one line, not the log.
    pub fn oldest_n(&self) -> Result<Option<u64>, LogError> {
        let mut n = None;
        self.scan(|l| {
            n = Some(LogEntry::from_line(&l)?.n);
            Ok(false)
        })?;
        Ok(n)
    }

    /// One `log` payload answering `log-sync {from_n}`: consecutive entries from
    /// `from_n` (or from the oldest kept entry when `from_n` was rotated away),
    /// at most 20 and within the 24 KiB envelope cap, none above `upto_n`.
    /// Holds at most one batch in memory. `None` when there is nothing to send.
    pub fn batch_from(&self, car: &str, from_n: u64, upto_n: u64) -> Result<Option<LogBatch>, LogError> {
        let mut cur: Option<LogBatch> = None;
        self.scan(|l| {
            let n = LogEntry::from_line(&l)?.n;
            if n < from_n {
                return Ok(true);
            }
            if n > upto_n {
                return Ok(false);
            }
            let b = cur.get_or_insert_with(|| LogBatch { car: car.to_string(), first_n: n, entries: Vec::new() });
            if b.entries.len() >= LOG_BATCH_MAX {
                return Ok(false);
            }
            b.entries.push(l);
            let fits = envelope::outer_len(Topic::Log, b.to_bytes()?.len()) <= Topic::Log.size_cap();
            if !fits && b.entries.len() > 1 {
                b.entries.pop();
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(cur)
    }

    /// The `log` payloads answering `log-sync {from_n}`, one at a time, up to
    /// the newest entry at the time of the call.
    // SPEC-Q29: the pace of sending them is the caller's (one batch per second).
    pub fn batches_from<'a>(&'a self, car: &'a str, from_n: u64) -> impl Iterator<Item = Result<LogBatch, LogError>> + 'a {
        let upto = self.head.n;
        let mut next = Some(from_n);
        std::iter::from_fn(move || {
            let from = next.take()?;
            match self.batch_from(car, from, upto) {
                Ok(Some(b)) => {
                    next = Some(b.first_n + b.entries.len() as u64);
                    Some(Ok(b))
                }
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            }
        })
    }

    /// Check the whole kept chain: consecutive `n`, each `prev` the hash of the
    /// line before, entry 1 with 64 zeros. The oldest kept entry's `prev` cannot
    /// be checked once rotated. Returns the newest `n` (0 when empty).
    pub fn verify(&self) -> Result<u64, LogError> {
        let mut last: Option<(u64, String)> = None;
        self.scan(|l| {
            last = Some(verify_next(last.take(), &l)?);
            Ok(true)
        })?;
        Ok(last.map_or(0, |x| x.0))
    }
}

fn verify_next(last: Option<(u64, String)>, l: &[u8]) -> Result<(u64, String), LogError> {
    let e = LogEntry::from_line(l).map_err(|_| LogError::ChainBreak(last.as_ref().map_or(1, |x| x.0 + 1)))?;
    match &last {
        None => {
            if e.n == 0 || (e.n == 1 && e.prev != ZERO_HASH) {
                return Err(LogError::ChainBreak(e.n));
            }
        }
        Some((n, h)) => {
            if e.n != n + 1 || e.prev != *h {
                return Err(LogError::ChainBreak(e.n));
            }
        }
    }
    Ok((e.n, entry_hash(l)))
}

/// Verify a run of consecutive entry lines (also used for vectors).
pub fn verify_lines(lines: &[Vec<u8>]) -> Result<u64, LogError> {
    let mut last: Option<(u64, String)> = None;
    for l in lines {
        last = Some(verify_next(last.take(), l)?);
    }
    Ok(last.map_or(0, |x| x.0))
}

/// What is wrong with a received `log` batch (D.8), as the vectors word it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchIssue {
    /// An entry is not strict base64url.
    BadBase64(u64),
    /// An entry's bytes are not a strict JSON object (its `json` code).
    BadJson(u64, &'static str),
    /// Over 2048 bytes, or `n`/`prev`/`at_ms`/`kind` missing, mistyped or unknown.
    BadEntry(u64),
    /// Entry `n` is not `first_n` + its index.
    WrongN(u64),
    /// Entry `n`'s `prev` is not the hash of entry `n − 1`.
    Break(u64),
    /// No entries, more than 20, or `first_n` 0.
    BadBatch,
}

impl BatchIssue {
    pub fn word(&self) -> String {
        match self {
            BatchIssue::BadBase64(n) => format!("bad_base64@{n}"),
            BatchIssue::BadJson(n, c) => format!("{c}@{n}"),
            BatchIssue::BadEntry(n) => format!("bad_entry@{n}"),
            BatchIssue::WrongN(n) => format!("wrong_n@{n}"),
            BatchIssue::Break(n) => format!("break@{n}"),
            BatchIssue::BadBatch => "bad_batch".into(),
        }
    }
}

/// The D.8 kinds.
pub const KINDS: [&str; 9] = ["cmd", "dropped", "kill", "pair", "rotate", "relock", "car_code", "boot", "sched"];

/// The receiver's D.8 check of a batch (`first_n`, `entries` as base64url
/// text): every entry in order, then the chain. `prev_hash` is the hash of entry
/// `first_n − 1` when known (64 zeros for `first_n` 1); with `None` the first
/// entry's `prev` is taken as given. Returns the hash of the last entry.
/// Sentry Mate's side of `log`; on the Pi it backs the vectors and self-checks.
pub fn check_batch(first_n: u64, entries: &[String], prev_hash: Option<&str>) -> Result<String, BatchIssue> {
    use crate::json::{ParseOptions, Value};
    if entries.is_empty() || entries.len() > LOG_BATCH_MAX || first_n == 0 {
        return Err(BatchIssue::BadBatch);
    }
    let mut expect: Option<String> = if first_n == 1 { Some(ZERO_HASH.to_string()) } else { prev_hash.map(str::to_string) };
    let mut last = String::new();
    for (i, e) in entries.iter().enumerate() {
        let n = first_n + i as u64;
        let line = crate::encoding::b64url_decode(e).map_err(|_| BatchIssue::BadBase64(n))?;
        if line.len() > crate::payload::LOG_ENTRY_MAX {
            return Err(BatchIssue::BadEntry(n));
        }
        let o = crate::json::parse_object(&line, &ParseOptions::PAYLOAD).map_err(|j| BatchIssue::BadJson(n, j.code()))?;
        let got_n = o.get("n").and_then(Value::as_u64);
        let prev = o.get("prev").and_then(Value::as_str);
        let kind = o.get("kind").and_then(Value::as_str);
        if got_n.is_none()
            || !prev.is_some_and(|p| crate::encoding::is_hex_lower(p, 64))
            || o.get("at_ms").and_then(Value::as_u64).is_none()
            || !kind.is_some_and(|k| KINDS.contains(&k))
        {
            return Err(BatchIssue::BadEntry(n));
        }
        if got_n != Some(n) {
            return Err(BatchIssue::WrongN(n));
        }
        if expect.as_deref().is_some_and(|w| prev != Some(w)) {
            return Err(BatchIssue::Break(n));
        }
        last = entry_hash(&line);
        expect = Some(last.clone());
    }
    Ok(last)
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    fsutil::fsync_dir(dir)
}

fn head_of(line: &[u8]) -> Result<Head, LogError> {
    let e = LogEntry::from_line(line)?;
    Ok(Head { n: e.n, hash: entry_hash(line) })
}

#[cfg(test)]
fn read_lines(path: &Path) -> Result<Vec<Vec<u8>>, LogError> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(data
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// The last complete line of a file, read from its tail.
fn last_line(path: &Path) -> Result<Option<Vec<u8>>, LogError> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(None);
    }
    // Entries are ≤ 2 KiB; 8 KiB holds the last one with its newline.
    let tail = len.min(8 * 1024);
    f.seek(SeekFrom::Start(len - tail))?;
    let mut buf = Vec::with_capacity(tail as usize);
    f.read_to_end(&mut buf)?;
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    let start = buf.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    Ok(Some(buf[start..].to_vec()))
}

/// A crash mid-append can leave a line without its newline. It was never
/// fsynced and so never published: cut it off.
fn repair_partial_tail(path: &Path) -> Result<(), LogError> {
    let mut f = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    let keep;
    let mut pos = len;
    let mut chunk = vec![0u8; 4096];
    loop {
        let start = pos.saturating_sub(chunk.len() as u64);
        let n = (pos - start) as usize;
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut chunk[..n])?;
        if pos == len && chunk[n - 1] == b'\n' {
            return Ok(());
        }
        if let Some(p) = chunk[..n].iter().rposition(|&b| b == b'\n') {
            keep = start + p as u64 + 1;
            break;
        }
        if start == 0 {
            keep = 0;
            break;
        }
        pos = start;
    }
    if keep != len {
        f.set_len(keep)?;
        f.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::Ulid;
    use crate::payload::ResStatus;

    fn cmd(i: u64) -> LogKind {
        LogKind::Cmd {
            id: Ulid::new(1_765_390_000_000 + i, [i as u8; 10]),
            verb: Some("lock".into()),
            actor: Some("u-3f9a0c1d2e4b".into()),
            seq: i,
            status: ResStatus::Done,
            code: "ok".into(),
            cc_slot: None,
        }
    }

    #[test]
    fn chain_and_reopen() {
        let d = tempfile::tempdir().unwrap();
        let mut log = CmdLog::open(d.path()).unwrap();
        assert_eq!(log.next_n(), 1);
        let (e1, l1) = log.append(10, cmd(1)).unwrap();
        assert_eq!(e1.n, 1);
        assert_eq!(e1.prev, ZERO_HASH);
        let (e2, _) = log.append(11, cmd(2)).unwrap();
        assert_eq!(e2.prev, entry_hash(&l1));
        drop(log);
        let mut log = CmdLog::open(d.path()).unwrap();
        assert_eq!(log.head().n, 2);
        let (e3, _) = log.append(12, LogKind::Boot { version: "1".into() }).unwrap();
        assert_eq!(e3.n, 3);
        assert_eq!(log.verify().unwrap(), 3);
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(std::fs::metadata(d.path().join(CURRENT)).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn rotation_keeps_two_files_and_chain() {
        let d = tempfile::tempdir().unwrap();
        let mut log = CmdLog::open_with_limit(d.path(), 1000).unwrap();
        for i in 1..=40 {
            log.append(i, cmd(i)).unwrap();
        }
        assert!(d.path().join(PREVIOUS).exists());
        let mut names: Vec<_> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, vec![CURRENT, PREVIOUS]);
        assert!(std::fs::metadata(d.path().join(CURRENT)).unwrap().len() <= 1000);
        assert_eq!(log.verify().unwrap(), 40);
        let lines = log.lines().unwrap();
        let oldest = LogEntry::from_line(&lines[0]).unwrap().n;
        assert!(oldest > 1);
        assert_eq!(log.oldest_n().unwrap(), Some(oldest));
        // The chain crosses the file boundary.
        let prev_last = read_lines(&d.path().join(PREVIOUS)).unwrap().pop().unwrap();
        let cur_first = read_lines(&d.path().join(CURRENT)).unwrap().remove(0);
        assert_eq!(LogEntry::from_line(&cur_first).unwrap().prev, entry_hash(&prev_last));
        // log-sync from a rotated-away n answers from the oldest kept entry.
        let got: Vec<_> = log.batches_from("c1", 1).collect::<Result<_, _>>().unwrap();
        assert_eq!(got[0].first_n, oldest);
        assert_eq!(got.iter().map(|b| b.entries.len()).sum::<usize>(), lines.len());
        // Reopen continues.
        drop(log);
        let mut log = CmdLog::open_with_limit(d.path(), 1000).unwrap();
        assert_eq!(log.append(41, cmd(41)).unwrap().0.n, 41);
        assert_eq!(log.verify().unwrap(), 41);
    }

    #[test]
    fn partial_tail_is_cut() {
        let d = tempfile::tempdir().unwrap();
        let mut log = CmdLog::open(d.path()).unwrap();
        log.append(1, cmd(1)).unwrap();
        log.append(2, cmd(2)).unwrap();
        drop(log);
        let p = d.path().join(CURRENT);
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"n\":3,\"prev\":\"ab").unwrap();
        drop(f);
        let mut log = CmdLog::open(d.path()).unwrap();
        assert_eq!(log.head().n, 2);
        assert_eq!(log.append(3, cmd(3)).unwrap().0.n, 3);
        assert_eq!(log.verify().unwrap(), 3);
    }

    /// D.8: a failed append leaves no partial line and no entry the head skipped;
    /// a retry in the same process reuses `n` and the chain stays whole.
    #[test]
    fn failed_append_is_cut_back() {
        for fault in [Fault::ShortWrite, Fault::SyncFail] {
            let d = tempfile::tempdir().unwrap();
            let mut log = CmdLog::open(d.path()).unwrap();
            for i in 1..=4 {
                log.append(i, cmd(i)).unwrap();
            }
            let len = std::fs::metadata(d.path().join(CURRENT)).unwrap().len();
            log.fault = Some(fault);
            assert!(log.append(5, cmd(5)).is_err());
            assert_eq!(log.head().n, 4);
            assert_eq!(std::fs::metadata(d.path().join(CURRENT)).unwrap().len(), len);
            let (e, line) = log.append(5, cmd(5)).unwrap();
            assert_eq!(e.n, 5);
            assert_eq!(log.verify().unwrap(), 5);
            assert_eq!(log.lines().unwrap().last().unwrap(), &line);
            drop(log);
            let log = CmdLog::open(d.path()).unwrap();
            assert_eq!(log.head().n, 5);
            assert_eq!(log.verify().unwrap(), 5);
            assert_eq!(log.batches_from("c1", 1).collect::<Result<Vec<_>, _>>().unwrap()[0].entries.len(), 5);
        }
    }

    /// When even the cut-back fails, the log cuts the file before the next
    /// read or write, and a reopen cuts a partial tail.
    #[test]
    fn failed_cut_back_is_finished_later() {
        for fault in [Fault::ShortWrite, Fault::SyncFail] {
            let d = tempfile::tempdir().unwrap();
            let mut log = CmdLog::open(d.path()).unwrap();
            log.append(1, cmd(1)).unwrap();
            log.fault = Some(fault);
            log.fail_undo = true;
            assert!(log.append(2, cmd(2)).is_err());
            // Reads ignore the stray bytes.
            assert_eq!(log.verify().unwrap(), 1);
            assert_eq!(log.lines().unwrap().len(), 1);
            assert_eq!(log.append(2, cmd(2)).unwrap().0.n, 2);
            assert_eq!(log.verify().unwrap(), 2);
            drop(log);
            assert_eq!(CmdLog::open(d.path()).unwrap().verify().unwrap(), 2);
        }
    }

    /// The folder is fsynced whenever cmd.log is newly created: at the first
    /// entry and after every rotation, not only when the folder was empty.
    #[test]
    fn new_file_after_rotation_fsyncs_folder() {
        let d = tempfile::tempdir().unwrap();
        let mut log = CmdLog::open_with_limit(d.path(), 1000).unwrap();
        log.append(1, cmd(1)).unwrap();
        assert_eq!(log.dir_syncs, 1);
        log.append(2, cmd(2)).unwrap();
        assert_eq!(log.dir_syncs, 1);
        let mut i = 3;
        while !d.path().join(PREVIOUS).exists() {
            log.append(i, cmd(i)).unwrap();
            i += 1;
        }
        // The rename and the new file's entry.
        assert_eq!(log.dir_syncs, 3);
    }

    #[test]
    fn break_detected() {
        let d = tempfile::tempdir().unwrap();
        let mut log = CmdLog::open(d.path()).unwrap();
        for i in 1..=3 {
            log.append(i, cmd(i)).unwrap();
        }
        let mut lines = log.lines().unwrap();
        // Re-serialising entry 2 with a space changes its hash: entry 3 no longer chains.
        let s = String::from_utf8(lines[1].clone()).unwrap().replacen(",", ", ", 1);
        lines[1] = s.into_bytes();
        assert!(matches!(verify_lines(&lines), Err(LogError::ChainBreak(3))));
        let mut gap = log.lines().unwrap();
        gap.remove(1);
        assert!(matches!(verify_lines(&gap), Err(LogError::ChainBreak(3))));
    }

    #[test]
    fn batches() {
        let d = tempfile::tempdir().unwrap();
        let mut log = CmdLog::open(d.path()).unwrap();
        for i in 1..=45 {
            log.append(i, cmd(i)).unwrap();
        }
        let b: Vec<_> = log.batches_from("c1", 3).collect::<Result<_, _>>().unwrap();
        assert_eq!(b.iter().map(|x| x.entries.len()).collect::<Vec<_>>(), vec![20, 20, 3]);
        assert_eq!(b.iter().map(|x| x.first_n).collect::<Vec<_>>(), vec![3, 23, 43]);
        let key = crate::keys::PiKey::from_seed(&[1; 32]);
        for x in &b {
            assert!(envelope::seal(&key, Topic::Log, &x.to_bytes().unwrap()).is_ok());
        }
        assert_eq!(log.batches_from("c1", 46).count(), 0);
        // Entries appended after the call are not part of it (the head at the call).
        let mut it = log.batches_from("c1", 44);
        let first = it.next().unwrap().unwrap();
        assert_eq!((first.first_n, first.entries.len()), (44, 2));
        assert!(it.next().is_none());
    }

    #[test]
    fn batches_split_on_size() {
        let d = tempfile::tempdir().unwrap();
        let mut log = CmdLog::open(d.path()).unwrap();
        for i in 1..=20 {
            let (e, l) = log.append(i, LogKind::Boot { version: "v".repeat(1900) }).unwrap();
            assert_eq!(e.n, i);
            assert!(l.len() < 2048);
        }
        let b: Vec<_> = log.batches_from("c1", 1).collect::<Result<_, _>>().unwrap();
        assert!(b.len() > 1);
        assert_eq!(b.iter().map(|x| x.entries.len()).sum::<usize>(), 20);
        let key = crate::keys::PiKey::from_seed(&[1; 32]);
        for x in &b {
            assert!(envelope::seal(&key, Topic::Log, &x.to_bytes().unwrap()).is_ok());
        }
        // Too large an entry is refused before anything is written.
        assert!(log.append(21, LogKind::Boot { version: "v".repeat(2100) }).is_err());
        assert_eq!(log.verify().unwrap(), 20);
    }
}
