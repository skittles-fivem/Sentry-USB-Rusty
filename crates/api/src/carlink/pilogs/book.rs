//! The Pi's marks of its logs (`docs/sentry-usb-logs.md` sections 4 and 5):
//! for each file its generations, how far Sentry Mate confirmed each, and the
//! place in the Pi's own file that belongs to that mark; `n`; and the journal's
//! spool. Kept in one file, written whole (temporary file, fsync, rename).
//!
//! Also the reading side: which bytes go next ([`Book::build`]), cut from text
//! already redacted, and what an answer does to the marks ([`Book::taken`],
//! [`Book::old_upload`]).
//!
//! Offsets (`from`, `to`, `confirmed`) count bytes of the redacted text of a
//! generation. A log's generation also has `base`: the place in its file where
//! its offset 0 is, and checkpoints (offset, place) at the ends of the parts
//! sent, so a `confirmed` is found again exactly; a `confirmed` that is no
//! checkpoint is never guessed: the rest goes as a new generation from the last
//! checkpoint below it (section 4).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sentryusb_carlink::files::{self, Code, FileAnswer, Kind, Part};

use super::redact::Redactor;

/// The marks file and the journal's spool, in the car-control state folder.
pub(crate) const STATE_FILE: &str = "logs-upload.json";
pub(crate) const SPOOL_DIR: &str = "logs-journal";
/// The diagnostics report the uploader made last (`diagnostics.txt`).
pub(crate) const DIAG_FILE: &str = "logs-diagnostics.txt";
/// The file the uploader's own failure lines go to (section 7).
pub(crate) const LINK_LOG: &str = "sentryusb-manager-link.log";
/// A last line without its line feed waits until it is this long.
pub(crate) const LONG_LINE: usize = 64 * 1024;
/// The journal's unsent text on the disk at most (the oldest dropped first).
pub(crate) const SPOOL_MAX: u64 = 8 * 1024 * 1024;
/// A spool drops its confirmed start once that is this long.
const SPOOL_COMPACT: u64 = 1024 * 1024;
/// One file in an upload while others wait (packed).
pub(crate) const PER_FILE: u64 = 256 * 1024;
/// A state version at most this often for each file.
pub(crate) const STATE_EVERY_MS: u64 = 5 * 60_000;
/// Checkpoints kept for a generation (more than the 64 parts of one upload).
const MAX_CPS: usize = 256;
/// Room (packed) under which a part that does not fit counts as a full upload.
const NEARLY_FULL: u64 = 16 * 1024;
/// Read in pieces this large: never a whole log in memory.
const READ_PIECE: usize = 64 * 1024;
/// Tries for one part before its bytes are left out (section 3, `bad_part`).
const BAD_TRIES: u32 = 3;

/// Where a file's bytes are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum At {
    /// `/mutable/<name>`.
    Mutable,
    /// The systemd journal, through the spool.
    Journal,
    /// The car-control state folder (`file`).
    StateDir(&'static str),
}

/// The files of section 4, in the order of section 4 ("Order"): `journal.log`
/// first, then the state files, then the other logs in turn.
pub(crate) struct Source {
    pub name: &'static str,
    pub kind: Kind,
    pub at: At,
}

const fn src(name: &'static str, kind: Kind, at: At) -> Source {
    Source { name, kind, at }
}

pub(crate) const SOURCES: &[Source] = &[
    src("journal.log", Kind::Log, At::Journal),
    src("wifi-health-latest.txt", Kind::State, At::Mutable),
    src("storage_health.json", Kind::State, At::Mutable),
    src("disk_health.json", Kind::State, At::Mutable),
    src("sentryusb-ble-health.json", Kind::State, At::Mutable),
    src("sentryusb-ble-status.txt", Kind::State, At::Mutable),
    src("archive_in_progress.json", Kind::State, At::Mutable),
    src("sentryusb-winter-precondition.json", Kind::State, At::Mutable),
    src("sentryusb-battery-heat.json", Kind::State, At::Mutable),
    src("sentry-mate-control-notes.txt", Kind::State, At::Mutable),
    src("diagnostics.txt", Kind::State, At::StateDir(DIAG_FILE)),
    src("archiveloop.log", Kind::Log, At::Mutable),
    src("shutdown.log", Kind::Log, At::Mutable),
    src("kernel.log", Kind::Log, At::Mutable),
    src("sentryusb-update.log", Kind::Log, At::Mutable),
    src("sentryusb-recovery.log", Kind::Log, At::Mutable),
    src("sentryusb-ble.log", Kind::Log, At::Mutable),
    src("sentryusb-ble-disconnects.log", Kind::Log, At::Mutable),
    src("keep-accessory.log", Kind::Log, At::Mutable),
    src(LINK_LOG, Kind::Log, At::Mutable),
];

/// kernel.log begins a generation at each boot: archiveloop's mirror starts
/// each boot's part with this line.
const KERNEL_BOOT_MARK: &[u8] = b"===== boot ";

pub(crate) fn source(name: &str) -> Option<&'static Source> {
    SOURCES.iter().find(|s| s.name == name)
}

/// The folders the book works in.
#[derive(Debug, Clone)]
pub(crate) struct Paths {
    pub mutable: PathBuf,
    pub state: PathBuf,
}

impl Paths {
    fn of(&self, s: &Source) -> Option<PathBuf> {
        match s.at {
            At::Mutable => Some(self.mutable.join(s.name)),
            At::StateDir(f) => Some(self.state.join(f)),
            At::Journal => None,
        }
    }

    /// A spool file: `<boot>.<base>.log`, its first byte being the stream
    /// offset `base`. The base is in the name, so a spool cut and a power cut
    /// before the marks are saved never put offsets and bytes out of step.
    fn spool_at(&self, boot: &str, base: u64) -> PathBuf {
        self.state.join(SPOOL_DIR).join(format!("{boot}.{base}.log"))
    }

    /// The spool files of `boot`, lowest base first.
    fn spools(&self, boot: &str) -> Vec<(PathBuf, u64)> {
        let mut out: Vec<(PathBuf, u64)> = std::fs::read_dir(self.state.join(SPOOL_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let base = name.to_str()?.strip_prefix(boot)?.strip_prefix('.')?.strip_suffix(".log")?.parse::<u64>().ok()?;
                Some((e.path(), base))
            })
            .collect();
        out.sort_by_key(|x| x.1);
        out
    }

    /// The spool of `boot` and its base (the highest: a cut left before its
    /// old file was removed).
    pub(crate) fn spool_of(&self, boot: &str) -> Option<(PathBuf, u64)> {
        self.spools(boot).pop()
    }

