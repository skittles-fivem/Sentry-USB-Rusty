//! Handshake: SessionInfoRequest → SessionInfo, per Tesla domain.

use std::time::Duration;

use anyhow::Context;
use prost::Message;
use rand::Rng;
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::crypto::{SessionKey, derive_session_key};
use crate::gatt::Connection;
use crate::keys::KeyPair;
use crate::proto::signatures::{SessionInfo, SessionInfoStatus, signature_data};
use crate::proto::universal_message::{
    Destination, Domain, RoutableMessage, SessionInfoRequest, destination,
    routable_message,
};

/// Distinct session-handshake error so callers (notably the API
/// crate's pair handler and the UI status broadcasts) can render a
/// specific message for "your key isn't paired on the car" instead of
/// the generic "decode failed" path. Mirrors tesla-control's
/// `protocol.ErrKeyNotPaired` (returned by `protocol.GetError` when the
/// car's SessionInfo response status is
/// `SESSION_INFO_STATUS_KEY_NOT_ON_WHITELIST`).
#[derive(Debug, Error)]
pub enum SessionError {
    /// Tesla returned a SessionInfo whose `status` field explicitly
    /// says our public key isn't on the car's whitelist. The user
    /// needs to re-run the pair flow and tap the card on the
    /// center-console NFC reader — this is NOT a transport bug or a
    /// retryable error.
    #[error(
        "key not paired with car (SESSION_INFO_STATUS_KEY_NOT_ON_WHITELIST) — \
         re-pair from the SentryUSB UI and tap your card on the center console"
    )]
    KeyNotPaired,
    /// The car's SessionInfo carried no authentication tag, or its
    /// HMAC tag didn't verify, once this car's tags are known to verify
    /// (see `crate::trust`). Tesla's reference client
    /// (vehicle-command `dispatcher.checkForSessionUpdate`,
    /// `NewAuthenticatedSigner`) discards such a SessionInfo; so do we.
    /// The tag binds the SessionInfo to our VIN and request; it does not
    /// by itself stop a device in range that answers with its own key
    /// (that's what the pinned car key, [`SessionError::VehicleKeyChanged`],
    /// is for).
    #[error("car's SessionInfo failed authentication: {0}")]
    Unauthenticated(String),
    /// The SessionInfo names a car public key other than the one pinned
    /// for this VIN and domain (`crate::trust`). Either a device in range
    /// is impersonating the car or the car's key really changed; re-pairing
    /// resets the pin.
    #[error(
        "the car's {0:?} public key differs from the one this Pi pinned for it — \
         refusing the session; if the car's key really changed (e.g. a module was \
         replaced), re-pair from the SentryUSB UI to reset"
    )]
    VehicleKeyChanged(Domain),
    /// This Pi's trust record (`crate::trust`) exists but can't be read or
    /// parsed, so whether this car's key is pinned or its tags enforced is
    /// unknown and the session is refused (fail closed). Re-pairing sets a
    /// corrupt file aside and starts a new record, so it is reported as a
    /// re-pair, like [`SessionError::VehicleKeyChanged`].
    #[error(
        "this Pi's trust record can't be read ({0}) — refusing the session; \
         re-pair from the SentryUSB UI to reset it"
    )]
    TrustUnreadable(String),
    /// Any other handshake failure (decode error, transport error,
    /// unexpected payload shape). Carries the underlying anyhow chain
    /// so existing call sites that just bail/propagate don't lose
    /// diagnostic detail.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Result of one SessionInfoRequest exchange. The raw bytes match
/// what tesla-control writes into its session-cache JSON, so we
/// can mirror its on-disk format byte-for-byte.
#[derive(Debug, Clone)]
pub struct SessionInfoResponse {
    pub domain: Domain,
    /// Raw SessionInfo proto bytes — keep for cache-file compat.
    pub raw: Vec<u8>,
    pub parsed: SessionInfo,
    /// `uuid` of the request this answers (our SessionInfoRequest).
    pub our_request_uuid: Vec<u8>,
    /// `request_uuid` the car echoed in the reply (may be empty).
    pub echoed_request_uuid: Vec<u8>,
    /// `signature_data.session_info_tag.tag`, when the car sent one.
    pub tag: Option<Vec<u8>>,
}

