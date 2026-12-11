//! One-shot CLI for keep-awake BLE actions.
//!
//! Replaces the `tesla-control wake|sentry-mode|charge-port-open|...`
//! shell-outs in `run/awake_start`. Each invocation tries two paths,
//! in this order:
//!
//!   1. **IPC fast-path** — connect to the running telemetry
//!      daemon's Unix socket at `/tmp/sentryusb-telemetry.sock`,
//!      send `"<verb>\n"`, read `"OK\n"` or `"ERR ...\n"`. The
//!      daemon dispatches the action through its already-warm
//!      PersistentSession. Zero new BLE connections, no slot
//!      handoff, telemetry polling never pauses. This is the
//!      preferred path whenever BLE telemetry is enabled.
//!
//!   2. **Direct-BLE fallback** — open our own PersistentSession,
//!      do the action, exit. Same path as before this binary
//!      learned about the IPC socket. Covers users who don't run
//!      the telemetry daemon (BLE telemetry disabled in settings),
//!      and cold paths where the daemon crashed and hasn't been
//!      restarted yet.
//!
//! Per-invocation overhead:
//!   * IPC path: ~50-300ms (daemon already has a connection)
//!   * Direct path: ~1-2s (scan + handshake + command)
//!
//! Usage:
//!   sentryusb-ble-action <verb>
//!
//! Verbs:
//!   wake               - VEHICLE_SECURITY RKE wake
//!   sentry-on          - turn Sentry Mode on
//!   sentry-off         - turn Sentry Mode off
//!   charge-port-open   - open the charge port
//!   charge-port-close  - close the charge port (explicit user command;
//!                        keep-awake never sends it)
//!   charge-start       - start charging
//!   charge-stop        - stop charging
//!   set-charging-amps:N - set charging current (1-80 A)
//!   set-charge-limit:N  - set charge limit (50-100%)
//!   climate-on         - turn cabin climate on
//!   climate-off        - turn cabin climate off
//!   climate-set-temp:C - set driver+passenger temperature (15.0-28.0 C)
//!   keep-accessory-on  - turn Keep Accessory Power on
//!   keep-accessory-off - turn Keep Accessory Power off
//!   session-info       - pairing probe (see below)
//!   drive-state        - current gear query (see below)
//!   sentry-state       - current Sentry Mode query (Off/On; missing state fails)
//!   sleep-state        - is the car asleep? (Awake/Asleep, from the body
//!                        controller, without waking the car)
//!   schedules          - the Tesla app's charge and precondition schedules
//!                        and the car's location, as one line of JSON
//!                        (fails if the car is asleep)
//!   schedules-wake     - the same, waking a sleeping car first
//!   charge-schedule-add:JSON / charge-schedule-remove:ID
//!   precondition-schedule-add:JSON / precondition-schedule-remove:ID
//!                      - add (or replace by id) / remove a schedule; see
//!                        sentryusb_tesla_ble::schedules for the JSON
//!   precondition-max-on / precondition-max-off
//!                      - max preconditioning (Defrost) on/off
//!   manual-precondition-start / manual-precondition-stop
//!                      - manual battery preconditioning (car software
//!                        2026.44+); the car's refusal reason is printed
//!   wake-if-asleep     - keep-awake without Sentry: confirm the car is
//!                        awake (wake it and wait if not), then one
//!                        infotainment read; prints Awake or Woken
//!   sentry-ensure      - keep-awake Sentry hold: wake if needed, read
//!                        Sentry Mode, turn it on if off (reply checked);
//!                        prints On or Enabled
//!   pair               - pair as Owner (prompts for NFC tap)
//!   pair-driver        - pair as Driver (experimental; may restrict functions)
//!   keygen             - generate the BLE P-256 keypair (replaces tesla-keygen)
//!   carlink-lease      - Sentry Mate car control: one lease (JSON lines on
//!                        stdin/stdout, see sentryusb_tesla_ble::carlink::lease).
//!                        Through the daemon when its socket answers (the
//!                        daemon's first line is passed on, never bypassed),
//!                        else over our own PersistentSession. The first line
//!                        out is always a `{"lease":"ok"|"err",…}`. Exit 0
//!                        when the lease ran, 2 on a config error, 3 otherwise.
//!
//! `session-info` is not an action: it prints exactly one stdout token
//! — `PAIRED`, `NOT_PAIRED`, or `UNREACHABLE` — and exits 0 for all
//! three. The API matches on that token (its shell helper only surfaces
//! stdout) and clears the paired marker only on `NOT_PAIRED`. Config
//! errors exit 2 with no token, which the API reads as "couldn't
//! verify", never "unpaired".
//!
//! `drive-state` is also a query, not an action: on success it prints
//! the gear token (`P`/`R`/`N`/`D`) to stdout and exits 0; on any
//! failure (car asleep/unreachable, no concrete gear, config/key error)
//! it exits non-zero with a stderr message. The lock-chime smart mode
//! reads this — exit 0 + `P` means "parked, safe to proceed".
//!
//! Exit codes:
//!   0 success (for session-info: a token was printed)
//!   1 invalid usage
//!   2 config error (missing VIN, missing key file)
//!   3 BLE error (scan/connect/handshake failed, timeout, daemon error)
//!   4 the car refused the command (`car refused the command: <reason>`
//!     on stderr), or a legacy "fault code" error
//!
//! Every command's reply is checked. A command the car refused exits 4
//! with `car refused the command: <reason>` on stderr, over the daemon or
//! direct BLE alike (the API and the keep-awake scripts key on that text;
//! the exit code lets a caller tell a refusal from a BLE failure without
//! parsing it). Replies meaning "already in that
//! state" (already_set, is_charging, ...) count as success. A verb with a
//! result line (sentry-ensure, wake-if-asleep, manual-precondition-start's
//! `manual_precon_status=<Idle|Heating|KeepHot>`) prints it on stdout.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use sentryusb_tesla_ble::{
    actions::{self, ActionPayload},
    carlink::lease::{self, LeaseStart},
    command,
    keys::KeyPair,
    manager::{PairingStatus, PersistentSession},
    pairing::PairingRole,
    responses::{shift_state_token, sentry_mode_token, sleep_state_token},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{error, info, warn};

