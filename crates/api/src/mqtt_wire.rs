//! The MQTT 3.1.1 wire code shared by the Sentry Mate telemetry subscriber
//! (`sentry_mate_mqtt.rs`) and the car-control link (`carlink/link.rs`):
//! packet building and parsing, broker URLs, and opening the TCP + TLS
//! stream. Hand-written because both clients need only a few packet types.
//!
//! TLS uses the same aws-lc-rs provider as the rest of the Pi. [`Verify`] says
//! how the broker's certificate is checked: public CA roots plus the host name,
//! a pinned leaf certificate (telemetry), or a pinned SubjectPublicKeyInfo
//! (car control, `docs/spec/car-control.md` I.2).

use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// Where the broker is, parsed from mqtts://host[:port] or mqtt://host[:port].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerUrl {
    pub tls: bool,
    /// Without brackets, also for IPv6.
    pub host: String,
    pub port: u16,
}

impl BrokerUrl {
    /// `host:port` for the owner's eyes (IPv6 in brackets).
    pub fn display(&self) -> String {
        if self.host.contains(':') { format!("[{}]:{}", self.host, self.port) } else { format!("{}:{}", self.host, self.port) }
    }

    /// The URL text this parses back from.
    pub fn to_url(&self) -> String {
        format!("{}://{}", if self.tls { "mqtts" } else { "mqtt" }, self.display())
    }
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

// ---- Packets ---------------------------------------------------------------

/// A packet from the broker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Packet {
    ConnAck { code: u8 },
    SubAck { id: u16, codes: Vec<u8> },
    Publish { topic: String, payload: Vec<u8>, qos: u8, id: Option<u16>, dup: bool, retain: bool },
    PubAck { id: u16 },
    PingResp,
    /// A packet type a client can ignore.
    Other(u8),
}

pub(crate) fn put_len(mut n: usize, out: &mut Vec<u8>) {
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

pub(crate) fn put_str(s: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s);
}

pub(crate) fn packet(header: u8, body: Vec<u8>) -> Vec<u8> {
    let mut out = vec![header];
    put_len(body.len(), &mut out);
    out.extend(body);
    out
}

/// A last will (MQTT 3.1.1 §3.1.2.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Will<'a> {
    pub topic: &'a str,
    pub payload: &'a [u8],
    pub qos: u8,
    pub retain: bool,
}

/// CONNECT with a clean session. MQTT 3.1.1 allows a password only with a
/// user name, so a password alone goes out with an empty user name. Without a
/// will the bytes are exactly what the telemetry client always sent.
pub(crate) fn connect_packet(client_id: &str, user: &str, pass: &str, keepalive: u16, will: Option<&Will<'_>>) -> Vec<u8> {
    let mut body = Vec::new();
    put_str(b"MQTT", &mut body);
    body.push(4); // protocol level 3.1.1
    let mut flags = 0x02; // clean session
    if let Some(w) = will {
        flags |= 0x04 | ((w.qos & 3) << 3);
        if w.retain {
            flags |= 0x20;
        }
    }
    if !user.is_empty() || !pass.is_empty() {
        flags |= 0x80;
    }
    if !pass.is_empty() {
        flags |= 0x40;
    }
    body.push(flags);
    body.extend_from_slice(&keepalive.to_be_bytes());
    put_str(client_id.as_bytes(), &mut body);
    if let Some(w) = will {
        put_str(w.topic.as_bytes(), &mut body);
        put_str(w.payload, &mut body);
    }
    if flags & 0x80 != 0 {
        put_str(user.as_bytes(), &mut body);
    }
    if flags & 0x40 != 0 {
        put_str(pass.as_bytes(), &mut body);
    }
    packet(0x10, body)
}

/// SUBSCRIBE every topic at `qos`.
pub(crate) fn subscribe_packet(id: u16, topics: &[String], qos: u8) -> Vec<u8> {
    let mut body = id.to_be_bytes().to_vec();
    for topic in topics {
        put_str(topic.as_bytes(), &mut body);
        body.push(qos);
    }
    packet(0x82, body)
}

