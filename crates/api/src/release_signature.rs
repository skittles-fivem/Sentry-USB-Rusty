//! Post-quantum release signatures, checked before an update installs.
//!
//! When this build carries a release public key (`SENTRYUSB_RELEASE_PUBKEY`
//! at compile time, from the repository variable of the same name), every
//! update must come with `SHA256SUMS` and `SHA256SUMS.sig` signed by that
//! key with both Ed25519 and ML-DSA-65 (crates/pqc/src/sign.rs), and every
//! file it installs must match the signed list: the programs by their
//! release names, the release's scripts as `src/<path>`. An unsigned,
//! differently signed or altered release isn't installed.
//!
//! A build without a key behaves as before (GitHub's own checksums only).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sentryusb_pqc::sign::{self, Manifest};

/// The release public key compiled into this build, if any.
pub fn release_key() -> Option<&'static str> {
    option_env!("SENTRYUSB_RELEASE_PUBKEY").map(str::trim).filter(|k| !k.is_empty())
}

/// For the version/status page.
pub fn status() -> serde_json::Value {
    match release_key() {
        Some(k) => serde_json::json!({
            "enforced": true,
            "key_id": sign::key_id(k).ok(),
            "algorithms": ["Ed25519", "ML-DSA-65"],
        }),
        None => serde_json::json!({ "enforced": false }),
    }
}

const MANIFEST: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.sig";

/// Download and check a release's signed file list. `Ok(None)` when this
/// build doesn't enforce signatures. `dir` is a writable scratch directory.
pub async fn fetch(
    repo: &str,
    release: Option<&crate::release_download::Release>,
    tag: Option<&str>,
    dir: &Path,
) -> Result<Option<Manifest>> {
    let Some(key) = release_key() else {
        tracing::info!("[release-signature] this build has no release key; signatures not checked");
        return Ok(None);
    };
    let source = |name: &str| match release {
        Some(r) => r.source(repo, name),
        None => Some(crate::release_download::Source::release_link(repo, tag, name)),
    };
    let unsigned = || anyhow::anyhow!(
        "This release isn't signed (it has no {MANIFEST}/{SIGNATURE}), and this Pi only installs releases signed with its release key"
    );
    std::fs::create_dir_all(dir)?;
    let manifest_path = dir.join(MANIFEST);
    let sig_path = dir.join(SIGNATURE);
    for (name, path) in [(MANIFEST, &manifest_path), (SIGNATURE, &sig_path)] {
        let src = source(name).ok_or_else(unsigned)?;
        crate::release_download::download(&src, path, &|_| {}, &mut |_, _| {})
            .await
            .map_err(|e| match e {
                crate::release_download::FetchError::NotFound => unsigned(),
                e => anyhow::anyhow!("Couldn't download the release signature: {}", e.sentence()),
            })?;
    }
    let manifest = std::fs::read(&manifest_path)?;
    let signature = std::fs::read_to_string(&sig_path)?;
    let _ = std::fs::remove_file(&manifest_path);
    let _ = std::fs::remove_file(&sig_path);
    sign::verify(key, &manifest, &signature)
        .map_err(|e| anyhow::anyhow!("The release signature check failed: {e}. The update wasn't installed"))?;
    let parsed = Manifest::parse(&String::from_utf8_lossy(&manifest))
        .map_err(|e| anyhow::anyhow!("The release's signed file list is malformed: {e}"))?;
    tracing::info!(
        "[release-signature] {} is signed by key {} (Ed25519 + ML-DSA-65), {} files listed",
        tag.unwrap_or("release"),
        sign::key_id(key).unwrap_or_default(),
        parsed.0.len()
    );
    Ok(Some(parsed))
}

/// Check a downloaded file against the signed list (no-op without one).
pub fn check_file(manifest: Option<&Manifest>, name: &str, path: &Path) -> Result<()> {
    let Some(m) = manifest else { return Ok(()) };
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    m.check(name, &bytes).map_err(|e| anyhow::anyhow!("{e}; the update wasn't installed"))
}

/// Check every file extracted under `root` (e.g. `run/…`, `setup/…`) against
/// the signed list's `src/<path>` entries. Returns how many were checked.
pub fn check_tree(manifest: Option<&Manifest>, root: &Path, subdirs: &[&str]) -> Result<usize> {
    let Some(m) = manifest else { return Ok(0) };
    let mut checked = 0;
    let mut stack: Vec<PathBuf> = subdirs.iter().map(|d| root.join(d)).filter(|p| p.exists()).collect();
    while let Some(p) = stack.pop() {
        if p.is_dir() {
            for e in std::fs::read_dir(&p)? {
                stack.push(e?.path());
            }
        } else if p.is_file() {
            let rel = p.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            let bytes = std::fs::read(&p)?;
            m.check(&format!("src/{rel}"), &bytes).map_err(|e| anyhow::anyhow!("{e}; the update wasn't installed"))?;
            checked += 1;
        }
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_for(files: &[(&str, &[u8])]) -> Manifest {
        let text: String = files
            .iter()
            .map(|(n, b)| {
                let h: String = ring::digest::digest(&ring::digest::SHA256, b).as_ref().iter().map(|x| format!("{x:02x}")).collect();
                format!("{h}  {n}\n")
            })
            .collect();
        Manifest::parse(&text).unwrap()
    }

    #[test]
    fn files_must_match_the_signed_list() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("bin");
        std::fs::write(&f, b"program").unwrap();
        let m = manifest_for(&[("sentryusb-linux-arm64-a72", b"program")]);
        check_file(Some(&m), "sentryusb-linux-arm64-a72", &f).unwrap();
        std::fs::write(&f, b"tampered").unwrap();
        assert!(check_file(Some(&m), "sentryusb-linux-arm64-a72", &f).is_err());
        assert!(check_file(Some(&m), "not-listed", &f).is_err());
        // Without a signed list (signatures not enforced) nothing is checked.
        check_file(None, "anything", &f).unwrap();
    }

    #[test]
    fn extracted_scripts_are_checked_as_src_paths() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("run/cifs_archive")).unwrap();
        std::fs::create_dir_all(d.path().join("setup/pi")).unwrap();
        std::fs::write(d.path().join("run/archiveloop"), b"loop").unwrap();
        std::fs::write(d.path().join("run/cifs_archive/archive-clips.sh"), b"clips").unwrap();
        std::fs::write(d.path().join("setup/pi/apply-runtime-patches.sh"), b"patches").unwrap();
        let m = manifest_for(&[
            ("src/run/archiveloop", b"loop"),
            ("src/run/cifs_archive/archive-clips.sh", b"clips"),
            ("src/setup/pi/apply-runtime-patches.sh", b"patches"),
        ]);
        assert_eq!(check_tree(Some(&m), d.path(), &["run", "setup"]).unwrap(), 3);
        std::fs::write(d.path().join("run/archiveloop"), b"evil").unwrap();
        assert!(check_tree(Some(&m), d.path(), &["run", "setup"]).is_err());
        assert_eq!(check_tree(None, d.path(), &["run"]).unwrap(), 0);
    }

    #[test]
    fn builds_without_a_key_report_not_enforced() {
        if release_key().is_none() {
            assert_eq!(status()["enforced"], false);
        }
    }
}