    fn remove_spools(&self, boot: &str) {
        for (p, _) in self.spools(boot) {
            let _ = std::fs::remove_file(p);
        }
    }
}

// ---------------------------------------------------------------- what is kept

/// Whose marks these are (section 5): one Pi key, one Sentry Mate key, one car.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Owner {
    pub pi_kid: String,
    pub sm_kid: String,
    pub car: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Src {
    /// A file on the disk, by its inode (found again after a rename).
    File { dev: u64, ino: u64 },
    /// The journal's spool of one boot (the boot is the generation's `boot`).
    Spool,
}

/// One generation of a log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Gen {
    #[serde(rename = "gen")]
    pub gen_no: u64,
    pub src: Src,
    /// Spool: the boot; a file: the boot of the last look.
    pub boot: String,
    /// Where offset 0 is: in the file; in a spool, the offset of its first byte.
    pub base: u64,
    pub confirmed: u64,
    /// (offset, place) at the ends of parts sent, ascending; the first is the mark's.
    pub cps: Vec<(u64, u64)>,
    /// The generation ended: it grows no more.
    pub closed: bool,
    /// It ended at this place of its file (kernel.log's boots, a new redaction).
    pub end_raw: Option<u64>,
    /// Its part from 0 says `lost` (generations before it are gone unconfirmed).
    pub lost_first: bool,
    /// After three bad parts: go on from here (offset, place), with `lost`.
    pub skip: Option<(u64, u64)>,
    /// The `from` of the last bad part and how often in a row.
    pub bad: (u64, u32),
    /// Place → the boot the bytes from there on were written in (None: can't tell).
    pub boots: Vec<(u64, Option<String>)>,
    /// The file's size at the last look.
    pub seen: u64,
    /// The redaction it was made with.
    pub fp: String,
}

impl Gen {
    /// The place of an offset that is a checkpoint.
    fn place(&self, offset: u64) -> Option<u64> {
        if self.src == Src::Spool {
            return Some(offset);
        }
        if offset == 0 {
            return Some(self.base);
        }
        self.cps.iter().find(|(o, _)| *o == offset).map(|(_, r)| *r)
    }

    fn add_cp(&mut self, offset: u64, place: u64) {
        if self.src == Src::Spool || offset == 0 {
            return;
        }
        match self.cps.binary_search_by_key(&offset, |c| c.0) {
            Ok(i) => self.cps[i].1 = place,
            Err(i) => self.cps.insert(i, (offset, place)),
        }
        // Over the cap, the lowest above the mark go first: the newest parts sent
        // (the highest offsets, what a late answer confirms) and the mark stay.
        while self.cps.len() > MAX_CPS {
            let i = usize::from(self.cps.first().is_some_and(|c| c.0 == self.confirmed));
            self.cps.remove(i);
        }
    }

    fn boot_at(&self, place: u64) -> Option<String> {
        if self.src == Src::Spool {
            return Some(self.boot.clone());
        }
        self.boots.iter().rev().find(|(p, _)| *p <= place).and_then(|(_, b)| b.clone())
    }

    /// The next place after `place` where the boot changes.
    fn boot_stop(&self, place: u64) -> Option<u64> {
        self.boots.iter().map(|(p, _)| *p).find(|p| *p > place)
    }
}

/// A version of a state file on its way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    #[serde(rename = "gen")]
    pub gen_no: u64,
    pub sha: String,
    pub len: u64,
    /// Answered refusals in a row (three: this version is skipped).
    pub tries: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileState {
    pub kind: String,
    /// The highest generation number ever used for this name.
    pub max_gen: u64,
    #[serde(default)]
    pub gens: Vec<Gen>,
    /// State files: the content Sentry Mate confirmed last.
    #[serde(default)]
    pub sent_sha: Option<String>,
    #[serde(default)]
    pub pending: Option<Pending>,
    /// A version left out until the content changes.
    #[serde(default)]
    pub skip_sha: Option<String>,
    /// When the last version was first sent (the 5-minute rule).
    #[serde(default)]
    pub version_ms: u64,
    /// Bytes of this file went unconfirmed: the next generation's first part says `lost`.
    #[serde(default)]
    pub lost_next: bool,
}

impl FileState {
    fn new(kind: Kind) -> Self {
        FileState {
            kind: kind.as_str().into(),
            max_gen: 0,
            gens: Vec::new(),
            sent_sha: None,
            pending: None,
            skip_sha: None,
            version_ms: 0,
            lost_next: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Saved {
    pub v: u8,
    /// The last upload number used.
    pub n: u64,
    /// The marks were lost: `n` stays 1 until a `409 old_upload` or a `200`.
    #[serde(default)]
    pub fresh: bool,
    #[serde(default)]
    pub owner: Option<Owner>,
    #[serde(default)]
    pub files: BTreeMap<String, FileState>,
    /// The journal is read on from here (boot, cursor).
    #[serde(default)]
    pub journal: Option<(String, String)>,
    /// When `diagnostics.txt` was made last (Pi ms).
    #[serde(default)]
    pub diag_ms: u64,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { v: 1, n: 0, fresh: true, owner: None, files: BTreeMap::new(), journal: None, diag_ms: 0 }
    }
}

/// A part ready to go, with what the Pi needs when its answer comes.
#[derive(Debug, Clone)]
pub(crate) struct Ready {
    pub part: Part,
    pub packed: Vec<u8>,
    /// The place in its file of `to`.
    pub raw_end: u64,
    /// Only the uploader's own lines (section 7: they never start an upload).
    pub own: bool,
}

/// What one look at the files needs.
pub(crate) struct Look<'a> {
    pub boot: &'a str,
    pub now_ms: u64,
    pub redactor: &'a Redactor,
    /// The uploader's own lines in the link log: (dev, ino, from, to).
    pub own: &'a [(u64, u64, u64, u64)],
}

/// The limits of one upload.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Packed bytes of the parts.
    pub packed: u64,
    /// Only these names (an upload of one file, `400 bad_upload`), or the archive's batch.
    pub per_file: u64,
    /// `log-push-now`: state files without the 5-minute rule.
    pub now: bool,
}

pub(crate) struct Book {
    pub paths: Paths,
    pub saved: Saved,
    /// New generation numbers since the last save (saved before they are sent).
    pub allocated: bool,
    /// Where the logs' turn starts in the next upload.
    turn: usize,
    /// State files: (dev, ino, len, mtime ns, redaction) → the sha of their
    /// redacted content, so an unchanged file is not read and redacted again.
    state_seen: BTreeMap<&'static str, (StateKey, String)>,
}

/// A state file as last seen: (dev, ino, len, mtime ns, redaction fingerprint).
type StateKey = (u64, u64, u64, i64, String);

