//! The Pi's clock: is it synced, from which time server, and the owner's own
//! "Time server" setting.
//!
//! Car control refuses every command until the clock is synced, and some
//! routers block outbound UDP 123, so an unsynced clock needs a reason the
//! owner can act on. The setting is a drop-in of systemd-timesyncd of its own
//! (`60-sentryusb-time-server.conf`). systemd reads the drop-ins by name and
//! tries the servers in that order, so a file someone wrote on the Pi (such
//! as `50-local.conf`) stays first. The last one read is
//! `90-sentryusb-dhcp.conf` under /run, written by setup/pi/nm-timesync.sh: it
//! holds the whole list (those servers, the main gateway, what the router
//! offers, internet servers), with the ones that answered in front. It also
//! clears what the files before it named, so it is made again when one of those
//! changes (see [`follow_own_files`]).

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

use crate::carlink::env::kernel_clock_synced;
use crate::router::AppState;

const SETTING_FILE: &str = "60-sentryusb-time-server.conf";
const ROUTER_FILE: &str = "90-sentryusb-dhcp.conf";
/// Written by systemd-timesyncd each time it sets the clock right.
const SYNCED_MARKER: &str = "/run/systemd/timesync/synchronized";
const DISPATCHER: &str = "/etc/NetworkManager/dispatcher.d/60-sentryusb-timesync";
/// It waits for its turn, NetworkManager, timesyncd and the time servers.
const DISPATCHER_FOR: Duration = Duration::from_secs(40);
const TIMESYNCD: &str = "systemd-timesyncd";
/// Services that keep the clock synced; `ntp` is another name of `ntpsec`.
const TIME_SERVICES: [&str; 4] = [TIMESYNCD, "ntpsec", "ntp", "chrony"];
/// What Debian's timesyncd asks when nothing is set.
const DEFAULT_SERVERS: [&str; 4] =
    ["0.debian.pool.ntp.org", "1.debian.pool.ntp.org", "2.debian.pool.ntp.org", "3.debian.pool.ntp.org"];

/// How long the Pi is online without a synced clock before the page warns.
const WARN_AFTER: Duration = Duration::from_secs(180);
const WATCH_EVERY: Duration = Duration::from_secs(60);
/// While online and unsynced, how soon all servers are asked again: one lost
/// packet, or names that cannot be looked up yet, must not cost minutes. The
/// last one repeats.
const RETRY_AFTER: [Duration; 4] =
    [Duration::from_secs(15), Duration::from_secs(30), Duration::from_secs(60), Duration::from_secs(180)];
/// The same without internet, while a server of the network here is left out
/// because of its time: timesyncd no longer asks it, and its clock may be set by
/// now.
const RETRY_LOCAL_AFTER: Duration = Duration::from_secs(300);
/// How long asking all servers at once may take.
const ASK_ALL_FOR: Duration = Duration::from_millis(2500);
/// Once two agree on the time, the others get this long.
const ASK_OTHERS_FOR: Duration = Duration::from_millis(700);
const ASK_AT_MOST: usize = 24;
/// Servers whose clocks differ by more than this (seconds) cannot both be
/// right. A lost packet can make one look 2.5 s off.
const SAME_TIME: f64 = 5.0;
/// The Pi's clock may be behind after a start, but not by years.
const TOO_FAR_AHEAD: f64 = 5.0 * 365.0 * 86_400.0;
/// How far an unsynced Pi's own clock, and so the time it saved, may run ahead.
const FLOOR_SLACK: f64 = 120.0;
/// Unix seconds, saved every hour by run/archiveloop.
const CLOCK_CHECKPOINT: &str = "/mutable/clock_checkpoint";
/// The network script keeps this while the synced clock is still to be compared
/// with several time servers, once for each connection.
const COMPARE_PENDING: &str = "/run/sentryusb-timesync/compare";
/// From 1900, where the time of an answer starts, to 1970.
const NTP_1970: u64 = 2_208_988_800;
/// One check of the servers serves every page open meanwhile.
const CHECK_FOR: Duration = Duration::from_secs(30);
/// A working timesyncd asks again after 34 minutes at most, so a last sync
/// older than two of those no longer shows that its server answers.
const SYNC_FRESH_FOR: Duration = Duration::from_secs(75 * 60);
/// When timesyncd does not take over the servers set, how soon to try again.
const RELOAD_AGAIN_AFTER: Duration = Duration::from_secs(600);

// ── The configuration files ─────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    /// The Time server setting.
    Setting,
    /// A file someone wrote on the Pi.
    File,
    /// The main gateway, asked because it may be a time server.
    Gateway,
    /// Offered by the router (DHCP).
    Router,
    /// The system's own list.
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Configured {
    server: String,
    source: Source,
    file: PathBuf,
}

/// The `NTP=` lines of one timesyncd file, each split into its servers.
fn ntp_lines(text: &str) -> Vec<Vec<String>> {
    let mut in_time = false;
    let mut lines = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_time = line == "[Time]";
        } else if in_time {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "NTP" {
                    lines.push(value.split_whitespace().map(str::to_owned).collect());
                }
            }
        }
    }
    lines
}

/// The servers our runtime file says it took from the gateway and the router.
fn noted<'a>(text: &'a str, what: &str) -> Vec<&'a str> {
    text.lines()
        .filter_map(|line| line.strip_prefix("# ")?.strip_prefix(what)?.strip_prefix('='))
        .flat_map(str::split_whitespace)
        .collect()
}

/// The servers timesyncd is told to use, in the order it tries them: its main
/// file, then the drop-ins by name (one in `etc` replaces the same name in
/// `run`). An empty `NTP=` clears the ones before it. Our runtime file does
/// that and lists them all again, so there each keeps where it came from.
fn configured(etc: &Path, run: &Path) -> Vec<Configured> {
    let mut servers: Vec<Configured> = Vec::new();
    for (name, file) in config_files(etc, run) {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let before = if name == ROUTER_FILE { servers.clone() } else { Vec::new() };
        let (gateway, offered) = (noted(&text, "gateway"), noted(&text, "router"));
        for (n, line) in ntp_lines(&text).into_iter().enumerate() {
            if line.is_empty() {
                servers.clear();
            }
            let source = match name.as_str() {
                SETTING_FILE if n == 0 => Source::Setting,
                ROUTER_FILE if n == 0 => Source::Router,
                // Their second line repeats the system's own list.
                SETTING_FILE | ROUTER_FILE => Source::Default,
                _ => Source::File,
            };
            for server in line {
                if servers.iter().any(|s| s.server == server) {
                    continue;
                }
                let known = before.iter().find(|s| s.server == server && s.source != Source::Default);
                servers.push(match known {
                    Some(known) => known.clone(),
                    None if gateway.contains(&server.as_str()) => Configured { server, source: Source::Gateway, file: file.clone() },
                    None if offered.contains(&server.as_str()) => Configured { server, source: Source::Router, file: file.clone() },
                    None => Configured { server, source, file: file.clone() },
                });
            }
        }
    }
    servers
}

/// timesyncd's files by name, in the order it reads them.
fn config_files(etc: &Path, run: &Path) -> Vec<(String, PathBuf)> {
    let mut files = BTreeMap::new();
    for dir in [run, etc] {
        for entry in std::fs::read_dir(dir.join("timesyncd.conf.d")).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".conf") {
                files.insert(name, entry.path());
            }
        }
    }
    std::iter::once((String::new(), etc.join("timesyncd.conf"))).chain(files).collect()
}

type OwnFiles = Vec<(PathBuf, String)>;

/// What the files say that someone or the Time server setting wrote.
fn own_files(etc: &Path, run: &Path) -> OwnFiles {
    config_files(etc, run)
        .into_iter()
        .filter(|(name, _)| name != ROUTER_FILE)
        .filter_map(|(_, file)| std::fs::read_to_string(&file).ok().map(|text| (file, text)))
        .collect()
}

/// timesyncd has `loaded`: is that another list, or in another order?
fn list_differs(servers: &[Configured], loaded: &[String]) -> bool {
    !servers.iter().map(|s| &s.server).eq(loaded)
}

fn setting_path(etc: &Path) -> PathBuf {
    etc.join("timesyncd.conf.d").join(SETTING_FILE)
}

fn read_setting(etc: &Path) -> String {
    std::fs::read_to_string(setting_path(etc))
        .ok()
        .and_then(|text| ntp_lines(&text).into_iter().flatten().next())
        .unwrap_or_default()
}

/// An IP address or a host name, as it goes into the file; empty means
/// automatic. Nothing else gets through: the value is written into a system
/// configuration file.
fn clean_server(input: &str) -> Result<String, &'static str> {
    const BAD: &str = "Enter one IP address or host name, such as 192.0.2.1 or time.example.com.";
    const UNUSABLE: &str = "This address cannot be a time server.";
    let value = input.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        let unusable = ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || match ip {
            IpAddr::V4(v4) => v4.is_broadcast() || v4.octets()[0] == 0,
            // Link-local needs an interface name too.
            IpAddr::V6(v6) => v6.is_unicast_link_local() || v6.to_ipv4_mapped().is_some(),
        };
        return if unusable { Err(UNUSABLE) } else { Ok(ip.to_string()) };
    }
    let label_ok = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    // A last part of digits only is a mistyped address, never a name.
    let last_is_number = value.rsplit('.').next().is_some_and(|last| last.bytes().all(|b| b.is_ascii_digit()));
    if value.len() > 253 || last_is_number || !value.split('.').all(label_ok) {
        return Err(BAD);
    }
    let name = value.to_ascii_lowercase();
    if name == "localhost" || name.ends_with(".localhost") { Err(UNUSABLE) } else { Ok(name) }
}

