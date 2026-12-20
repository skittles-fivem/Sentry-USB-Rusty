//! Runs the crate against the shared, normative vectors of the contract
//! (`crates/carlink/vectors/*.json`, copied unchanged from the Sentry Mate commit
//! in `vectors/SOURCE`, I.8) and the Pi's own extra cases (`vectors/pi-extra/`).
//!
//! Every case is `{name, op, in, out}` (`vectors/README.md` "Format"): the op is
//! run here on the Pi's implementation with `in` and the whole result is compared
//! with `out`. The only keys left out are the informative ones the README names
//! (`message`, `field`/`why`, `hashed_hex`, `hmac_msg_hex`, `legacy_verify_accepts`) when the
//! case or this runner does not have them, and the `verb` keys of Q100 (`can`,
//! `evidence`, `was`, `args[].rule`). Every op of every file is run; there is no
//! skipped case.
//!
//! The `pi-extra/` cases are compared exactly, informative keys included,
//! as Sentry Mate's runner compares them.
//!
//! Copy checks (Q99, v1.3): `vectors_match_sha256sums` checks every copied file
//! against Sentry Mate's own `vectors/SHA256SUMS` (which travels with the files,
//! so it shows the copy is whole), and `vectors_match_source` checks them, and
//! `SHA256SUMS` itself, against the committed manifest `tests/vectors.sha256`,
//! which also names the `SOURCE` commit. That the copy is Sentry Mate's at that
//! commit is checked online by `tools/check-carlink-vectors.sh`.

#![allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)]

#[path = "vectors_ops/mod.rs"]
mod ops;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value as J;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vectors")
}

/// The 11 shared files and their case counts (1,628 in all, `vectors/README.md`;
/// `pi-logs.json` is the contract `docs/sentry-usb-logs.md`).
const FILES: &[(&str, usize)] = &[
    ("fp.json", 74),
    ("hash.json", 16),
    ("encoding.json", 232),
    ("envelope.json", 89),
    ("registry.json", 588),
    ("park.json", 106),
    ("cc.json", 38),
    ("sched.json", 131),
    ("log.json", 25),
    ("checks.json", 122),
    ("pi-logs.json", 207),
];

/// Keys the README calls informative: compared only when both the case and the op have them.
const INFORMATIVE: &[&str] = &["message", "field", "why", "hashed_hex", "hmac_msg_hex", "legacy_verify_accepts"];

/// The `verb` op's keys that only describe Sentry Mate (`vectors/README.md`
/// "Informative keys", v1.3, Q100).
const SM_ONLY_VERB_KEYS: &[&str] = &["can", "evidence", "was"];

/// `exact` (the `pi-extra/` cases): nothing is left out, since Sentry Mate
/// runs those cases with a whole-object compare (`pi_extra_vectors_pass`), so
/// each `out` must carry every key both implementations produce.
fn comparable(op: &str, got: &J, want: &J, exact: bool) -> (J, J) {
    let (mut g, mut w) = (got.clone(), want.clone());
    if exact {
        return (g, w);
    }
    if let (Some(go), Some(wo)) = (g.as_object_mut(), w.as_object_mut()) {
        for k in INFORMATIVE {
            if !go.contains_key(*k) || !wo.contains_key(*k) {
                wo.remove(*k);
                go.remove(*k);
            }
        }
        if op == "verb" {
            for k in SM_ONLY_VERB_KEYS {
                wo.remove(*k);
                go.remove(*k);
            }
            if let Some(args) = wo.get_mut("args").and_then(J::as_array_mut) {
                for a in args {
                    if let Some(a) = a.as_object_mut() {
                        a.remove("rule");
                    }
                }
            }
        }
    }
    (g, w)
}

/// Runs every case of one file; returns (passed, failures).
fn run_file(path: &Path, exact: bool) -> (usize, usize, Vec<String>) {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let v: J = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let cases = v["cases"].as_array().unwrap_or_else(|| panic!("{}: no cases", path.display()));
    let mut names = std::collections::BTreeSet::new();
    let (mut pass, mut fails) = (0, Vec::new());
    for c in cases {
        let name = c["name"].as_str().unwrap();
        assert!(names.insert(name.to_string()), "{}: case name {name} twice", path.display());
        let op = c["op"].as_str().unwrap();
        let got = std::panic::catch_unwind(|| ops::run(op, &c["in"]))
            .unwrap_or_else(|_| serde_json::json!({"panicked": true}));
        let (g, w) = comparable(op, &got, &c["out"], exact);
        if g == w {
            pass += 1;
        } else {
            let cut = |v: &J| {
                let t = v.to_string();
                if t.len() > 400 { format!("{}…", &t[..t.char_indices().nth(400).map_or(t.len(), |x| x.0)]) } else { t }
            };
            let file = path.file_name().unwrap().to_string_lossy();
            fails.push(format!("{file} / {name} [{op}]\n    in:   {}\n    want: {}\n    got:  {}", cut(&c["in"]), cut(&w), cut(&g)));
        }
    }
    (cases.len(), pass, fails)
}

fn report(results: &[(String, usize, usize, Vec<String>)]) -> bool {
    let mut ok = true;
    for (name, total, pass, fails) in results {
        eprintln!("{name}: {pass}/{total} passed");
        for f in fails.iter().take(40) {
            eprintln!("  FAIL {f}");
        }
        if fails.len() > 40 {
            eprintln!("  ... and {} more", fails.len() - 40);
        }
        ok &= fails.is_empty();
    }
    ok
}

