//! Hybrid X25519 + ML-KEM-768 TLS 1.3 key exchange for rustls, with the
//! pure-Rust `ml-kem` (FIPS 203) on top of rustls's ring provider.
//!
//! Wire format (draft-ietf-tls-ecdhe-mlkem, codepoint 0x11EC, the group
//! browsers and Cloudflare/Google use): the client share is the ML-KEM-768
//! encapsulation key (1184 bytes) followed by its X25519 public key (32); the
//! server share is the ML-KEM ciphertext (1088) followed by its X25519 public
//! key (32); the shared secret is the ML-KEM secret (32) followed by the
//! X25519 secret (32). Modelled on rustls's own aws-lc-rs hybrid.
//!
//! The client also sends a plain X25519 share (`hybrid_component`), so a
//! server without ML-KEM answers in one round trip as before.

use std::sync::Arc;

use ml_kem::kem::{Decapsulate, Encapsulate, Kem, KeyExport, TryKeyInit};
use ml_kem::{DecapsulationKey768, EncapsulationKey768, MlKem768};
use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup};
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};

const X25519_LEN: usize = 32;
const MLKEM768_ENCAP_LEN: usize = 1184;
const MLKEM768_CIPHERTEXT_LEN: usize = 1088;

fn invalid_share() -> Error {
    Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

/// The hybrid group, most preferred first in [`provider`].
pub static X25519MLKEM768: &dyn SupportedKxGroup = &Hybrid;

/// rustls's ring provider with the hybrid group added in front of X25519,
/// secp256r1 and secp384r1 (still offered for servers without ML-KEM).
pub fn provider() -> CryptoProvider {
    // rustls deprecates its ring provider for lacking post-quantum key
    // exchange; adding that is exactly what this provider does.
    #[allow(deprecated)]
    let mut p = rustls::crypto::ring::default_provider();
    let mut groups: Vec<&'static dyn SupportedKxGroup> = vec![X25519MLKEM768];
    groups.extend(p.kx_groups.iter().copied());
    p.kx_groups = groups;
    p
}

/// Install [`provider`] as the process default, which reqwest and every
/// other rustls user picks up. Call once, first thing in `main`, before any
/// HTTP client is built. Returns false if a default was already installed.
pub fn install_default() -> bool {
    provider().install_default().is_ok()
}

/// The provider actually in use for new connections, for status pages.
pub fn default_offers_post_quantum() -> bool {
    CryptoProvider::get_default()
        .is_some_and(|p| p.kx_groups.iter().any(|g| g.name() == NamedGroup::X25519MLKEM768))
}

#[derive(Debug)]
struct Hybrid;

fn classical() -> &'static dyn SupportedKxGroup {
    rustls::crypto::ring::kx_group::X25519
}

impl SupportedKxGroup for Hybrid {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let x25519 = classical().start()?;
        let (dk, ek) = MlKem768::generate_keypair();
        let mut share = ek.to_bytes().as_slice().to_vec();
        share.extend_from_slice(x25519.pub_key());
        Ok(Box::new(Active { x25519, dk, share }))
    }

    /// Server side: encapsulate to the client's ML-KEM key and complete X25519.
    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if client_share.len() != MLKEM768_ENCAP_LEN + X25519_LEN {
            return Err(invalid_share());
        }
        let (pq_share, cl_share) = client_share.split_at(MLKEM768_ENCAP_LEN);
        let ek = EncapsulationKey768::new_from_slice(pq_share).map_err(|_| invalid_share())?;
        let (ct, pq_secret) = ek.encapsulate();
        let cl = classical().start_and_complete(cl_share)?;
        let mut pub_key = ct.as_slice().to_vec();
        pub_key.extend_from_slice(&cl.pub_key);
        let mut secret = pq_secret.as_slice().to_vec();
        secret.extend_from_slice(cl.secret.secret_bytes());
        Ok(CompletedKeyExchange { group: NamedGroup::X25519MLKEM768, pub_key, secret: SharedSecret::from(secret) })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct Active {
    x25519: Box<dyn ActiveKeyExchange>,
    dk: DecapsulationKey768,
    /// ML-KEM encapsulation key followed by the X25519 public key.
    share: Vec<u8>,
}

