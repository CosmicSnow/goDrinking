//! Pure wire contract for opt-in, bounded P2P room discovery.
//!
//! Production builds expose no discovery socket or command. Only the unit
//! test transport below opens sockets, and it uses a single explicitly
//! configured localhost candidate. Any future known-neighbor or opt-in
//! discovery must be an explicit user action, bound to an authorized
//! [`crate::private_net::PrivateRoute`], unicast-only, and independently
//! rate-limited with bounded socket lifetime. This contract is not evidence
//! of LAN/VPN discovery; exact-IP binds, egress/ingress parity, and network
//! authorization need separate platform work. It does not imply broadcast.
//!
//! A query is a fixed-size packet containing a caller-generated nonzero nonce
//! and an optional exact room-label selector. A response is also fixed-size
//! and must echo that nonce. It carries one room label and a WSS port only;
//! its IPv4 host is always the observed datagram source, never a payload field.
//! The packet contains no invitation, CA, password, authorization, or identity
//! semantics.

use std::net::Ipv4Addr;

/// Reserved UDP discovery service port. It is distinct from the WSS room
/// service (the existing local convention is UDP 18791 / WSS 18790).
pub const SERVICE_PORT: u16 = 18_791;
pub const MAGIC: [u8; 4] = *b"GLVD";
pub const VERSION: u8 = 1;
pub const PACKET_LEN: usize = 64;
pub const MAX_ROOM_LABEL_BYTES: usize = 40;
pub const MAX_QUERY_SELECTOR_BYTES: usize = MAX_ROOM_LABEL_BYTES;

const HEADER_LEN: usize = 15;
const TYPE_QUERY: u8 = 1;
const TYPE_REPLY: u8 = 2;
const PAYLOAD_CAPACITY: usize = PACKET_LEN - HEADER_LEN;
const REPLY_PREFIX_LEN: usize = 3; // WSS port + room-label length

pub type Packet = [u8; PACKET_LEN];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Query {
    pub nonce: [u8; 8],
    /// `None` requests the single room represented by a response; `Some`
    /// requires an exact ASCII room-label match.
    pub room_selector: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reply {
    pub nonce: [u8; 8],
    pub room_label: String,
    pub wss_port: u16,
}

/// A discovered service endpoint. The host address is the observed IPv4
/// source passed to [`decode_reply`], not a redirect from the packet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredEndpoint {
    pub room_label: String,
    pub host: Ipv4Addr,
    pub wss_port: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    WrongLength,
    BadMagic,
    UnsupportedVersion,
    WrongMessageType,
    InvalidNonce,
    InvalidLength,
    NonZeroPadding,
    InvalidRoomLabel,
    InvalidPort,
    NonMatchingSelector,
    NonMatchingNonce,
    InvalidObservedSource,
}

impl Query {
    pub fn new(nonce: [u8; 8], room_selector: Option<&str>) -> Result<Self, WireError> {
        if nonce.iter().all(|byte| *byte == 0) {
            return Err(WireError::InvalidNonce);
        }
        if let Some(label) = room_selector {
            validate_room_label(label)?;
        }
        Ok(Self {
            nonce,
            room_selector: room_selector.map(str::to_owned),
        })
    }
}

/// Encodes a fixed-length query. The query's full 64-byte envelope bounds
/// every response to exactly the same maximum size.
pub fn encode_query(query: &Query) -> Result<Packet, WireError> {
    validate_nonce(&query.nonce)?;
    let selector = query.room_selector.as_deref().unwrap_or("");
    if !selector.is_empty() {
        validate_room_label(selector)?;
    }
    let mut packet = header(TYPE_QUERY, query.nonce);
    packet[14] = selector.len() as u8;
    packet[HEADER_LEN..HEADER_LEN + selector.len()].copy_from_slice(selector.as_bytes());
    Ok(packet)
}