const KEY_FILE: &str = "/root/.ble/key_private.pem";
const CONFIG_FILE: &str = "/root/sentryusb.conf";
/// Must match `action_socket::SOCKET_PATH` in the telemetry daemon.
const IPC_SOCKET: &str = "/tmp/sentryusb-telemetry.sock";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,btleplug=warn".into()),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let verb = match std::env::args().nth(1) {
        Some(v) => v,
        None => {
            eprintln!(
                "usage: sentryusb-ble-action <wake|sentry-on|sentry-off|charge-port-open|charge-port-close|keep-accessory-on|keep-accessory-off|charge-start|charge-stop|set-charging-amps:N|set-charge-limit:N|climate-on|climate-off|climate-set-temp:C|precondition-max-on|precondition-max-off|manual-precondition-start|manual-precondition-stop|wake-if-asleep|sentry-ensure|session-info|drive-state|sentry-state|sleep-state|pair|pair-driver|keygen>"
            );
            return ExitCode::from(1);
        }
    };
    // Car control's lease: its own protocol on stdin/stdout.
    if verb == lease::LEASE_VERB {
        return run_carlink_lease().await;
    }
    // `session-info` is a pairing probe, not an action — it reports a
    // stdout token rather than running a command. Handle it on its own
    // IPC-first / direct-fallback path before the action dispatch.
    if verb == "session-info" {
        return run_session_info().await;
    }
    // `drive-state` is a query too — prints the gear token and uses
    // distinct exit codes, so handle it before the action dispatch.
    if matches!(verb.as_str(), "drive-state" | "sentry-state" | "sleep-state" | "schedules" | "schedules-wake") {
        return run_state_query(&verb).await;
    }
    // `pair` is a fire-and-forget add-key-to-whitelist request — it has
    // its own IPC-first / direct-fallback path and exit-code semantics
    // (0 = request delivered, tap your card; 3 = BLE/slot failure), so
    // handle it before the action dispatch too.
    if let Some(role) = PairingRole::from_pair_verb(&verb) {
        return run_pair(role).await;
    }
    // `keygen` generates the P-256 keypair natively (replaces
    // `tesla-keygen create`). No BLE — pure local key generation.
    if verb == "keygen" {
        return run_keygen();
    }

    // Turning Sentry off through SentryUSB (Home Assistant, the dashboard,
    // awake_stop) ends the keep-awake Sentry hold, on the daemon and the
    // direct-BLE path alike, so neither the sampler nor the no-daemon hold
    // loop turns it straight back on.
    if verb == "sentry-off" {
        command::release_sentry_hold_at(Path::new(command::SENTRY_HOLD_FLAG));
    }

    // Try the IPC fast-path first. If the telemetry daemon is up,
    // it'll service the action via its already-warm session and
    // return in <300ms — without competing for the BLE slot. If the
    // socket isn't there (telemetry disabled) or the connect fails
    // (daemon crashed), fall back to direct BLE so users without
    // the telemetry daemon keep working.
    match try_via_ipc(verb.as_str()).await {
        Ok(payload) => {
            info!("action via daemon IPC: {} OK", verb);
            if !payload.is_empty() {
                println!("{payload}");
            }
            return ExitCode::SUCCESS;
        }
        Err(IpcError::Unavailable(reason)) => {
            // Expected on systems where telemetry isn't running.
            // Not a warning — this is the design's intended fallback.
            info!(
                "telemetry IPC unavailable ({}), falling back to direct BLE",
                reason
            );
        }
        Err(IpcError::DaemonRejected(msg)) => {
            // Daemon is up but refused the action (e.g. BLE disabled
            // in settings, VIN missing, radio held by something
            // else). These would also fail on the direct path, so
            // exit with the error rather than thrashing the radio.
            error!("daemon refused action: {}", msg);
            return if msg.contains(command::REFUSED_PREFIX) {
                ExitCode::from(4)
            } else {
                ExitCode::from(3)
            };
        }
    }

    let action = if command::is_keep_awake_verb(&verb) {
        None
    } else {
        match actions::parse_verb(verb.as_str()) {
            Ok(action) => Some(action),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        }
    };

    match run(verb.as_str(), action).await {
        Ok(payload) => {
            if !payload.is_empty() {
                println!("{payload}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("{e:#}");
            // Map error categories to distinct exit codes so
            // awake_start can choose to retry vs log-and-skip.
            let msg = format!("{e:#}");
            if command::refusal_reason(&e).is_some() {
                ExitCode::from(4)
            } else if msg.contains("config") || msg.contains("TESLA_BLE_VIN") || msg.contains("key file")
            {
                ExitCode::from(2)
            } else if msg.contains("fault code") {
                ExitCode::from(4)
            } else {
                ExitCode::from(3)
            }
        }
    }
}

/// Two-axis result for the IPC attempt:
///   * `Unavailable` → no daemon listening; fall back to direct BLE
///   * `DaemonRejected` → daemon is up but said no; surface the
///     error instead of retrying via direct (same failure mode would
///     just repeat)
#[derive(Debug)]
enum IpcError {
    Unavailable(String),
    DaemonRejected(String),
}

/// Connect to the telemetry daemon's Unix socket, send the verb,
/// read the response. Tight timeouts on every step so a hung
/// daemon doesn't make us wait minutes before falling back.
async fn try_via_ipc(verb: &str) -> Result<String, IpcError> {
    // Connect with a 1s timeout. The daemon either accepts
    // immediately (it's already in its accept() loop) or doesn't
    // exist — any failure means "not available, fall back."
    let stream = match tokio::time::timeout(
        Duration::from_millis(1000),
        UnixStream::connect(IPC_SOCKET),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err(IpcError::Unavailable(format!(
                "connect to {}: {}",
                IPC_SOCKET, e
            )));
        }
        Err(_) => {
            return Err(IpcError::Unavailable(format!(
                "connect to {} timed out",
                IPC_SOCKET
            )));
        }
    };

    let (read_half, mut write_half) = stream.into_split();

    // Send the verb as one line.
    let cmd = format!("{}\n", verb);
    if let Err(e) = write_half.write_all(cmd.as_bytes()).await {
        return Err(IpcError::Unavailable(format!(
            "writing verb: {}",
            e
        )));
    }

    // Read one line of response. 90s wall-clock — generous because
    // the daemon's own 60s per-request timeout plus connect /
    // handshake overhead can push this close to that, but bounded
    // so a stuck daemon doesn't wedge us forever.
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read_result = tokio::time::timeout(
        Duration::from_secs(90),
        reader.read_line(&mut line),
    )
    .await;
    match read_result {
        Ok(Ok(0)) => Err(IpcError::Unavailable(
            "daemon closed connection without response".into(),
        )),
        Ok(Ok(_)) => {
            let line = line.trim();
            if line == "OK" {
                Ok(String::new())
            } else if let Some(payload) = line.strip_prefix("OK ") {
                Ok(payload.trim().to_string())
            } else if let Some(rest) = line.strip_prefix("ERR ") {
                Err(IpcError::DaemonRejected(rest.to_string()))
            } else {
                Err(IpcError::DaemonRejected(format!(
                    "unexpected response: {:?}",
                    line
                )))
            }
        }
        Ok(Err(e)) => Err(IpcError::Unavailable(format!(
            "read response: {}",
            e
        ))),
        Err(_) => Err(IpcError::Unavailable(
            "daemon response timed out after 90s".into(),
        )),
    }
}

/// `keygen` verb. Generates the P-256 BLE keypair under /root/.ble
/// (PKCS#8 private + SPKI public PEM) via the native generator — the
/// drop-in replacement for `tesla-keygen … create`. Idempotent and
/// safe: a valid pair is left untouched, a missing/malformed public key is
/// derived again from the existing private key, and this explicit command
/// atomically replaces an unusable regular private-key file.
/// Marks the keys freshly generated so the UI knows pairing is pending.
///
/// Exit codes: 0 keys present/created, 2 filesystem/keygen error.
fn run_keygen() -> ExitCode {
    let dir = Path::new("/root/.ble");
    let priv_path = dir.join("key_private.pem");

    if sentryusb_tesla_ble::keys::load_keypair(dir).is_ok() {
        info!(
            "keygen: valid keypair already present at {} — leaving it untouched",
            dir.display()
        );
        println!("OK");
        return ExitCode::SUCCESS;
    }

    let had_usable_private_key = sentryusb_tesla_ble::keys::key_is_usable(&priv_path);
    if had_usable_private_key {
        warn!(
            "keygen: public key at {} is missing or invalid — repairing it from the existing private key",
            dir.display()
        );
    } else if priv_path.exists() {
        warn!(
            "keygen: existing key at {} is unusable — regenerating. The car must be re-paired afterwards.",
            priv_path.display()
        );
    }

    // Persist keys on read-only-root installations. Without this, keygen
    // hits EROFS mid-write; that is precisely what produces the 0-byte
    // key this function now has to recover from. Mirrors the remount in
    // crates/setup/src/archive.rs before its own generate_keypair call.
    let _rw = sentryusb_config::rootfs::WritableRoot::acquire();

    if let Err(e) = std::fs::create_dir_all(dir) {
        error!("keygen: creating {}: {e:#}", dir.display());
        return ExitCode::from(2);
    }
    match sentryusb_tesla_ble::keys::regenerate_keypair(dir) {
        Ok(_) => {
            if !had_usable_private_key {
                info!("keygen: generated BLE keypair under {}", dir.display());
            } else {
                info!("keygen: repaired BLE public key under {}", dir.display());
            }
            println!("OK");
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("keygen: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// `session-info` verb. Prints one pairing token to stdout and exits 0
/// (config errors exit 2 with no token). IPC-first so the probe reuses
/// the telemetry daemon's warm connection; direct fallback covers a
/// disabled/crashed daemon.
async fn run_session_info() -> ExitCode {
    match session_info_via_ipc().await {
        Ok(token) => {
            println!("{token}");
            return ExitCode::SUCCESS;
        }
        Err(IpcError::Unavailable(reason)) => {
            info!(
                "telemetry IPC unavailable ({}), checking pairing via direct BLE",
                reason
            );
        }
        Err(IpcError::DaemonRejected(msg)) => {
            // Daemon answered with something we don't recognise. Don't
            // fall through to a direct attempt (it would just wake the
            // car again and likely repeat) — report unknown as
            // unreachable so the API leaves the marker alone.
            warn!("daemon returned unexpected session-info reply: {}", msg);
            println!("UNREACHABLE");
            return ExitCode::SUCCESS;
        }
    }

    // Direct fallback: open our own one-shot session.
    let (vin, adapter) = match load_config() {
        Ok(c) => c,
        Err(e) => {
            error!("{e:#}");
            return ExitCode::from(2);
        }
    };
    let keypair = match KeyPair::load(Path::new(KEY_FILE)) {
        Ok(k) => k,
        Err(e) => {
            error!("loading BLE key file {KEY_FILE}: {e:#}");
            return ExitCode::from(2);
        }
    };
    let _radio = match direct_ble_guard(Path::new(DIRECT_BLE_LOCK), DIRECT_VERB_WAIT).await {
        Ok(g) => g,
        Err(e) => {
            error!("{e:#}");
            return ExitCode::from(3);
        }
    };
    let session = PersistentSession::start(keypair, vin, adapter);
    let status = session.check_pairing().await;
    session.shutdown().await;
    let token = match status {
        PairingStatus::Paired => "PAIRED",
        PairingStatus::NotPaired => "NOT_PAIRED",
        PairingStatus::Unreachable(reason) => {
            info!("session-info direct probe unreachable: {reason}");
            "UNREACHABLE"
        }
    };
    println!("{token}");
    ExitCode::SUCCESS
}

/// `pair` verb. Sends an unauthenticated add-key-to-whitelist request for
/// our own public key, so the car prompts for an NFC-card tap on the
/// center console. Fire-and-forget: success (exit 0, prints `OK`) means
/// the request was delivered — the caller then waits for the tap and
/// confirms enrolment with `session-info`. Replaces the old
/// `tesla-control add-key-request` shell-out.
///
/// IPC-first: routes through the telemetry daemon's already-open
/// connection, reusing the BLE slot the daemon holds. This is the key
/// fix for the "maximum number of BLE devices" failure — the old flow
/// stopped the daemon and opened a *new* connection before the car freed
/// the slot. Direct fallback (own one-shot session) covers a
/// disabled/crashed daemon.
///
/// Exit codes: 0 request delivered, 2 config/key error, 3 BLE/slot error.
async fn run_pair(role: PairingRole) -> ExitCode {
    match try_via_ipc(role.pair_verb()).await {
        Ok(_) => {
            println!("OK");
            info!("add-key-request delivered via daemon IPC — tap your card on the console");
            return ExitCode::SUCCESS;
        }
        Err(IpcError::Unavailable(reason)) => {
            info!(
                "telemetry IPC unavailable ({}), sending add-key-request via direct BLE",
                reason
            );
        }
        Err(IpcError::DaemonRejected(msg)) => {
            // Daemon is up but the add-key write failed (slot full, car
            // out of range/asleep). A direct attempt would open a *new*
            // connection — exactly what hits the car's slot limit — so
            // surface the daemon's error rather than thrashing the radio.
            eprintln!("{msg}");
            return ExitCode::from(3);
        }
    }

    // Direct fallback: open our own one-shot session and send the request.
    let (vin, adapter) = match load_config() {
        Ok(c) => c,
        Err(e) => {
            error!("{e:#}");
            return ExitCode::from(2);
        }
    };
    let keypair = match KeyPair::load(Path::new(KEY_FILE)) {
        Ok(k) => k,
        Err(e) => {
            error!("loading BLE key file {KEY_FILE}: {e:#}");
            return ExitCode::from(2);
        }
    };
    let _radio = match direct_ble_guard(Path::new(DIRECT_BLE_LOCK), DIRECT_VERB_WAIT).await {
        Ok(g) => g,
        Err(e) => {
            error!("{e:#}");
            return ExitCode::from(3);
        }
    };
    let session = PersistentSession::start(keypair, vin, adapter);
    let result = tokio::time::timeout(Duration::from_secs(60), session.add_key_request(role)).await;
    session.shutdown().await;
    match result {
        Ok(Ok(())) => {
            println!("OK");
            info!("add-key-request delivered via direct BLE — tap your card on the console");
            ExitCode::SUCCESS
        }
        Ok(Err(e)) => {
            error!("{e:#}");
            ExitCode::from(3)
        }
        Err(_) => {
            error!("pair (add-key) timed out after 60s");
            ExitCode::from(3)
        }
    }
}

/// Send `session-info` over the daemon IPC socket and map the reply to
/// a stdout token. `Unavailable` means no daemon is listening (caller
/// falls back to direct); `DaemonRejected` means an unrecognised reply.
async fn session_info_via_ipc() -> Result<&'static str, IpcError> {
    let stream = match tokio::time::timeout(
        Duration::from_millis(1000),
        UnixStream::connect(IPC_SOCKET),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err(IpcError::Unavailable(format!(
                "connect to {}: {}",
                IPC_SOCKET, e
            )));
        }
        Err(_) => {
            return Err(IpcError::Unavailable(format!(
                "connect to {} timed out",
                IPC_SOCKET
            )));
        }
    };

    let (read_half, mut write_half) = stream.into_split();
    if let Err(e) = write_half.write_all(b"session-info\n").await {
        return Err(IpcError::Unavailable(format!("writing verb: {}", e)));
    }

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    match tokio::time::timeout(Duration::from_secs(90), reader.read_line(&mut line)).await {
        Ok(Ok(0)) => Err(IpcError::Unavailable(
            "daemon closed connection without response".into(),
        )),
        Ok(Ok(_)) => {
            let line = line.trim();
            let rest = line.strip_prefix("ERR ").map(str::trim);
            if line == "OK" {
                Ok("PAIRED")
            } else if rest.is_some_and(|r| r.starts_with("NOT_PAIRED")) {
                Ok("NOT_PAIRED")
            } else if rest.is_some_and(|r| r.starts_with("UNREACHABLE")) {
                Ok("UNREACHABLE")
            } else {
                Err(IpcError::DaemonRejected(line.to_string()))
            }
        }
        Ok(Err(e)) => Err(IpcError::Unavailable(format!("read response: {}", e))),
        Err(_) => Err(IpcError::Unavailable(
            "daemon response timed out after 90s".into(),
        )),
    }
}

/// Read-only vehicle query. Prints gear (`P`/`R`/`N`/`D`) or Sentry (`Off`/`On`)
/// and exits 0 on success; exits non-zero on any failure (so the
/// lock-chime caller's `run_with_timeout` sees an Err). IPC-first so the
/// query reuses the telemetry daemon's warm connection; direct fallback
/// covers a disabled/crashed daemon.
async fn run_state_query(verb: &str) -> ExitCode {
    match state_query_via_ipc(verb).await {
        Ok(token) => {
            println!("{token}");
            return ExitCode::SUCCESS;
        }
        Err(IpcError::Unavailable(reason)) => {
            info!(
                "telemetry IPC unavailable ({}), reading vehicle state via direct BLE",
                reason
            );
        }
        Err(IpcError::DaemonRejected(msg)) => {
            // Daemon is up but couldn't read the state (car asleep /
            // unreachable / no concrete reading). A direct attempt would
            // just repeat against the same car, so surface the failure
            // instead of thrashing the radio.
            eprintln!("{msg}");
            return ExitCode::from(3);
        }
    }

    // Direct fallback: open our own one-shot session.
    let (vin, adapter) = match load_config() {
        Ok(c) => c,
        Err(e) => {
            error!("{e:#}");
            return ExitCode::from(2);
        }
    };
    let keypair = match KeyPair::load(Path::new(KEY_FILE)) {
        Ok(k) => k,
        Err(e) => {
            error!("loading BLE key file {KEY_FILE}: {e:#}");
            return ExitCode::from(2);
        }
    };
    let _radio = match direct_ble_guard(Path::new(DIRECT_BLE_LOCK), DIRECT_VERB_WAIT).await {
        Ok(g) => g,
        Err(e) => {
            error!("{e:#}");
            return ExitCode::from(3);
        }
    };
    let session = PersistentSession::start(keypair, vin, adapter);
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        if verb == "schedules" || verb == "schedules-wake" {
            let snapshot = session.read_schedules(verb == "schedules-wake").await?;
            Ok(serde_json::to_string(&snapshot)?)
        } else if verb == "sleep-state" {
            let status = session.body_controller_state().await?;
            sleep_state_token(status.vehicle_sleep_status).map(str::to_owned).context("car reported no sleep state")
        } else if verb == "sentry-state" {
            let state = session.get_closures().await?;
            sentry_mode_token(&state).map(str::to_owned).context("car reported no Sentry state")
        } else {
            let state = session.get_drive().await?;
            shift_state_token(&state).map(str::to_owned).context("car reported no gear (may be asleep)")
        }
    }).await;
    session.shutdown().await;
    match result {
        Ok(Ok(token)) => {
            println!("{token}");
            ExitCode::SUCCESS
        }
        Ok(Err(e)) => {
            error!("{e:#}");
            ExitCode::from(3)
        }
        Err(_) => {
            error!("{verb} timed out after 60s");
            ExitCode::from(3)
        }
    }
}

/// Send a read-only state query over the daemon IPC socket and read its
/// state token. `Unavailable` means no daemon is listening (caller falls
/// back to direct); `DaemonRejected` carries the daemon's error line.
async fn state_query_via_ipc(verb: &str) -> Result<String, IpcError> {
    let stream = match tokio::time::timeout(
        Duration::from_millis(1000),
        UnixStream::connect(IPC_SOCKET),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err(IpcError::Unavailable(format!(
                "connect to {}: {}",
                IPC_SOCKET, e
            )));
        }
        Err(_) => {
            return Err(IpcError::Unavailable(format!(
                "connect to {} timed out",
                IPC_SOCKET
            )));
        }
    };

    let (read_half, mut write_half) = stream.into_split();
    if let Err(e) = write_half.write_all(format!("{verb}\n").as_bytes()).await {
        return Err(IpcError::Unavailable(format!("writing verb: {}", e)));
    }

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    match tokio::time::timeout(Duration::from_secs(90), reader.read_line(&mut line)).await {
        Ok(Ok(0)) => Err(IpcError::Unavailable(
            "daemon closed connection without response".into(),
        )),
        Ok(Ok(_)) => {
            let line = line.trim();
            if let Some(tok) = line.strip_prefix("OK ") {
                Ok(tok.trim().to_string())
            } else if let Some(rest) = line.strip_prefix("ERR ") {
                Err(IpcError::DaemonRejected(rest.trim().to_string()))
            } else {
                // Bare "OK" (no token) or anything unexpected — the
                // daemon should always include a gear token here.
                Err(IpcError::DaemonRejected(format!(
                    "unexpected state-query reply: {:?}",
                    line
                )))
            }
        }
        Ok(Err(e)) => Err(IpcError::Unavailable(format!("read response: {}", e))),
        Err(_) => Err(IpcError::Unavailable(
            "daemon response timed out after 90s".into(),
        )),
    }
}