/// Writes or removes the setting's drop-in (`server` from [`clean_server`]).
/// A server set in a file turns the system's own list (`fallback`) off, so it
/// follows on a second line: the router's address is of no use away from home.
fn write_setting(etc: &Path, server: &str, fallback: &[String]) -> std::io::Result<()> {
    let path = setting_path(etc);
    if server.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(etc.join("timesyncd.conf.d"))?;
    let new = path.with_extension("conf.new");
    let mut usual: Vec<String> = fallback.iter().filter_map(|s| clean_server(s).ok()).filter(|s| !s.is_empty()).collect();
    if usual.is_empty() {
        usual = DEFAULT_SERVERS.map(str::to_owned).to_vec();
    }
    let text = format!(
        "# Managed by Sentry USB: the Time server setting (Settings, Display & Units), then the usual ones.\n\
         [Time]\nNTP={server}\nNTP={}\n",
        usual.join(" ")
    );
    std::fs::write(&new, text)
        .and_then(|_| std::fs::File::open(&new)?.sync_all())
        .and_then(|_| std::fs::rename(&new, &path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })
}

/// The servers an ntpsec/ntp or chrony configuration names.
fn daemon_servers(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let kind = words.next()?;
            let server = words.find(|word| !word.starts_with('-'))?;
            // 127.x is a clock attached to the Pi, not a server.
            (matches!(kind, "server" | "pool" | "peer") && !server.starts_with("127.")).then(|| server.to_owned())
        })
        .collect()
}

// ── Asking a time server ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Answered,
    /// It answers, but its own clock is not set, so nobody can use its time.
    NotSet,
    /// Asked twice, nothing came back.
    #[serde(rename = "no_answer")]
    Silent,
    /// The name has no address.
    NameLookup,
    /// Not an answer: no time service runs, so nothing sets the clock.
    /// Only ever [`Status::problem`].
    NoService,
}

/// 2025-01-01 in seconds since 1900.
const NTP_2025: u32 = 3_944_678_400;

/// A client request (SNTP, RFC 4330) carrying `nonce` as its send time, which
/// the server has to repeat.
fn ntp_request(nonce: u64) -> [u8; 48] {
    let mut packet = [0u8; 48];
    packet[0] = 0x23; // version 4, client
    packet[40..].copy_from_slice(&nonce.to_be_bytes());
    packet
}

/// What `packet` says when it is the answer to the request with `nonce`. The
/// time services drop an answer that says "not synchronised" (leap 3), has no
/// stratum from 1 to 15 or is more than 5 s off by its own account, so it must
/// not count as a working time server. Nor does one that is years behind.
fn read_ntp_answer(packet: &[u8], nonce: u64) -> Option<Answer> {
    if packet.len() < 48 || packet[0] & 7 != 4 || packet[24..32] != nonce.to_be_bytes() {
        return None;
    }
    let word = |at: usize| u32::from_be_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]]);
    // Both in seconds times 65536.
    let distance = u64::from(word(4)) / 2 + u64::from(word(8));
    // Seconds since 1900; from 2036 they start over at 0.
    let sent = word(40);
    let time_set = sent != 0 && !(1 << 31..NTP_2025).contains(&sent);
    let usable = packet[0] >> 6 != 3 && (1..=15).contains(&packet[1]) && distance <= 5 << 16 && time_set;
    Some(if usable { Answer::Answered } else { Answer::NotSet })
}

/// The time in an answer, in seconds since 1900.
fn ntp_time(packet: &[u8]) -> f64 {
    let word = |at: usize| u32::from_be_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]]);
    let sent = word(40);
    // From 2036 the seconds start over at 0.
    let era = if sent < 1 << 31 { (1u64 << 32) as f64 } else { 0.0 };
    era + f64::from(sent) + f64::from(word(44)) / (1u64 << 32) as f64
}

/// An answer, and what the clock of the server at that address said at `start`.
type Heard = (Answer, Option<(IpAddr, f64)>);

/// Asks one address twice, a second apart, for at most two and a half seconds.
async fn ask(addr: SocketAddr, start: Instant) -> Heard {
    let local: SocketAddr = if addr.is_ipv4() { ([0u8; 4], 0).into() } else { ([0u16; 8], 0).into() };
    let Ok(socket) = UdpSocket::bind(local).await else { return (Answer::Silent, None) };
    if socket.connect(addr).await.is_err() {
        return (Answer::Silent, None);
    }
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    for wait_ms in [1000, 1500] {
        if socket.send(&ntp_request(nonce)).await.is_err() {
            return (Answer::Silent, None);
        }
        let heard = tokio::time::timeout(Duration::from_millis(wait_ms), async {
            let mut buf = [0u8; 256];
            loop {
                match socket.recv(&mut buf).await {
                    Ok(n) => {
                        if let Some(answer) = read_ntp_answer(&buf[..n], nonce) {
                            // Not the Pi's own clock: that may be set just now.
                            return (answer, Some((addr.ip(), ntp_time(&buf) - start.elapsed().as_secs_f64())));
                        }
                    }
                    Err(_) => return (Answer::Silent, None), // refused: no time server there
                }
            }
        })
        .await;
        if let Ok(heard) = heard {
            return heard;
        }
    }
    (Answer::Silent, None)
}

async fn ask_server(server: &str, port: u16) -> Answer {
    ask_for_time(server, port, Instant::now()).await.0
}

async fn ask_for_time(server: &str, port: u16, start: Instant) -> Heard {
    let found = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((server, port))).await;
    let mut addrs: Vec<SocketAddr> = match found {
        Ok(Ok(addrs)) => addrs.collect(),
        _ => Vec::new(),
    };
    if addrs.is_empty() {
        return (Answer::NameLookup, None);
    }
    addrs.sort_by_key(|addr| addr.is_ipv6());
    addrs.truncate(2);
    let heard = futures_util::future::join_all(addrs.into_iter().map(|addr| ask(addr, start))).await;
    let best = overall(&heard.iter().map(|h| h.0).collect::<Vec<_>>()).unwrap_or(Answer::Silent);
    heard.into_iter().find(|h| h.0 == best).unwrap_or((best, None))
}

/// One answer is enough. A failed name lookup is only the reason when no
/// server could even be asked.
fn overall(answers: &[Answer]) -> Option<Answer> {
    [Answer::Answered, Answer::NotSet, Answer::Silent, Answer::NameLookup].into_iter().find(|a| answers.contains(a))
}

async fn ask_servers(servers: &[String]) -> Option<Answer> {
    let answers = futures_util::future::join_all(servers.iter().take(ASK_AT_MOST).map(|s| ask_server(s, 123))).await;
    overall(&answers)
}

/// The time most of `clocks` agree on. With as many for one as for another it
/// is the later one: a clock that is not set is behind, such as at the day the
/// router's software was made. But one years after `own`, the Pi's clock, is
/// nonsense. Says how many agree too; None when there is no clock. Each clock
/// comes with its [`witness`], which counts once however often it is there.
fn agreed_time(clocks: &[Option<(IpAddr, f64)>], own: f64) -> Option<(usize, f64)> {
    let likely = |at: f64| at < own + TOO_FAR_AHEAD;
    let witnesses = |at: f64| {
        let agree = clocks.iter().flatten().filter(|(_, other)| (other - at).abs() <= SAME_TIME);
        agree.map(|(ip, _)| ip).collect::<std::collections::HashSet<_>>().len()
    };
    clocks
        .iter()
        .flatten()
        .map(|(_, at)| (witnesses(*at), *at))
        .max_by(|a, b| a.0.cmp(&b.0).then(likely(a.1).cmp(&likely(b.1))).then(a.1.total_cmp(&b.1)))
}

/// Times that have surely passed, in unix seconds: a time server behind them is
/// wrong. The day this program was built is certain. The saved time can be wrong
/// itself (saved while the clock was ahead, damaged), so it counts for less.
#[derive(Debug, Default, Clone, Copy)]
pub struct Floor {
    built: u64,
    saved: Option<u64>,
}

impl Floor {
    pub fn read(built: u64) -> Floor {
        Floor::from_file(built, Path::new(CLOCK_CHECKPOINT))
    }

    fn from_file(built: u64, saved: &Path) -> Floor {
        Floor { built, saved: std::fs::read_to_string(saved).ok().and_then(|text| text.trim().parse().ok()) }
    }
}

/// What asking all servers at once found, each list in the order given.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Round {
    /// They have the time.
    pub answered: Vec<String>,
    /// They answered too, but their time is not that of the others.
    pub wrong: Vec<String>,
    /// No two servers agree, and these are behind the time the Pi saved. Only
    /// the latest time: of clocks that are behind, it is the likeliest.
    pub doubtful: Vec<String>,
    /// No two servers agree, and these are older than this program, years
    /// ahead, or behind both the saved time and another server: never used on
    /// their word alone.
    pub refused: Vec<String>,
    /// Is the Pi's clock off? None when no two servers agree.
    pub clock_off: Option<bool>,
}

/// What the answers say about each server. `clocks` are the servers' witnesses
/// and times, `own` the Pi's clock; all in seconds since 1900.
fn judge(servers: &[String], clocks: &[Option<(IpAddr, f64)>], own: f64, floor: Floor) -> Round {
    let built = (floor.built + NTP_1970) as f64;
    let newest = own.max(built);
    // Years ahead: damaged.
    let saved = floor.saved.map(|at| at as f64 + NTP_1970 as f64).filter(|at| *at < newest + TOO_FAR_AHEAD);
    let newest = newest.max(saved.unwrap_or(0.0));
    let mut round = Round::default();
    let Some((agree, time)) = agreed_time(clocks, newest) else { return round };
    for (server, clock) in servers.iter().zip(clocks) {
        let Some((_, clock)) = clock else { continue };
        // What several servers say counts, whatever the Pi believes.
        let list = if agree < 2 && (*clock < built - FLOOR_SLACK || *clock > newest + TOO_FAR_AHEAD) {
            &mut round.refused
        } else if agree < 2 && saved.is_some_and(|at| *clock < at - FLOOR_SLACK) {
            if *clock < time - SAME_TIME { &mut round.refused } else { &mut round.doubtful }
        } else if (clock - time).abs() <= SAME_TIME {
            &mut round.answered
        } else {
            &mut round.wrong
        };
        list.push(server.clone());
    }
    round.clock_off = (agree >= 2).then(|| (own - time).abs() > SAME_TIME);
    round
}