pub fn decode_query(packet: &[u8]) -> Result<Query, WireError> {
    validate_header(packet, TYPE_QUERY)?;
    let len = packet[14] as usize;
    if len > MAX_QUERY_SELECTOR_BYTES || len > PAYLOAD_CAPACITY {
        return Err(WireError::InvalidLength);
    }
    validate_padding(packet, HEADER_LEN + len)?;
    let selector = std::str::from_utf8(&packet[HEADER_LEN..HEADER_LEN + len])
        .map_err(|_| WireError::InvalidRoomLabel)?;
    let room_selector = if selector.is_empty() {
        None
    } else {
        validate_room_label(selector)?;
        Some(selector.to_owned())
    };
    let nonce = packet[6..14]
        .try_into()
        .map_err(|_| WireError::InvalidNonce)?;
    validate_nonce(&nonce)?;
    Ok(Query {
        nonce,
        room_selector,
    })
}

/// Encodes one response to `query`. It can describe only one room and refuses
/// labels that do not satisfy the query selector; no endpoint list can be
/// placed in the packet.
pub fn encode_reply(query: &Query, reply: &Reply) -> Result<Packet, WireError> {
    validate_nonce(&query.nonce)?;
    validate_nonce(&reply.nonce)?;
    if query.nonce != reply.nonce {
        return Err(WireError::NonMatchingNonce);
    }
    validate_room_label(&reply.room_label)?;
    if query
        .room_selector
        .as_deref()
        .is_some_and(|selector| selector != reply.room_label)
    {
        return Err(WireError::NonMatchingSelector);
    }
    validate_wss_port(reply.wss_port)?;

    let mut packet = header(TYPE_REPLY, reply.nonce);
    packet[14] = (REPLY_PREFIX_LEN + reply.room_label.len()) as u8;
    packet[HEADER_LEN..HEADER_LEN + 2].copy_from_slice(&reply.wss_port.to_be_bytes());
    packet[HEADER_LEN + 2] = reply.room_label.len() as u8;
    packet[HEADER_LEN + REPLY_PREFIX_LEN..HEADER_LEN + REPLY_PREFIX_LEN + reply.room_label.len()]
        .copy_from_slice(reply.room_label.as_bytes());
    Ok(packet)
}

/// Decodes a response only when its nonce matches this request. The observed
/// IPv4 source is validated and used as host; payload data cannot redirect the
/// result to another address.
pub fn decode_reply(
    packet: &[u8],
    expected_nonce: [u8; 8],
    observed_source: Ipv4Addr,
) -> Result<DiscoveredEndpoint, WireError> {
    validate_nonce(&expected_nonce)?;
    validate_observed_source(observed_source)?;
    validate_header(packet, TYPE_REPLY)?;
    let nonce: [u8; 8] = packet[6..14]
        .try_into()
        .map_err(|_| WireError::InvalidNonce)?;
    if nonce != expected_nonce {
        return Err(WireError::NonMatchingNonce);
    }
    let payload_len = packet[14] as usize;
    if payload_len < REPLY_PREFIX_LEN
        || payload_len > REPLY_PREFIX_LEN + MAX_ROOM_LABEL_BYTES
        || payload_len > PAYLOAD_CAPACITY
    {
        return Err(WireError::InvalidLength);
    }
    validate_padding(packet, HEADER_LEN + payload_len)?;
    let port = u16::from_be_bytes([packet[HEADER_LEN], packet[HEADER_LEN + 1]]);
    validate_wss_port(port)?;
    let label_len = packet[HEADER_LEN + 2] as usize;
    if label_len == 0
        || label_len > MAX_ROOM_LABEL_BYTES
        || REPLY_PREFIX_LEN + label_len != payload_len
    {
        return Err(WireError::InvalidLength);
    }
    let label = std::str::from_utf8(
        &packet[HEADER_LEN + REPLY_PREFIX_LEN..HEADER_LEN + REPLY_PREFIX_LEN + label_len],
    )
    .map_err(|_| WireError::InvalidRoomLabel)?;
    validate_room_label(label)?;
    Ok(DiscoveredEndpoint {
        room_label: label.to_owned(),
        host: observed_source,
        wss_port: port,
    })
}