impl SessionInfoResponse {
    /// The session key for this SessionInfo (ECDH with the key it names).
    pub fn session_key(
        &self,
        our_secret: &p256::SecretKey,
    ) -> std::result::Result<SessionKey, SessionError> {
        Ok(derive_session_key(our_secret, &self.parsed.public_key)
            .context("deriving session key")?)
    }

    /// Verify the car's HMAC tag over this SessionInfo under `key` (see
    /// [`verify_session_info`]).
    pub fn verify_tag(
        &self,
        key: &SessionKey,
        vin: &[u8],
    ) -> std::result::Result<(), SessionError> {
        verify_session_info(
            key,
            vin,
            self.domain,
            &self.our_request_uuid,
            &self.echoed_request_uuid,
            &self.raw,
            self.tag.as_deref(),
        )
    }

    /// Derive the session key and verify the tag, strictly: the key is
    /// returned only when the SessionInfo is authentic. (The manager applies
    /// the per-car policy in `crate::trust` instead.)
    pub fn authenticate(
        &self,
        our_secret: &p256::SecretKey,
        vin: &[u8],
    ) -> std::result::Result<SessionKey, SessionError> {
        let key = self.session_key(our_secret)?;
        self.verify_tag(&key, vin)?;
        Ok(key)
    }
}

/// The SessionInfoTag from a reply's `signature_data`, if present.
pub fn session_info_tag(rm: &RoutableMessage) -> Option<Vec<u8>> {
    let Some(routable_message::SubSigData::SignatureData(sd)) = rm.sub_sig_data.as_ref() else {
        return None;
    };
    match sd.sig_type.as_ref()? {
        signature_data::SigType::SessionInfoTag(t) => Some(t.tag.clone()),
        _ => None,
    }
}

/// Verify the car's SessionInfo tag the way Tesla's reference does
/// (vehicle-command `NativeSession.SessionInfoHMAC`, checked with
/// `hmac.Equal` in `NewAuthenticatedSigner` / `UpdateSignedSessionInfo`).
///
/// The challenge is the request UUID the car answered. The reference
/// takes it from the reply's `request_uuid` (dispatcher
/// `checkForSessionUpdate`), and rejects one that isn't 16 bytes; our
/// correlation already rejects a reply whose non-empty `request_uuid`
/// isn't ours, so when it's echoed it IS our UUID. When the car doesn't
/// echo it (seen on the wire, see `crate::correlate`) the reference's
/// challenge is nil, so its tag is computed with the challenge TLV
/// omitted; we try that form first, for every domain, and also accept a
/// tag over our own request UUID.
///
/// Never logs the key or the tag; on a mismatch it logs only the input
/// lengths so a field report can tell which input differs.
pub fn verify_session_info(
    key: &SessionKey,
    vin: &[u8],
    domain: Domain,
    our_request_uuid: &[u8],
    echoed_request_uuid: &[u8],
    encoded_info: &[u8],
    tag: Option<&[u8]>,
) -> std::result::Result<(), SessionError> {
    let Some(tag) = tag.filter(|t| !t.is_empty()) else {
        warn!("session-info from {:?}: no authentication tag — discarding", domain);
        return Err(SessionError::Unauthenticated(
            "the car's SessionInfo has no authentication tag".into(),
        ));
    };
    const UUID_LEN: usize = 16;
    if !echoed_request_uuid.is_empty() && echoed_request_uuid.len() != UUID_LEN {
        warn!(
            "session-info from {:?}: echoed request uuid is {} bytes, not {UUID_LEN} — discarding",
            domain,
            echoed_request_uuid.len()
        );
        return Err(SessionError::Unauthenticated(format!(
            "the SessionInfo's request uuid is {} bytes, not {UUID_LEN}",
            echoed_request_uuid.len()
        )));
    }
    let challenges: Vec<Option<&[u8]>> = if !echoed_request_uuid.is_empty() {
        vec![Some(echoed_request_uuid)]
    } else {
        vec![None, Some(our_request_uuid)]
    };
    if crate::crypto::verify_session_info_tag(key, vin, &challenges, encoded_info, tag) {
        return Ok(());
    }
    warn!(
        "session-info from {:?}: HMAC tag invalid (tag {} bytes, info {} bytes, VIN {} bytes, \
         challenge echoed={} ours={} bytes) — discarding",
        domain,
        tag.len(),
        encoded_info.len(),
        vin.len(),
        !echoed_request_uuid.is_empty(),
        our_request_uuid.len(),
    );
    Err(SessionError::Unauthenticated(
        "the SessionInfo HMAC tag is invalid".into(),
    ))
}

