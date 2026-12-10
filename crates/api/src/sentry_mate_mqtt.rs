//! A small MQTT 3.1.1 subscriber for Sentry Mate's broker.
//!
//! Sentry Mate (the Android CAN bridge app in the car) publishes decoded CAN
//! signals to the owner's MQTT broker, per car under `sentrymate/<car name>`.
//! The winter precondition feature only needs a handful of topics (battery
//! temperatures, charge cable, gear and status), so this is a hand-written
//! client: CONNECT,
//! SUBSCRIBE at QoS 0, PINGREQ, and reading PUBLISH. A full MQTT crate would
//! pull in far more than that.
//!
//! TLS (mqtts://) uses the same aws-lc-rs provider as the rest of the Pi.
//! Without a pin the broker must have a certificate from a public CA that
//! matches its host name. With a pin, only a leaf certificate with that
//! SHA-256 is accepted, which is how a self-signed home broker is trusted.
//! Plain mqtt:// is only used when the owner allowed it.

use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;

/// Seconds between PINGREQs the broker should expect from us.
const KEEPALIVE_SECS: u16 = 30;
/// A packet bigger than this is not one of Sentry Mate's; refusing it keeps
/// a broken or hostile broker from making the Pi buffer without limit.
const MAX_PACKET: usize = 64 * 1024;
/// How long connecting, the TLS handshake and CONNACK may each take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest wait between reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A session must stay up this long after subscribing before its failure
/// starts the backoff over. A broker that accepts the subscription and then
/// always drops us (an oversized retained message, an ACL that disconnects)
/// would otherwise be redialled every second forever.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);

/// Where the broker is, parsed from mqtts://host[:port] or mqtt://host[:port].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerUrl {
    pub tls: bool,
    /// Without brackets, also for IPv6.
    pub host: String,
    pub port: u16,
}

/// Parse a broker URL. Plain mqtt:// is refused unless `allow_plain`: the
/// broker password and the car's data would otherwise cross the network
/// unencrypted.
pub fn parse_broker_url(url: &str, allow_plain: bool) -> Result<BrokerUrl, String> {
    let url = url.trim();
    let (tls, rest) = if let Some(rest) = url.strip_prefix("mqtts://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("mqtt://") {
        if !allow_plain {
            return Err("mqtt:// is not encrypted. Use mqtts://, or allow unencrypted MQTT".into());
        }
        (false, rest)
    } else {
        return Err("The broker address must start with mqtts:// (or mqtt://)".into());
    };
    let default_port = if tls { 8883 } else { 1883 };
    let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
        let (host, after) = v6.split_once(']').ok_or("Missing ] in the broker address")?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("The broker's IPv6 address is not valid".into());
        }
        (host, after.strip_prefix(':').map(Some).unwrap_or(if after.is_empty() { None } else { Some("") }))
    } else {
        match rest.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        }
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && (host.contains(':') || host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
    if !host_ok {
        return Err("The broker address needs a host name and nothing after the port".into());
    }
    let port = match port {
        None => default_port,
        Some(p) => match p.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return Err("The broker port must be a number from 1 to 65535".into()),
        },
    };
    Ok(BrokerUrl { tls, host: host.to_string(), port })
}

/// Normalize a certificate SHA-256 pin to `AA:BB:...` (the form `openssl x509
/// -fingerprint -sha256` prints). Empty stays empty (no pin).
pub fn normalize_pin(pin: &str) -> Result<String, String> {
    let hex: String = pin.trim().chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
    if hex.is_empty() {
        return Ok(String::new());
    }
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("The certificate pin must be a SHA-256 fingerprint: 64 hex digits".into());
    }
    let upper = hex.to_ascii_uppercase();
    Ok(upper.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect::<Vec<_>>().join(":"))
}

/// The pin as bytes, or None when there is no (valid) pin.
pub fn pin_bytes(pin: &str) -> Option<[u8; 32]> {
    let normalized = normalize_pin(pin).ok()?;
    let raw = hex::decode(normalized.replace(':', "")).ok()?;
    raw.try_into().ok()
}

