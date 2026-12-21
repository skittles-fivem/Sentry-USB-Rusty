//! One upload as one HTTPS `POST` (`docs/sentry-usb-logs.md` section 2):
//! to the host and port of the broker URL the Pi was paired with, TLS checked
//! as for that link (the pinned SPKI, else public roots and the host name),
//! never plain HTTP and never a redirect followed. The answer is read while
//! the body is sent: an early answer stops the sending (section 3).

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::mqtt_wire::{self, BrokerUrl, Verify};

/// The path of the route.
pub(crate) const PATH: &str = "/api/v1/sentry-usb/logs";
/// Connecting and the TLS handshake, each.
const CONNECT: Duration = Duration::from_secs(15);
/// The answer's head and body are at most this long.
const MAX_HEAD: usize = 16 * 1024;
const MAX_ANSWER: usize = 256 * 1024;
/// The body is written in pieces this large.
const PIECE: usize = 16 * 1024;

/// An HTTP answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

/// Where uploads go and how the server is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Server {
    pub broker: BrokerUrl,
    pub pin: Option<[u8; 32]>,
}

/// The request's head for a body of `len` bytes.
pub(crate) fn head(broker: &BrokerUrl, len: usize) -> Vec<u8> {
    let host = if broker.port == 443 { host_text(&broker.host) } else { broker.display() };
    format!(
        "POST {PATH} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/x-sentry-usb-logs\r\nContent-Length: {len}\r\n\
         X-Sentry-Mate: 1\r\nUser-Agent: sentryusb\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

fn host_text(h: &str) -> String {
    if h.contains(':') { format!("[{h}]") } else { h.to_string() }
}

/// Sends `body`; the whole exchange may take `within`. `Err`: the connection
/// broke before an answer (the Pi knows nothing).
pub(crate) async fn post(server: &Server, body: &[u8], within: Duration) -> Result<Reply, String> {
    if !server.broker.tls && !cfg!(test) {
        return Err("the Sentry Mate address is not encrypted (mqtts://)".into());
    }
    let verify = match server.pin {
        Some(p) => Verify::SpkiSha256(p),
        None => Verify::WebPki,
    };
    tokio::time::timeout(within, async {
        let stream = mqtt_wire::open(&server.broker, verify, CONNECT).await?;
        exchange(stream, &head(&server.broker, body.len()), body).await
    })
    .await
    .map_err(|_| "the upload took too long".to_string())?
}

/// Writes the head and the body while reading the answer; the first complete
/// answer wins (the rest of the body is then not sent).
pub(crate) async fn exchange<S>(stream: S, head: &[u8], body: &[u8]) -> Result<Reply, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut r, mut w) = tokio::io::split(stream);
    let write = async {
        w.write_all(head).await?;
        for piece in body.chunks(PIECE) {
            w.write_all(piece).await?;
        }
        w.flush().await?;
        Ok::<_, std::io::Error>(w)
    };
    let read = read_reply(&mut r);
    tokio::pin!(write, read);
    let mut written = false;
    loop {
        tokio::select! {
            reply = &mut read => return reply,
            done = &mut write, if !written => {
                written = true;
                if let Err(e) = done {
                    // The server may have answered and closed: read what came.
                    return match tokio::time::timeout(Duration::from_secs(5), &mut read).await {
                        Ok(Ok(reply)) => Ok(reply),
                        _ => Err(format!("the connection broke while sending: {e}")),
                    };
                }
            }
        }
    }
}