fn stat(p: &Path) -> Option<(u64, u64, u64)> {
    let m = std::fs::metadata(p).ok()?;
    m.is_file().then(|| (m.dev(), m.ino(), m.len()))
}

impl Book {
    /// The marks, or none (a Pi without them starts with `n` = 1, section 4).
    pub(crate) fn load(paths: Paths) -> Book {
        let saved = std::fs::read(paths.state.join(STATE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice::<Saved>(&b).ok())
            .filter(|s| s.v == 1)
            .unwrap_or_default();
        let mut b = Book { paths, saved, allocated: false, turn: 0, state_seen: BTreeMap::new() };
        // A spool's base is the one in its file name (it may have been cut after
        // the marks were saved last); files left by a cut go.
        let paths = b.paths.clone();
        if let Some(f) = b.saved.files.get_mut("journal.log") {
            for g in f.gens.iter_mut().filter(|g| g.src == Src::Spool) {
                let mut all = paths.spools(&g.boot);
                if let Some((_, base)) = all.pop() {
                    g.base = base;
                }
                for (old, _) in all {
                    let _ = std::fs::remove_file(old);
                }
            }
        }
        b
    }

    /// Written whole: temporary file, fsync, rename.
    pub(crate) fn save(&mut self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.paths.state)?;
        let bytes = serde_json::to_vec(&self.saved).map_err(std::io::Error::other)?;
        sentryusb_carlink::fsutil::write_atomic(&self.paths.state, STATE_FILE, &bytes, 0o600)?;
        self.allocated = false;
        Ok(())
    }

    /// The number the next upload carries (section 4: never above 1 without marks).
    pub(crate) fn next_n(&self) -> u64 {
        if self.saved.fresh { 1 } else { self.saved.n.saturating_add(1) }
    }

    fn file(&mut self, name: &str, kind: Kind) -> &mut FileState {
        self.saved.files.entry(name.to_string()).or_insert_with(|| FileState::new(kind))
    }

    /// Section 5, "Whose marks": a new Pi key starts `n` again at 1; another
    /// key, Sentry Mate or car keeps the generation numbers and sends every
    /// generation still here from its start.
    pub(crate) fn set_owner(&mut self, owner: &Owner) {
        match &self.saved.owner {
            Some(o) if o == owner => return,
            Some(o) => {
                if o.pi_kid != owner.pi_kid {
                    self.saved.n = 0;
                    self.saved.fresh = false;
                }
                for f in self.saved.files.values_mut() {
                    for g in &mut f.gens {
                        reset_to_start(g);
                    }
                    f.sent_sha = None;
                    if let Some(p) = &mut f.pending {
                        p.tries = 0;
                    }
                    f.skip_sha = None;
                    f.version_ms = 0;
                }
            }
            None => {}
        }
        self.saved.owner = Some(owner.clone());
        self.allocated = true;
    }

    fn new_gen(&mut self, name: &str, src: Src, base: u64, boot: &str, fp: &str) -> &mut Gen {
        self.allocated = true;
        let f = self.file(name, Kind::Log);
        f.max_gen += 1;
        let gen_no = f.max_gen;
        let lost_first = std::mem::take(&mut f.lost_next);
        f.gens.push(Gen {
            gen_no,
            src,
            boot: boot.to_string(),
            base,
            confirmed: 0,
            cps: Vec::new(),
            closed: false,
            end_raw: None,
            lost_first,
            skip: None,
            bad: (0, 0),
            boots: Vec::new(),
            seen: base,
            fp: fp.to_string(),
        });
        f.gens.last_mut().expect("just pushed")
    }

    // ------------------------------------------------------------ looking at the files

    /// Section 4: notes rotations, truncations, deleted files, new boots and
    /// a changed redaction, and drops what is complete or gone.
    pub(crate) fn look(&mut self, l: &Look<'_>) {
        let fp = l.redactor.fingerprint();
        for s in SOURCES.iter().filter(|s| s.kind == Kind::Log && s.at == At::Mutable) {
            let path = self.paths.mutable.join(s.name);
            self.look_log(s.name, &path, l, &fp);
        }
        // Spools of boots that are over.
        if let Some(f) = self.saved.files.get_mut("journal.log") {
            for g in &mut f.gens {
                if g.boot != l.boot {
                    g.closed = true;
                }
            }
        }
        self.redaction_changed(&fp);
        self.drop_finished();
    }

    fn look_log(&mut self, name: &str, path: &Path, l: &Look<'_>, fp: &str) {
        let st = stat(path);
        let gens = self.saved.files.get(name).map(|f| f.gens.clone()).unwrap_or_default();
        let open = gens.iter().rposition(|g| !g.closed);
        // The closed ones: still there (under another name), or gone.
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        if let Some(f) = self.saved.files.get_mut(name) {
            for g in f.gens.iter_mut().filter(|g| g.closed) {
                if let Src::File { dev, ino } = g.src {
                    match find_inode(&dir, name, dev, ino) {
                        Some(p) => g.seen = stat(&p).map_or(g.seen, |s| s.2),
                        None => g.src = Src::File { dev: 0, ino: 0 },
                    }
                }
            }
        }
        let Some((dev, ino, size)) = st else {
            if let Some(i) = open {
                self.gen_mut(name, i).closed = true;
            }
            return;
        };
        let first_look = gens.is_empty();
        let Some(i) = open else {
            // A file with no open generation: a new one from its start.
            let boot = l.boot.to_string();
            let g = self.new_gen(name, Src::File { dev, ino }, 0, l.boot, fp);
            // What was there before the first look was written in a boot the Pi can't tell.
            g.boots = if first_look || size > 0 { vec![(0, None), (size, Some(boot))] } else { vec![(0, Some(boot))] };
            g.seen = size;
            return;
        };
        let g = gens[i].clone();
        let same = g.src == Src::File { dev, ino };
        if same && size < g.seen {
            // Truncated: what was not confirmed is gone.
            let gm = self.gen_mut(name, i);
            gm.closed = true;
            gm.src = Src::File { dev: 0, ino: 0 };
            let ng = self.new_gen(name, Src::File { dev, ino }, 0, l.boot, fp);
            ng.boots = vec![(0, Some(l.boot.to_string()))];
            ng.seen = size;
            return;
        }
        if !same {
            // Rotated, or deleted and made anew: the old one is finished from where it is now.
            self.gen_mut(name, i).closed = true;
            let boot = (g.boot == l.boot).then(|| l.boot.to_string());
            let ng = self.new_gen(name, Src::File { dev, ino }, 0, l.boot, fp);
            ng.boots = vec![(0, boot), (size, Some(l.boot.to_string()))];
            ng.seen = size;
            return;
        }
        if g.boot != l.boot {
            if name == "kernel.log" {
                // One generation a boot: the new one begins at this boot's mark line.
                let at = find_mark(path, g.seen, size).unwrap_or(g.seen);
                let gm = self.gen_mut(name, i);
                gm.closed = true;
                gm.end_raw = Some(at);
                gm.seen = size;
                let ng = self.new_gen(name, Src::File { dev, ino }, at, l.boot, fp);
                ng.boots = vec![(at, Some(l.boot.to_string()))];
                ng.seen = size;
                return;
            }
            let gm = self.gen_mut(name, i);
            if size > gm.seen {
                gm.boots.push((gm.seen, None));
            }
            gm.boots.push((size, Some(l.boot.to_string())));
            gm.boot = l.boot.to_string();
        }
        self.gen_mut(name, i).seen = size;
    }

