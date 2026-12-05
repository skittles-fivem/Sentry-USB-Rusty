//! HTTPS for the web UI, with post-quantum key exchange.
//!
//! The same router as the HTTP port, also served over TLS 1.3 on
//! `WEB_HTTPS_PORT` (sentryusb.conf; default 443, `0` or `off` turns it off).
//! The key exchange prefers the hybrid X25519MLKEM768 (aws-lc-rs, the same
//! provider as crates/tls), which current Chrome, Edge, Firefox and Safari
//! offer: the session keys then stay safe against a future quantum computer.
//!
//! The certificate is self-signed (ECDSA P-256), made on first start and kept
//! in /mutable/sentryusb-web-tls, so browsers show a warning the first time.
//! No browser accepts a post-quantum certificate yet, so the certificate
//! itself stays classic. Plain HTTP stays on the main port: the Sentry
//! Connect app and the Pi's own scripts use it.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tracing::{info, warn};

pub const CERT_DIR: &str = "/mutable/sentryusb-web-tls";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The HTTPS port from `WEB_HTTPS_PORT`, or None when turned off.
pub fn configured_port() -> Option<u16> {
    let (active, _) = sentryusb_config::parse_file(sentryusb_config::find_config_path()).unwrap_or_default();
    parse_port(active.get("WEB_HTTPS_PORT").map(String::as_str))
}

pub fn parse_port(value: Option<&str>) -> Option<u16> {
    match value.map(str::trim) {
        None | Some("") => Some(443),
        Some(v) if v.eq_ignore_ascii_case("off") || v == "0" => None,
        Some(v) => v.parse::<u16>().ok().filter(|p| *p > 0),
    }
}

/// Load the web certificate, or make one (hostname, hostname.local,
/// sentryusb.local and localhost) the first time.
pub fn load_or_create(dir: &Path, hostname: &str) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    if !(cert_path.exists() && key_path.exists()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut names = vec![hostname.to_string(), format!("{hostname}.local"), "sentryusb.local".into(), "localhost".into()];
        names.dedup();
        let made = rcgen::generate_simple_self_signed(names).context("making the web certificate")?;
        write_private(&key_path, made.signing_key.serialize_pem().as_bytes())?;
        write_private(&cert_path, made.cert.pem().as_bytes())?;
        info!("https: made a self-signed web certificate in {}", dir.display());
    }
    let certs = CertificateDer::pem_file_iter(&cert_path)
        .context("reading the web certificate")?
        .collect::<Result<Vec<_>, _>>()
        .context("parsing the web certificate")?;
    let key = PrivateKeyDer::from_pem_file(&key_path).context("reading the web certificate key")?;
    Ok((certs, key))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp: PathBuf = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// TLS 1.2/1.3 with aws-lc-rs: X25519MLKEM768 preferred, then X25519.
pub fn server_config(certs: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Arc<rustls::ServerConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// An axum listener whose connections are TLS. Handshakes run in their own
/// tasks, so a slow or stalled client never holds up the others.
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, config: Arc<rustls::ServerConfig>) -> Result<Self> {
        let local = tcp.local_addr()?;
        let acceptor = TlsAcceptor::from(config);
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let (stream, peer) = match tcp.accept().await {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("https: accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => {
                            let _ = tx.send((tls, peer)).await;
                        }
                        // Browsers that don't trust the certificate yet close
                        // the connection mid-handshake; that's normal.
                        Ok(Err(e)) => tracing::debug!("https: handshake with {peer} failed: {e}"),
                        Err(_) => tracing::debug!("https: handshake with {peer} timed out"),
                    }
                });
            }
        });
        Ok(Self { rx, local })
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(conn) => conn,
            // The accept task never ends; if it somehow did, wait forever
            // rather than spin.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}

/// Serve `app` over HTTPS on `port` until the process exits. Errors (no
/// certificate, port in use) are logged; plain HTTP is unaffected.
pub async fn serve(app: axum::Router, port: u16) {
    if let Err(e) = try_serve(app, port).await {
        warn!("https: web UI over HTTPS is unavailable: {e:#}");
    }
}

async fn try_serve(app: axum::Router, port: u16) -> Result<()> {
    use axum::serve::ListenerExt;
    let hostname = std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "sentryusb".into());
    let (certs, key) = load_or_create(Path::new(CERT_DIR), &hostname)?;
    let config = server_config(certs, key)?;
    let addr = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
    let tcp = TcpListener::bind(addr).await.with_context(|| format!("binding port {port}"))?;
    info!("https: web UI also on https://{hostname}.local:{port}/ (TLS 1.3, X25519MLKEM768 preferred)");
    // tap_io lets ConnectInfo<SocketAddr> carry the real peer address, which
    // login and the loopback-only endpoints rely on.
    let listener = TlsListener::new(tcp, config)?.tap_io(|_| {});
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_setting() {
        assert_eq!(parse_port(None), Some(443));
        assert_eq!(parse_port(Some("")), Some(443));
        assert_eq!(parse_port(Some("8443")), Some(8443));
        assert_eq!(parse_port(Some("0")), None);
        assert_eq!(parse_port(Some("off")), None);
        assert_eq!(parse_port(Some("nope")), None);
    }

    #[tokio::test]
    async fn serves_the_router_over_tls_with_post_quantum_key_exchange() {
        let d = tempfile::tempdir().unwrap();
        let (certs, key) = load_or_create(d.path(), "testpi").unwrap();
        // A second start reuses the same certificate.
        let (again, _) = load_or_create(d.path(), "testpi").unwrap();
        assert_eq!(certs, again);
        let roots = {
            let mut r = rustls::RootCertStore::empty();
            r.add(certs[0].clone()).unwrap();
            r
        };
        let config = server_config(certs, key).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/who",
            axum::routing::get(|axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>| async move {
                format!("hello {}", peer.ip())
            }),
        );
        use axum::serve::ListenerExt;
        let listener = TlsListener::new(tcp, config).unwrap().tap_io(|_| {});
        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
        });

        // A client with the post-quantum provider, trusting the certificate.
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut tls = connector.connect("localhost".try_into().unwrap(), stream).await.unwrap();
        let (_, conn) = tls.get_ref();
        assert_eq!(conn.negotiated_key_exchange_group().unwrap().name(), rustls::NamedGroup::X25519MLKEM768);
        assert_eq!(conn.protocol_version(), Some(rustls::ProtocolVersion::TLSv1_3));
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tls.write_all(b"GET /who HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut body = String::new();
        tls.read_to_string(&mut body).await.unwrap();
        assert!(body.starts_with("HTTP/1.1 200"), "{body}");
        assert!(body.ends_with("hello 127.0.0.1"), "{body}");
    }
}