/// Everything one connection needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MqttConfig {
    pub broker: BrokerUrl,
    pub user: String,
    pub pass: String,
    pub pin: Option<[u8; 32]>,
    /// Topics to subscribe to at QoS 0.
    pub topics: Vec<String>,
}

/// What the client reports to its owner.
#[derive(Clone, Debug, PartialEq)]
pub enum MqttEvent {
    /// No broker configured.
    Off,
    Connecting,
    /// Connected and subscribed. The text says where.
    Connected(String),
    /// The connection failed or dropped; the text says why in plain words.
    Error(String),
    Message { topic: String, payload: Vec<u8> },
}

// ---- Packets ---------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Packet {
    ConnAck { code: u8 },
    SubAck { id: u16, codes: Vec<u8> },
    Publish { topic: String, payload: Vec<u8>, qos: u8, id: Option<u16> },
    PingResp,
    /// A packet type a subscriber can ignore.
    Other(u8),
}

fn put_len(mut n: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            break;
        }
    }
}

fn put_str(s: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s);
}

fn packet(header: u8, body: Vec<u8>) -> Vec<u8> {
    let mut out = vec![header];
    put_len(body.len(), &mut out);
    out.extend(body);
    out
}

/// CONNECT with a clean session. MQTT 3.1.1 allows a password only with a
/// user name, so a password alone goes out with an empty user name.
pub(crate) fn connect_packet(client_id: &str, user: &str, pass: &str, keepalive: u16) -> Vec<u8> {
    let mut body = Vec::new();
    put_str(b"MQTT", &mut body);
    body.push(4); // protocol level 3.1.1
    let mut flags = 0x02; // clean session
    if !user.is_empty() || !pass.is_empty() {
        flags |= 0x80;
    }
    if !pass.is_empty() {
        flags |= 0x40;
    }
    body.push(flags);
    body.extend_from_slice(&keepalive.to_be_bytes());
    put_str(client_id.as_bytes(), &mut body);
    if flags & 0x80 != 0 {
        put_str(user.as_bytes(), &mut body);
    }
    if flags & 0x40 != 0 {
        put_str(pass.as_bytes(), &mut body);
    }
    packet(0x10, body)
}

pub(crate) fn subscribe_packet(id: u16, topics: &[String]) -> Vec<u8> {
    let mut body = id.to_be_bytes().to_vec();
    for topic in topics {
        put_str(topic.as_bytes(), &mut body);
        body.push(0); // QoS 0
    }
    packet(0x82, body)
}

pub(crate) fn pingreq_packet() -> Vec<u8> {
    vec![0xC0, 0]
}

pub(crate) fn puback_packet(id: u16) -> Vec<u8> {
    let [hi, lo] = id.to_be_bytes();
    vec![0x40, 2, hi, lo]
}