    fn gen_mut(&mut self, name: &str, i: usize) -> &mut Gen {
        &mut self.saved.files.get_mut(name).expect("a known file").gens[i]
    }

    /// A generation made with other redaction rules or secrets ends at its mark;
    /// the rest goes as a new generation (offsets of different redactions never mix).
    fn redaction_changed(&mut self, fp: &str) {
        let names: Vec<String> = self.saved.files.keys().cloned().collect();
        for name in names {
            let gens = self.saved.files[&name].gens.clone();
            for (i, g) in gens.iter().enumerate() {
                if g.src == Src::Spool || g.fp == fp {
                    continue;
                }
                let Some(at) = g.place(g.confirmed) else { continue };
                let gm = self.gen_mut(&name, i);
                gm.fp = fp.to_string();
                let had_more = !gm.closed || gm.end_raw.is_none_or(|e| e > at);
                let (src, closed, end_raw, boots) = (gm.src, gm.closed, gm.end_raw, gm.boots.clone());
                gm.closed = true;
                gm.end_raw = Some(at);
                if had_more {
                    let boot = g.boot.clone();
                    let ng = self.new_gen(&name, src, at, &boot, fp);
                    ng.closed = closed;
                    ng.end_raw = end_raw;
                    ng.boots = boots;
                    ng.seen = g.seen;
                }
            }
            self.sort(&name);
        }
    }

    fn sort(&mut self, name: &str) {
        if let Some(f) = self.saved.files.get_mut(name) {
            f.gens.sort_by_key(|g| g.gen_no);
        }
    }

    /// Generations confirmed to their end, or whose bytes are gone, are dropped;
    /// the next one's first part then says `lost` when anything went unconfirmed.
    fn drop_finished(&mut self) {
        let paths = self.paths.clone();
        for (name, f) in self.saved.files.iter_mut() {
            let mut lost = f.lost_next;
            let mut keep = Vec::with_capacity(f.gens.len());
            f.gens.sort_by_key(|g| g.gen_no);
            for mut g in std::mem::take(&mut f.gens) {
                if lost {
                    if g.confirmed == 0 {
                        g.lost_first = true;
                    }
                    lost = false;
                }
                if !g.closed {
                    keep.push(g);
                    continue;
                }
                let (end, there) = match g.src {
                    // A spool that is gone (the 8 MiB cap dropped it) is not done.
                    Src::Spool => match paths.spool_of(&g.boot).and_then(|(p, base)| Some((base, std::fs::metadata(p).ok()?.len()))) {
                        Some((base, len)) => (base + len, true),
                        None => (u64::MAX, false),
                    },
                    Src::File { dev: 0, ino: 0 } => (g.end_raw.unwrap_or(g.seen), false),
                    Src::File { dev, ino } => {
                        // Its size now (a rotated file may have grown since the last look).
                        let now = find_inode(&paths.mutable, name, dev, ino).and_then(|p| stat(&p)).map_or(g.seen, |s| s.2);
                        g.seen = g.seen.max(now);
                        (g.end_raw.unwrap_or(g.seen), true)
                    }
                };
                let done_at = if g.src == Src::Spool { g.confirmed } else { g.place(g.confirmed).unwrap_or(0) };
                if done_at >= end {
                    if g.src == Src::Spool {
                        paths.remove_spools(&g.boot);
                    }
                    continue;
                }
                if !there {
                    // Its bytes are gone unconfirmed: the next generation says so.
                    lost = true;
                    continue;
                }
                keep.push(g);
            }
            f.gens = keep;
            f.lost_next = lost;
        }
    }

    // ------------------------------------------------------------ the journal

    /// Appends journal text (already redacted) of `boot` to its spool, and
    /// keeps all spools together within [`SPOOL_MAX`] (the oldest dropped first:
    /// the next part says `lost`).
    pub(crate) fn spool(&mut self, boot: &str, text: &[u8], fp: &str) -> std::io::Result<()> {
        let base = self.saved.files.get("journal.log").and_then(|f| f.gens.iter().find(|g| g.boot == boot)).map(|g| g.base);
        let base = match base {
            Some(b) => b,
            None if text.is_empty() => return Ok(()),
            None => self.new_gen("journal.log", Src::Spool, 0, boot, fp).base,
        };
        if !text.is_empty() {
            use std::io::Write as _;
            let path = self.paths.spool_of(boot).map_or_else(|| self.paths.spool_at(boot, base), |x| x.0);
            std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            f.write_all(text)?;
            f.sync_data()?;
        }
        self.trim_spools(boot)
    }

    /// All spools together at most [`SPOOL_MAX`]: the oldest text goes first,
    /// a whole older boot's spool or the start of one (cut at a line).
    fn trim_spools(&mut self, current: &str) -> std::io::Result<()> {
        let paths = self.paths.clone();
        let Some(f) = self.saved.files.get_mut("journal.log") else { return Ok(()) };
        f.gens.sort_by_key(|g| g.gen_no);
        let sizes: Vec<u64> = f
            .gens
            .iter()
            .map(|g| paths.spool_of(&g.boot).and_then(|(p, _)| std::fs::metadata(p).ok()).map_or(0, |m| m.len()))
            .collect();
        let mut total: u64 = sizes.iter().sum();
        if total <= SPOOL_MAX {
            return Ok(());
        }
        let target = SPOOL_MAX * 7 / 8;
        let mut changed = false;
        for (g, len) in f.gens.iter_mut().zip(sizes) {
            if total <= target {
                break;
            }
            if len == 0 {
                continue;
            }
            let excess = total - target;
            if g.boot != current && len <= excess {
                // An older boot's whole spool.
                paths.remove_spools(&g.boot);
                g.closed = true;
                total -= len;
                changed = true;
                continue;
            }
            let Some((path, base)) = paths.spool_of(&g.boot) else { continue };
            let mut file = File::open(&path)?;
            let keep_from = excess.min(len);
            file.seek(SeekFrom::Start(keep_from))?;
            let mut probe = vec![0u8; READ_PIECE];
            let n = file.read(&mut probe)?;
            let cut = probe[..n].iter().position(|b| *b == b'\n').map_or(keep_from, |p| keep_from + p as u64 + 1).min(len);
            cut_spool(&paths, g, base + cut)?;
            total -= cut;
            changed = true;
        }
        if changed {
            self.allocated = true;
        }
        Ok(())
    }