/// Who vouches for the time from `ip`. A server listed by name and by address
/// must not vouch for itself. The router has several addresses here, so all
/// local ones are one witness, the unspecified address: two need a public one.
/// `networks` are those of the Pi.
fn witness(ip: IpAddr, networks: &[(IpAddr, IpAddr)]) -> IpAddr {
    let ip = ip.to_canonical();
    let local = match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    };
    if local || networks.iter().any(|network| in_network(ip, *network)) {
        return std::net::Ipv4Addr::UNSPECIFIED.into();
    }
    ip
}

/// Is `ip` in the network of the address and mask given?
fn in_network(ip: IpAddr, network: (IpAddr, IpAddr)) -> bool {
    match (ip, network) {
        (_, (_, mask)) if mask.is_unspecified() => false, // everything: not a network
        (IpAddr::V4(ip), (IpAddr::V4(own), IpAddr::V4(mask))) => (ip.to_bits() ^ own.to_bits()) & mask.to_bits() == 0,
        (IpAddr::V6(ip), (IpAddr::V6(own), IpAddr::V6(mask))) => (ip.to_bits() ^ own.to_bits()) & mask.to_bits() == 0,
        _ => false,
    }
}

/// The Pi's own addresses, each with the mask of its network.
fn own_networks() -> Vec<(IpAddr, IpAddr)> {
    /// SAFETY: `addr` is null or a socket address from getifaddrs.
    unsafe fn ip(addr: *const libc::sockaddr) -> Option<IpAddr> {
        if addr.is_null() {
            return None;
        }
        unsafe {
            match i32::from((*addr).sa_family) {
                libc::AF_INET => Some(IpAddr::from((*addr.cast::<libc::sockaddr_in>()).sin_addr.s_addr.to_ne_bytes())),
                libc::AF_INET6 => Some(IpAddr::from((*addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr)),
                _ => None,
            }
        }
    }
    let mut networks = Vec::new();
    let mut first: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `first` with a list that stays valid until it is
    // freed here; its entries are only read before that.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 {
            return networks;
        }
        let mut next = first;
        while let Some(entry) = next.as_ref() {
            networks.extend(ip(entry.ifa_addr).zip(ip(entry.ifa_netmask)));
            next = entry.ifa_next;
        }
        libc::freeifaddrs(first);
    }
    networks
}

/// Asks all of `servers` at once and tells which ones have the time.
/// timesyncd asks one at a time and waits ten seconds for each silent one; this
/// takes 2.5 s at most, and less once two agree. One alone may be a router
/// whose own clock is wrong, so the others get all the time then, and what the
/// Pi knows has passed (`floor`) may speak against it. For
/// `sentryusb ask-time-servers`, which setup/pi/nm-timesync.sh calls.
pub async fn ask_all(servers: &[String], port: u16, floor: Floor) -> Round {
    ask_all_from(servers, port, floor, &own_networks()).await
}

async fn ask_all_from(servers: &[String], port: u16, floor: Floor, networks: &[(IpAddr, IpAddr)]) -> Round {
    use futures_util::StreamExt;

    let servers = &servers[..servers.len().min(ASK_AT_MOST)];
    let start = Instant::now();
    // The Pi's clock at `start`; read again at the end, as timesyncd may set it
    // right meanwhile.
    let own = || {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        now - start.elapsed().as_secs_f64() + NTP_1970 as f64
    };
    let mut asked: futures_util::stream::FuturesUnordered<_> =
        servers.iter().enumerate().map(|(n, server)| async move { (n, ask_for_time(server, port, start).await) }).collect();
    let mut clocks = vec![None; servers.len()];
    let mut until = tokio::time::Instant::now() + ASK_ALL_FOR;
    while let Ok(Some((n, (answer, clock)))) = tokio::time::timeout_at(until, asked.next()).await {
        if answer == Answer::Answered {
            clocks[n] = clock.map(|(ip, at)| (witness(ip, networks), at));
            if agreed_time(&clocks, own()).is_some_and(|(servers, _)| servers >= 2) {
                until = until.min(tokio::time::Instant::now() + ASK_OTHERS_FOR);
            }
        }
    }
    judge(servers, &clocks, own(), floor)
}

// ── The running state ───────────────────────────────────────────────────

/// Since when the Pi is online without a synced clock.
#[derive(Debug)]
struct Watch {
    since: Option<Instant>,
}

impl Watch {
    fn note(&mut self, now: Instant, synced: bool, online: bool) {
        if synced || !online {
            self.since = None;
        } else {
            self.since.get_or_insert(now);
        }
    }

    fn long_enough(&self, now: Instant) -> bool {
        self.since.is_some_and(|since| now.saturating_duration_since(since) >= WARN_AFTER)
    }
}

static WATCH: Mutex<Watch> = Mutex::new(Watch { since: None });

#[derive(Debug, Clone)]
struct Check {
    at: Instant,
    servers: Vec<String>,
    online: bool,
    answer: Option<Answer>,
}

static CHECK: tokio::sync::Mutex<Option<Check>> = tokio::sync::Mutex::const_new(None);
/// The files [`follow_own_files`] saw last.
static OWN_FILES: tokio::sync::Mutex<Option<OwnFiles>> = tokio::sync::Mutex::const_new(None);
/// One save at a time.
static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// timesyncd reads its files only when it starts. The router's server may be
/// written while the clock still counts as synced, and a synced service is
/// not restarted then, so this finds out once the clock is unsynced.
#[derive(Default)]
struct Reload {
    last: Option<(Instant, Vec<String>)>,
}

impl Reload {
    /// Must timesyncd, which has `loaded`, start over to use `servers`? Never
    /// while the clock is synced.
    fn due(&mut self, now: Instant, synced: bool, servers: &[Configured], loaded: &[String]) -> bool {
        let missing: Vec<String> = servers.iter().map(|s| s.server.clone()).filter(|s| !loaded.contains(s)).collect();
        let tried = self.last.as_ref()
            .is_some_and(|(at, what)| *what == missing && now.saturating_duration_since(*at) < RELOAD_AGAIN_AFTER);
        if synced || missing.is_empty() || tried {
            return false;
        }
        self.last = Some((now, missing));
        true
    }
}

/// When to ask all time servers again while unsynced: online soon, offline only
/// now and then while a server is left out.
#[derive(Default)]
struct Retry {
    next: Option<Instant>,
    tries: usize,
    /// The next time offline.
    local: Option<Instant>,
}

impl Retry {
    /// Is it time? The network script asks at once when a connection comes up,
    /// so the first time is a while after that.
    fn due(&mut self, now: Instant, synced: bool, online: bool, left_out: bool) -> bool {
        if synced || !online {
            let local = self.local.filter(|_| !synced && left_out);
            *self = Retry::default();
            if synced || !left_out {
                return false;
            }
            let due = local.is_some_and(|at| now >= at);
            self.local = local.filter(|_| !due).or(Some(now + RETRY_LOCAL_AFTER));
            return due;
        }
        self.local = None;
        if self.next.is_some_and(|next| now < next) {
            return false;
        }
        let due = self.next.is_some();
        self.next = Some(now + RETRY_AFTER[self.tries.min(RETRY_AFTER.len() - 1)]);
        self.tries += 1;
        due
    }

    /// How long until the next look.
    fn wait(&self, now: Instant, synced: bool) -> Duration {
        match self.next {
            Some(next) => next.saturating_duration_since(now).min(WATCH_EVERY),
            None if synced => WATCH_EVERY,
            None => RETRY_AFTER[0],
        }
    }
}

/// What to call the network script with, if anything. A synced clock is only
/// compared, while that is `pending`, and only online. `long`: unsynced for
/// minutes although online, so a server that answers alone is used even when it
/// is behind the time the Pi saved, as that may be the wrong one.
fn script_call(synced: bool, online: bool, pending: bool, ask_again: bool, long: bool) -> Option<&'static [&'static str]> {
    match (synced, online) {
        (true, false) => None,
        (true, true) => pending.then_some(&["none", "sentryusb-compare"]),
        (false, _) if !ask_again => None,
        (false, _) if long => Some(&["none", "sentryusb-retry", "long"]),
        (false, _) => Some(&["none", "sentryusb-retry"]),
    }
}

/// Has the network script left a server out of timesyncd's list?
fn server_left_out(run: &Path) -> bool {
    std::fs::read_to_string(run.join("timesyncd.conf.d").join(ROUTER_FILE)).is_ok_and(|text| !noted(&text, "left-out").is_empty())
}

/// Notes whether the clock is synced, so the page can tell a clock that just
/// needs a moment from one that stays unsynced. While it is not, asks all time
/// servers again with growing waits, and restarts a timesyncd that does not
/// know the servers set by now. While the clock is synced this reads one kernel
/// value and timesyncd's files once a minute and sends nothing, except to compare
/// the clock with several servers after a new connection. Another time service
/// looks after its clock itself.
pub fn spawn() {
    tokio::spawn(async {
        let (mut reload, mut retry) = (Reload::default(), Retry::default());
        loop {
            follow_own_files().await;
            let synced = kernel_clock_synced();
            // Only for timesyncd, so that no one is asked for nothing.
            let pending = synced && Path::new(COMPARE_PENDING).exists() && active_service().await == Some(TIMESYNCD);
            let online = (!synced || pending) && crate::update::internet_reachable().await;
            let now = Instant::now();
            let long = {
                let mut watch = WATCH.lock().unwrap_or_else(|e| e.into_inner());
                watch.note(now, synced, online);
                watch.long_enough(now)
            };
            let left_out = !synced && server_left_out(Path::new("/run/systemd"));
            let call = script_call(synced, online, pending, retry.due(now, synced, online, left_out), long);
            if (online || call.is_some()) && active_service().await == Some(TIMESYNCD) {
                let restarted = match call {
                    Some(args) => call_script(args).await,
                    None => false,
                };
                if online && !synced && !restarted {
                    reload_if_due(&mut reload).await;
                }
            }
            tokio::time::sleep(retry.wait(Instant::now(), synced)).await;
        }
    });
}