/// PUBLISH. `id` is required for QoS 1 and 2 and ignored for QoS 0.
pub(crate) fn publish_packet(topic: &str, payload: &[u8], qos: u8, retain: bool, dup: bool, id: u16) -> Vec<u8> {
    let mut body = Vec::with_capacity(topic.len() + payload.len() + 4);
    put_str(topic.as_bytes(), &mut body);
    if qos > 0 {
        body.extend_from_slice(&id.to_be_bytes());
    }
    body.extend_from_slice(payload);
    let mut header = 0x30 | ((qos & 3) << 1);
    if retain {
        header |= 0x01;
    }
    if dup && qos > 0 {
        header |= 0x08;
    }
    packet(header, body)
}

pub(crate) fn pingreq_packet() -> Vec<u8> {
    vec![0xC0, 0]
}

pub(crate) fn puback_packet(id: u16) -> Vec<u8> {
    let [hi, lo] = id.to_be_bytes();
    vec![0x40, 2, hi, lo]
}

pub(crate) fn disconnect_packet() -> Vec<u8> {
    vec![0xE0, 0]
}

/// Take one complete packet off the front of `buf`. Ok(None) means more
/// bytes are needed; Err means the stream is broken and must be dropped.
/// A packet longer than `max` is refused before its body arrives, so a broken
/// or hostile broker cannot make the Pi buffer without limit.
pub(crate) fn take_packet(buf: &mut Vec<u8>, max: usize) -> Result<Option<Packet>, String> {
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
    if len > max {
        return Err(format!("the broker sent a {len}-byte packet (limit {max})"));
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
            Packet::Publish { topic, payload: body[at..].to_vec(), qos, id, dup: header & 0x08 != 0, retain: header & 0x01 != 0 }
        }
        4 => {
            if body.len() != 2 {
                return Err(short());
            }
            Packet::PubAck { id: u16::from_be_bytes([body[0], body[1]]) }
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

/// How the broker's certificate is checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verify {
    /// Public CA roots (webpki-roots) and the host name.
    WebPki,
    /// Exactly one leaf certificate, by the SHA-256 of its DER.
    CertSha256([u8; 32]),
    /// Any leaf whose DER SubjectPublicKeyInfo (the whole SEQUENCE) has this
    /// SHA-256, whatever its name or issuer.
    SpkiSha256([u8; 32]),
}

/// SHA-256 of a certificate's DER SubjectPublicKeyInfo, or None when the
/// certificate does not parse.
pub(crate) fn spki_sha256(cert: &CertificateDer<'_>) -> Option<[u8; 32]> {
    let ee = webpki::EndEntityCert::try_from(cert).ok()?;
    let spki = ee.subject_public_key_info();
    ring::digest::digest(&ring::digest::SHA256, spki.as_ref()).as_ref().try_into().ok()
}

/// Byte equality in time independent of where the inputs differ.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Accepts one leaf, by certificate or SPKI hash, whatever its name or
/// issuer. The handshake signature is still checked, so a server that only
/// copied the certificate (without its key) can't pass.
#[derive(Debug)]
struct PinnedVerifier {
    pin: [u8; 32],
    spki: bool,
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
        let digest: Option<[u8; 32]> = if self.spki {
            spki_sha256(end_entity)
        } else {
            ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref()).as_ref().try_into().ok()
        };
        if digest.is_some_and(|d| ct_eq(&d, &self.pin)) {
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

fn tls_config(verify: Verify) -> Result<Arc<ClientConfig>, String> {
    sentryusb_tls::ensure_provider();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let algorithms = provider.signature_verification_algorithms;
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    let pinned = |pin, spki| {
        Arc::new(PinnedVerifier { pin, spki, algorithms }) as Arc<dyn ServerCertVerifier>
    };
    let config = match verify {
        Verify::CertSha256(pin) => builder.dangerous().with_custom_certificate_verifier(pinned(pin, false)).with_no_client_auth(),
        Verify::SpkiSha256(pin) => builder.dangerous().with_custom_certificate_verifier(pinned(pin, true)).with_no_client_auth(),
        Verify::WebPki => {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    Ok(Arc::new(config))
}

// ---- Connection ------------------------------------------------------------

pub(crate) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// Connect to the broker, then (for mqtts) do the TLS handshake. Each step
/// may take `timeout`.
pub(crate) async fn open(broker: &BrokerUrl, verify: Verify, timeout: Duration) -> Result<Box<dyn Stream>, String> {
    let where_ = broker.display();
    let tcp = connect_tcp(broker, timeout).await?;
    let _ = tcp.set_nodelay(true);
    set_keepalive(&tcp);
    if !broker.tls {
        return Ok(Box::new(tcp));
    }
    let config = tls_config(verify)?;
    let name = ServerName::try_from(broker.host.clone()).map_err(|_| format!("{} is not a valid host name", broker.host))?;
    let tls = tokio::time::timeout(timeout, tokio_rustls::TlsConnector::from(config).connect(name, tcp))
        .await
        .map_err(|_| format!("TLS handshake with {where_} timed out"))?
        .map_err(|e| format!("TLS with {where_} failed: {e}"))?;
    Ok(Box::new(tls))
}

/// The time one address may take, out of `total` for `n` addresses: an even
/// share, but at least 3 s (and never more than `total`).
pub(crate) fn per_address_timeout(total: Duration, n: usize) -> Duration {
    let share = total / (n.max(1) as u32);
    share.max(Duration::from_secs(3)).min(total)
}

/// Resolve, then try each address in turn (IPv4 first) with its own share of
/// `timeout`, so a black-holed IPv6 route cannot use up the whole attempt.
async fn connect_tcp(broker: &BrokerUrl, timeout: Duration) -> Result<TcpStream, String> {
    let where_ = broker.display();
    let started = tokio::time::Instant::now();
    let addrs = tokio::time::timeout(timeout, tokio::net::lookup_host((broker.host.as_str(), broker.port)))
        .await
        .map_err(|_| format!("No answer from {where_}"))?
        .map_err(|e| format!("Could not reach {where_}: {e}"))?;
    let mut addrs: Vec<std::net::SocketAddr> = addrs.collect();
    // Stable: IPv4 first, each family in resolver order.
    addrs.sort_by_key(|a| a.is_ipv6());
    if addrs.is_empty() {
        return Err(format!("Could not reach {where_}: no address"));
    }
    let each = per_address_timeout(timeout, addrs.len());
    let mut last = format!("No answer from {where_}");
    for a in addrs {
        let left = timeout.saturating_sub(started.elapsed());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(each.min(left), TcpStream::connect(a)).await {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(e)) => last = format!("Could not reach {where_}: {e}"),
            Err(_) => last = format!("No answer from {where_}"),
        }
    }
    Err(last)
}

/// TCP keepalive (60 s idle, then 4 probes 15 s apart), so a dead path is
/// noticed even while a write is blocked.
#[cfg(target_os = "linux")]
fn set_keepalive(tcp: &TcpStream) {
    use std::os::fd::AsRawFd as _;
    let fd = tcp.as_raw_fd();
    let set = |level: i32, name: i32, v: i32| {
        // SAFETY: setsockopt on a socket this stream owns, with an int value.
        unsafe {
            libc::setsockopt(fd, level, name, (&v as *const i32).cast(), std::mem::size_of::<i32>() as libc::socklen_t);
        }
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 15);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 4);
    // Unacknowledged data for this long drops the connection.
    set(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 90_000);
}

#[cfg(not(target_os = "linux"))]
fn set_keepalive(_tcp: &TcpStream) {}

/// Read until one whole packet is buffered. Cancel-safe: bytes stay in `buf`.
pub(crate) async fn next_packet(stream: &mut Box<dyn Stream>, buf: &mut Vec<u8>, max: usize) -> Result<Packet, String> {
    loop {
        if let Some(p) = take_packet(buf, max)? {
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

pub(crate) async fn send(stream: &mut Box<dyn Stream>, bytes: &[u8]) -> Result<(), String> {
    stream.write_all(bytes).await.map_err(|e| format!("Connection to the broker failed: {e}"))?;
    stream.flush().await.map_err(|e| format!("Connection to the broker failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_with_a_will() {
        let w = Will { topic: "a/will", payload: b"W", qos: 0, retain: false };
        let p = connect_packet("smpi-c1", "u", "pw", 30, Some(&w));
        // flags: user, password, will (no QoS, no retain), clean session.
        assert_eq!(p[9], 0xC6);
        assert_eq!(&p[10..12], &[0, 30]);
        let rest = &p[12..];
        assert_eq!(rest, &[&[0u8, 7][..], b"smpi-c1", &[0, 6], b"a/will", &[0, 1], b"W", &[0, 1], b"u", &[0, 2], b"pw"].concat()[..]);
        let w1 = Will { topic: "t", payload: b"", qos: 1, retain: true };
        assert_eq!(connect_packet("x", "", "", 30, Some(&w1))[9], 0x02 | 0x04 | 0x08 | 0x20);
        // No will: exactly the old bytes.
        assert_eq!(connect_packet("id", "", "", 30, None), vec![0x10, 14, 0, 4, b'M', b'Q', b'T', b'T', 4, 0x02, 0, 30, 0, 2, b'i', b'd']);
    }

    #[test]
    fn publish_flags_round_trip() {
        let p = publish_packet("a/b", b"xyz", 1, false, true, 0x0102);
        assert_eq!(p[0], 0x3A);
        let mut buf = p;
        assert_eq!(
            take_packet(&mut buf, 1024).unwrap(),
            Some(Packet::Publish { topic: "a/b".into(), payload: b"xyz".to_vec(), qos: 1, id: Some(0x0102), dup: true, retain: false })
        );
        assert_eq!(publish_packet("t", b"", 0, true, true, 9), vec![0x31, 3, 0, 1, b't']);
        assert_eq!(subscribe_packet(1, &["a".to_string()], 1), vec![0x82, 6, 0, 1, 0, 1, b'a', 1]);
        let mut ack = vec![0x40, 2, 0, 7];
        assert_eq!(take_packet(&mut ack, 1024).unwrap(), Some(Packet::PubAck { id: 7 }));
        assert!(take_packet(&mut vec![0x40, 1, 0], 1024).is_err());
        assert!(take_packet(&mut vec![0x30, 5, 0, 1, b'a', 1, 2], 4).is_err());
    }

    #[test]
    fn each_address_gets_its_share_of_the_connect_time() {
        let t = Duration::from_secs(15);
        assert_eq!(per_address_timeout(t, 1), t);
        assert_eq!(per_address_timeout(t, 2), Duration::from_millis(7_500));
        assert_eq!(per_address_timeout(t, 10), Duration::from_secs(3));
        assert_eq!(per_address_timeout(Duration::from_secs(2), 4), Duration::from_secs(2));
        assert_eq!(per_address_timeout(t, 0), t);
    }

    /// One address that never answers (a black-holed route) does not stop the
    /// next one from being tried.
    #[tokio::test]
    async fn a_dead_address_does_not_use_up_the_attempt() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        // "localhost" may resolve to ::1 (nothing listens there) and 127.0.0.1.
        let b = BrokerUrl { tls: false, host: "localhost".into(), port };
        let accepted = tokio::spawn(async move { l.accept().await.is_ok() });
        let s = open(&b, Verify::WebPki, Duration::from_secs(6)).await;
        assert!(s.is_ok(), "{:?}", s.err());
        assert!(accepted.await.unwrap());
    }

    #[test]
    fn broker_url_display_round_trips() {
        for u in ["mqtts://sm.example.com:443", "mqtts://[fd00::1]:8883"] {
            assert_eq!(parse_broker_url(u, false).unwrap().to_url(), u);
        }
    }
}
