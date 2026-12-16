//! The restart that ends an update.
//!
//! By now the new files are installed, so a restart that does not happen
//! leaves the Pi half updated: a refused command is tried another way, and
//! finally forced. The shutdown itself is written down by a small unit of its
//! own, because everything else that logs is stopped first.

use std::future::Future;
use std::time::Duration;

use tracing::{info, warn};

/// What the owner is told when every way to restart failed.
pub(crate) const NOT_RESTARTED: &str = "The update is installed, but the Pi didn't restart. Restart it to finish the update.";

/// Tells the owner, whose page may have stopped waiting by now.
pub(crate) async fn notify_not_restarted() {
    let _ = crate::notifications::dispatch_and_record("SentryUSB:", NOT_RESTARTED,
        Some("update"), Some("error"), None, Some(NOT_RESTARTED)).await;
}

type Command = (&'static str, &'static [&'static str]);

/// In this order: the normal restart, the same without waiting for an answer,
/// and one that does not stop the services first.
const WAYS: [Command; 3] = [("reboot", &[]), ("systemctl", &["reboot", "--no-block"]), ("reboot", &["-f"])];

/// Restarts the Pi. Returns only if it would not restart in any way.
/// `before_force` runs just before the forced restart, which stops no service
/// and so leaves no shutdown receipt.
pub(crate) async fn restart(before_force: impl Future<Output = ()>) -> anyhow::Error {
    if let Err(e) = start_trace().await {
        warn!("The shutdown can't be written to the update log: {e:#}");
    }
    restart_with(
        |(name, args)| async move {
            info!("Restarting the Pi: {name} {}", args.join(" "));
            crate::update_log::flush().await;
            sentryusb_shell::run(name, args).await.map(|_| ())
        },
        |accepted| async move {
            // A refused command can still have started a shutdown (it gave up
            // waiting for the answer), so look before trying the next way.
            crate::update::await_reboot(Duration::from_secs(if accepted { 90 } else { 3 })).await;
        },
        before_force,
    )
    .await
}

async fn restart_with<R, W>(
    mut run: impl FnMut(Command) -> R, mut not_restarted: impl FnMut(bool) -> W, before_force: impl Future<Output = ()>,
) -> anyhow::Error
where
    R: Future<Output = anyhow::Result<()>>,
    W: Future<Output = ()>,
{
    let mut before_force = Some(before_force);
    for way in WAYS {
        if way.1.contains(&"-f") && let Some(first) = before_force.take() {
            first.await;
        }
        let result = run(way).await;
        if let Err(e) = &result {
            warn!("{} {} failed: {e:#}", way.0, way.1.join(" "));
        }
        not_restarted(result.is_ok()).await;
        warn!("The Pi did not restart after {} {}", way.0, way.1.join(" "));
    }
    anyhow::anyhow!(NOT_RESTARTED)
}

const TRACE_SCRIPT: &str = "/run/sentryusb-shutdown-trace.sh";

/// Starts the unit that writes the shutdown down. It has no default
/// dependencies, so a shutdown does not stop it: it runs until the very end
/// and shows which unit the Pi was waiting for.
async fn start_trace() -> anyhow::Result<()> {
    // From a file in /run: systemd would expand the `$` of an argument.
    std::fs::write(TRACE_SCRIPT, TRACE)?;
    let limit = Duration::from_secs(10);
    let _ = sentryusb_shell::run_with_timeout(limit, "systemctl", &["stop", "sentryusb-shutdown-trace.service"]).await;
    sentryusb_shell::run_with_timeout(limit, "systemd-run", &[
        "--unit=sentryusb-shutdown-trace", "--collect", "--quiet",
        "--property=DefaultDependencies=no", "--property=IgnoreOnIsolate=yes",
        "--property=StandardOutput=null", "--property=StandardError=null",
        "/bin/bash", TRACE_SCRIPT, crate::update_log::path(), "/proc/mounts", "/dev/kmsg", "5",
    ])
    .await?;
    Ok(())
}

/// Every few seconds: what the shutdown is doing, to the kernel log and the
/// update log. The log is opened and closed for each line so its partition
/// can still unmount, left alone once it has, and written by a child so a
/// stalled card cannot stop the lines to the kernel log. Ends by itself when
/// no shutdown comes.
const TRACE: &str = r#"log=$1 mounts=$2 kmsg=$3 tick=$4
boot=$(head -c 8 /proc/sys/kernel/random/boot_id)
last='' idle=0
add_line() {
  grep -q " ${log%/*} " "$mounts" || return 0
  printf '%s up=%ss boot=%s [shutdown] %s\n' "$(date +%Y-%m-%dT%H:%M:%S%:z)" "$(cut -d' ' -f1 /proc/uptime | sed 's/.$//')" "$boot" "$1" >> "$log"
  sync -d "$log"
}
for ((n = 0; n < 600; n++)); do
  state=$(timeout 4 systemctl is-system-running 2>/dev/null)
  queue=$(timeout 4 systemctl list-jobs --no-legend --no-pager 2>/dev/null | awk '
    { job = $2 " " $3 " " $4; total++ }
    $4 == "running" { running = running ", " job; next }
    others < 8 { others++; waiting = waiting ", " job }
    END { printf "%d jobs%s", total, (total ? ": " substr(running waiting, 3) : "") }')
  line="${state:-no answer from systemd}, ${queue:-no list of jobs}"
  if [ "$state" = stopping ]; then idle=0; else idle=$((idle + 1)); fi
  [ "$idle" -le 90 ] || exit 0
  if [ "$state" = stopping ] || [ "$line" != "$last" ]; then
    echo "<5>sentryusb shutdown: $line" > "$kmsg"
    if [ -z "$(jobs -rp)" ]; then add_line "$line" & fi
  fi
  last=$line
  sleep "$tick"
done
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Runs every way against `answers`, and returns what was run, and for
    /// which of them a restart was expected.
    async fn ways(answers: [Result<(), &'static str>; 3]) -> (Vec<String>, Vec<bool>, String) {
        let (ran, waited) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let error = restart_with(
            |(name, args)| {
                let answer = answers[ran.borrow().len()];
                ran.borrow_mut().push(format!("{name} {}", args.join(" ")).trim().to_string());
                async move { answer.map_err(anyhow::Error::msg) }
            },
            |accepted| {
                waited.borrow_mut().push(accepted);
                async {}
            },
            async {},
        ).await;
        (ran.into_inner(), waited.into_inner(), error.to_string())
    }

    #[tokio::test]
    async fn a_refused_restart_is_retried_and_then_forced() {
        let (ran, waited, error) = ways([Err("no bus"), Err("no bus"), Ok(())]).await;
        assert_eq!(ran, ["reboot", "systemctl reboot --no-block", "reboot -f"]);
        assert_eq!(waited, [false, false, true]);
        assert_eq!(error, NOT_RESTARTED);
        // Accepted but never carried out: the next way is tried too.
        assert_eq!(ways([Ok(()), Ok(()), Ok(())]).await.0.len(), 3);
    }

    #[tokio::test]
    async fn an_accepted_restart_is_waited_for_and_nothing_else_is_run() {
        let ran = RefCell::new(0);
        let restart = restart_with(|_| { *ran.borrow_mut() += 1; async { Ok(()) } }, |_| std::future::pending(),
            async { panic!("not forced") });
        assert!(tokio::time::timeout(Duration::from_millis(50), restart).await.is_err());
        assert_eq!(ran.into_inner(), 1);
    }

    #[tokio::test]
    async fn the_record_says_so_before_the_restart_is_forced() {
        use crate::update_attempt::{self, Attempt, StartupPlan};
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("attempt.json");
        let mut attempt = Attempt::new("old-boot", "cycle", "v1.0.0", "v2.0.0");
        attempt.phase = "awaiting_reboot".into();
        attempt.binary_sha256 = "new-program".into();
        update_attempt::save(&path, &attempt).unwrap();
        let recorded = RefCell::new(Vec::new());
        restart_with(
            |_| {
                recorded.borrow_mut().push(update_attempt::load(&path).unwrap().unwrap().restart_unconfirmed);
                async { Err(anyhow::anyhow!("no bus")) }
            },
            |_| async {},
            update_attempt::expect_no_receipt(&path, &attempt),
        ).await;
        assert_eq!(recorded.into_inner(), [false, false, true]);
        // So the forced restart ends in a verified update, not an interrupted one.
        assert_eq!(update_attempt::startup_plan(&path, &update_attempt::StartCounter::beside(&path), "new-boot", || Ok("new-program".into()), "v2.0.0", false), StartupPlan::Verify);
    }

    /// Four rounds of the trace with a stand-in for systemctl: the update log
    /// and the kernel log.
    fn trace(systemctl: &str, mounted: bool) -> (String, String) {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let at = |name: &str| d.path().join(name);
        // The stand-in kernel log is a file, so keep every line of it.
        let script = TRACE.replace("n < 600", "n < 4").replace("> \"$kmsg\"", ">> \"$kmsg\"") + "wait\n";
        std::fs::write(at("trace.sh"), script).unwrap();
        std::fs::write(at("systemctl"), format!("#!/bin/bash\n{systemctl}\n")).unwrap();
        std::fs::set_permissions(at("systemctl"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir(at("mutable")).unwrap();
        let mounts = if mounted { format!("/dev/x {} xfs rw 0 0\n", at("mutable").display()) } else { String::new() };
        std::fs::write(at("mounts"), mounts).unwrap();
        let path = format!("{}:{}", d.path().display(), std::env::var("PATH").unwrap());
        let ended = std::process::Command::new("bash").arg(at("trace.sh")).arg(at("mutable/update.log"))
            .arg(at("mounts")).arg(at("kmsg")).arg("0.3").env("PATH", path).status().unwrap();
        assert!(ended.success());
        let read = |name: &str| std::fs::read_to_string(at(name)).unwrap_or_default();
        (read("mutable/update.log"), read("kmsg"))
    }

    const STOPPING: &str = r#"case $1 in
is-system-running) echo stopping; exit 1 ;;
list-jobs) printf '7 reboot.target start waiting\n9 example.service stop running\n' ;;
esac"#;

    #[test]
    fn the_shutdown_is_written_down_with_the_unit_it_waits_for() {
        let (log, kmsg) = trace(STOPPING, true);
        let expected = "stopping, 2 jobs: example.service stop running, reboot.target start waiting";
        assert_eq!(kmsg.lines().count(), 4, "{kmsg}");
        assert!(kmsg.lines().all(|l| l == format!("<5>sentryusb shutdown: {expected}")), "{kmsg}");
        // The same form as the server's own lines.
        let form = regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d[+-]\d\d:\d\d up=\d+\.\ds boot=[0-9a-f]{8} \[shutdown\] (.*)$").unwrap();
        assert!(!log.is_empty());
        for line in log.lines() {
            assert_eq!(&form.captures(line).unwrap_or_else(|| panic!("{line}"))[1], expected);
        }
    }

    #[test]
    fn an_unmounted_log_partition_is_left_alone() {
        let (log, kmsg) = trace(STOPPING, false);
        assert!(log.is_empty() && kmsg.lines().count() == 4, "{log}{kmsg}");
    }

    #[test]
    fn nothing_new_is_not_repeated_while_no_shutdown_runs() {
        let (_, kmsg) = trace("case $1 in is-system-running) echo running ;; esac", true);
        assert_eq!(kmsg, "<5>sentryusb shutdown: running, 0 jobs\n");
    }
}