/// Take one complete packet off the front of `buf`. Ok(None) means more
/// bytes are needed; Err means the stream is broken and must be dropped.
pub(crate) fn take_packet(buf: &mut Vec<u8>) -> Result<Option<Packet>, String> {
    if buf.is_empty() {
        return Ok(None);
    }
    let mut len = 0usize;
    let mut i = 1;
    loop {
        if i > 4 {
            return Err("the broker sent a packet length longer than 4 bytes".into());
        }
        let Some(&byte) = buf.get(i) else { return Ok(None) };
        len |= ((byte & 0x7f) as usize) << (7 * (i - 1));
        i += 1;
        if byte & 0x80 == 0 {
            break;
        }
    }
    if len > MAX_PACKET {
        return Err(format!("the broker sent a {len}-byte packet (limit {MAX_PACKET})"));
    }
    if buf.len() < i + len {
        return Ok(None);
    }
    let header = buf[0];
    let body: Vec<u8> = buf[i..i + len].to_vec();
    buf.drain(..i + len);
    let short = || format!("the broker sent a short packet (type {})", header >> 4);
    let parsed = match header >> 4 {
        2 => {
            if body.len() != 2 {
                return Err(short());
            }
            Packet::ConnAck { code: body[1] }
        }
        3 => {
            let qos = (header >> 1) & 3;
            if qos == 3 {
                return Err("the broker sent a PUBLISH with QoS 3".into());
            }
            if body.len() < 2 {
                return Err(short());
            }
            let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
            let mut at = 2 + topic_len;
            if body.len() < at {
                return Err(short());
            }
            let topic = String::from_utf8(body[2..at].to_vec())
                .map_err(|_| "the broker sent a topic that is not UTF-8".to_string())?;
            let id = if qos > 0 {
                if body.len() < at + 2 {
                    return Err(short());
                }
                let id = u16::from_be_bytes([body[at], body[at + 1]]);
                at += 2;
                Some(id)
            } else {
                None
            };
            Packet::Publish { topic, payload: body[at..].to_vec(), qos, id }
        }
        9 => {
            if body.len() < 3 {
                return Err(short());
            }
            Packet::SubAck { id: u16::from_be_bytes([body[0], body[1]]), codes: body[2..].to_vec() }
        }
        13 => Packet::PingResp,
        other => Packet::Other(other),
    };
    Ok(Some(parsed))
}

/// CONNACK refusal codes in the owner's words.
pub(crate) fn connack_error(code: u8) -> String {
    match code {
        1 => "The broker does not speak MQTT 3.1.1".into(),
        2 => "The broker rejected the client id".into(),
        3 => "The broker is not available right now".into(),
        4 => "Wrong MQTT user name or password".into(),
        5 => "The broker says this user is not allowed".into(),
        other => format!("The broker refused the connection (code {other})"),
    }
}

// ---- TLS -------------------------------------------------------------------

/// Accepts exactly one leaf certificate, by SHA-256, whatever its name or
/// issuer. The handshake signature is still checked, so a server that only
/// copied the certificate (without its key) can't pass.
#[derive(Debug)]
struct PinnedVerifier {
    pin: [u8; 32],
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if digest.as_ref() == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the broker's certificate does not match the pin".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn tls_config(pin: Option<[u8; 32]>) -> Result<Arc<ClientConfig>, String> {
    sentryusb_tls::ensure_provider();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let algorithms = provider.signature_verification_algorithms;
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    let config = match pin {
        Some(pin) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedVerifier { pin, algorithms }))
            .with_no_client_auth(),
        None => {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    Ok(Arc::new(config))
}

// ---- Connection ------------------------------------------------------------

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

async fn open(broker: &BrokerUrl, pin: Option<[u8; 32]>) -> Result<Box<dyn Stream>, String> {
    let where_ = format!("{}:{}", broker.host, broker.port);
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((broker.host.as_str(), broker.port)))
        .await
        .map_err(|_| format!("No answer from {where_}"))?
        .map_err(|e| format!("Could not reach {where_}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    if !broker.tls {
        return Ok(Box::new(tcp));
    }
    let config = tls_config(pin)?;
    let name = ServerName::try_from(broker.host.clone()).map_err(|_| format!("{} is not a valid host name", broker.host))?;
    let tls = tokio::time::timeout(CONNECT_TIMEOUT, tokio_rustls::TlsConnector::from(config).connect(name, tcp))
        .await
        .map_err(|_| format!("TLS handshake with {where_} timed out"))?
        .map_err(|e| format!("TLS with {where_} failed: {e}"))?;
    Ok(Box::new(tls))
}