/// Send SessionInfoRequest to `domain` and decode the response.
///
/// Returns `SessionError::KeyNotPaired` if the car responds with
/// `SESSION_INFO_STATUS_KEY_NOT_ON_WHITELIST` — distinct from generic
/// transport/decode failures so the caller can render a clear "re-pair
/// your card" error in the UI instead of "AES-GCM decrypt failed three
/// minutes later because we tried to use an unauthorized session."
pub async fn request_session_info(
    conn: &mut Connection,
    keypair: &KeyPair,
    domain: Domain,
) -> std::result::Result<SessionInfoResponse, SessionError> {
    let payload = build_request(keypair, domain);
    debug!(
        "session-info: TX {} bytes to {:?}",
        payload.len(),
        domain,
    );
    // Correlate the response to our request (echoed routing address +
    // originating domain) so a stale straggler on the shared session
    // can't be mistaken for the handshake reply. See `crate::correlate`.
    let (our_uuid, our_addr) = crate::correlate::our_correlators(&payload);
    let response = conn
        .round_trip(&payload, Duration::from_secs(10), |b| {
            crate::correlate::is_response_to(b, &our_uuid, &our_addr, domain)
        })
        .await
        .context("session-info round-trip")?;
    debug!("session-info: RX {} bytes", response.len());
    parse_response(&response, domain, &our_uuid)
}

fn build_request(keypair: &KeyPair, domain: Domain) -> Vec<u8> {
    let from_uuid = random_uuid_bytes();
    let req_uuid = random_uuid_bytes();
    let msg = RoutableMessage {
        to_destination: Some(Destination {
            sub_destination: Some(destination::SubDestination::Domain(domain as i32)),
        }),
        from_destination: Some(Destination {
            sub_destination: Some(destination::SubDestination::RoutingAddress(
                from_uuid.to_vec(),
            )),
        }),
        payload: Some(routable_message::Payload::SessionInfoRequest(
            SessionInfoRequest {
                public_key: keypair.pub_uncompressed.clone(),
                challenge: Vec::new(),
            },
        )),
        uuid: req_uuid.to_vec(),
        ..Default::default()
    };
    msg.encode_to_vec()
}