/// The network script asks all servers, puts those that answer first and
/// restarts timesyncd when that helps. True when it did.
async fn call_script(args: &[&str]) -> bool {
    if !Path::new(DISPATCHER).exists() {
        return false;
    }
    match sentryusb_shell::run_with_timeout(DISPATCHER_FOR, DISPATCHER, args).await {
        Ok(said) if said.contains("restarted") => {
            tracing::info!("time server: the clock was not synced or off, asked all time servers and restarted {TIMESYNCD}");
            true
        }
        _ => false,
    }
}

async fn reload_if_due(reload: &mut Reload) {
    let Some(timesyncd) = ask_timesyncd().await else { return };
    let servers = configured(etc(), Path::new("/run/systemd"));
    // Asked again: it may have synced meanwhile.
    if reload.due(Instant::now(), kernel_clock_synced(), &servers, &timesyncd.loaded) {
        tracing::info!("time server: {TIMESYNCD} has an older list of servers, restarting it");
        restart_timesyncd().await;
    }
}

/// Our runtime file is read last and holds the servers of the other files as
/// they were when it was made. When someone changes one of those, the list is
/// made again and timesyncd starts over with it, also while the clock is synced
/// (it stays so, like after a save on the page). Otherwise a changed file would
/// do nothing until the next connection. Does nothing while a save or another
/// look is under way.
async fn follow_own_files() {
    let Ok(mut seen) = OWN_FILES.try_lock() else { return };
    let run = Path::new("/run/systemd");
    let files = own_files(etc(), run);
    if seen.as_ref() == Some(&files) || !Path::new(DISPATCHER).exists()
        || !run.join("timesyncd.conf.d").join(ROUTER_FILE).exists()
    {
        return;
    }
    match active_service().await {
        // Just restarting, perhaps.
        None => return,
        Some(TIMESYNCD) => {}
        Some(_) => {
            *seen = Some(files);
            return;
        }
    }
    let Ok(_saving) = SAVING.try_lock() else { return };
    let Ok(said) = sentryusb_shell::run_with_timeout(DISPATCHER_FOR, DISPATCHER, &["none", "sentryusb-check"]).await else {
        return;
    };
    if seen.is_none() && !said.contains("changed") {
        *seen = Some(files);
        return;
    }
    // Noted as seen only once timesyncd has the list: the next look tries
    // again otherwise, and is no first look then.
    seen.get_or_insert_with(Default::default);
    let Some(timesyncd) = ask_timesyncd().await else { return };
    if list_differs(&configured(etc(), run), &timesyncd.loaded) {
        tracing::info!("time server: a file with time servers changed, restarting {TIMESYNCD}");
        if !restart_timesyncd().await {
            return;
        }
    }
    *seen = Some(files);
}

/// The time service running now.
async fn active_service() -> Option<&'static str> {
    let units = TIME_SERVICES.map(|s| format!("{s}.service"));
    let mut args = vec!["is-active"];
    args.extend(units.iter().map(String::as_str));
    // Answers one line per unit, and success when any of them is active.
    let out = sentryusb_shell::run_with_timeout(Duration::from_secs(5), "systemctl", &args).await.ok()?;
    out.lines().zip(TIME_SERVICES).find(|(state, _)| state.trim() == "active").map(|(_, service)| service)
}

/// What timesyncd says about itself.
#[derive(Debug, Default, PartialEq, Eq)]
struct Timesyncd {
    /// The server in use or being tried.
    server: Option<String>,
    address: Option<String>,
    /// The `NTP=` servers it read when it started.
    loaded: Vec<String>,
    fallback: Vec<String>,
}

fn parse_timesyncd(out: &str) -> Timesyncd {
    let mut t = Timesyncd::default();
    for (key, value) in out.lines().filter_map(|line| line.split_once('=')) {
        let list = || value.split_whitespace().map(str::to_owned).collect();
        let one = || Some(value.trim().to_owned()).filter(|v| !v.is_empty());
        match key {
            "ServerName" => t.server = one(),
            "ServerAddress" => t.address = one(),
            "SystemNTPServers" => t.loaded = list(),
            "FallbackNTPServers" => t.fallback = list(),
            _ => {}
        }
    }
    t
}

/// Only for a running timesyncd: asking would start one that is off.
async fn ask_timesyncd() -> Option<Timesyncd> {
    let args = ["show-timesync", "-p", "ServerName", "-p", "ServerAddress", "-p", "SystemNTPServers", "-p", "FallbackNTPServers"];
    let out = sentryusb_shell::run_with_timeout(Duration::from_secs(5), "timedatectl", &args).await.ok()?;
    Some(parse_timesyncd(&out))
}

/// The kernel counts the clock as synced for hours after the last sync, and
/// over a restart of the service. Only timesyncd's own marker, which goes away
/// when it stops, tells that the service running now has synced it lately.
fn synced_lately(last_sync_ms: Option<u64>, now_ms: u64) -> bool {
    last_sync_ms.and_then(|at| now_ms.checked_sub(at)).is_some_and(|age| u128::from(age) < SYNC_FRESH_FOR.as_millis())
}

/// The file another time service takes its servers from.
fn service_file(service: &str) -> &'static str {
    match service {
        "chrony" => "/etc/chrony/chrony.conf",
        _ if Path::new("/etc/ntpsec/ntp.conf").exists() => "/etc/ntpsec/ntp.conf",
        _ => "/etc/ntp.conf",
    }
}

/// What was read for one answer.
struct Read<'a> {
    synced: bool,
    service: Option<&'static str>,
    setting: String,
    servers: &'a [Configured],
    timesyncd: Timesyncd,
    last_sync_ms: Option<u64>,
    /// [`synced_lately`] for a clock that is synced.
    server_synced: bool,
    /// None when nobody was asked.
    check: Option<Check>,
    long_enough: bool,
}

#[derive(Debug, Serialize, PartialEq)]
struct Status {
    synced: bool,
    /// The running time service, if any.
    service: Option<&'static str>,
    /// The Time server setting; empty is automatic.
    setting: String,
    /// The setting is one of systemd-timesyncd; another service ignores it.
    setting_used: bool,
    /// Where that other service has its servers.
    service_file: Option<&'static str>,
    /// The time server in use or being tried.
    server: Option<String>,
    address: Option<String>,
    source: Option<Source>,
    /// The file that names it, for a server someone set in a file.
    source_file: Option<String>,
    /// A server from someone's own file, tried along with the setting.
    file_server: Option<String>,
    /// The running service synced the clock lately. False with a synced clock:
    /// that was an earlier run or a while ago, and `server` is only tried.
    server_synced: bool,
    /// Epoch ms of the last sync, if known.
    last_sync_ms: Option<u64>,
    /// Whether a time server answers; null while it is not known.
    reachable: Option<bool>,
    /// Why not, or null.
    problem: Option<Answer>,
    /// Online, unsynced for minutes, and no time server answers or no time
    /// service runs.
    show_warning: bool,
}

impl Status {
    fn of(read: Read) -> Status {
        let uses_timesyncd = read.service == Some(TIMESYNCD);
        let (mut server, mut source, mut source_file) = (None, None, None);
        if uses_timesyncd {
            server = read.timesyncd.server.or_else(|| read.servers.first().map(|s| s.server.clone()));
            let named = read.servers.iter().find(|s| Some(&s.server) == server.as_ref());
            source = server.as_ref().map(|_| named.map_or(Source::Default, |s| s.source));
            source_file = named.filter(|s| s.source == Source::File).map(|s| s.file.display().to_string());
        }
        let answer = read.check.filter(|c| c.online).and_then(|c| c.answer);
        // Not at once: a service that is just restarting is not active either.
        let no_service = read.service.is_none() && !read.synced && read.long_enough;
        let reachable = if read.server_synced { Some(true) } else { answer.map(|a| a == Answer::Answered) };
        Status {
            synced: read.synced,
            service: read.service,
            setting: read.setting,
            setting_used: read.service.is_none() || uses_timesyncd,
            service_file: read.service.filter(|_| !uses_timesyncd).map(service_file),
            server,
            address: read.timesyncd.address.filter(|_| uses_timesyncd),
            source,
            source_file,
            file_server: read.servers.iter().find(|s| s.source == Source::File).map(|s| s.server.clone()),
            server_synced: read.server_synced,
            last_sync_ms: read.last_sync_ms,
            reachable,
            problem: if no_service { Some(Answer::NoService) } else { answer.filter(|a| *a != Answer::Answered) },
            show_warning: no_service || (!read.synced && read.long_enough && reachable == Some(false)),
        }
    }
}

/// The servers to ask whether they answer: those set, else the service's own.
async fn servers_to_ask(service: Option<&str>, servers: &[Configured], fallback: &[String]) -> Vec<String> {
    match service {
        Some(TIMESYNCD) if !servers.is_empty() => servers.iter().map(|s| s.server.clone()).collect(),
        Some(TIMESYNCD) if !fallback.is_empty() => fallback.to_vec(),
        Some(TIMESYNCD) => DEFAULT_SERVERS.map(str::to_owned).to_vec(),
        Some(service) => daemon_servers(&tokio::fs::read_to_string(service_file(service)).await.unwrap_or_default()),
        None => Vec::new(),
    }
}

fn etc() -> &'static Path {
    Path::new("/etc/systemd")
}

async fn status() -> Status {
    // On its own, so that closing the page can't stop it half way.
    let _ = tokio::spawn(follow_own_files()).await;
    let synced = kernel_clock_synced();
    let service = active_service().await;
    let servers = configured(etc(), Path::new("/run/systemd"));
    let (mut timesyncd, mut last_sync_ms) = (Timesyncd::default(), None);
    if service == Some(TIMESYNCD) {
        timesyncd = ask_timesyncd().await.unwrap_or_default();
        last_sync_ms = std::fs::metadata(SYNCED_MARKER)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
    }
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let server_synced = synced && synced_lately(last_sync_ms, now_ms);
    // Another service keeps the kernel's answer current itself.
    let check = if server_synced || (synced && service != Some(TIMESYNCD)) {
        None
    } else {
        Some(check_servers(servers_to_ask(service, &servers, &timesyncd.fallback).await).await)
    };
    let long_enough = {
        let mut watch = WATCH.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        watch.note(now, synced, check.as_ref().is_some_and(|c| c.online));
        watch.long_enough(now)
    };
    Status::of(Read {
        synced, service, setting: read_setting(etc()), servers: &servers, timesyncd, last_sync_ms, server_synced, check,
        long_enough,
    })
}