/// Reads one HTTP/1.1 answer (Content-Length, chunked, or to the end).
pub(crate) async fn read_reply<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> Result<Reply, String> {
    let mut buf = Vec::with_capacity(4096);
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEAD {
            return Err("the answer's head is too long".into());
        }
        let mut chunk = [0u8; 4096];
        let n = r.read(&mut chunk).await.map_err(|e| format!("the connection broke: {e}"))?;
        if n == 0 {
            return Err("the connection closed before an answer".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut rest = buf[head_end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut words = status_line.split(' ');
    let (proto, code) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
    if !proto.starts_with("HTTP/1.") {
        return Err("not an HTTP answer".into());
    }
    let status: u16 = code.parse().map_err(|_| "not an HTTP answer".to_string())?;
    let (mut length, mut chunked, mut retry_after) = (None, false, None);
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let v = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "content-length" => length = v.parse::<usize>().ok(),
            "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
            "retry-after" => retry_after = Some(v.to_string()),
            _ => {}
        }
    }
    let mut more = async |rest: &mut Vec<u8>| -> Result<bool, String> {
        let mut chunk = [0u8; 8192];
        let n = r.read(&mut chunk).await.map_err(|e| format!("the connection broke: {e}"))?;
        rest.extend_from_slice(&chunk[..n]);
        Ok(n > 0)
    };
    let body = if chunked {
        let mut out = Vec::new();
        loop {
            let Some(p) = rest.windows(2).position(|w| w == b"\r\n") else {
                if rest.len() > 64 || !more(&mut rest).await? {
                    return Err("a broken chunked answer".into());
                }
                continue;
            };
            let size_text = String::from_utf8_lossy(&rest[..p]).into_owned();
            let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| "a broken chunked answer".to_string())?;
            if size == 0 {
                break out;
            }
            // (`size` is checked before any sum: a huge one would wrap past the
            // checks below and slice backwards)
            if size > MAX_ANSWER - out.len() {
                return Err("the answer is too long".into());
            }
            while rest.len() < p + 2 + size + 2 {
                if !more(&mut rest).await? {
                    return Err("a broken chunked answer".into());
                }
            }
            out.extend_from_slice(&rest[p + 2..p + 2 + size]);
            rest.drain(..p + 2 + size + 2);
        }
    } else if let Some(len) = length {
        if len > MAX_ANSWER {
            return Err("the answer is too long".into());
        }
        while rest.len() < len {
            if !more(&mut rest).await? {
                return Err("the answer was cut".into());
            }
        }
        rest.truncate(len);
        rest
    } else {
        while more(&mut rest).await? {
            if rest.len() > MAX_ANSWER {
                return Err("the answer is too long".into());
            }
        }
        rest
    };
    Ok(Reply { status, retry_after, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_head_has_the_headers_the_contract_names() {
        let b = BrokerUrl { tls: true, host: "sm.example".into(), port: 8443 };
        let h = String::from_utf8(head(&b, 1234)).unwrap();
        assert!(h.starts_with("POST /api/v1/sentry-usb/logs HTTP/1.1\r\nHost: sm.example:8443\r\n"));
        for want in ["Content-Type: application/x-sentry-usb-logs\r\n", "Content-Length: 1234\r\n", "X-Sentry-Mate: 1\r\n"] {
            assert!(h.contains(want), "{want}");
        }
        assert!(!h.to_ascii_lowercase().contains("cookie") && !h.to_ascii_lowercase().contains("authorization"));
    }

    #[tokio::test]
    async fn answers_are_read_in_each_form() {
        for (raw, want) in [
            (&b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"[..], (200, None, &b"{}"[..])),
            (b"HTTP/1.1 503 x\r\nRetry-After: 2\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n", (503, Some("2"), b"abcde")),
            (b"HTTP/1.0 302 Found\r\nLocation: http://portal\r\n\r\n<html>", (302, None, b"<html>")),
        ] {
            let mut r = raw;
            let reply = read_reply(&mut r).await.unwrap();
            assert_eq!((reply.status, reply.retry_after.as_deref(), &reply.body[..]), want);
        }
        let mut cut: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{}";
        assert!(read_reply(&mut cut).await.is_err());
        let mut nothing: &[u8] = b"";
        assert!(read_reply(&mut nothing).await.is_err());
    }

    #[tokio::test]
    async fn a_huge_chunk_size_is_refused_not_wrapped() {
        // After a 5-byte chunk, 5 + this size wraps to 0 and the end of the
        // slice to below its start: an error, never a panic.
        let wrap = format!("{:x}", usize::MAX - 4);
        for size in [wrap.as_str(), "ffffffffffffffff", "7fffffffffffffff"] {
            let raw = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n{size}\r\nab\r\n0\r\n\r\n");
            let mut r = raw.as_bytes();
            // (too long on 64-bit; on 32-bit the size does not even parse)
            assert!(read_reply(&mut r).await.is_err());
        }
    }

    #[tokio::test]
    async fn an_early_answer_stops_the_sending() {
        // A server that answers after the head and reads nothing more.
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let srv = tokio::spawn(async move {
            let mut buf = vec![0u8; 1024];
            let _ = server.read(&mut buf).await;
            server.write_all(b"HTTP/1.1 413 Too Large\r\nContent-Length: 2\r\n\r\n{}").await.unwrap();
            // Holds the connection without reading: a writer that waited for the
            // whole body would never finish.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let body = vec![b'x'; 4 * 1024 * 1024];
        let reply = tokio::time::timeout(Duration::from_secs(5), exchange(client, b"POST / HTTP/1.1\r\n\r\n", &body)).await.unwrap().unwrap();
        assert_eq!(reply.status, 413);
        srv.abort();
    }
}