fn parse_response(
    bytes: &[u8],
    domain: Domain,
    our_request_uuid: &[u8],
) -> std::result::Result<SessionInfoResponse, SessionError> {
    debug!("session-info RX hex: {}", hex::encode(bytes));
    let routable = RoutableMessage::decode(bytes)
        .context("decode outer Routable")?;
    debug!("session-info RX decoded: {:#?}", routable);

    // Newer car firmware answers a SessionInfoRequest from an unenrolled
    // key with a bare MESSAGEFAULT_ERROR_UNKNOWN_KEY_ID status instead of
    // a SessionInfo carrying KEY_NOT_ON_WHITELIST. Both mean the same
    // thing — the key isn't paired — so map both to KeyNotPaired, or the
    // UI's pairing probe reads this as "couldn't reach the car" and tells
    // the user their Bluetooth adapter is bad instead of "re-pair and tap
    // your card" (seen live on a Pi 4B against 2026 firmware).
    const MESSAGEFAULT_ERROR_UNKNOWN_KEY_ID: i32 = 3;
    if routable
        .signed_message_status
        .as_ref()
        .is_some_and(|s| s.signed_message_fault == MESSAGEFAULT_ERROR_UNKNOWN_KEY_ID)
    {
        warn!(
            "session-info from {:?}: car returned MESSAGEFAULT_ERROR_UNKNOWN_KEY_ID — \
             our public key is not paired with this VIN. \
             User must re-pair from the SentryUSB UI and tap the card on the console.",
            domain,
        );
        return Err(SessionError::KeyNotPaired);
    }

    let tag = session_info_tag(&routable);
    let echoed_request_uuid = routable.request_uuid.clone();
    let raw = match routable.payload {
        Some(routable_message::Payload::SessionInfo(b)) => b,
        Some(other) => {
            return Err(SessionError::Other(anyhow::anyhow!(
                "expected session_info payload, got {:?}",
                other
            )));
        }
        None => {
            return Err(SessionError::Other(anyhow::anyhow!(
                "response has no payload (signed_message_status={:?}, to={:?}, from={:?})",
                routable.signed_message_status,
                routable.to_destination,
                routable.from_destination
            )));
        }
    };
    let parsed = SessionInfo::decode(raw.as_slice())
        .context("decode SessionInfo proto")?;

    // Promote KEY_NOT_ON_WHITELIST to a distinct error so the UI can
    // tell the user to re-pair their card. Matches tesla-control's
    // `protocol.GetError` behavior. Without this check the bytes
    // would parse fine, we'd derive a useless session key, and the
    // next encrypted query would fail with AES-GCM decrypt error —
    // a confusing failure mode that hides the actual problem.
    if parsed.status == SessionInfoStatus::KeyNotOnWhitelist as i32 {
        warn!(
            "session-info from {:?}: car returned KEY_NOT_ON_WHITELIST — \
             our public key is not paired with this VIN. \
             User must re-pair from the SentryUSB UI and tap the card on the console.",
            domain,
        );
        return Err(SessionError::KeyNotPaired);
    }

    info!(
        "session-info from {:?}: counter={}, clock_time={}, pubkey={} bytes, status={}",
        domain,
        parsed.counter,
        parsed.clock_time,
        parsed.public_key.len(),
        parsed.status,
    );
    Ok(SessionInfoResponse {
        domain,
        raw,
        parsed,
        our_request_uuid: our_request_uuid.to_vec(),
        echoed_request_uuid,
        tag,
    })
}