    // ------------------------------------------------------------ the next upload

    /// The parts of the next upload, in the order of section 4, within `lim`.
    /// `more`: something was left for a later upload.
    /// `prefer`: these names first (the archive's batch: `journal.log`, `archiveloop.log`).
    pub(crate) fn build(&mut self, l: &Look<'_>, lim: Limits, only: Option<&str>, prefer: &[&str]) -> (Vec<Ready>, bool) {
        let mut b = Batch { out: Vec::new(), packed: 0, unpacked: 0, more: false, lim };
        let names: Vec<&'static Source> = SOURCES.iter().filter(|s| only.is_none_or(|o| o == s.name)).collect();
        let logs: Vec<&'static Source> = names.iter().copied().filter(|s| s.kind == Kind::Log && s.at != At::Journal).collect();
        let n_logs = logs.len().max(1);
        let turn = self.turn % n_logs;
        self.turn = self.turn.wrapping_add(1);
        let mut order: Vec<&'static Source> = prefer.iter().filter_map(|p| names.iter().copied().find(|s| s.name == *p)).collect();
        let rest: Vec<&'static Source> = names.iter().copied().filter(|s| s.at == At::Journal).collect();
        order.extend(rest);
        order.extend(names.iter().copied().filter(|s| s.kind == Kind::State));
        order.extend(logs.iter().cycle().skip(turn).take(logs.len()));
        let mut seen = std::collections::HashSet::new();
        order.retain(|s| seen.insert(s.name));
        // At most PER_FILE of each file while others wait (section 4); more of
        // one file only when it is the only one left with something to send.
        let mut left: Vec<&'static str> = Vec::new();
        for s in &order {
            if b.full() {
                b.more = true;
                break;
            }
            match s.kind {
                Kind::State => self.build_state(s, l, &mut b),
                Kind::Log => {
                    if self.build_log(s.name, l, &mut b, lim.per_file) {
                        left.push(s.name);
                    }
                }
            }
        }
        if let [only_left] = left[..]
            && !b.more
            && !b.full()
            && lim.per_file < lim.packed
        {
            if self.build_log(only_left, l, &mut b, lim.packed) {
                b.more = true;
            }
        } else if !left.is_empty() {
            b.more = true;
        }
        (b.out, b.more)
    }

