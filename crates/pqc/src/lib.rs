//! Post-quantum cryptography for Sentry USB.
//!
//! - [`tls`]: the hybrid X25519 + ML-KEM-768 key exchange (`X25519MLKEM768`,
//!   IANA 0x11EC) for every HTTPS connection the Pi makes. A recording of
//!   today's traffic stays safe even against a future quantum computer, as
//!   long as either X25519 or ML-KEM holds. Servers that don't support it
//!   negotiate plain X25519 as before.
//! - [`sign`]: hybrid Ed25519 + ML-DSA-65 signatures on a release's
//!   `SHA256SUMS`, so the Pi installs only releases signed with the owner's
//!   key, even if the GitHub account or a download is tampered with.

pub mod sign;
pub mod tls;
