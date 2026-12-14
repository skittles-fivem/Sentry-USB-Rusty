//! Runs the runtime-patches helper: its output goes to the update log line by
//! line, and on a timeout everything it started is stopped with it.
//!
//! Killing only the script left its `sync` or `mount` running, which could
//! change the root mount after the caller had moved on.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// How long the helper may take. Normally it needs a few seconds; its own
/// limits (a stalled download, a busy service manager right after a start)
/// add up to more than the 30 s older programs allowed, which cut off the
/// last patches. The caller's stuck-guard hold has to cover this.
const TIMEOUT: Duration = Duration::from_secs(120);
/// Between asking its processes to stop and killing them.
const GRACE: Duration = Duration::from_secs(3);
/// Lines of error output kept for the error message.
const ERROR_LINES: usize = 40;

/// Runs the helper at `path` and logs what it prints.
pub async fn run(path: &str) -> Result<()> {
    crate::update_log::line("patches", &format!("Running {path}"));
    run_in_group(TIMEOUT, GRACE, path, &[], |line| crate::update_log::line("patches", line)).await
}

/// A process group, killed when dropped before [`Group::done`]: a cancelled
/// caller must not leave the helper's children behind either.
struct Group(Option<i32>);

impl Group {
    fn signal(&self, signal: i32) {
        if let Some(id) = self.0 {
            // SAFETY: a plain syscall; a group that is gone answers ESRCH.
            unsafe { libc::killpg(id, signal) };
        }
    }

    fn done(&mut self) {
        self.0 = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

async fn read_lines(from: impl AsyncRead + Unpin, is_error: bool, tx: mpsc::Sender<(bool, String)>) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    // Bytes, not `lines()`: that stops at the first invalid UTF-8.
    while matches!(from.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
        if tx.send((is_error, String::from_utf8_lossy(&line).trim_end().to_string())).await.is_err() {
            return;
        }
        line.clear();
    }
}

async fn run_in_group(
    timeout: Duration, grace: Duration, name: &str, args: &[&str], mut on_line: impl FnMut(&str),
) -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let mut command = std::process::Command::new(name);
    command.args(args).process_group(0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command).kill_on_drop(true).spawn().context("failed to execute command")?;
    let mut group = Group(child.id().and_then(|id| i32::try_from(id).ok()));

    let (tx, mut rx) = mpsc::channel(64);
    let mut readers = tokio::task::JoinSet::new();
    if let Some(out) = child.stdout.take() {
        readers.spawn(read_lines(out, false, tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        readers.spawn(read_lines(err, true, tx.clone()));
    }
    drop(tx);

    let mut errors: VecDeque<String> = VecDeque::new();
    let mut take = |(is_error, line): (bool, String)| {
        on_line(&line);
        if is_error {
            if errors.len() == ERROR_LINES {
                errors.pop_front();
            }
            errors.push_back(line);
        }
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        tokio::select! {
            Some(line) = rx.recv() => take(line),
            status = child.wait() => break Some(status),
            () = tokio::time::sleep_until(deadline) => break None,
        }
    };
    if status.is_none() {
        group.signal(libc::SIGTERM);
        let _ = tokio::time::timeout(grace, child.wait()).await;
        group.signal(libc::SIGKILL);
        // Not forever: a process stuck on the card cannot be killed at all.
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    group.done();
    // What was printed last. Bounded: something left running on purpose can
    // keep the pipe open.
    let drain = Instant::now() + Duration::from_secs(1);
    while let Ok(Some(line)) = tokio::time::timeout_at(drain, rx.recv()).await {
        take(line);
    }

    let stderr = errors.into_iter().collect::<Vec<_>>().join("\n");
    match status {
        None => bail!("command timed out after {timeout:?}"),
        Some(Err(e)) => bail!("failed to execute command: {e}"),
        Some(Ok(status)) if status.success() => Ok(()),
        Some(Ok(status)) => Err(sentryusb_shell::CommandError {
            code: status.code(), stderr: sentryusb_shell::clean_stderr(&stderr),
        }.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alive(pid: i32) -> bool {
        // A killed orphan can stay a zombie for a moment; that counts as gone.
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| !s.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')))
    }

    async fn gone(pids: &[i32]) -> bool {
        for _ in 0..200 {
            if !pids.iter().any(|p| alive(*p)) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[tokio::test]
    async fn output_is_handed_on_in_lines_and_failures_keep_their_error() {
        let mut seen = Vec::new();
        run_in_group(secs(20), secs(1), "bash", &["-c", "echo one; printf 'tw\\377o'"], |l| seen.push(l.to_string())).await.unwrap();
        assert_eq!(seen, ["one", "tw\u{fffd}o"]);
        seen.clear();
        let error = run_in_group(secs(20), secs(1), "bash", &["-c", "echo no room >&2; exit 3"], |l| seen.push(l.to_string())).await.unwrap_err();
        assert_eq!(seen, ["no room"]);
        assert_eq!(error.downcast_ref::<sentryusb_shell::CommandError>().unwrap().code, Some(3));
        assert!(error.to_string().contains("no room"));
        assert!(run_in_group(secs(1), secs(1), "/nonexistent-helper", &[], |_| {}).await.is_err());
    }

    #[tokio::test]
    async fn a_timeout_stops_everything_the_script_started() {
        // The second script ignores the polite request, as do its children.
        for script in [
            "sleep 60 & echo $!; sleep 60 & echo $!; wait",
            "trap '' TERM; sleep 60 & echo $!; sleep 60 & echo $!; sleep 60",
        ] {
            let mut pids = Vec::new();
            let started = std::time::Instant::now();
            let error = run_in_group(Duration::from_millis(700), Duration::from_millis(300), "bash", &["-c", script],
                |l| pids.extend(l.parse::<i32>())).await.unwrap_err();
            assert!(error.to_string().contains("timed out"), "{error}");
            assert!(started.elapsed() < secs(10));
            assert_eq!(pids.len(), 2);
            assert!(gone(&pids).await, "left running: {pids:?}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_run_leaves_nothing_behind() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("pid");
        let script = format!("sleep 60 & echo $! > {}; wait", file.display());
        let args = ["-c", script.as_str()];
        let run = run_in_group(secs(60), secs(1), "bash", &args, |_| {});
        assert!(tokio::time::timeout(Duration::from_millis(700), run).await.is_err());
        let pid = std::fs::read_to_string(&file).unwrap().trim().parse().unwrap();
        assert!(gone(&[pid]).await);
    }

    #[tokio::test]
    async fn something_left_running_on_purpose_does_not_hold_the_result() {
        let started = std::time::Instant::now();
        run_in_group(secs(20), secs(1), "bash", &["-c", "sleep 8 & echo done"], |_| {}).await.unwrap();
        assert!(started.elapsed() < secs(6));
    }
}
