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

use std::time::Duration;

use tokio::sync::watch;

pub use crate::mqtt_wire::{BrokerUrl, parse_broker_url};
#[cfg(test)]
use crate::mqtt_wire::{packet, put_len, put_str};
use crate::mqtt_wire::{Stream, Verify, connack_error, pingreq_packet, puback_packet, send};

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

// ---- Packets (the shared codec in `mqtt_wire`, in this client's shape) -----

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Packet {
    ConnAck { code: u8 },
    SubAck { id: u16, codes: Vec<u8> },
    Publish { topic: String, payload: Vec<u8>, qos: u8, id: Option<u16> },
    PingResp,
    /// A packet type a subscriber can ignore.
    Other(u8),
}

/// CONNECT with a clean session and no will.
pub(crate) fn connect_packet(client_id: &str, user: &str, pass: &str, keepalive: u16) -> Vec<u8> {
    crate::mqtt_wire::connect_packet(client_id, user, pass, keepalive, None)
}

/// SUBSCRIBE at QoS 0.
pub(crate) fn subscribe_packet(id: u16, topics: &[String]) -> Vec<u8> {
    crate::mqtt_wire::subscribe_packet(id, topics, 0)
}

/// Take one complete packet off the front of `buf` (at most 64 KiB).
pub(crate) fn take_packet(buf: &mut Vec<u8>) -> Result<Option<Packet>, String> {
    use crate::mqtt_wire::Packet as W;
    Ok(crate::mqtt_wire::take_packet(buf, MAX_PACKET)?.map(|p| match p {
        W::ConnAck { code } => Packet::ConnAck { code },
        W::SubAck { id, codes } => Packet::SubAck { id, codes },
        W::Publish { topic, payload, qos, id, .. } => Packet::Publish { topic, payload, qos, id },
        W::PubAck { .. } => Packet::Other(4),
        W::PingResp => Packet::PingResp,
        W::Other(t) => Packet::Other(t),
    }))
}

// ---- Connection ------------------------------------------------------------

async fn open(broker: &BrokerUrl, pin: Option<[u8; 32]>) -> Result<Box<dyn Stream>, String> {
    let verify = match pin {
        Some(pin) => Verify::CertSha256(pin),
        None => Verify::WebPki,
    };
    crate::mqtt_wire::open(broker, verify, CONNECT_TIMEOUT).await
}

/// Read until one whole packet is buffered. Cancel-safe: bytes stay in `buf`.
async fn next_packet(stream: &mut Box<dyn Stream>, buf: &mut Vec<u8>) -> Result<Packet, String> {
    use tokio::io::AsyncReadExt as _;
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
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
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