async fn run(verb: &str, action: Option<ActionPayload>) -> Result<String> {
    let (vin, adapter) = load_config()?;
    info!(
        "sentryusb-ble-action: verb={} domain={:?} vin={}…{}",
        verb,
        action.as_ref().map(|a| a.domain),
        &vin[..3],
        &vin[vin.len() - 4..]
    );

    let keypair = KeyPair::load(Path::new(KEY_FILE))
        .with_context(|| format!("loading BLE key file {KEY_FILE}"))?;
    let _radio = direct_ble_guard(Path::new(DIRECT_BLE_LOCK), DIRECT_VERB_WAIT).await?;
    let session = PersistentSession::start(keypair, vin, adapter);

    // One-shot — wrap in an outer timeout so the script doesn't hang
    // indefinitely if the car never advertises. The reply is checked for
    // every verb: a command the car turned down (low battery, not
    // supported, ...) fails with the car's own words.
    let send = async {
        match action {
            Some(action) => command::run_action(&session, verb, action).await,
            None => command::run_keep_awake_verb(&session, verb).await,
        }
    };
    let resp = tokio::time::timeout(Duration::from_secs(60), send)
        .await
        .context("BLE action timed out after 60s");
    session.shutdown().await;
    let payload = resp??;
    info!("action OK (car confirmed): {verb}");
    Ok(payload)
}

