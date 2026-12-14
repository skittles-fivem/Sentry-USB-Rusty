//! Crash-safe file helpers. Every whole-file write in this crate goes through
//! [`write_atomic`]; the D.8 log is the one append-only file.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// fsync a directory so a rename or create inside it is durable.
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// fsync the directory that holds `path`.
pub fn fsync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => fsync_dir(p),
        _ => fsync_dir(Path::new(".")),
    }
}

/// Replace `dir/name` with `bytes`: a temp file in the same directory
/// (O_EXCL, `mode`), write, fsync, rename over the target, fsync the directory.
/// `name` must be a plain file name (no `/`).
pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8], mode: u32) -> io::Result<()> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad state file name"));
    }
    let tmp = dir.join(format!(".{name}.tmp"));
    // A stale temp file from a crash is ours to remove.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut f = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
    let res = (|| {
        f.write_all(bytes)?;
        f.sync_all()
    })();
    drop(f);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, dir.join(name))?;
    fsync_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    #[test]
    fn atomic_write_replaces_with_mode() {
        let d = tempfile::tempdir().unwrap();
        write_atomic(d.path(), "a.json", b"one", 0o600).unwrap();
        write_atomic(d.path(), "a.json", b"two", 0o600).unwrap();
        assert_eq!(std::fs::read(d.path().join("a.json")).unwrap(), b"two");
        assert_eq!(std::fs::metadata(d.path().join("a.json")).unwrap().mode() & 0o777, 0o600);
        assert!(!d.path().join(".a.json.tmp").exists());
        assert!(write_atomic(d.path(), "../x", b"", 0o600).is_err());
    }
}