/// Read until one whole packet is buffered. Cancel-safe: bytes stay in `buf`.
async fn next_packet(stream: &mut Box<dyn Stream>, buf: &mut Vec<u8>) -> Result<Packet, String> {
    loop {
        if let Some(p) = take_packet(buf)? {
            return Ok(p);
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await.map_err(|e| format!("Connection to the broker failed: {e}"))?;
        if n == 0 {
            return Err("The broker closed the connection".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn send(stream: &mut Box<dyn Stream>, bytes: &[u8]) -> Result<(), String> {
    stream.write_all(bytes).await.map_err(|e| format!("Connection to the broker failed: {e}"))?;
    stream.flush().await.map_err(|e| format!("Connection to the broker failed: {e}"))
}

/// One connection, until it fails. Sets `subscribed` to when the broker
/// accepted the subscription, so the caller can tell a healthy session.
async fn session<F: Fn(MqttEvent)>(config: &MqttConfig, sink: &F, subscribed: &mut Option<tokio::time::Instant>) -> String {
    match session_inner(config, sink, subscribed).await {
        Ok(()) => "The broker closed the connection".into(),
        Err(e) => e,
    }
}

async fn session_inner<F: Fn(MqttEvent)>(config: &MqttConfig, sink: &F, subscribed: &mut Option<tokio::time::Instant>) -> Result<(), String> {
    let mut stream = open(&config.broker, config.pin).await?;
    let client_id = format!("sentryusb-{:08x}", rand::random::<u32>());
    send(&mut stream, &connect_packet(&client_id, &config.user, &config.pass, KEEPALIVE_SECS)).await?;
    let mut buf = Vec::new();
    match tokio::time::timeout(CONNECT_TIMEOUT, next_packet(&mut stream, &mut buf)).await {
        Err(_) => return Err("The broker did not answer the MQTT connect".into()),
        Ok(Err(e)) => return Err(e),
        Ok(Ok(Packet::ConnAck { code: 0 })) => {}
        Ok(Ok(Packet::ConnAck { code })) => return Err(connack_error(code)),
        Ok(Ok(other)) => return Err(format!("The broker sent {other:?} before accepting the connection")),
    }
    const SUBSCRIBE_ID: u16 = 1;
    send(&mut stream, &subscribe_packet(SUBSCRIBE_ID, &config.topics)).await?;

    // Ping a little more often than the keepalive so the broker never
    // times us out, and give up when it has been silent for 2.5 keepalives
    // (each ping should have drawn a PINGRESP).
    let ping_every = Duration::from_secs(u64::from(KEEPALIVE_SECS) * 5 / 6);
    let silent_limit = Duration::from_secs(u64::from(KEEPALIVE_SECS) * 5 / 2);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    let mut last_heard = tokio::time::Instant::now();
    loop {
        tokio::select! {
            packet = next_packet(&mut stream, &mut buf) => {
                last_heard = tokio::time::Instant::now();
                match packet? {
                    Packet::SubAck { id: SUBSCRIBE_ID, codes } => {
                        if codes.contains(&0x80) {
                            return Err("The broker refused the subscription. Check the user's topic permissions".into());
                        }
                        *subscribed = Some(tokio::time::Instant::now());
                        sink(MqttEvent::Connected(format!("{}:{}", config.broker.host, config.broker.port)));
                    }
                    Packet::Publish { topic, payload, qos, id } => {
                        if qos == 1 {
                            if let Some(id) = id {
                                send(&mut stream, &puback_packet(id)).await?;
                            }
                        }
                        sink(MqttEvent::Message { topic, payload });
                    }
                    _ => {}
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > silent_limit {
                    return Err("The broker stopped answering".into());
                }
                send(&mut stream, &pingreq_packet()).await?;
            }
        }
    }
}

/// Keep a connection to whatever broker `config` names, forever. Reports
/// through `sink`. A new config (or None) drops the current connection at
/// once. Failures retry after 1 s, doubling to 60 s; a connection that stayed
/// up for a minute after subscribing starts the backoff over.
pub async fn run<F>(mut config: watch::Receiver<Option<MqttConfig>>, sink: F)
where
    F: Fn(MqttEvent) + Send + Sync,
{
    let mut backoff = Duration::from_secs(1);
    loop {
        let current = config.borrow_and_update().clone();
        let Some(current) = current else {
            sink(MqttEvent::Off);
            if config.changed().await.is_err() {
                return;
            }
            backoff = Duration::from_secs(1);
            continue;
        };
        sink(MqttEvent::Connecting);
        let mut subscribed = None;
        let error = tokio::select! {
            e = session(&current, &sink, &mut subscribed) => e,
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                backoff = Duration::from_secs(1);
                continue;
            }
        };
        sink(MqttEvent::Error(error));
        if subscribed.is_some_and(|at| at.elapsed() >= HEALTHY_AFTER) {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                backoff = Duration::from_secs(1);
                continue;
            }
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    #[test]
    fn broker_urls() {
        let u = parse_broker_url("mqtts://broker.example.com", false).unwrap();
        assert_eq!(u, BrokerUrl { tls: true, host: "broker.example.com".into(), port: 8883 });
        assert_eq!(parse_broker_url("mqtts://10.0.0.5:9000", false).unwrap().port, 9000);
        // A home broker on a high custom port.
        assert_eq!(
            parse_broker_url("mqtts://192.168.1.3:10101", false).unwrap(),
            BrokerUrl { tls: true, host: "192.168.1.3".into(), port: 10101 }
        );
        assert_eq!(parse_broker_url(" mqtt://192.168.1.3:10101 ", true).unwrap().port, 10101);
        assert_eq!(parse_broker_url("mqtt://pi.local", true).unwrap(), BrokerUrl { tls: false, host: "pi.local".into(), port: 1883 });
        let v6 = parse_broker_url("mqtts://[fd00::1]:8884", false).unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("fd00::1", 8884));
        assert_eq!(parse_broker_url("mqtts://[fd00::1]", false).unwrap().port, 8883);
        // Plain needs the owner's say-so; other schemes, paths and bad ports are refused.
        assert!(parse_broker_url("mqtt://pi.local", false).is_err());
        for bad in ["", "https://x", "mqtts://", "mqtts://host/path", "mqtts://host:0", "mqtts://host:70000",
            "mqtts://host:", "mqtts://ho st", "mqtts://[nope]", "mqtts://[fd00::1]x", "mqtts://user@host"] {
            assert!(parse_broker_url(bad, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn pins_normalize_to_colon_hex() {
        let hex = "ab".repeat(32);
        let want = vec!["AB"; 32].join(":");
        assert_eq!(normalize_pin(&hex).unwrap(), want);
        assert_eq!(normalize_pin(&want.to_lowercase()).unwrap(), want);
        assert_eq!(normalize_pin("  ").unwrap(), "");
        assert!(normalize_pin(&"ab".repeat(31)).is_err());
        assert!(normalize_pin(&"zz".repeat(32)).is_err());
        assert_eq!(pin_bytes(&want), Some([0xAB; 32]));
        assert_eq!(pin_bytes(""), None);
    }

    #[test]
    fn connect_packet_layout() {
        let p = connect_packet("id", "", "", 30);
        assert_eq!(p, vec![0x10, 14, 0, 4, b'M', b'Q', b'T', b'T', 4, 0x02, 0, 30, 0, 2, b'i', b'd']);
        let p = connect_packet("id", "u", "pw", 30);
        assert_eq!(p[9], 0xC2);
        assert_eq!(&p[16..], &[0, 1, b'u', 0, 2, b'p', b'w']);
        // A password alone still needs the user name flag, with an empty name.
        let p = connect_packet("id", "", "pw", 30);
        assert_eq!(p[9], 0xC2);
        assert_eq!(&p[16..], &[0, 0, 0, 2, b'p', b'w']);
    }

    #[test]
    fn subscribe_ping_and_puback_layout() {
        let p = subscribe_packet(1, &["a/b".to_string()]);
        assert_eq!(p, vec![0x82, 8, 0, 1, 0, 3, b'a', b'/', b'b', 0]);
        assert_eq!(pingreq_packet(), vec![0xC0, 0]);
        assert_eq!(puback_packet(0x1234), vec![0x40, 2, 0x12, 0x34]);
    }

    fn publish(topic: &str, payload: &[u8], qos: u8, id: u16) -> Vec<u8> {
        let mut body = Vec::new();
        put_str(topic.as_bytes(), &mut body);
        if qos > 0 {
            body.extend_from_slice(&id.to_be_bytes());
        }
        body.extend_from_slice(payload);
        packet(0x30 | (qos << 1), body)
    }

    #[test]
    fn length_varint_round_trips() {
        for n in [0usize, 127, 128, 16_383, 16_384, 65_536, 2_097_151, 2_097_152] {
            let mut out = Vec::new();
            put_len(n, &mut out);
            let expect = if n < 128 { 1 } else if n < 16_384 { 2 } else if n < 2_097_152 { 3 } else { 4 };
            assert_eq!(out.len(), expect, "{n}");
        }
        // A 300-byte payload needs a 2-byte length and parses back whole.
        let mut buf = publish("t", &[7u8; 300], 0, 0);
        assert_eq!(buf[1] & 0x80, 0x80);
        assert_eq!(take_packet(&mut buf).unwrap(), Some(Packet::Publish { topic: "t".into(), payload: vec![7; 300], qos: 0, id: None }));
        assert!(buf.is_empty());
    }

    #[test]
    fn packets_parse_and_wait_for_more_bytes() {
        let mut bytes = vec![0x20, 2, 0, 0];
        bytes.extend(publish("x/y", b"12.5", 1, 9));
        bytes.extend([0x90, 3, 0, 1, 0]);
        bytes.extend([0xD0, 0]);
        // Fed one byte at a time, each packet appears only once it is whole.
        let mut buf = Vec::new();
        let mut got = Vec::new();
        for b in bytes {
            buf.push(b);
            while let Some(p) = take_packet(&mut buf).unwrap() {
                got.push(p);
            }
        }
        assert_eq!(got, vec![
            Packet::ConnAck { code: 0 },
            Packet::Publish { topic: "x/y".into(), payload: b"12.5".to_vec(), qos: 1, id: Some(9) },
            Packet::SubAck { id: 1, codes: vec![0] },
            Packet::PingResp,
        ]);
        assert!(buf.is_empty());
    }

    #[test]
    fn broken_packets_are_errors() {
        // Five length bytes.
        assert!(take_packet(&mut vec![0x30, 0xff, 0xff, 0xff, 0xff, 0x01]).is_err());
        // Over 64 KiB, refused before the body arrives.
        let mut big = vec![0x30];
        put_len(MAX_PACKET + 1, &mut big);
        assert!(take_packet(&mut big).is_err());
        // Exactly 64 KiB is fine (and waits for the body).
        let mut ok = vec![0x30];
        put_len(MAX_PACKET, &mut ok);
        assert_eq!(take_packet(&mut ok).unwrap(), None);
        assert!(take_packet(&mut vec![0x36, 2, 0, 0]).is_err()); // QoS 3
        assert!(take_packet(&mut vec![0x30, 2, 0, 5]).is_err()); // topic longer than the packet
        assert!(take_packet(&mut vec![0x32, 3, 0, 1, b'a']).is_err()); // QoS 1 without an id
        assert!(take_packet(&mut vec![0x20, 1, 0]).is_err()); // short CONNACK
        assert!(take_packet(&mut vec![0x30, 3, 0, 1, 0xff]).is_err()); // topic not UTF-8
    }

    #[test]
    fn connack_refusals_read_plainly() {
        assert_eq!(connack_error(4), "Wrong MQTT user name or password");
        assert!(connack_error(5).contains("not allowed"));
        assert!(connack_error(9).contains("code 9"));
    }

    /// A broker that speaks just enough MQTT for the client: it checks the
    /// CONNECT, answers with `connack_code`, acknowledges the subscription,
    /// then sends a QoS 0 and a QoS 1 message and records what comes back.
    async fn fake_broker<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, connack_code: u8, seen: mpsc::UnboundedSender<Packet>) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut connect = None;
        // CONNECT isn't a packet the client parses; read its fixed header by hand.
        while connect.is_none() {
            let n = s.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() >= 2 && buf.len() >= 2 + buf[1] as usize {
                connect = Some(buf.drain(..2 + buf[1] as usize).collect::<Vec<u8>>());
            }
        }
        let connect = connect.unwrap();
        assert_eq!(connect[0], 0x10);
        assert_eq!(&connect[4..8], b"MQTT");
        let id_len = u16::from_be_bytes([connect[12], connect[13]]) as usize;
        assert!(std::str::from_utf8(&connect[14..14 + id_len]).unwrap().starts_with("sentryusb-"));
        s.write_all(&[0x20, 2, 0, connack_code]).await.unwrap();
        if connack_code != 0 {
            return;
        }
        // SUBSCRIBE: read it whole.
        while !(buf.len() >= 2 && buf.len() >= 2 + buf[1] as usize) {
            let n = s.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(buf[0], 0x82);
        let sub: Vec<u8> = buf.drain(..2 + buf[1] as usize).collect();
        let topic_len = u16::from_be_bytes([sub[4], sub[5]]) as usize;
        let first_topic = String::from_utf8(sub[6..6 + topic_len].to_vec()).unwrap();
        s.write_all(&[0x90, 3, 0, 1, 0]).await.unwrap();
        s.write_all(&publish(&first_topic, b"{\"value\":4.5}", 0, 0)).await.unwrap();
        s.write_all(&publish(&first_topic, b"{\"value\":5.0}", 1, 77)).await.unwrap();
        // The client must acknowledge the QoS 1 message with its id.
        let mut ack = buf.clone();
        while ack.len() < 4 {
            let n = s.read(&mut chunk).await.unwrap();
            if n == 0 {
                return;
            }
            ack.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(&ack[..4], &[0x40, 2, 0, 77]);
        let _ = seen.send(Packet::Other(4));
        // Hold the connection open until the client goes away.
        while let Ok(n) = s.read(&mut chunk).await {
            if n == 0 {
                return;
            }
        }
    }

    type Events = Arc<Mutex<Vec<MqttEvent>>>;

    fn start_client(config: MqttConfig) -> (watch::Sender<Option<MqttConfig>>, Events, tokio::task::JoinHandle<()>) {
        let (tx, rx) = watch::channel(Some(config));
        let events: Events = Arc::default();
        let sink_events = events.clone();
        let task = tokio::spawn(run(rx, move |e| sink_events.lock().unwrap().push(e)));
        (tx, events, task)
    }

    async fn wait_for(events: &Events, what: impl Fn(&[MqttEvent]) -> bool) {
        for _ in 0..200 {
            if what(&events.lock().unwrap()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out; events: {:?}", events.lock().unwrap());
    }

    fn config_for(port: u16, tls: bool, pin: Option<[u8; 32]>) -> MqttConfig {
        MqttConfig {
            broker: BrokerUrl { tls, host: if tls { "localhost".into() } else { "127.0.0.1".into() }, port },
            user: "car".into(),
            pass: "secret".into(),
            pin,
            topics: vec!["sentrymate/bingbong/json/BMSminPackTemperature".into(), "sentrymate/bingbong/status".into()],
        }
    }

    fn messages(events: &[MqttEvent]) -> Vec<Vec<u8>> {
        events.iter().filter_map(|e| match e {
            MqttEvent::Message { payload, .. } => Some(payload.clone()),
            _ => None,
        }).collect()
    }

    #[tokio::test]
    async fn client_subscribes_receives_and_acks_qos1() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            fake_broker(s, 0, seen_tx).await;
        });
        let (_tx, events, task) = start_client(config_for(port, false, None));
        wait_for(&events, |e| messages(e).len() == 2).await;
        {
            let e = events.lock().unwrap();
            assert_eq!(e[0], MqttEvent::Connecting);
            assert_eq!(e[1], MqttEvent::Connected(format!("127.0.0.1:{port}")));
            assert_eq!(messages(&e), vec![b"{\"value\":4.5}".to_vec(), b"{\"value\":5.0}".to_vec()]);
        }
        let ack = tokio::time::timeout(Duration::from_secs(5), seen_rx.recv()).await.unwrap();
        assert_eq!(ack, Some(Packet::Other(4)));
        task.abort();
    }

    #[tokio::test]
    async fn a_refused_connection_reports_why_and_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(Mutex::new(0));
        let counted = accepts.clone();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                *counted.lock().unwrap() += 1;
                let (tx, _rx) = mpsc::unbounded_channel();
                tokio::spawn(fake_broker(s, 4, tx));
            }
        });
        let (_tx, events, task) = start_client(config_for(port, false, None));
        wait_for(&events, |e| e.contains(&MqttEvent::Error("Wrong MQTT user name or password".into()))).await;
        // The retry comes after the 1 s backoff, not in a tight loop.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(*accepts.lock().unwrap(), 1);
        wait_for(&events, |_| *accepts.lock().unwrap() >= 2).await;
        task.abort();
    }

    #[tokio::test]
    async fn a_broker_that_drops_us_after_subscribing_still_backs_off() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(Mutex::new(0));
        let counted = accepts.clone();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                *counted.lock().unwrap() += 1;
                // Subscribe, deliver, then hang up a moment later.
                tokio::spawn(async move {
                    let (tx, _rx) = mpsc::unbounded_channel();
                    let _ = tokio::time::timeout(Duration::from_millis(200), fake_broker(s, 0, tx)).await;
                });
            }
        });
        let (_tx, events, task) = start_client(config_for(port, false, None));
        wait_for(&events, |e| e.iter().any(|e| matches!(e, MqttEvent::Connected(_)))).await;
        // Retries after 1 s, then 2 s, then 4 s: a fixed 1 s would have
        // connected four times by now.
        tokio::time::sleep(Duration::from_millis(4500)).await;
        assert!(*accepts.lock().unwrap() <= 3, "{} connections", accepts.lock().unwrap());
        task.abort();
    }

    #[tokio::test]
    async fn a_new_config_reconnects_and_none_turns_it_off() {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (p1, p2) = (first.local_addr().unwrap().port(), second.local_addr().unwrap().port());
        for l in [first, second] {
            tokio::spawn(async move {
                loop {
                    let (s, _) = l.accept().await.unwrap();
                    let (tx, _rx) = mpsc::unbounded_channel();
                    tokio::spawn(fake_broker(s, 0, tx));
                }
            });
        }
        let (tx, events, task) = start_client(config_for(p1, false, None));
        wait_for(&events, |e| e.contains(&MqttEvent::Connected(format!("127.0.0.1:{p1}")))).await;
        tx.send(Some(config_for(p2, false, None))).unwrap();
        wait_for(&events, |e| e.contains(&MqttEvent::Connected(format!("127.0.0.1:{p2}")))).await;
        tx.send(None).unwrap();
        wait_for(&events, |e| e.last() == Some(&MqttEvent::Off)).await;
        task.abort();
    }

    #[tokio::test]
    async fn pinned_tls_accepts_only_the_pinned_certificate() {
        sentryusb_tls::ensure_provider();
        let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = made.cert.der().clone();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(s).await {
                        let (tx, _rx) = mpsc::unbounded_channel();
                        fake_broker(tls, 0, tx).await;
                    }
                });
            }
        });
        let digest = ring::digest::digest(&ring::digest::SHA256, cert_der.as_ref());
        let pin: [u8; 32] = digest.as_ref().try_into().unwrap();

        let (_tx, events, task) = start_client(config_for(port, true, Some(pin)));
        wait_for(&events, |e| messages(e).len() == 2).await;
        task.abort();

        // A different pin is refused, and so is the self-signed certificate
        // when there is no pin (it is not from a public CA).
        for wrong in [Some([0u8; 32]), None] {
            let (_tx, events, task) = start_client(config_for(port, true, wrong));
            wait_for(&events, |e| e.iter().any(|m| matches!(m, MqttEvent::Error(t) if t.contains("TLS")))).await;
            assert!(messages(&events.lock().unwrap()).is_empty());
            task.abort();
        }
    }
}