/// `carlink-lease`: the daemon's lease when its socket answers, else our own.
async fn run_carlink_lease() -> ExitCode {
    match tokio::time::timeout(Duration::from_millis(1000), UnixStream::connect(IPC_SOCKET)).await {
        Ok(Ok(stream)) => proxy_lease(stream).await,
        Ok(Err(e)) => {
            info!("carlink-lease: telemetry IPC unavailable ({e}); serving the lease over direct BLE");
            direct_lease().await
        }
        Err(_) => {
            info!("carlink-lease: connecting to {IPC_SOCKET} timed out; serving the lease over direct BLE");
            direct_lease().await
        }
    }
}

/// Write one JSON line to stdout.
async fn write_stdout_line<T: serde::Serialize>(out: &mut tokio::io::Stdout, v: &T) -> bool {
    let Ok(mut line) = serde_json::to_string(v) else { return false };
    line.push('\n');
    out.write_all(line.as_bytes()).await.is_ok() && out.flush().await.is_ok()
}

/// Copy lines both ways between stdin/stdout and the daemon until the daemon
/// closes the lease. The daemon's first line (its `LeaseStart`) is passed on
/// as it is: a daemon that refuses is not bypassed (the direct path would meet
/// the same gate).
async fn proxy_lease(stream: UnixStream) -> ExitCode {
    let (sock_r, mut sock_w) = stream.into_split();
    let mut out = tokio::io::stdout();
    if let Err(e) = sock_w.write_all(format!("{}\n", lease::LEASE_VERB).as_bytes()).await {
        let start = LeaseStart::Err { kind: "other".into(), msg: format!("writing to the daemon: {e}") };
        write_stdout_line(&mut out, &start).await;
        return ExitCode::from(3);
    }
    let upstream = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let _ = tokio::io::copy(&mut stdin, &mut sock_w).await;
        let _ = sock_w.shutdown().await;
    });
    let mut sock_r = sock_r;
    let copied = tokio::io::copy(&mut sock_r, &mut out).await;
    let _ = out.flush().await;
    upstream.abort();
    match copied {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            error!("carlink-lease: daemon connection failed: {e}");
            ExitCode::from(3)
        }
    }
}