/// Is the Pi online, and does any of `servers` answer? Kept for half a minute.
async fn check_servers(servers: Vec<String>) -> Check {
    let mut last = CHECK.lock().await;
    if let Some(check) = last.as_ref() {
        if check.servers == servers && check.at.elapsed() < CHECK_FOR {
            return check.clone();
        }
    }
    let online = crate::update::internet_reachable().await;
    let answer = if online { ask_servers(&servers).await } else { None };
    let check = Check { at: Instant::now(), servers, online, answer };
    *last = Some(check.clone());
    check
}

/// GET /api/system/time-sync
pub async fn get_time_sync(State(_s): State<AppState>) -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Json(status().await))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveBody {
    server: String,
}

/// PUT /api/system/time-sync `{"server": "192.0.2.1"}`; empty is automatic.
/// Answers the new status, with `test` telling whether that server answers.
pub async fn set_time_server(State(_s): State<AppState>, Json(body): Json<SaveBody>) -> Response {
    let server = match clean_server(&body.server) {
        Ok(server) => server,
        Err(why) => return crate::json_error(StatusCode::BAD_REQUEST, why).into_response(),
    };
    let _one = SAVING.lock().await;
    let service = active_service().await;
    if let Some(other) = service.filter(|s| *s != TIMESYNCD) {
        let why = format!("This Pi keeps its clock with {other}, which has its own settings.");
        return crate::json_error(StatusCode::CONFLICT, &why).into_response();
    }
    if read_setting(etc()) != server {
        let wanted = server.clone();
        let fallback = if service.is_some() { ask_timesyncd().await.unwrap_or_default().fallback } else { Vec::new() };
        let written = tokio::task::spawn_blocking(move || {
            let _rw = sentryusb_config::rootfs::WritableRoot::acquire();
            write_setting(etc(), &wanted, &fallback)
        })
        .await;
        if !matches!(written, Ok(Ok(()))) {
            tracing::warn!("time server: could not write the setting: {written:?}");
            return crate::json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not save the time server.").into_response();
        }
        tracing::info!("time server: {}", if server.is_empty() { "automatic" } else { &server });
        apply_setting().await;
    }
    let test = if server.is_empty() { None } else { Some(ask_server(&server, 123).await) };
    let mut answer = serde_json::to_value(status().await).unwrap_or_default();
    if let Some(fields) = answer.as_object_mut() {
        fields.insert("test".into(), serde_json::json!(test));
    }
    Json(answer).into_response()
}

/// Makes the list again with the new setting in it; then the service starts
/// over with it.
async fn apply_setting() {
    if Path::new(DISPATCHER).exists() {
        let _ = sentryusb_shell::run_with_timeout(DISPATCHER_FOR, DISPATCHER, &["none", "sentryusb-rebuild"]).await;
    }
    restart_timesyncd().await;
}