#[test]
fn shared_vectors_pass() {
    let mut results = Vec::new();
    let mut total = 0;
    for (name, count) in FILES {
        let (n, pass, fails) = run_file(&dir().join(name), false);
        assert_eq!(n, *count, "{name}: case count");
        total += n;
        results.push((name.to_string(), n, pass, fails));
    }
    assert_eq!(total, 1628);
    assert!(report(&results), "some shared vectors fail (see above)");
}

#[test]
fn pi_extra_vectors_pass() {
    let paths = pi_extra_paths();
    assert!(!paths.is_empty(), "pi-extra has no case files");
    let mut results = Vec::new();
    for p in paths {
        let (n, pass, fails) = run_file(&p, true);
        assert!(n > 0, "{}: no cases", p.display());
        let v: J = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        for k in ["file", "contract", "sections", "about", "fixtures", "cases"] {
            assert!(v.get(k).is_some(), "{}: no `{k}`", p.display());
        }
        results.push((p.file_name().unwrap().to_string_lossy().into_owned(), n, pass, fails));
    }
    assert!(report(&results), "some pi-extra vectors fail (see above)");
}

/// The Pi's own output for every `pi-extra/` case, written to the file named by
/// `CARLINK_PI_EXTRA_DUMP` (a helper for regenerating the cases' `out`; run
/// with `--ignored`). Writes nothing without the variable.
#[test]
#[ignore = "writes only with CARLINK_PI_EXTRA_DUMP=<file>"]
fn dump_pi_extra_outputs() {
    let Some(target) = std::env::var_os("CARLINK_PI_EXTRA_DUMP") else { return };
    let mut all = Vec::new();
    for p in pi_extra_paths() {
        let v: J = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let file = p.file_name().unwrap().to_string_lossy().into_owned();
        for c in v["cases"].as_array().unwrap() {
            let got = ops::run(c["op"].as_str().unwrap(), &c["in"]);
            all.push(serde_json::json!({"file": file, "name": c["name"], "got": got}));
        }
    }
    std::fs::write(target, serde_json::to_vec_pretty(&all).unwrap()).unwrap();
}

fn pi_extra_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir().join("pi-extra"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    paths
}

// ------------------------------------------------------------ copy checks (Q99)

const MANIFEST: &str = "tests/vectors.sha256";

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest as _;
    sentryusb_carlink::encoding::hex_lower(&sha2::Sha256::digest(b))
}

/// The copied files: everything in `vectors/` except `SOURCE` and `pi-extra/`.
fn copied_files() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dir()).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "SOURCE" || name == "pi-extra" {
            continue;
        }
        assert!(e.file_type().unwrap().is_file(), "vectors/{name}: not a file (only SOURCE and pi-extra/ may be added)");
        out.insert(name, sha256_hex(&std::fs::read(e.path()).unwrap()));
    }
    out
}

fn source_commit() -> String {
    let s = std::fs::read_to_string(dir().join("SOURCE")).unwrap();
    let s = s.trim_end_matches('\n');
    assert!(s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "SOURCE: {s:?}");
    s.to_string()
}

fn manifest_text() -> String {
    let mut t = format!("source {}\n", source_commit());
    for (name, h) in copied_files() {
        t.push_str(&format!("{h}  {name}\n"));
    }
    t
}

/// The copied vector files (`SHA256SUMS` included) equal the copy recorded in
/// `tests/vectors.sha256`: the same `SOURCE` commit, the same files (none added,
/// none missing), the same bytes. `SOURCE` and `pi-extra/` are not checked (I.8).
#[test]
fn vectors_match_source() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(MANIFEST);
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{MANIFEST}: {e}"));
    let got = manifest_text();
    assert_eq!(
        got, want,
        "vectors/ differs from the copy recorded in {MANIFEST}. The copied files must never be edited; after \
         re-copying from Sentry Mate, run CARLINK_VECTORS_MANIFEST=1 cargo test -p sentryusb-carlink --test vectors \
         -- --ignored write_manifest"
    );
}

/// Sentry Mate's `SHA256SUMS` (B.1a, Q99): `sha256sum` lines for `README.md` and
/// every `.json` file of the folder (not itself, not `pi-extra/`). Every copied
/// file must be listed exactly once with its hash, and nothing else may be listed.
#[test]
fn vectors_match_sha256sums() {
    let text = std::fs::read_to_string(dir().join("SHA256SUMS")).expect("vectors/SHA256SUMS is missing (v1.3 copies it)");
    let mut listed = BTreeMap::new();
    for line in text.lines() {
        let (h, name) = line.split_once("  ").unwrap_or_else(|| panic!("SHA256SUMS: bad line {line:?}"));
        assert!(h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "SHA256SUMS: bad hash {line:?}");
        assert!(!name.contains('/') && name != "SHA256SUMS" && name != "SOURCE", "SHA256SUMS lists {name}");
        assert!(listed.insert(name.to_string(), h.to_string()).is_none(), "SHA256SUMS lists {name} twice");
    }
    assert!(text.ends_with('\n'), "SHA256SUMS: no final newline");
    let mut files = copied_files();
    assert!(files.remove("SHA256SUMS").is_some());
    assert!(files.contains_key("README.md") && files.len() == FILES.len() + 1, "copied files: {:?}", files.keys());
    assert_eq!(
        files, listed,
        "the copied vector files differ from vectors/SHA256SUMS: the copy is not whole or was edited; copy the folder \
         again from the Sentry Mate commit in vectors/SOURCE"
    );
}

/// Writes `tests/vectors.sha256` (only with `CARLINK_VECTORS_MANIFEST=1`, after a re-copy).
#[test]
#[ignore]
fn write_manifest() {
    if std::env::var("CARLINK_VECTORS_MANIFEST").as_deref() != Ok("1") {
        return;
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(MANIFEST);
    std::fs::write(path, manifest_text()).unwrap();
}