impl ActiveKeyExchange for Active {
    fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
        if server_share.len() != MLKEM768_CIPHERTEXT_LEN + X25519_LEN {
            return Err(invalid_share());
        }
        let (ct, cl_share) = server_share.split_at(MLKEM768_CIPHERTEXT_LEN);
        let pq_secret = self.dk.decapsulate_slice(ct).map_err(|_| invalid_share())?;
        let cl_secret = self.x25519.complete(cl_share)?;
        let mut secret = pq_secret.as_slice().to_vec();
        secret.extend_from_slice(cl_secret.secret_bytes());
        Ok(SharedSecret::from(secret))
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.x25519.group(), self.x25519.pub_key()))
    }

    fn complete_hybrid_component(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        self.x25519.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

/// A shared provider handle, for code that builds its own rustls config.
pub fn provider_arc() -> Arc<CryptoProvider> {
    Arc::new(provider())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_and_server_agree_on_the_hybrid_secret() {
        let client = X25519MLKEM768.start().unwrap();
        assert_eq!(client.pub_key().len(), MLKEM768_ENCAP_LEN + X25519_LEN);
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.pub_key.len(), MLKEM768_CIPHERTEXT_LEN + X25519_LEN);
        assert_eq!(server.secret.secret_bytes().len(), 64);
        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn the_classical_part_is_offered_for_servers_without_ml_kem() {
        let client = X25519MLKEM768.start().unwrap();
        let (group, share) = client.hybrid_component().unwrap();
        assert_eq!(group, NamedGroup::X25519);
        assert_eq!(share, &client.pub_key()[MLKEM768_ENCAP_LEN..]);
    }

    #[test]
    fn malformed_shares_are_rejected() {
        assert!(X25519MLKEM768.start_and_complete(&[0u8; 100]).is_err());
        let client = X25519MLKEM768.start().unwrap();
        assert!(client.complete(&[0u8; 100]).is_err());
    }

    #[test]
    fn a_tampered_ciphertext_gives_a_different_secret() {
        // ML-KEM's implicit rejection: no error, but the keys don't match,
        // so the TLS handshake fails at Finished.
        let client = X25519MLKEM768.start().unwrap();
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        let mut bad = server.pub_key.clone();
        bad[10] ^= 1;
        let s = client.complete(&bad).unwrap();
        assert_ne!(s.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn the_provider_prefers_the_hybrid_and_keeps_the_classical_groups() {
        let p = provider();
        let names: Vec<_> = p.kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(names[0], NamedGroup::X25519MLKEM768);
        assert!(names.contains(&NamedGroup::X25519));
        assert!(names.contains(&NamedGroup::secp256r1));
    }

    #[test]
    fn a_tls_1_3_handshake_negotiates_the_hybrid_group() {
        handshake::run();
    }

    /// An in-memory rustls client/server handshake, both on [`provider`].
    mod handshake {
        use super::super::*;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::io::{Read, Write};

        // Throwaway test certificates: a CA, and a P-256 server certificate
        // for "pq.test" signed by it.
        const CA: &[u8] = include_bytes!("../testdata/pq-test-ca.der");
        const CERT: &[u8] = include_bytes!("../testdata/pq-test-cert.der");
        const KEY: &[u8] = include_bytes!("../testdata/pq-test-key.pk8");

        pub(super) fn run() {
            let cert = CertificateDer::from(CERT.to_vec());
            let mut roots = rustls::RootCertStore::empty();
            roots.add(CertificateDer::from(CA.to_vec())).unwrap();
            let client_cfg = rustls::ClientConfig::builder_with_provider(provider_arc())
                .with_protocol_versions(&[&rustls::version::TLS13]).unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let server_cfg = rustls::ServerConfig::builder_with_provider(provider_arc())
                .with_protocol_versions(&[&rustls::version::TLS13]).unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec())))
                .unwrap();
            let mut client = rustls::ClientConnection::new(Arc::new(client_cfg), "pq.test".try_into().unwrap()).unwrap();
            let mut server = rustls::ServerConnection::new(Arc::new(server_cfg)).unwrap();
            for _ in 0..10 {
                let mut buf = Vec::new();
                client.write_tls(&mut buf).unwrap();
                server.read_tls(&mut buf.as_slice()).unwrap();
                server.process_new_packets().unwrap();
                let mut buf = Vec::new();
                server.write_tls(&mut buf).unwrap();
                client.read_tls(&mut buf.as_slice()).unwrap();
                client.process_new_packets().unwrap();
                if !client.is_handshaking() && !server.is_handshaking() {
                    break;
                }
            }
            assert!(!client.is_handshaking());
            assert_eq!(client.negotiated_key_exchange_group().unwrap().name(), NamedGroup::X25519MLKEM768);
            assert_eq!(server.negotiated_key_exchange_group().unwrap().name(), NamedGroup::X25519MLKEM768);
            // Data flows over the agreed keys.
            client.writer().write_all(b"hello").unwrap();
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            server.read_tls(&mut buf.as_slice()).unwrap();
            server.process_new_packets().unwrap();
            let mut got = [0u8; 5];
            server.reader().read_exact(&mut got).unwrap();
            assert_eq!(&got, b"hello");
        }
    }
}
