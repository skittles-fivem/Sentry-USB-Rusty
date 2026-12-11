//! Unauthenticated body-controller-state query (door/lock/presence/sleep).
//!
//! VCSEC accepts `GET_STATUS` without authentication, so this is the
//! perfect first end-to-end test of the bluez-based BLE port — proves
//! transport + framing + protobuf without needing any crypto.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use prost::Message;
use rand::Rng;
use tracing::{debug, info};

use crate::gatt::Connection;
use crate::proto::universal_message::{
    Destination, Domain, RoutableMessage, destination, routable_message,
};
use crate::proto::vcsec::{
    FromVcsecMessage, InformationRequest, InformationRequestType, UnsignedMessage,
    VehicleStatus, WhitelistEntryInfo, WhitelistInfo, from_vcsec_message::SubMessage,
    information_request, unsigned_message,
};

/// Run a `body-controller-state` query and return the parsed
/// VehicleStatus (closures, lock state, sleep status, user presence).
pub async fn query(conn: &mut Connection) -> Result<VehicleStatus> {
    let msg = info_request(conn, InformationRequestType::GetStatus, None, "body-controller-state").await?;
    let Some(SubMessage::VehicleStatus(status)) = msg.sub_message else {
        bail!("FromVCSECMessage did not contain VehicleStatus");
    };
    debug!("parsed VehicleStatus: {:?}", status);
    Ok(status)
}

/// The car's whitelist summary (GET_WHITELIST_INFO): the slot mask of the keys
/// it holds. Unauthenticated, like `query`; never wakes the car.
pub async fn whitelist_info(conn: &mut Connection) -> Result<WhitelistInfo> {
    let msg = info_request(conn, InformationRequestType::GetWhitelistInfo, None, "whitelist-info").await?;
    match msg.sub_message {
        Some(SubMessage::WhitelistInfo(w)) => Ok(w),
        other => bail!("FromVCSECMessage did not contain WhitelistInfo: {other:?}"),
    }
}

/// One whitelist slot (GET_WHITELIST_ENTRY_INFO with `key.slot`): its public
/// key and role.
pub async fn whitelist_entry(conn: &mut Connection, slot: u32) -> Result<WhitelistEntryInfo> {
    let msg = info_request(
        conn,
        InformationRequestType::GetWhitelistEntryInfo,
        Some(information_request::Key::Slot(slot)),
        "whitelist-entry",
    )
    .await?;
    match msg.sub_message {
        Some(SubMessage::WhitelistEntryInfo(e)) => Ok(e),
        other => bail!("FromVCSECMessage did not contain WhitelistEntryInfo for slot {slot}: {other:?}"),
    }
}

/// One unauthenticated VCSEC information request and its decoded reply.
async fn info_request(
    conn: &mut Connection,
    kind: InformationRequestType,
    key: Option<information_request::Key>,
    what: &str,
) -> Result<FromVcsecMessage> {
    let payload = build_request(kind, key);
    info!("{what}: TX {} bytes", payload.len());
    // Correlate the response to our request: it must originate from the
    // VEHICLE_SECURITY domain we addressed and echo our per-request
    // routing address. Without this, a late Infotainment straggler on the
    // shared session could be parsed as a VCSEC reply. See
    // `crate::correlate`.
    let (our_uuid, our_addr) = crate::correlate::our_correlators(&payload);
    let response_bytes = conn
        .round_trip(&payload, Duration::from_secs(10), |b| {
            crate::correlate::is_response_to(b, &our_uuid, &our_addr, Domain::VehicleSecurity)
        })
        .await
        .context("BLE round-trip")?;
    info!("{what}: RX {} bytes", response_bytes.len());
    parse_response(&response_bytes)
}

/// Build the request byte payload (Routable wrapping an UnsignedMessage
/// wrapping an InformationRequest of `kind`).
fn build_request(kind: InformationRequestType, key: Option<information_request::Key>) -> Vec<u8> {
    let unsigned = UnsignedMessage {
        sub_message: Some(unsigned_message::SubMessage::InformationRequest(
            InformationRequest {
                information_request_type: kind as i32,
                key,
            },
        )),
    };
    let inner_bytes = unsigned.encode_to_vec();

    // Outer Routable. We're talking to VEHICLE_SECURITY domain; our
    // "from_destination" is a random per-process routing UUID; per-
    // request UUID is also random.
    let from_uuid = random_uuid_bytes();
    let req_uuid = random_uuid_bytes();
    let msg = RoutableMessage {
        to_destination: Some(Destination {
            sub_destination: Some(destination::SubDestination::Domain(
                crate::proto::universal_message::Domain::VehicleSecurity as i32,
            )),
        }),
        from_destination: Some(Destination {
            sub_destination: Some(destination::SubDestination::RoutingAddress(
                from_uuid.to_vec(),
            )),
        }),
        payload: Some(routable_message::Payload::ProtobufMessageAsBytes(inner_bytes)),
        // Match the flag value tesla-control emits for this query.
        flags: 2,
        uuid: req_uuid.to_vec(),
        ..Default::default()
    };
    msg.encode_to_vec()
}

/// Decode the Routable wrapper, then the VCSEC FromVCSECMessage.
fn parse_response(bytes: &[u8]) -> Result<FromVcsecMessage> {
    debug!("RX hex: {}", hex::encode(bytes));
    let routable =
        RoutableMessage::decode(bytes).context("decode outer Routable")?;
    debug!("RX decoded: {:#?}", routable);
    let inner = match routable.payload {
        Some(routable_message::Payload::ProtobufMessageAsBytes(b)) => b,
        Some(other) => bail!("unexpected payload variant: {:?}", other),
        None => bail!(
            "response has no payload (signedMessageStatus={:?})",
            routable.signed_message_status
        ),
    };
    FromVcsecMessage::decode(inner.as_slice()).context("decode FromVCSECMessage")
}

fn random_uuid_bytes() -> [u8; 16] {
    let mut out = [0u8; 16];
    rand::rng().fill_bytes(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inner(payload: &[u8]) -> InformationRequest {
        let rm = RoutableMessage::decode(payload).unwrap();
        let Some(routable_message::Payload::ProtobufMessageAsBytes(b)) = rm.payload else { panic!() };
        let Some(unsigned_message::SubMessage::InformationRequest(r)) =
            UnsignedMessage::decode(b.as_slice()).unwrap().sub_message
        else {
            panic!()
        };
        r
    }

    #[test]
    fn information_requests_carry_their_type_and_slot() {
        let r = inner(&build_request(InformationRequestType::GetStatus, None));
        assert_eq!((r.information_request_type, r.key), (0, None));
        let r = inner(&build_request(InformationRequestType::GetWhitelistInfo, None));
        assert_eq!((r.information_request_type, r.key), (5, None));
        let r = inner(&build_request(
            InformationRequestType::GetWhitelistEntryInfo,
            Some(information_request::Key::Slot(3)),
        ));
        assert_eq!((r.information_request_type, r.key), (6, Some(information_request::Key::Slot(3))));
    }
}