fn random_uuid_bytes() -> [u8; 16] {
    let mut out = [0u8; 16];
    rand::rng().fill_bytes(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::signatures::{HmacSignatureData, SignatureData};
    use p256::SecretKey;
    use p256::elliptic_curve::rand_core::OsRng;

    const VIN: &[u8] = b"5YJ3E1EA4JF000001";

    struct Fixture {
        ours: SecretKey,
        car_pub: Vec<u8>,
        key: SessionKey,
        our_uuid: Vec<u8>,
    }

    fn fixture() -> Fixture {
        let ours = SecretKey::random(&mut OsRng);
        let car = SecretKey::random(&mut OsRng);
        let car_pub = car.public_key().to_sec1_bytes().to_vec();
        let key = derive_session_key(&ours, &car_pub).unwrap();
        Fixture { ours, car_pub, key, our_uuid: vec![0x42; 16] }
    }

    /// A car-style SessionInfo reply. `tag_with`: Some((vin, challenge))
    /// signs it the way the car does; None sends no tag.
    fn reply(
        f: &Fixture,
        status: SessionInfoStatus,
        echo_uuid: bool,
        tag_with: Option<(&[u8], Option<&[u8]>)>,
    ) -> Vec<u8> {
        let info = SessionInfo {
            counter: 7,
            public_key: f.car_pub.clone(),
            epoch: vec![0x55; 16],
            clock_time: 1000,
            status: status as i32,
            handle: 0,
        }
        .encode_to_vec();
        let signature_data = tag_with.map(|(vin, ch)| SignatureData {
            signer_identity: None,
            sig_type: Some(signature_data::SigType::SessionInfoTag(HmacSignatureData {
                tag: crate::crypto::session_info_hmac(&f.key, vin, ch, &info)
                    .unwrap()
                    .to_vec(),
            })),
        });
        RoutableMessage {
            payload: Some(routable_message::Payload::SessionInfo(info)),
            sub_sig_data: signature_data.map(routable_message::SubSigData::SignatureData),
            request_uuid: if echo_uuid { f.our_uuid.clone() } else { Vec::new() },
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn check(f: &Fixture, bytes: &[u8], domain: Domain) -> Result<SessionKey, SessionError> {
        parse_response(bytes, domain, &f.our_uuid)?.authenticate(&f.ours, VIN)
    }

    #[test]
    fn valid_tag_is_accepted_and_yields_the_session_key() {
        let f = fixture();
        let ch = f.our_uuid.clone();
        let bytes = reply(&f, SessionInfoStatus::Ok, true, Some((VIN, Some(&ch))));
        assert_eq!(check(&f, &bytes, Domain::Infotainment).unwrap(), f.key);
        // Not echoed: our own request uuid is the challenge.
        let bytes = reply(&f, SessionInfoStatus::Ok, false, Some((VIN, Some(&ch))));
        assert_eq!(check(&f, &bytes, Domain::Infotainment).unwrap(), f.key);
    }

    #[test]
    fn without_echo_the_reference_no_challenge_form_verifies_for_every_domain() {
        // vehicle-command passes the reply's (missing) request_uuid as the
        // challenge, so an un-echoed reply's tag has no challenge TLV.
        let f = fixture();
        let bytes = reply(&f, SessionInfoStatus::Ok, false, Some((VIN, None)));
        assert!(check(&f, &bytes, Domain::VehicleSecurity).is_ok());
        assert_eq!(check(&f, &bytes, Domain::Infotainment).unwrap(), f.key);
        // When the uuid IS echoed, the challenge must be present.
        let bytes = reply(&f, SessionInfoStatus::Ok, true, Some((VIN, None)));
        assert!(matches!(
            check(&f, &bytes, Domain::Infotainment),
            Err(SessionError::Unauthenticated(_))
        ));
    }

    #[test]
    fn an_echoed_uuid_that_is_not_16_bytes_is_rejected() {
        let f = fixture();
        let info = SessionInfo {
            counter: 7,
            public_key: f.car_pub.clone(),
            ..Default::default()
        }
        .encode_to_vec();
        let long = vec![0x42; 300];
        // Whatever the tag, a malformed echoed uuid is refused outright.
        let tag = [0u8; 32];
        for echoed in [&long[..], &long[..15]] {
            assert!(matches!(
                verify_session_info(
                    &f.key,
                    VIN,
                    Domain::Infotainment,
                    &f.our_uuid,
                    echoed,
                    &info,
                    Some(&tag)
                ),
                Err(SessionError::Unauthenticated(_))
            ));
        }
    }

    #[test]
    fn missing_tag_is_rejected() {
        let f = fixture();
        let bytes = reply(&f, SessionInfoStatus::Ok, true, None);
        assert!(matches!(
            check(&f, &bytes, Domain::Infotainment),
            Err(SessionError::Unauthenticated(_))
        ));
    }

    #[test]
    fn wrong_vin_or_challenge_is_rejected() {
        let f = fixture();
        let bytes = reply(
            &f,
            SessionInfoStatus::Ok,
            true,
            Some((b"5YJ3E1EA4JF000002", Some(&f.our_uuid))),
        );
        assert!(matches!(
            check(&f, &bytes, Domain::Infotainment),
            Err(SessionError::Unauthenticated(_))
        ));
        let other = vec![0x43; 16];
        for echo in [true, false] {
            let bytes = reply(&f, SessionInfoStatus::Ok, echo, Some((VIN, Some(&other))));
            assert!(matches!(
                check(&f, &bytes, Domain::Infotainment),
                Err(SessionError::Unauthenticated(_))
            ));
        }
    }

    #[test]
    fn tampered_session_info_is_rejected() {
        let f = fixture();
        let bytes = reply(&f, SessionInfoStatus::Ok, true, Some((VIN, Some(&f.our_uuid))));
        let mut rm = RoutableMessage::decode(bytes.as_slice()).unwrap();
        if let Some(routable_message::Payload::SessionInfo(info)) = rm.payload.as_mut() {
            info[1] ^= 1; // counter 7 -> 6
        }
        let bytes = rm.encode_to_vec();
        assert!(matches!(
            check(&f, &bytes, Domain::Infotainment),
            Err(SessionError::Unauthenticated(_))
        ));
    }

    #[test]
    fn key_not_on_whitelist_wins_over_a_missing_tag() {
        // The unpaired flow has no valid tag; like the reference's
        // GetError, the whitelist verdict comes first.
        let f = fixture();
        let bytes = reply(&f, SessionInfoStatus::KeyNotOnWhitelist, true, None);
        assert!(matches!(
            parse_response(&bytes, Domain::Infotainment, &f.our_uuid),
            Err(SessionError::KeyNotPaired)
        ));
    }
}
