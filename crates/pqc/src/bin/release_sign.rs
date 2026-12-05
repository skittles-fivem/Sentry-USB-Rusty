//! sentryusb-release-sign: make and check Sentry USB release signatures.
//!
//!   sentryusb-release-sign keygen
//!       Print a new key pair. The secret key goes into the GitHub secret
//!       SENTRYUSB_RELEASE_SIGNING_KEY, the public key into the repository
//!       variable SENTRYUSB_RELEASE_PUBKEY.
//!   sentryusb-release-sign sign <SHA256SUMS>
//!       Print the signature file for it; the secret key is read from the
//!       SENTRYUSB_RELEASE_SIGNING_KEY environment variable.
//!   sentryusb-release-sign verify <SHA256SUMS> <SHA256SUMS.sig>
//!       Check it with the public key in SENTRYUSB_RELEASE_PUBKEY.
//!   sentryusb-release-sign pubkey
//!       Print the public key of SENTRYUSB_RELEASE_SIGNING_KEY.

use std::process::ExitCode;

use sentryusb_pqc::sign;

fn env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} isn't set"))
}

fn run(args: &[String]) -> Result<(), String> {
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["keygen"] => {
            let (sk, pk) = sign::generate();
            println!("Secret key (GitHub secret SENTRYUSB_RELEASE_SIGNING_KEY, keep it private):\n{sk}\n");
            println!("Public key (GitHub variable SENTRYUSB_RELEASE_PUBKEY), key id {}:\n{pk}", sign::key_id(&pk).map_err(|e| e.to_string())?);
            Ok(())
        }
        ["pubkey"] => {
            let pk = sign::public_from_secret(&env("SENTRYUSB_RELEASE_SIGNING_KEY")?).map_err(|e| e.to_string())?;
            println!("{pk}");
            Ok(())
        }
        ["sign", manifest] => {
            let bytes = std::fs::read(manifest).map_err(|e| format!("{manifest}: {e}"))?;
            sign::Manifest::parse(&String::from_utf8_lossy(&bytes))?;
            let sig = sign::sign(&env("SENTRYUSB_RELEASE_SIGNING_KEY")?, &bytes).map_err(|e| e.to_string())?;
            print!("{sig}");
            Ok(())
        }
        ["verify", manifest, signature] => {
            let bytes = std::fs::read(manifest).map_err(|e| format!("{manifest}: {e}"))?;
            let sig = std::fs::read_to_string(signature).map_err(|e| format!("{signature}: {e}"))?;
            let pk = env("SENTRYUSB_RELEASE_PUBKEY")?;
            sign::verify(&pk, &bytes, &sig).map_err(|e| e.to_string())?;
            println!("OK: {manifest} is signed by key {} (Ed25519 + ML-DSA-65)", sign::key_id(&pk).map_err(|e| e.to_string())?);
            Ok(())
        }
        _ => Err("usage: sentryusb-release-sign keygen | pubkey | sign <SHA256SUMS> | verify <SHA256SUMS> <SHA256SUMS.sig>".into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