/// A service that is off stays off.
async fn restart_timesyncd() -> bool {
    let unit = format!("{TIMESYNCD}.service");
    // Several restarts in a row must not run into systemd's start limit.
    let _ = sentryusb_shell::run_with_timeout(Duration::from_secs(5), "systemctl", &["reset-failed", &unit]).await;
    if let Err(e) = sentryusb_shell::run_with_timeout(Duration::from_secs(20), "systemctl", &["try-restart", &unit]).await {
        tracing::warn!("time server: {TIMESYNCD} did not restart: {e}");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn names(servers: &[Configured]) -> Vec<(&str, Source)> {
        servers.iter().map(|s| (s.server.as_str(), s.source)).collect()
    }

    #[test]
    fn only_one_plain_address_or_name_is_accepted() {
        assert_eq!(clean_server("  ").unwrap(), "");
        for (typed, kept) in [
            (" 192.0.2.1\r\n", "192.0.2.1"),
            ("2001:DB8::1", "2001:db8::1"),
            ("Time.Example.com", "time.example.com"),
            ("router", "router"),
            ("0.pool.example.org", "0.pool.example.org"),
        ] {
            assert_eq!(clean_server(typed).unwrap(), kept);
        }
        for bad in [
            "0.0.0.0", "0.1.2.3", "127.0.0.1", "::1", "::", "224.0.1.1", "255.255.255.255", "ff02::101", "fe80::1",
            "::ffff:127.0.0.1", "localhost", "a.localhost", "192.0.2", "192.0.2.300", "192.0.2.1:123", "192.0.2.1/24",
            "a b", "a,b", "a\nNTP=b", "a\rb", "a\0b", "[Time]", "#x", "-a.example", "a-.example", "a..b", "a.example.",
            "time_server", "caf\u{e9}.example", "$(reboot)", "%H", "http://a.example",
            &"a".repeat(64), &format!("{}com", "abcdefgh.".repeat(30)),
        ] {
            assert!(clean_server(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn someones_own_file_is_first_and_the_setting_is_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let (etc, run) = (dir.path().join("etc"), dir.path().join("run"));
        assert!(configured(&etc, &run).is_empty());
        put(&etc.join("timesyncd.conf"), "[Time]\n#NTP=commented.example\nFallbackNTP=x.example\n");
        let own = etc.join("timesyncd.conf.d/50-local.conf");
        put(&own, "[Time]\nNTP=192.0.2.1\n");
        put(&run.join("timesyncd.conf.d").join(ROUTER_FILE), "[Time]\nNTP=192.0.2.9 192.0.2.1\nNTP=pool.example\n");

        write_setting(&etc, "time.example.com", &["pool.example".into(), "x\ny".into()]).unwrap();
        assert_eq!(read_setting(&etc), "time.example.com");
        assert_eq!(names(&configured(&etc, &run)), vec![
            ("192.0.2.1", Source::File),
            ("time.example.com", Source::Setting),
            // The usual servers follow the setting: it may not exist on
            // another network.
            ("pool.example", Source::Default),
            ("192.0.2.9", Source::Router),
        ]);
        write_setting(&etc, "192.0.2.7", &[]).unwrap();
        assert_eq!(read_setting(&etc), "192.0.2.7");
        assert_eq!(
            std::fs::read_to_string(setting_path(&etc)).unwrap().lines().skip(1).collect::<Vec<_>>(),
            vec!["[Time]", "NTP=192.0.2.7",
                "NTP=0.debian.pool.ntp.org 1.debian.pool.ntp.org 2.debian.pool.ntp.org 3.debian.pool.ntp.org"]
        );

        // Automatic again: only our own file goes.
        write_setting(&etc, "", &[]).unwrap();
        write_setting(&etc, "", &[]).unwrap();
        assert_eq!(read_setting(&etc), "");
        assert_eq!(std::fs::read_to_string(&own).unwrap(), "[Time]\nNTP=192.0.2.1\n");
        assert_eq!(std::fs::read_dir(etc.join("timesyncd.conf.d")).unwrap().count(), 1, "nothing left behind");

        // The whole list in our runtime file: those that answered are first,
        // and each is still known by where it came from.
        write_setting(&etc, "192.0.2.7", &[]).unwrap();
        put(&run.join("timesyncd.conf.d").join(ROUTER_FILE),
            "# x\n# gateway=192.0.2.8\n# router=192.0.2.9 192.0.2.8\n[Time]\nNTP=\n\
             NTP=192.0.2.8 pool.example 192.0.2.1 192.0.2.7 192.0.2.9 0.debian.pool.ntp.org\n");
        let servers = configured(&etc, &run);
        assert_eq!(names(&servers), vec![
            ("192.0.2.8", Source::Gateway),
            ("pool.example", Source::Default),
            ("192.0.2.1", Source::File),
            ("192.0.2.7", Source::Setting),
            ("192.0.2.9", Source::Router),
            ("0.debian.pool.ntp.org", Source::Default),
        ]);
        assert_eq!(servers[2].file, own);
        assert_eq!(serde_json::json!(Source::Gateway), "gateway");
        write_setting(&etc, "", &[]).unwrap();

        // The same name in /etc replaces the one in /run; an empty line clears.
        put(&etc.join("timesyncd.conf.d").join(ROUTER_FILE), "");
        put(&etc.join("timesyncd.conf.d/70-x.conf"), "[Other]\nNTP=no.example\n[Time]\nNTP=\nNTP = a.example\n");
        assert_eq!(names(&configured(&etc, &run)), vec![("a.example", Source::File)]);
    }

    /// The script that writes the router's file uses the same names, and
    /// systemd reads that file last.
    #[test]
    fn file_names_match_the_network_script() {
        let script = include_str!("../../../setup/pi/nm-timesync.sh");
        assert!(script.contains(&format!("$runtime/{ROUTER_FILE}")));
        for call in ["sentryusb-rebuild)", "sentryusb-retry)", "sentryusb-check)", "sentryusb-compare)", "then echo changed; fi"] {
            assert!(script.contains(call), "{call}");
        }
        assert!(script.contains("echo \"restarted $unit\""));
        assert!(script.contains("state=${SENTRYUSB_TIMESYNC_STATE:-/run/sentryusb-timesync}\n"));
        assert!(script.contains("pending=$state/compare\n") && COMPARE_PENDING == "/run/sentryusb-timesync/compare");
        assert!(include_str!("../../../run/archiveloop").contains(&format!("CLOCK_CHECKPOINT_FILE={CLOCK_CHECKPOINT}\n")));
        assert!(script.contains("# gateway=$router\n# router=$("));
        assert!("50-local.conf" < SETTING_FILE && SETTING_FILE < ROUTER_FILE);
        assert!(script.contains(&format!("for unit in {}; do", TIME_SERVICES.join(" "))));
        let patch = include_str!("../../../setup/pi/apply-runtime-patches.sh");
        assert!(patch.contains("dispatcher.d/60-sentryusb-timesync") && DISPATCHER.ends_with("dispatcher.d/60-sentryusb-timesync"));
    }

    #[test]
    fn timesyncd_and_other_daemons_are_read() {
        assert_eq!(
            parse_timesyncd("SystemNTPServers=192.0.2.9 c.example\nFallbackNTPServers=a.example b.example\nServerName=a.example\nServerAddress=192.0.2.1\n"),
            Timesyncd {
                server: Some("a.example".into()),
                address: Some("192.0.2.1".into()),
                loaded: vec!["192.0.2.9".into(), "c.example".into()],
                fallback: vec!["a.example".into(), "b.example".into()],
            }
        );
        assert_eq!(parse_timesyncd("ServerName=\nServerAddress=\n"), Timesyncd::default());
        assert_eq!(
            daemon_servers("# server x\npool 0.p.example iburst\nserver -4 192.0.2.1\nserver 127.127.1.0\nrestrict default\npool\n"),
            vec!["0.p.example", "192.0.2.1"]
        );
    }

    fn check(online: bool, answer: Option<Answer>) -> Option<Check> {
        Some(Check { at: Instant::now(), servers: vec![], online, answer })
    }

    fn view(synced: bool, check: Option<Check>, long_enough: bool) -> Status {
        Status::of(Read {
            synced, service: Some(TIMESYNCD), setting: String::new(), servers: &[], timesyncd: Timesyncd::default(),
            last_sync_ms: None, server_synced: false, check, long_enough,
        })
    }

    #[test]
    fn the_warning_needs_online_minutes_unsynced_and_no_answer() {
        for silent in [Answer::Silent, Answer::NameLookup, Answer::NotSet] {
            let s = view(false, check(true, Some(silent)), true);
            assert!(s.show_warning && s.reachable == Some(false) && s.problem == Some(silent));
        }
        // Only just online and unsynced.
        assert!(!view(false, check(true, Some(Answer::Silent)), false).show_warning);
        // Offline.
        let s = view(false, check(false, None), true);
        assert!(!s.show_warning && s.reachable.is_none() && s.problem.is_none());
        // A server answers: the clock just needs a moment.
        let s = view(false, check(true, Some(Answer::Answered)), true);
        assert!(!s.show_warning && s.reachable == Some(true) && s.problem.is_none());
        // Nobody to ask.
        let s = view(false, check(true, None), true);
        assert!(!s.show_warning && s.reachable.is_none());
        // Synced, nobody asked: not known.
        let s = view(true, None, true);
        assert!(!s.show_warning && s.reachable.is_none());
    }

    #[test]
    fn an_unsynced_clock_without_a_time_service_says_so() {
        let view = |synced, long_enough| Status::of(Read {
            synced, service: None, setting: String::new(), servers: &[], timesyncd: Timesyncd::default(),
            last_sync_ms: None, server_synced: false, check: check(true, None), long_enough,
        });
        let s = view(false, true);
        assert!(s.show_warning && s.problem == Some(Answer::NoService) && s.service.is_none() && s.reachable.is_none());
        assert_eq!(serde_json::to_value(&s).unwrap()["problem"], "no_service");
        for s in [view(false, false), view(true, true)] {
            assert!(!s.show_warning && s.problem.is_none());
        }
    }

    /// The kernel's "synced" outlives the last sync by hours, so it says
    /// nothing about a server just saved, or about a network that blocks now.
    #[test]
    fn a_synced_clock_does_not_vouch_for_a_silent_server() {
        let s = view(true, check(true, Some(Answer::Silent)), true);
        assert!(s.synced && !s.server_synced && !s.show_warning);
        assert_eq!((s.reachable, s.problem), (Some(false), Some(Answer::Silent)));

        let hour = 3_600_000;
        assert!(synced_lately(Some(9 * hour), 10 * hour));
        assert!(!synced_lately(Some(7 * hour), 10 * hour), "too long ago");
        assert!(!synced_lately(None, 10 * hour), "not since the service started");
        assert!(!synced_lately(Some(11 * hour), 10 * hour), "the clock was set back");
        let s = Status::of(Read {
            synced: true, service: Some(TIMESYNCD), setting: String::new(), servers: &[], timesyncd: Timesyncd::default(),
            last_sync_ms: Some(1), server_synced: true, check: None, long_enough: false,
        });
        assert_eq!((s.server_synced, s.reachable), (true, Some(true)));
    }

    /// The router's server arrives while the clock counts as synced from
    /// another network; hours later the clock is unsynced and no connection
    /// event comes to restart the service.
    #[test]
    fn servers_set_while_synced_are_loaded_once_unsynced() {
        let dir = tempfile::tempdir().unwrap();
        let (etc, run) = (dir.path().join("etc"), dir.path().join("run"));
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut reload = Reload::default();
        assert!(!reload.due(at(0), false, &configured(&etc, &run), &[]), "nothing set");

        let ours = run.join("timesyncd.conf.d").join(ROUTER_FILE);
        put(&ours, "# own=\n# gateway=\n# router=192.0.2.1\n[Time]\nNTP=\nNTP=192.0.2.1 pool.example\n");
        let servers = configured(&etc, &run);
        assert!(!reload.due(at(60), true, &servers, &[]), "never while synced");
        assert!(reload.due(at(120), false, &servers, &[]));
        let loaded = ["192.0.2.1".to_owned(), "pool.example".to_owned()];
        assert!(!reload.due(at(180), false, &servers, &loaded), "it has them now");
        // It did not take: not every minute, but again later.
        assert!(!reload.due(at(240), false, &servers, &[]));
        assert!(reload.due(at(720), false, &servers, &[]));
        // Someone's new file does not wait for that, once it is in the list.
        put(&etc.join("timesyncd.conf.d/50-local.conf"), "[Time]\nNTP=192.0.2.5\n");
        put(&ours, "# own=192.0.2.5\n# gateway=\n# router=192.0.2.1\n[Time]\nNTP=\nNTP=192.0.2.5 192.0.2.1 pool.example\n");
        assert!(reload.due(at(780), false, &configured(&etc, &run), &loaded));
    }

    /// Our runtime file hides a changed file, so a change has to be noticed,
    /// and timesyncd has to start over when it has another list.
    #[test]
    fn a_changed_file_is_noticed_and_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let (etc, run) = (dir.path().join("etc"), dir.path().join("run"));
        let own = etc.join("timesyncd.conf.d/50-local.conf");
        let ours = run.join("timesyncd.conf.d").join(ROUTER_FILE);
        put(&etc.join("timesyncd.conf"), "[Time]\n#NTP=\n");
        put(&own, "[Time]\nNTP=192.0.2.1\n");
        put(&ours, "# own=192.0.2.1\n[Time]\nNTP=\nNTP=192.0.2.1 pool.example\n");
        let before = own_files(&etc, &run);
        assert_eq!(before.len(), 2);
        let loaded = ["192.0.2.1".to_owned(), "pool.example".to_owned()];
        assert!(!list_differs(&configured(&etc, &run), &loaded));

        // Our own file changes with the network; that is none of it.
        put(&ours, "# own=192.0.2.1\n[Time]\nNTP=\nNTP=pool.example 192.0.2.1\n");
        assert_eq!(own_files(&etc, &run), before);
        assert!(list_differs(&configured(&etc, &run), &loaded), "another order");

        put(&own, "[Time]\nNTP=192.0.2.5\n");
        assert_ne!(own_files(&etc, &run), before, "edited");
        put(&ours, "# own=192.0.2.5\n[Time]\nNTP=\nNTP=192.0.2.5 pool.example\n");
        assert!(list_differs(&configured(&etc, &run), &loaded));
        std::fs::remove_file(&own).unwrap();
        assert_eq!(own_files(&etc, &run).len(), 1, "removed");
        put(&run.join("timesyncd.conf.d/55-x.conf"), "[Time]\nNTP=192.0.2.6\n");
        assert_eq!(own_files(&etc, &run).len(), 2, "added");
    }

    #[test]
    fn all_servers_are_asked_again_soon_while_unsynced() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut retry = Retry::default();
        assert!(!retry.due(at(0), false, false, false), "offline");
        assert_eq!(retry.wait(at(0), false), Duration::from_secs(15));
        // Online from here: the network script has just asked.
        assert!(!retry.due(at(10), false, true, false));
        assert_eq!(retry.wait(at(10), false), Duration::from_secs(15));
        let mut tries = vec![];
        let mut now = 10;
        while now < 700 {
            now += retry.wait(at(now), false).as_secs();
            if retry.due(at(now), false, true, false) {
                tries.push(now - 10);
            }
        }
        assert_eq!(tries, vec![15, 45, 105, 285, 465, 645]);
        // Synced: nothing, and from the start when it gets lost.
        assert!(!retry.due(at(2000), true, false, false));
        assert_eq!(retry.wait(at(2000), true), WATCH_EVERY);
        assert!(!retry.due(at(3000), false, true, false));
        assert!(retry.due(at(3015), false, true, false));
    }

    #[test]
    fn a_server_left_out_is_asked_again_now_and_then_offline() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut retry = Retry::default();
        let mut tries = vec![];
        let mut now = 0;
        while now < 1000 {
            if retry.due(at(now), false, false, true) {
                tries.push(now);
            }
            now += retry.wait(at(now), false).as_secs();
        }
        assert_eq!(tries, vec![300, 600, 900]);
        // Nothing is left out any more, or the clock is synced: from the start.
        assert!(!retry.due(at(2000), false, false, false));
        assert!(!retry.due(at(2001), false, false, true));
        assert!(!retry.due(at(2100), true, false, true));
        assert!(!retry.due(at(2400), false, false, true));
        // Online the short waits count, from the start.
        assert!(!retry.due(at(2410), false, true, true));
        assert!(retry.due(at(2425), false, true, true));

        let run = tempfile::tempdir().unwrap();
        assert!(!server_left_out(run.path()));
        for (line, out) in [("# left-out=", false), ("# left-out=192.0.2.1", true)] {
            put(&run.path().join("timesyncd.conf.d").join(ROUTER_FILE), &format!("{line}\n[Time]\nNTP=\nNTP=pool.example\n"));
            assert_eq!(server_left_out(run.path()), out, "{line}");
        }
    }

    #[test]
    fn the_watch_starts_over_when_offline_or_synced() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut watch = Watch { since: None };
        assert!(!watch.long_enough(at(0)));
        watch.note(at(0), false, true);
        watch.note(at(170), false, true);
        assert!(!watch.long_enough(at(170)));
        assert!(watch.long_enough(at(180)));
        watch.note(at(190), false, false);
        assert!(!watch.long_enough(at(400)));
        watch.note(at(400), false, true);
        watch.note(at(500), true, false);
        assert!(!watch.long_enough(at(900)));
    }

    #[test]
    fn the_server_in_use_is_traced_to_its_source() {
        let servers = [
            Configured { server: "192.0.2.1".into(), source: Source::File, file: "/etc/x/50-local.conf".into() },
            Configured { server: "t.example".into(), source: Source::Setting, file: "/etc/x/60.conf".into() },
        ];
        let with = |server: Option<&str>, service| {
            Status::of(Read {
                synced: true, service, setting: "t.example".into(), servers: &servers,
                timesyncd: Timesyncd { server: server.map(str::to_owned), ..Timesyncd::default() },
                last_sync_ms: Some(5), server_synced: true, check: None, long_enough: false,
            })
        };
        let s = with(None, Some(TIMESYNCD));
        assert_eq!((s.server.as_deref(), s.source, s.source_file.as_deref()),
            (Some("192.0.2.1"), Some(Source::File), Some("/etc/x/50-local.conf")));
        assert_eq!(s.file_server.as_deref(), Some("192.0.2.1"));
        let s = with(Some("t.example"), Some(TIMESYNCD));
        assert_eq!((s.source, s.source_file, s.last_sync_ms), (Some(Source::Setting), None, Some(5)));
        assert_eq!(with(Some("pool.example"), Some(TIMESYNCD)).source, Some(Source::Default));
        // Another time service: none of timesyncd's files count.
        let s = with(None, Some("chrony"));
        assert!(s.server.is_none() && s.source.is_none() && !s.setting_used);
        assert_eq!(s.service_file, Some("/etc/chrony/chrony.conf"));
        assert!(with(None, None).setting_used);
        assert!(with(None, Some(TIMESYNCD)).service_file.is_none());
    }

    #[test]
    fn one_answer_is_enough() {
        use Answer::*;
        assert_eq!(overall(&[NameLookup, Answered, Silent]), Some(Answered));
        assert_eq!(overall(&[Silent, NotSet]), Some(NotSet));
        assert_eq!(overall(&[NameLookup, Silent]), Some(Silent));
        assert_eq!(overall(&[NameLookup]), Some(NameLookup));
        assert_eq!(overall(&[]), None);
        // The words the page knows.
        assert_eq!(
            serde_json::json!([Answered, NotSet, Silent, NameLookup]),
            serde_json::json!(["answered", "not_set", "no_answer", "name_lookup"])
        );
    }

    /// systemd-timesyncd drops these, so the clock would never be set.
    #[test]
    fn a_server_without_the_time_itself_does_not_count() {
        let answer = |first: u8, stratum: u8| {
            let mut packet = [0u8; 48];
            (packet[0], packet[1]) = (first, stratum);
            packet[40..44].copy_from_slice(&(NTP_2025 + 5).to_be_bytes());
            packet[24..32].copy_from_slice(&7u64.to_be_bytes());
            read_ntp_answer(&packet, 7)
        };
        for (first, stratum) in [(0x24, 1), (0x24, 15), (0x64, 3), (0x1c, 2)] {
            assert_eq!(answer(first, stratum), Some(Answer::Answered), "{first:#x} {stratum}");
        }
        for (first, stratum) in [(0xe4, 3), (0xe4, 16), (0x24, 0), (0x24, 16), (0x24, 255)] {
            assert_eq!(answer(first, stratum), Some(Answer::NotSet), "{first:#x} {stratum}");
        }
        assert_eq!(answer(0x23, 2), None, "not from a server");
        // (root delay, root dispersion, time sent)
        let more = |delay: u32, dispersion: u32, sent: u32| {
            let mut packet = [0u8; 48];
            (packet[0], packet[1]) = (0x24, 2);
            for (at, value) in [(4, delay), (8, dispersion), (28, 7), (40, sent)] {
                packet[at..at + 4].copy_from_slice(&value.to_be_bytes());
            }
            read_ntp_answer(&packet, 7)
        };
        let second = 1 << 16;
        for (delay, dispersion, sent) in [(second, second, NTP_2025), (0, 0, 1), (2 * second, 4 * second, NTP_2025)] {
            assert_eq!(more(delay, dispersion, sent), Some(Answer::Answered));
        }
        // No time, 1970 and a server that is unsure by more than 5 s.
        for (delay, dispersion, sent) in [(0, 0, 0), (0, 0, NTP_1970 as u32), (0, 6 * second, NTP_2025), (u32::MAX, 0, NTP_2025)] {
            assert_eq!(more(delay, dispersion, sent), Some(Answer::NotSet));
        }
        assert_eq!(read_ntp_answer(&[0x24; 47], 7), None);
    }

    #[tokio::test]
    async fn a_server_must_answer_this_very_request() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            // The first request gets a stray answer only; the second a real one.
            for real in [false, true] {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                assert_eq!((n, buf[0]), (48, 0x23));
                let mut answer = [0u8; 48];
                (answer[0], answer[1]) = (0x24, 2);
                answer[40..44].copy_from_slice(&NTP_2025.to_be_bytes());
                if real {
                    answer[24..32].copy_from_slice(&buf[40..48]);
                }
                server.send_to(&answer, from).await.unwrap();
            }
        });
        assert_eq!(ask_server("127.0.0.1", port).await, Answer::Answered);
        task.await.unwrap();

        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(ask_server("127.0.0.1", silent.local_addr().unwrap().port()).await, Answer::Silent);
        assert_eq!(ask_server("no-such-host.invalid", 123).await, Answer::NameLookup);
    }

    #[test]
    fn the_time_most_servers_agree_on_counts() {
        let own = 50.0;
        // Each at an address of its own.
        let agreed_time = |clocks: &[f64], own| {
            let clocks: Vec<_> = (1u8..).zip(clocks).map(|(x, at)| Some(([192, 0, 2, x].into(), *at))).collect();
            super::agreed_time(&clocks, own)
        };
        assert_eq!(agreed_time(&[], own), None);
        assert_eq!(agreed_time(&[100.0], own), Some((1, 100.0)));
        assert_eq!(agreed_time(&[900.0, 100.0, 102.0], own), Some((2, 102.0)), "the most, not the latest");
        assert_eq!(agreed_time(&[100.0, 900.0], own), Some((1, 900.0)), "one against one: an unset clock is behind");
        let years = own + 2.0 * TOO_FAR_AHEAD;
        assert_eq!(agreed_time(&[years, 100.0], own), Some((1, 100.0)), "nor is it years ahead");
        assert_eq!(agreed_time(&[years, years + 1.0, 100.0], own), Some((2, years + 1.0)), "unless the Pi is wrong");
        // Also over the day in 2036 when the seconds start over.
        let at = |sent: u32| {
            let mut packet = [0u8; 48];
            packet[40..44].copy_from_slice(&sent.to_be_bytes());
            packet[44] = 0x80;
            ntp_time(&packet)
        };
        assert_eq!(at(NTP_2025), f64::from(NTP_2025) + 0.5);
        assert_eq!(at(1) - at(u32::MAX), 2.0);
    }

    /// A time server on `ip` that answers after `delay_ms`, or never.
    async fn serve(ip: &str, port: u16, delay_ms: Option<u64>, leap: u8) -> u16 {
        serve_time(ip, port, delay_ms, leap, NTP_2025 + 40_000_000).await
    }

    async fn serve_time(ip: &str, port: u16, delay_ms: Option<u64>, leap: u8, time: u32) -> u16 {
        let socket = UdpSocket::bind((ip, port)).await.unwrap();
        let port = socket.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            while let Ok((_, from)) = socket.recv_from(&mut buf).await {
                let Some(delay) = delay_ms else { continue };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let mut answer = [0u8; 48];
                (answer[0], answer[1]) = (leap << 6 | 0x24, 2);
                answer[24..32].copy_from_slice(&buf[40..48]);
                answer[40..44].copy_from_slice(&time.to_be_bytes());
                let _ = socket.send_to(&answer, from).await;
            }
        });
        port
    }

    /// On loopback, as if each were a public server.
    #[cfg(target_os = "linux")]
    async fn ask_all(servers: &[String], port: u16, floor: Floor) -> Round {
        ask_all_from(servers, port, floor, &[]).await
    }

    /// The owner's case: the first one is silent and the next ones answer.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn all_servers_are_asked_at_once() {
        let port = serve("127.0.0.1", 0, None, 0).await;
        serve("127.0.0.2", port, Some(200), 0).await;
        serve("127.0.0.3", port, Some(0), 3).await;
        serve("127.0.0.4", port, Some(0), 0).await;
        let list = |ips: &[&str]| ips.iter().map(|ip| ip.to_string()).collect::<Vec<_>>();

        let start = Instant::now();
        let all = list(&["127.0.0.1", "no-such-host.invalid", "127.0.0.2", "127.0.0.3", "127.0.0.4"]);
        assert_eq!(ask_all(&all, port, Floor::default()).await.answered, list(&["127.0.0.2", "127.0.0.4"]), "in the order of the list");
        assert!(start.elapsed() < Duration::from_millis(1500), "{:?}", start.elapsed());

        let start = Instant::now();
        assert_eq!(ask_all(&list(&["127.0.0.1"; 10]), port, Floor::default()).await, Round::default());
        assert!(start.elapsed() < Duration::from_millis(3000), "{:?}", start.elapsed());
        assert_eq!(ask_all(&[], port, Floor::default()).await, Round::default());
    }

    /// The gateway is asked without anyone having chosen it, and its clock may
    /// stand at the day its software was made.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_gateway_with_another_time_is_not_put_first() {
        let port = serve_time("127.0.1.1", 0, Some(0), 0, NTP_2025 + 15_000_000).await;
        // Later than the others get once there is a good answer.
        serve("127.0.1.2", port, Some(900), 0).await;
        let list = |ips: &[&str]| ips.iter().map(|ip| ip.to_string()).collect::<Vec<_>>();
        let wrong = list(&["127.0.1.1"]);
        assert_eq!(ask_all(&list(&["127.0.1.1", "127.0.1.2"]), port, Floor::default()).await,
            Round { answered: list(&["127.0.1.2"]), wrong: wrong.clone(), ..Round::default() });
        serve("127.0.1.3", port, Some(0), 0).await;
        serve("127.0.1.4", port, Some(100), 0).await;
        assert_eq!(ask_all(&list(&["127.0.1.1", "127.0.1.3", "127.0.1.4"]), port, Floor::default()).await,
            Round { answered: list(&["127.0.1.3", "127.0.1.4"]), wrong: wrong.clone(), clock_off: Some(true), ..Round::default() });
        // The only one there is: nothing speaks against it.
        assert_eq!(ask_all(&wrong, port, Floor::default()).await.answered, wrong);
    }

    /// Loopback stands for the Pi's network: the router under two addresses.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_network_of_the_pi_is_one_witness() {
        let port = serve("127.0.2.1", 0, Some(0), 0).await;
        serve("127.0.2.2", port, Some(0), 0).await;
        let both = ["127.0.2.1", "127.0.2.2"].map(String::from);
        let years_ago = Floor { built: BUILT + 3650 * DAY, saved: None };
        assert_eq!(super::ask_all(&both, port, years_ago).await, Round { refused: both.to_vec(), ..Round::default() });
        assert_eq!(super::ask_all(&both, port, Floor::default()).await, Round { answered: both.to_vec(), ..Round::default() });
    }

    const DAY: u64 = 86_400;
    /// A made-up day the program was built, in unix seconds.
    const BUILT: u64 = 1_790_000_000;

    /// Judges servers "0", "1", ... at 192.0.2.x, given as (x, unix seconds).
    fn judged(clocks: &[(u8, u64)], own: u64, saved: Option<u64>) -> Round {
        let clocks: Vec<_> = clocks.iter().map(|(x, unix)| (IpAddr::from([192, 0, 2, *x]), *unix)).collect();
        judged_at(&clocks, own, saved)
    }

    /// The same with any addresses; the Pi has 198.51.100.7/24 and 2001:db8:1::7/64.
    fn judged_at(clocks: &[(IpAddr, u64)], own: u64, saved: Option<u64>) -> Round {
        let networks = [("198.51.100.7", "255.255.255.0"), ("2001:db8:1::7", "ffff:ffff:ffff:ffff::"), ("192.0.2.99", "0.0.0.0")]
            .map(|(ip, mask)| (ip.parse().unwrap(), mask.parse().unwrap()));
        let names: Vec<String> = (0..clocks.len()).map(|n| n.to_string()).collect();
        let at = |unix: u64| (unix + NTP_1970) as f64;
        let clocks: Vec<_> = clocks.iter().map(|(ip, unix)| Some((witness(*ip, &networks), at(*unix)))).collect();
        judge(&names, &clocks, at(own), Floor { built: BUILT, saved })
    }

    fn round(answered: &[&str], wrong: &[&str], doubtful: &[&str], refused: &[&str], clock_off: Option<bool>) -> Round {
        let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        Round { answered: list(answered), wrong: list(wrong), doubtful: list(doubtful), refused: list(refused), clock_off }
    }

    #[test]
    fn a_lone_server_behind_the_known_time_is_not_believed() {
        let saved = BUILT + 100 * DAY;
        let now = saved + 3600;
        assert_eq!(judged(&[(1, now)], saved, Some(saved)), round(&["0"], &[], &[], &[], None), "plausible: used");
        assert_eq!(judged(&[(1, saved - 60)], saved, Some(saved)).answered, ["0"], "the Pi's clock ran ahead a little");
        assert_eq!(judged(&[(1, saved - DAY)], saved, Some(saved)), round(&[], &[], &["0"], &[], None));
        assert_eq!(judged(&[(1, BUILT - DAY)], saved, Some(saved)), round(&[], &[], &[], &["0"], None));
        assert_eq!(judged(&[(1, BUILT - DAY)], 0, None).refused, ["0"], "no saved time: the build date is left");
        assert_eq!(judged(&[(1, now + 3650 * DAY)], saved, Some(saved)), round(&[], &[], &[], &["0"], None), "years ahead");
        assert_eq!(judged(&[(1, now + 3650 * DAY)], 0, None).refused, ["0"], "years ahead of the build date");
        assert_eq!(judged(&[(1, now + 3650 * DAY), (2, saved - DAY)], saved, Some(saved)), round(&[], &[], &["1"], &["0"], None));
        // Two that do not agree: the one behind is not kept as a spare.
        assert_eq!(judged(&[(1, saved - DAY), (2, now)], saved, Some(saved)), round(&["1"], &[], &[], &["0"], None));
        // All behind: the latest may be let in after a while, not the others.
        assert_eq!(judged(&[(1, saved - 9 * DAY), (2, saved - DAY), (3, saved - 2 * DAY)], saved, Some(saved)),
            round(&[], &[], &["1"], &["0", "2"], None));
        // The router by address and by name is one server.
        assert_eq!(judged(&[(1, saved - DAY), (1, saved - DAY)], saved, Some(saved)), round(&[], &[], &["0", "1"], &[], None));
        assert_eq!(judged(&[(1, now), (1, now)], saved, Some(saved)), round(&["0", "1"], &[], &[], &[], None));
    }

    #[test]
    fn several_servers_win_over_a_wrong_saved_time() {
        let now = BUILT + 100 * DAY;
        for saved in [None, Some(0), Some(now + DAY), Some(now + 900 * DAY), Some(u64::MAX)] {
            assert_eq!(judged(&[(1, now), (2, now + 1)], now, saved), round(&["0", "1"], &[], &[], &[], Some(false)), "{saved:?}");
        }
        // Centuries ahead is damaged: it speaks against nobody.
        assert_eq!(judged(&[(1, now)], now, Some(u64::MAX)).answered, ["0"]);
        assert_eq!(judged(&[(1, BUILT - DAY), (2, BUILT - DAY)], now, None).answered, ["0", "1"], "even over the build date");

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clock_checkpoint");
        assert_eq!(Floor::from_file(BUILT, &file).saved, None, "missing");
        for (text, saved) in [("1790000001\n", Some(BUILT + 1)), ("", None), ("17x\n", None), ("-5", None), ("\0\0\0", None)] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(Floor::from_file(BUILT, &file).saved, saved, "{text:?}");
        }
    }

    /// The router may be there as the gateway, by IPv6 and as offered by DHCP.
    #[test]
    fn local_servers_are_one_witness() {
        let saved = BUILT + 100 * DAY;
        let (now, behind) = (saved + 3600, saved - DAY);
        let at = |ip: &str, unix: u64| (ip.parse::<IpAddr>().unwrap(), unix);
        let gateway = "198.51.100.1";
        let local = ["10.0.0.1", "172.16.0.1", "169.254.0.1", "::ffff:10.0.0.1", "fe80::1", "fd00::1", "198.51.100.2", "2001:db8:1::1"];
        for other in local {
            let both = |unix| judged_at(&[at(gateway, unix), at(other, unix)], saved, Some(saved));
            assert_eq!(both(behind), round(&[], &[], &["0", "1"], &[], None), "{other}");
            assert_eq!(both(BUILT - DAY), round(&[], &[], &[], &["0", "1"], None), "{other}");
            assert_eq!(both(now), round(&["0", "1"], &[], &[], &[], None), "{other}: plausible, and no word on the Pi's clock");
        }
        // One public server that agrees makes it two.
        for public in ["192.0.2.1", "2001:db8:2::1"] {
            assert_eq!(judged_at(&[at(gateway, behind), at(public, behind)], behind, Some(saved)),
                round(&["0", "1"], &[], &[], &[], Some(false)), "{public}");
        }
        // However many local ones agree, they do not outvote it.
        assert_eq!(judged_at(&[at(gateway, behind), at("fe80::1", behind), at("192.0.2.1", now)], behind, None),
            round(&["2"], &["0", "1"], &[], &[], None));
    }

    #[test]
    fn only_several_servers_tell_that_the_clock_is_off() {
        let now = BUILT + 100 * DAY;
        let off = |own| judged(&[(1, now - 50 * DAY), (2, now), (3, now)], own, None);
        assert_eq!(off(now + 4).clock_off, Some(false));
        assert_eq!(off(now + 6).clock_off, Some(true));
        assert_eq!(off(now - 50 * DAY), round(&["1", "2"], &["0"], &[], &[], Some(true)), "the router's time is in use");
        assert_eq!(judged(&[(1, now)], now - DAY, None).clock_off, None);
        assert_eq!(judged(&[(1, now), (2, now + DAY)], now, None).clock_off, None, "one against one");
    }

    #[test]
    fn a_synced_clock_is_compared_only_while_that_is_pending() {
        assert_eq!(script_call(true, true, true, false, false), Some(&["none", "sentryusb-compare"][..]));
        assert_eq!(script_call(true, true, false, false, false), None);
        assert_eq!(script_call(true, false, true, false, false), None, "offline");
        assert_eq!(script_call(false, true, true, false, true), None, "not yet");
        assert_eq!(script_call(false, true, true, true, false), Some(&["none", "sentryusb-retry"][..]));
        assert_eq!(script_call(false, true, true, true, true), Some(&["none", "sentryusb-retry", "long"][..]));
        assert_eq!(script_call(false, false, true, true, false), Some(&["none", "sentryusb-retry"][..]), "offline, a server is left out");
        assert_eq!(script_call(false, false, true, false, false), None);
    }
}
