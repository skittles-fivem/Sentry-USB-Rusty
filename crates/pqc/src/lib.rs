//! Post-quantum cryptography for Sentry USB. (The post-quantum TLS key
//! exchange lives in crates/tls.)
//!
//! - [`sign`]: hybrid Ed25519 + ML-DSA-65 signatures on a release's
//!   `SHA256SUMS`, so the Pi installs only releases signed with the owner's
//!   key, even if the GitHub account or a download is tampered with.

pub mod sign;