/// Room labels are ASCII-only, printable, and bounded. The allowed spelling
/// is intentionally conservative and contains no control characters or
/// markup: ASCII letters/digits, spaces, `_`, `-`, and `.`.
pub fn validate_room_label(label: &str) -> Result<(), WireError> {
    let bytes = label.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_ROOM_LABEL_BYTES
        || bytes.first().is_some_and(u8::is_ascii_whitespace)
        || bytes.last().is_some_and(u8::is_ascii_whitespace)
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b' ' | b'_' | b'-' | b'.'))
    {
        return Err(WireError::InvalidRoomLabel);
    }
    Ok(())
}

fn validate_wss_port(port: u16) -> Result<(), WireError> {
    if port == 0 {
        Err(WireError::InvalidPort)
    } else {
        Ok(())
    }
}

fn validate_observed_source(source: Ipv4Addr) -> Result<(), WireError> {
    if source.is_unspecified() || source.is_multicast() || source.is_broadcast() {
        Err(WireError::InvalidObservedSource)
    } else {
        Ok(())
    }
}

fn validate_nonce(nonce: &[u8; 8]) -> Result<(), WireError> {
    if nonce.iter().all(|byte| *byte == 0) {
        Err(WireError::InvalidNonce)
    } else {
        Ok(())
    }
}

fn header(kind: u8, nonce: [u8; 8]) -> Packet {
    let mut packet = [0u8; PACKET_LEN];
    packet[..4].copy_from_slice(&MAGIC);
    packet[4] = VERSION;
    packet[5] = kind;
    packet[6..14].copy_from_slice(&nonce);
    packet
}

fn validate_header(packet: &[u8], expected_type: u8) -> Result<(), WireError> {
    if packet.len() != PACKET_LEN {
        return Err(WireError::WrongLength);
    }
    if packet[..4] != MAGIC {
        return Err(WireError::BadMagic);
    }
    if packet[4] != VERSION {
        return Err(WireError::UnsupportedVersion);
    }
    if packet[5] != expected_type {
        return Err(WireError::WrongMessageType);
    }
    Ok(())
}