/// One direct BLE session at a time on this Pi: every direct (no-daemon)
/// path of this binary holds an exclusive `flock` on this file while its
/// PersistentSession runs. The lock goes with the process.
const DIRECT_BLE_LOCK: &str = "/tmp/sentryusb-ble-direct.lock";
/// How long a direct verb waits for another direct session to end (a car-
/// control lease lasts at most 150 s; keep-awake's verbs are short).
const DIRECT_VERB_WAIT: Duration = Duration::from_secs(60);
/// How long a direct car-control lease waits (the API waits 30 s for its
/// first line).
const DIRECT_LEASE_WAIT: Duration = Duration::from_secs(20);

/// Holds the direct-BLE lock until dropped.
struct DirectBleGuard(#[allow(dead_code)] std::fs::File);

async fn direct_ble_guard(path: &Path, wait: Duration) -> Result<DirectBleGuard> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::io::AsRawFd as _;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let until = tokio::time::Instant::now() + wait;
    loop {
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(DirectBleGuard(f));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(e).with_context(|| format!("locking {}", path.display()));
        }
        if tokio::time::Instant::now() >= until {
            anyhow::bail!("radio busy: another direct Bluetooth session is using the car");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Serve the lease over our own PersistentSession (no telemetry daemon).
async fn direct_lease() -> ExitCode {
    let mut out = tokio::io::stdout();
    let (vin, adapter) = match load_config() {
        Ok(c) => c,
        Err(e) => {
            let start = LeaseStart::Err { kind: "no_vin".into(), msg: lease::one_line(&format!("{e:#}")) };
            write_stdout_line(&mut out, &start).await;
            return ExitCode::from(2);
        }
    };
    let keypair = match KeyPair::load(Path::new(KEY_FILE)) {
        Ok(k) => k,
        Err(e) => {
            let start = LeaseStart::Err { kind: "no_key".into(), msg: lease::one_line(&format!("{e:#}")) };
            write_stdout_line(&mut out, &start).await;
            return ExitCode::from(2);
        }
    };
    // No two direct sessions on the adapter at once (keep-awake's direct
    // verbs, another helper): wait a little, then refuse.
    let _radio = match direct_ble_guard(Path::new(DIRECT_BLE_LOCK), DIRECT_LEASE_WAIT).await {
        Ok(g) => g,
        Err(e) => {
            let start = LeaseStart::Err { kind: "radio_busy".into(), msg: lease::one_line(&format!("{e:#}")) };
            write_stdout_line(&mut out, &start).await;
            return ExitCode::from(3);
        }
    };
    let session = PersistentSession::start(keypair, vin, adapter);
    if !write_stdout_line(&mut out, &LeaseStart::Ok { via: "direct".into() }).await {
        session.shutdown().await;
        return ExitCode::from(3);
    }
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let end = lease::serve_lines(
        BufReader::new(tokio::io::stdin()),
        &mut out,
        &session,
        "direct",
        lease::LIMITS,
        cancel,
    )
    .await;
    info!("carlink-lease: direct lease ended: {end:?}");
    session.shutdown().await;
    ExitCode::SUCCESS
}

/// Read TESLA_BLE_VIN and (optionally) BLE_ADAPTER from sentryusb.conf.
/// Returns (vin, Some(adapter)) or fails if VIN missing.
fn load_config() -> Result<(String, Option<String>)> {
    let raw = std::fs::read_to_string(CONFIG_FILE)
        .with_context(|| format!("reading {CONFIG_FILE}"))?;
    let mut vin: Option<String> = None;
    let mut adapter: Option<String> = None;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("export TESLA_BLE_VIN=") {
            vin = Some(unquote(rest).to_uppercase());
        } else if let Some(rest) = trimmed.strip_prefix("export BLE_ADAPTER=") {
            adapter = Some(unquote(rest));
        }
    }
    let vin = vin.context("TESLA_BLE_VIN not set in /root/sentryusb.conf")?;
    if vin.len() != 17 {
        anyhow::bail!("TESLA_BLE_VIN must be 17 chars, got {}", vin.len());
    }
    Ok((vin, adapter))
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    // len >= 2 so a value that is a single quote character can't
    // underflow the slice below.
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_sessions_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("direct.lock");
        let first = direct_ble_guard(&p, Duration::from_millis(100)).await.unwrap();
        let e = direct_ble_guard(&p, Duration::from_millis(300)).await.err().expect("busy while held");
        assert!(format!("{e:#}").contains("radio busy"), "{e:#}");
        drop(first);
        assert!(direct_ble_guard(&p, Duration::from_millis(100)).await.is_ok());
    }
}