    fn build_state(&mut self, s: &'static Source, l: &Look<'_>, b: &mut Batch) {
        let Some(path) = self.paths.of(s) else { return };
        let Ok(meta) = std::fs::metadata(&path) else { return };
        if !meta.is_file() || meta.len() == 0 || meta.len() > files::MAX_PART {
            return;
        }
        // Unchanged since the last look and already sent (or left out): not read again.
        let key = (meta.dev(), meta.ino(), meta.len(), meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec()), l.redactor.fingerprint());
        if let Some((k, sha)) = self.state_seen.get(s.name)
            && *k == key
            && let Some(f) = self.saved.files.get_mut(s.name)
            && (f.sent_sha.as_deref() == Some(sha) || f.skip_sha.as_deref() == Some(sha))
        {
            f.pending = None;
            return;
        }
        let Ok(raw) = std::fs::read(&path) else { return };
        let text = l.redactor.text(&raw);
        if text.is_empty() || text.len() as u64 > files::MAX_PART {
            return;
        }
        let sha = files::sha256_hex(&text);
        self.state_seen.insert(s.name, (key, sha.clone()));
        let f = self.file(s.name, Kind::State);
        if f.sent_sha.as_deref() == Some(&sha) || f.skip_sha.as_deref() == Some(&sha) {
            f.pending = None;
            return;
        }
        if f.skip_sha.is_some() {
            f.skip_sha = None;
        }
        let gen_no = match &f.pending {
            Some(p) if p.sha == sha => p.gen_no,
            _ => {
                // A new version: at most one every 5 minutes (the newest content
                // then). It waits for a later look, not for a loop that spins (a
                // clock put back counts as the time being up).
                if !b.lim.now && f.version_ms > 0 && l.now_ms >= f.version_ms && l.now_ms - f.version_ms < STATE_EVERY_MS {
                    return;
                }
                f.max_gen += 1;
                f.version_ms = l.now_ms;
                f.pending = Some(Pending { gen_no: f.max_gen, sha: sha.clone(), len: text.len() as u64, tries: 0 });
                let g = f.max_gen;
                self.allocated = true;
                g
            }
        };
        let packed = files::gzip(&text);
        if !b.fits(packed.len() as u64, text.len() as u64, b.lim.per_file) {
            b.more = true;
            return;
        }
        let boot = written_this_boot(&meta, l.now_ms).then(|| l.boot.to_string());
        let part = Part {
            name: s.name.to_string(),
            kind: Kind::State,
            gen_no,
            boot,
            from: 0,
            to: text.len() as u64,
            lost: false,
            sha256: sha,
            packed: packed.len() as u64,
        };
        b.push(Ready { part, packed, raw_end: 0, own: false });
    }

    /// Adds parts of a log within `cap` packed; true when it stopped at a limit
    /// (something may be left).
    fn build_log(&mut self, name: &str, l: &Look<'_>, b: &mut Batch, cap: u64) -> bool {
        let Some(f) = self.saved.files.get(name) else { return false };
        let mut used: u64 = b.out.iter().filter(|r| r.part.name == name).map(|r| r.part.packed).sum();
        let gens: Vec<usize> = (0..f.gens.len()).collect();
        let dir = self.paths.mutable.clone();
        for i in gens {
            loop {
                if b.full() || used >= cap {
                    return true;
                }
                let Some(g) = self.saved.files.get(name).map(|f| f.gens[i].clone()) else { return false };
                // Where this generation goes on: after its parts already in this upload.
                let (from, place, lost) = match b.out.iter().rev().find(|r| r.part.name == name && r.part.gen_no == g.gen_no) {
                    Some(r) => (r.part.to, r.raw_end, false),
                    None => match next_from(&g, &self.paths) {
                        Some(x) => x,
                        None => break,
                    },
                };
                let room = (cap - used).min(b.lim.packed - b.packed);
                let Some(r) = self.read_part(name, &g, from, place, lost, room, b, l, &dir) else {
                    // Nothing more fits in what is left of the room: stopped at a limit.
                    if room < NEARLY_FULL {
                        return true;
                    }
                    break;
                };
                used += r.part.packed;
                b.push(r);
            }
        }
        false
    }

    /// One part of `g` from `from` (at `place`), packed within `room`.
    #[allow(clippy::too_many_arguments)]
    fn read_part(
        &self,
        name: &str,
        g: &Gen,
        from: u64,
        place: u64,
        lost: bool,
        room: u64,
        b: &mut Batch,
        l: &Look<'_>,
        dir: &Path,
    ) -> Option<Ready> {
        let (path, redact) = match g.src {
            Src::Spool => (self.paths.spool_of(&g.boot)?.0, false),
            Src::File { dev, ino } => (find_inode(dir, name, dev, ino)?, true),
        };
        let mut file = File::open(&path).ok()?;
        let file_len = file.metadata().ok()?.len();
        // In a spool, offsets are places of the stream; the file holds them from `base`.
        let (skip_in_file, hard) = match g.src {
            Src::Spool => (g.base, g.base + file_len),
            Src::File { .. } => (0, g.end_raw.unwrap_or(file_len).min(file_len)),
        };
        let soft = g.boot_stop(place).unwrap_or(u64::MAX).min(hard);
        let ended = g.closed;
        if place >= hard || place < skip_in_file {
            return None;
        }
        let mut want = files::MAX_PART.min(files::MAX_UNPACKED - b.unpacked).min(room.saturating_mul(16)).max(1);
        for _ in 0..5 {
            let (text, raw_end) = read_lines(
                &mut file,
                place - skip_in_file,
                soft.saturating_sub(skip_in_file),
                hard - skip_in_file,
                want,
                ended,
                redact.then_some(l.redactor),
            )?;
            if text.is_empty() {
                return None;
            }
            let packed = files::gzip(&text);
            let plen = packed.len() as u64;
            if plen > room || !b.fits(plen, text.len() as u64, u64::MAX) {
                // Too large: fewer bytes (by the ratio seen, a little under).
                let fewer = (text.len() as u64).saturating_mul(room) / plen.max(1) * 9 / 10;
                if fewer == 0 || fewer >= want {
                    return None;
                }
                want = fewer;
                continue;
            }
            let raw_end = raw_end + skip_in_file;
            let own = name == LINK_LOG
                && match g.src {
                    Src::File { dev, ino } => l.own.iter().any(|&(d, i, a, z)| d == dev && i == ino && a <= place && raw_end <= z),
                    Src::Spool => false,
                };
            let part = Part {
                name: name.to_string(),
                kind: Kind::Log,
                gen_no: g.gen_no,
                boot: g.boot_at(place),
                from,
                to: from + text.len() as u64,
                lost,
                sha256: files::sha256_hex(&text),
                packed: plen,
            };
            return Some(Ready { part, packed, raw_end, own });
        }
        None
    }

    // ------------------------------------------------------------ answers

    /// Before an upload goes: the ends of its log parts become checkpoints, so
    /// a `confirmed` of an upload whose answer was lost (a resend that is
    /// shorter comes back `duplicate` with it) is found again exactly.
    pub(crate) fn sent(&mut self, sent: &[Ready]) {
        for r in sent.iter().filter(|r| r.part.kind == Kind::Log) {
            if let Some(g) = self.gen_of(&r.part.name, r.part.gen_no) {
                g.add_cp(r.part.to, r.raw_end);
            }
        }
    }

    /// A `200`: every part's answer (section 3).
    pub(crate) fn taken(&mut self, n: u64, sent: &[Ready], answers: &[FileAnswer]) {
        self.saved.n = self.saved.n.max(n);
        self.saved.fresh = false;
        // The ends of the parts sent are checkpoints first, so marks are found.
        for r in sent.iter().filter(|r| r.part.kind == Kind::Log) {
            if let Some(g) = self.gen_of(&r.part.name, r.part.gen_no) {
                g.add_cp(r.part.to, r.raw_end);
            }
        }
        let mut renumber: BTreeMap<String, u64> = BTreeMap::new();
        let mut remap: Vec<(String, u64, u64)> = Vec::new();
        for (r, a) in sent.iter().zip(answers) {
            let p = &r.part;
            if a.code == Code::OldGen {
                let newest = a.newest_gen.unwrap_or(0);
                let e = renumber.entry(p.name.clone()).or_insert(newest);
                *e = (*e).max(newest);
                continue;
            }
            if p.kind == Kind::State {
                let Some(f) = self.saved.files.get_mut(&p.name) else { continue };
                let Some(pending) = f.pending.as_mut().filter(|x| x.gen_no == p.gen_no) else { continue };
                match a.code {
                    Code::Ok | Code::Duplicate if a.confirmed >= p.to => {
                        f.sent_sha = Some(pending.sha.clone());
                        f.pending = None;
                    }
                    Code::BadPart => {
                        pending.tries += 1;
                        if pending.tries >= BAD_TRIES {
                            f.skip_sha = Some(pending.sha.clone());
                            f.pending = None;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            let Some(g) = self.gen_of(&p.name, p.gen_no) else { continue };
            if a.code == Code::BadPart {
                g.bad = if g.bad.0 == p.from { (p.from, g.bad.1 + 1) } else { (p.from, 1) };
                if g.bad.1 >= BAD_TRIES {
                    // The next part starts at the old `to`, with `lost`.
                    g.skip = Some((p.to, r.raw_end));
                    g.bad = (0, 0);
                }
            } else if matches!(a.code, Code::Ok | Code::Duplicate) {
                g.bad = (0, 0);
            }
            if g.confirmed != a.confirmed {
                if g.place(a.confirmed).is_some() {
                    set_mark(g, a.confirmed);
                } else {
                    remap.push((p.name.clone(), p.gen_no, a.confirmed));
                }
            }
        }
        for (name, gen_no, confirmed) in remap {
            self.remap(&name, gen_no, confirmed);
        }
        for (name, newest) in renumber {
            self.renumber(&name, newest);
        }
        self.drop_finished();
        self.compact_spools();
    }

    /// A `confirmed` the Pi has no place for (the rules changed, Sentry Mate was
    /// put back): never guessed; the rest goes as a new generation from the last
    /// checkpoint below it (the oldest text that may be unconfirmed).
    fn remap(&mut self, name: &str, gen_no: u64, confirmed: u64) {
        let Some(g) = self.gen_of(name, gen_no) else { return };
        let below = g.cps.iter().rev().find(|(o, _)| *o < confirmed).map_or(g.base, |c| c.1);
        let below = if confirmed == 0 { g.base } else { below };
        let old = g.clone();
        g.confirmed = confirmed;
        g.closed = true;
        g.end_raw = Some(below);
        g.cps.clear();
        let fp = old.fp.clone();
        let ng = self.new_gen(name, old.src, below, &old.boot, &fp);
        ng.closed = old.closed;
        ng.end_raw = old.end_raw;
        ng.boots = old.boots;
        ng.seen = old.seen;
        // (the old one counts as finished: nothing of its text is missing from the new one)
        if let Some(g) = self.gen_of(name, gen_no) {
            g.src = Src::File { dev: 0, ino: 0 };
            g.closed = true;
        }
        if let Some(f) = self.saved.files.get_mut(name) {
            f.gens.retain(|g| g.gen_no != gen_no);
        }
    }

    /// `old_gen` (section 3) or a Pi that lost its marks (`409` `gens`): every
    /// generation of the name that is not confirmed to its end gets a new number
    /// above `newest`, in the same order, and is sent from 0.
    pub(crate) fn renumber(&mut self, name: &str, newest: u64) {
        let Some(f) = self.saved.files.get_mut(name) else { return };
        let mut next = newest.max(f.max_gen) + 1;
        if f.kind == Kind::State.as_str() {
            if let Some(p) = &mut f.pending {
                p.gen_no = next;
                next += 1;
            }
            f.max_gen = next - 1;
            self.allocated = true;
            return;
        }
        f.gens.sort_by_key(|g| g.gen_no);
        for g in &mut f.gens {
            g.gen_no = next;
            next += 1;
            reset_to_start(g);
        }
        f.max_gen = next - 1;
        self.allocated = true;
    }

    /// `409 old_upload`: the counter goes on from `last_n`; a Pi that lost its
    /// marks also begins every file named in `gens` above the number given there.
    pub(crate) fn old_upload(&mut self, last_n: u64, gens: &BTreeMap<String, u64>) {
        if self.saved.fresh {
            for (name, newest) in gens {
                if self.saved.files.contains_key(name) {
                    self.renumber(name, *newest);
                } else if let Some(s) = source(name) {
                    // Nothing of it here yet: its first generation comes above.
                    let f = self.file(s.name, s.kind);
                    f.max_gen = f.max_gen.max(*newest);
                }
            }
        }
        self.saved.n = last_n;
        self.saved.fresh = false;
    }

    /// An upload that was answered with a refusal: each state version in it
    /// counts one try (three in a row: skipped until the content changes).
    pub(crate) fn refused(&mut self, sent: &[Ready]) {
        for r in sent.iter().filter(|r| r.part.kind == Kind::State) {
            if let Some(f) = self.saved.files.get_mut(&r.part.name)
                && let Some(p) = f.pending.as_mut().filter(|p| p.gen_no == r.part.gen_no)
            {
                p.tries += 1;
                if p.tries >= BAD_TRIES {
                    f.skip_sha = Some(p.sha.clone());
                    f.pending = None;
                }
            }
        }
    }

    fn gen_of(&mut self, name: &str, gen_no: u64) -> Option<&mut Gen> {
        self.saved.files.get_mut(name)?.gens.iter_mut().find(|g| g.gen_no == gen_no)
    }

    /// Spools drop their confirmed start.
    fn compact_spools(&mut self) {
        let paths = self.paths.clone();
        if let Some(f) = self.saved.files.get_mut("journal.log") {
            for g in f.gens.iter_mut() {
                if g.confirmed >= g.base + SPOOL_COMPACT {
                    let _ = cut_spool(&paths, g, g.confirmed);
                    self.allocated = true;
                }
            }
        }
    }

    /// Whether anything is unsent, besides the uploader's own lines.
    #[cfg(test)]
    pub(crate) fn gens(&self, name: &str) -> Vec<Gen> {
        self.saved.files.get(name).map(|f| f.gens.clone()).unwrap_or_default()
    }
}

/// Back to the start of the generation (another Sentry Mate, or a new number).
fn reset_to_start(g: &mut Gen) {
    g.confirmed = 0;
    g.cps.clear();
    g.skip = None;
    g.bad = (0, 0);
}

/// The mark moves to `c` (also down: Sentry Mate was put back); checkpoints
/// below it are no longer needed.
fn set_mark(g: &mut Gen, c: u64) {
    let place = g.place(c).unwrap_or(g.base);
    g.confirmed = c;
    if g.src != Src::Spool && c > 0 {
        g.cps.retain(|(o, _)| *o >= c);
        if g.cps.first().is_none_or(|x| x.0 != c) {
            g.cps.insert(0, (c, place));
        }
    }
    if g.skip.is_some_and(|(o, _)| o <= c) {
        g.skip = None;
    }
}

/// Where a generation goes on: (offset, place, lost).
fn next_from(g: &Gen, paths: &Paths) -> Option<(u64, u64, bool)> {
    if let Some((o, r)) = g.skip
        && o > g.confirmed
    {
        return Some((o, r, true));
    }
    if g.src == Src::Spool {
        // The spool no longer has what came before its base: from there, `lost`.
        let _ = paths;
        if g.confirmed < g.base {
            return Some((g.base, g.base, true));
        }
        return Some((g.confirmed, g.confirmed, g.confirmed == 0 && g.lost_first));
    }
    let place = g.place(g.confirmed)?;
    Some((g.confirmed, place, g.confirmed == 0 && g.lost_first))
}

struct Batch {
    out: Vec<Ready>,
    packed: u64,
    unpacked: u64,
    more: bool,
    lim: Limits,
}

impl Batch {
    fn full(&self) -> bool {
        self.out.len() >= files::MAX_PARTS || self.packed >= self.lim.packed || self.unpacked >= files::MAX_UNPACKED
    }

    fn fits(&self, packed: u64, unpacked: u64, cap: u64) -> bool {
        self.out.len() < files::MAX_PARTS
            && self.packed + packed <= self.lim.packed
            && packed <= cap
            && self.unpacked + unpacked <= files::MAX_UNPACKED
    }

    fn push(&mut self, r: Ready) {
        self.packed += r.part.packed;
        self.unpacked += r.part.to - r.part.from;
        self.out.push(r);
    }
}

/// Whole lines from `from`, redacted, at most about `want` bytes of text. No
/// line starting at or after `soft` (a new boot) is taken, and nothing at or
/// after `hard` (the end of the generation in this file). A last line without
/// its line feed is taken only when the generation `ended` or it is over
/// 64 KiB (then 64 KiB of it). Returns the text and the place after it.
#[allow(clippy::too_many_arguments)]
fn read_lines(
    file: &mut File,
    from: u64,
    soft: u64,
    hard: u64,
    want: u64,
    ended: bool,
    redactor: Option<&Redactor>,
) -> Option<(Vec<u8>, u64)> {
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut out = Vec::new();
    let mut at = from;
    let mut carry: Vec<u8> = Vec::new();
    let mut piece = vec![0u8; READ_PIECE];
    let push = |line: &[u8], out: &mut Vec<u8>| match redactor {
        Some(r) => out.extend_from_slice(&r.line(line)),
        None => out.extend_from_slice(line),
    };
    let mut eof = false;
    loop {
        let mut start = 0;
        while let Some(p) = carry[start..].iter().position(|b| *b == b'\n') {
            if at >= soft {
                return Some((out, at));
            }
            let line = &carry[start..start + p + 1];
            let before = out.len();
            push(line, &mut out);
            if out.len() as u64 > want && before > 0 {
                out.truncate(before);
                return Some((out, at));
            }
            at += line.len() as u64;
            start += p + 1;
            if out.len() as u64 >= want {
                return Some((out, at));
            }
        }
        carry.drain(..start);
        if carry.len() > LONG_LINE && at < soft {
            // A line longer than 64 KiB goes in pieces of at most 64 KiB, cut
            // where no secret or match of a rule is split (else half of it
            // would go out on each side).
            let cut = redactor.map_or(LONG_LINE, |r| r.safe_cut(&carry, LONG_LINE));
            let line: Vec<u8> = carry.drain(..cut).collect();
            push(&line, &mut out);
            at += line.len() as u64;
            if out.len() as u64 >= want {
                return Some((out, at));
            }
            continue;
        }
        if eof {
            break;
        }
        let left = hard.saturating_sub(at + carry.len() as u64);
        let n = if left == 0 { 0 } else { file.read(&mut piece[..(left.min(READ_PIECE as u64)) as usize]).ok()? };
        if n == 0 {
            eof = true;
            continue;
        }
        carry.extend_from_slice(&piece[..n]);
    }
    if ended && !carry.is_empty() && at < soft {
        push(&carry, &mut out);
        at += carry.len() as u64;
    }
    Some((out, at))
}

/// The file `name` or a sibling of it (`name.1`, …) with this inode.
fn find_inode(dir: &Path, name: &str, dev: u64, ino: u64) -> Option<PathBuf> {
    if dev == 0 && ino == 0 {
        return None;
    }
    let main = dir.join(name);
    if stat(&main).is_some_and(|s| s.0 == dev && s.1 == ino) {
        return Some(main);
    }
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let fname = e.file_name();
        let Some(f) = fname.to_str() else { continue };
        if f != name && f.starts_with(name) {
            let p = e.path();
            if stat(&p).is_some_and(|s| s.0 == dev && s.1 == ino) {
                return Some(p);
            }
        }
    }
    None
}

/// The place of kernel.log's boot line at or after `from` (a line start),
/// read in pieces.
fn find_mark(path: &Path, from: u64, to: u64) -> Option<u64> {
    let mut f = File::open(path).ok()?;
    f.seek(SeekFrom::Start(from)).ok()?;
    let mut needle = b"\n".to_vec();
    needle.extend_from_slice(KERNEL_BOOT_MARK);
    // `from` is a line start: as if a line feed came just before it.
    let mut hay: Vec<u8> = b"\n".to_vec();
    let mut hay_start = from.wrapping_sub(1);
    let mut at = from;
    let mut piece = vec![0u8; READ_PIECE];
    while at < to {
        let n = f.read(&mut piece[..(to - at).min(READ_PIECE as u64) as usize]).ok()?;
        if n == 0 {
            break;
        }
        hay.extend_from_slice(&piece[..n]);
        at += n as u64;
        if let Some(p) = hay.windows(needle.len()).position(|w| w == needle) {
            return Some(hay_start.wrapping_add(p as u64 + 1));
        }
        let keep = (needle.len() - 1).min(hay.len());
        let drop = hay.len() - keep;
        hay.drain(..drop);
        hay_start = hay_start.wrapping_add(drop as u64);
    }
    None
}

/// Drops the spool's bytes before the stream offset `at`: they are copied
/// in pieces into `<boot>.<at>.log` (temporary file, fsync, rename), then the
/// old file goes. The base moves with the file name.
fn cut_spool(paths: &Paths, g: &mut Gen, at: u64) -> std::io::Result<()> {
    let Some((old, base)) = paths.spool_of(&g.boot) else { return Ok(()) };
    g.base = base;
    if at <= base {
        return Ok(());
    }
    let mut src = File::open(&old)?;
    src.seek(SeekFrom::Start(at - base))?;
    let new = paths.spool_at(&g.boot, at);
    let tmp = new.with_extension("tmp");
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut dst = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
    }
    std::fs::rename(&tmp, &new)?;
    if let Some(dir) = new.parent()
        && let Ok(d) = File::open(dir)
    {
        let _ = d.sync_all();
    }
    let _ = std::fs::remove_file(&old);
    g.base = at;
    Ok(())
}

/// Whether a file was written in this boot (its time after the boot's start).
fn written_this_boot(meta: &std::fs::Metadata, now_ms: u64) -> bool {
    let up_ms = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|t| t.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()))
        .map_or(0, |s| (s * 1000.0) as u64);
    let mtime_ms = (meta.mtime().max(0) as u64) * 1000;
    up_ms > 0 && mtime_ms + 2000 >= now_ms.saturating_sub(up_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_over_the_cap_keep_the_mark_and_the_newest() {
        let mut g = Gen {
            gen_no: 1,
            src: Src::File { dev: 1, ino: 2 },
            boot: String::new(),
            base: 0,
            confirmed: 0,
            cps: Vec::new(),
            closed: false,
            end_raw: None,
            lost_first: false,
            skip: None,
            bad: (0, 0),
            boots: Vec::new(),
            seen: 0,
            fp: String::new(),
        };
        set_mark(&mut g, 0);
        g.add_cp(10, 10);
        set_mark(&mut g, 10);
        for i in 1..=300u64 {
            g.add_cp(10 + i * 10, 10 + i * 10);
        }
        assert_eq!(g.cps.len(), MAX_CPS);
        assert_eq!(g.cps[0], (10, 10), "the mark stays");
        assert_eq!(g.cps.last(), Some(&(3010, 3010)), "the newest (highest) stay");
        assert_eq!(g.place(3010), Some(3010));
    }
}