fn validate_padding(packet: &[u8], used: usize) -> Result<(), WireError> {
    if packet[used..].iter().any(|byte| *byte != 0) {
        Err(WireError::NonZeroPadding)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: [u8; 8] = *b"n0nce001";
    const SOURCE: Ipv4Addr = Ipv4Addr::new(10, 23, 4, 7);

    #[test]
    fn stable_query_reply_vector_correlates_and_uses_observed_source() {
        let query = Query::new(NONCE, Some("Game Room")).unwrap();
        let query_wire = encode_query(&query).unwrap();
        assert_eq!(&query_wire[..6], b"GLVD\x01\x01");
        assert_eq!(&query_wire[6..14], &NONCE);
        assert_eq!(query_wire[14], 9);
        assert_eq!(&query_wire[15..24], b"Game Room");
        assert_eq!(decode_query(&query_wire).unwrap(), query);

        let reply = Reply {
            nonce: NONCE,
            room_label: "Game Room".into(),
            wss_port: 18_790,
        };
        let wire = encode_reply(&query, &reply).unwrap();
        assert_eq!(&wire[..6], b"GLVD\x01\x02");
        assert!(wire.len() <= query_wire.len());
        assert_eq!(
            decode_reply(&wire, NONCE, SOURCE).unwrap(),
            DiscoveredEndpoint {
                room_label: "Game Room".into(),
                host: SOURCE,
                wss_port: 18_790,
            }
        );
    }

    #[test]
    fn selector_may_be_empty_and_reply_is_one_bounded_room() {
        let query = Query::new(NONCE, None).unwrap();
        let reply = Reply {
            nonce: NONCE,
            room_label: "Room-1".into(),
            wss_port: 18_790,
        };
        assert_eq!(encode_reply(&query, &reply).unwrap().len(), PACKET_LEN);
        assert_eq!(decode_query(&encode_query(&query).unwrap()).unwrap(), query);
        assert_eq!(
            encode_reply(&Query::new(NONCE, Some("Other")).unwrap(), &reply),
            Err(WireError::NonMatchingSelector)
        );
    }

    #[test]
    fn rejects_truncated_overlong_unknown_or_corrupt_packets() {
        let query = Query::new(NONCE, None).unwrap();
        let mut wire = encode_query(&query).unwrap();
        assert_eq!(
            decode_query(&wire[..PACKET_LEN - 1]),
            Err(WireError::WrongLength)
        );
        let mut bad = wire;
        bad[4] = VERSION + 1;
        assert_eq!(decode_query(&bad), Err(WireError::UnsupportedVersion));
        let mut bad = wire;
        bad[5] = TYPE_REPLY;
        assert_eq!(decode_query(&bad), Err(WireError::WrongMessageType));
        let mut bad = wire;
        bad[14] = u8::MAX;
        assert_eq!(decode_query(&bad), Err(WireError::InvalidLength));
        let mut bad = wire;
        bad[15] = b'<';
        bad[14] = 1;
        assert_eq!(decode_query(&bad), Err(WireError::InvalidRoomLabel));
        wire[63] = 1;
        assert_eq!(decode_query(&wire), Err(WireError::NonZeroPadding));
        assert_eq!(Query::new([0; 8], None), Err(WireError::InvalidNonce));
        assert_eq!(
            Query::new(NONCE, Some("  Room")),
            Err(WireError::InvalidRoomLabel)
        );
        assert_eq!(
            Query::new(NONCE, Some(&"R".repeat(MAX_QUERY_SELECTOR_BYTES + 1))),
            Err(WireError::InvalidRoomLabel)
        );
    }

    #[test]
    fn rejects_bad_nonce_endpoint_port_and_reply_lengths() {
        let query = Query::new(NONCE, None).unwrap();
        let reply = Reply {
            nonce: NONCE,
            room_label: "Room".into(),
            wss_port: 18_790,
        };
        let mut wire = encode_reply(&query, &reply).unwrap();
        assert_eq!(
            decode_reply(&wire, *b"wrong001", SOURCE),
            Err(WireError::NonMatchingNonce)
        );
        assert_eq!(
            decode_reply(&wire, NONCE, Ipv4Addr::UNSPECIFIED),
            Err(WireError::InvalidObservedSource)
        );
        assert_eq!(
            decode_reply(&wire, NONCE, Ipv4Addr::BROADCAST),
            Err(WireError::InvalidObservedSource)
        );
        assert_eq!(
            encode_reply(
                &query,
                &Reply {
                    wss_port: 0,
                    ..reply.clone()
                }
            ),
            Err(WireError::InvalidPort)
        );
        // Discovery is UDP and the WSS service is TCP; equal numeric ports
        // are valid because they are distinct transport protocols.
        assert!(encode_reply(
            &query,
            &Reply {
                wss_port: SERVICE_PORT,
                ..reply.clone()
            }
        )
        .is_ok());
        wire[14] = u8::MAX;
        assert_eq!(
            decode_reply(&wire, NONCE, SOURCE),
            Err(WireError::InvalidLength)
        );
        let mut bad = encode_reply(&query, &reply).unwrap();
        bad[HEADER_LEN + 2] = 0;
        assert_eq!(
            decode_reply(&bad, NONCE, SOURCE),
            Err(WireError::InvalidLength)
        );
    }

    #[test]
    fn labels_and_datagrams_stay_inside_fixed_limits() {
        let label = "R".repeat(MAX_ROOM_LABEL_BYTES);
        validate_room_label(&label).unwrap();
        for invalid in ["", " room", "room ", "bad/room", "room\nname", "área"] {
            assert_eq!(
                validate_room_label(invalid),
                Err(WireError::InvalidRoomLabel)
            );
        }
        let query = Query::new(NONCE, None).unwrap();
        let reply = Reply {
            nonce: NONCE,
            room_label: label,
            wss_port: 18_790,
        };
        let packet = encode_reply(&query, &reply).unwrap();
        assert_eq!(packet.len(), PACKET_LEN);
        assert_eq!(PACKET_LEN, 64);
    }
}

#[cfg(test)]
mod transport;
