//! Fixed-size, versioned controller wire values.
//!
//! These codecs carry no peer identity or `Fence`; the receiving transport
//! must bind a decoded value to its locally verified connection and lease.
//! This is a codec only, not a data-channel or HID/injection implementation.

use super::{ControllerState, Lease, MAX_CONTROLLERS};

pub const VERSION: u8 = 1;
const HEADER_LEN: usize = 2;
const SNAPSHOT_LEN: usize = HEADER_LEN + 1 + 8 + 8 + 4 + (4 * 2) + (2 * 2);
const CONTROL_LEN: usize = HEADER_LEN + 1 + 8;

const KIND_SNAPSHOT: u8 = 1;
const KIND_GRANT: u8 = 2;
const KIND_REVOKE: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    UnsupportedVersion,
    UnsupportedKind,
    InvalidLength,
    InvalidLease,
    InvalidState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub lease: Lease,
    pub sequence: u64,
    pub state: ControllerState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Grant(Lease),
    Revoke(Lease),
}

fn valid_lease(lease: Lease) -> bool {
    usize::from(lease.slot) < MAX_CONTROLLERS && lease.generation != 0
}

fn header(kind: u8) -> [u8; HEADER_LEN] {
    [VERSION, kind]
}

fn validate_frame(bytes: &[u8], expected_len: usize) -> Result<u8, CodecError> {
    if bytes.len() != expected_len {
        return Err(CodecError::InvalidLength);
    }
    if bytes[0] != VERSION {
        return Err(CodecError::UnsupportedVersion);
    }
    Ok(bytes[1])
}

/// Encode a snapshot as exactly 35 bytes, all integers little-endian.
pub fn encode_snapshot(
    lease: Lease,
    sequence: u64,
    state: ControllerState,
) -> Result<[u8; SNAPSHOT_LEN], CodecError> {
    if !valid_lease(lease) {
        return Err(CodecError::InvalidLease);
    }
    if !state.is_valid() {
        return Err(CodecError::InvalidState);
    }
    let mut out = [0; SNAPSHOT_LEN];
    out[..HEADER_LEN].copy_from_slice(&header(KIND_SNAPSHOT));
    out[2] = lease.slot;
    out[3..11].copy_from_slice(&lease.generation.to_le_bytes());
    out[11..19].copy_from_slice(&sequence.to_le_bytes());
    out[19..23].copy_from_slice(&state.buttons.to_le_bytes());
    let mut at = 23;
    for axis in state.axes {
        out[at..at + 2].copy_from_slice(&axis.to_le_bytes());
        at += 2;
    }
    for trigger in state.triggers {
        out[at..at + 2].copy_from_slice(&trigger.to_le_bytes());
        at += 2;
    }
    Ok(out)
}

pub fn decode_snapshot(bytes: &[u8]) -> Result<Snapshot, CodecError> {
    match validate_frame(bytes, SNAPSHOT_LEN)? {
        KIND_SNAPSHOT => {}
        _ => return Err(CodecError::UnsupportedKind),
    }
    let lease = Lease {
        slot: bytes[2],
        generation: u64::from_le_bytes(bytes[3..11].try_into().expect("fixed frame")),
    };
    if !valid_lease(lease) {
        return Err(CodecError::InvalidLease);
    }
    let mut axes = [0; 4];
    let mut at = 23;
    for axis in &mut axes {
        *axis = i16::from_le_bytes(bytes[at..at + 2].try_into().expect("fixed frame"));
        at += 2;
    }
    let mut triggers = [0; 2];
    for trigger in &mut triggers {
        *trigger = u16::from_le_bytes(bytes[at..at + 2].try_into().expect("fixed frame"));
        at += 2;
    }
    let state = ControllerState {
        buttons: u32::from_le_bytes(bytes[19..23].try_into().expect("fixed frame")),
        axes,
        triggers,
    };
    if !state.is_valid() {
        return Err(CodecError::InvalidState);
    }
    Ok(Snapshot {
        lease,
        sequence: u64::from_le_bytes(bytes[11..19].try_into().expect("fixed frame")),
        state,
    })
}

pub fn encode_grant(lease: Lease) -> Result<[u8; CONTROL_LEN], CodecError> {
    encode_control(KIND_GRANT, lease)
}

pub fn encode_revoke(lease: Lease) -> Result<[u8; CONTROL_LEN], CodecError> {
    encode_control(KIND_REVOKE, lease)
}

fn encode_control(kind: u8, lease: Lease) -> Result<[u8; CONTROL_LEN], CodecError> {
    if !valid_lease(lease) {
        return Err(CodecError::InvalidLease);
    }
    let mut out = [0; CONTROL_LEN];
    out[..HEADER_LEN].copy_from_slice(&header(kind));
    out[2] = lease.slot;
    out[3..11].copy_from_slice(&lease.generation.to_le_bytes());
    Ok(out)
}

pub fn decode_control(bytes: &[u8]) -> Result<Control, CodecError> {
    let kind = validate_frame(bytes, CONTROL_LEN)?;
    let lease = Lease {
        slot: bytes[2],
        generation: u64::from_le_bytes(bytes[3..11].try_into().expect("fixed frame")),
    };
    if !valid_lease(lease) {
        return Err(CodecError::InvalidLease);
    }
    match kind {
        KIND_GRANT => Ok(Control::Grant(lease)),
        KIND_REVOKE => Ok(Control::Revoke(lease)),
        _ => Err(CodecError::UnsupportedKind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::{Action, GamepadControllers};
    use crate::ids::{AttemptId, LinkId, SessionId, ShareId};
    use crate::owner::Fence;
    use std::time::Instant;

    fn fence(link: u128) -> Fence {
        Fence {
            session: SessionId(1),
            share: Some(ShareId(2)),
            link: Some(LinkId(link)),
            attempt: AttemptId(1),
        }
    }

    #[test]
    fn codecs_roundtrip_and_reject_bounds_versions_kinds_and_trailing_data() {
        let lease = Lease {
            slot: 3,
            generation: u64::MAX,
        };
        let state = ControllerState {
            buttons: (1 << 17) - 1,
            axes: [i16::MIN + 1, i16::MAX, -1, 0],
            triggers: [0, 32_767],
        };
        let bytes = encode_snapshot(lease, u64::MAX, state).unwrap();
        assert_eq!(bytes.len(), SNAPSHOT_LEN);
        assert_eq!(
            decode_snapshot(&bytes),
            Ok(Snapshot {
                lease,
                sequence: u64::MAX,
                state
            })
        );
        assert_eq!(
            decode_control(&encode_grant(lease).unwrap()),
            Ok(Control::Grant(lease))
        );
        assert_eq!(
            decode_control(&encode_revoke(lease).unwrap()),
            Ok(Control::Revoke(lease))
        );

        assert_eq!(
            encode_grant(Lease {
                slot: 4,
                generation: 1
            }),
            Err(CodecError::InvalidLease)
        );
        assert_eq!(
            encode_grant(Lease {
                slot: 0,
                generation: 0
            }),
            Err(CodecError::InvalidLease)
        );
        let mut malformed = bytes.to_vec();
        malformed[0] = VERSION + 1;
        assert_eq!(
            decode_snapshot(&malformed),
            Err(CodecError::UnsupportedVersion)
        );
        let mut malformed = bytes.to_vec();
        malformed[1] = KIND_REVOKE;
        assert_eq!(
            decode_snapshot(&malformed),
            Err(CodecError::UnsupportedKind)
        );
        let mut malformed = bytes.to_vec();
        malformed.push(0);
        assert_eq!(decode_snapshot(&malformed), Err(CodecError::InvalidLength));
        let mut malformed = bytes;
        malformed[3..11].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(decode_snapshot(&malformed), Err(CodecError::InvalidLease));
        let mut malformed = encode_snapshot(lease, 1, ControllerState::neutral()).unwrap();
        malformed[19..23].copy_from_slice(&(1u32 << 17).to_le_bytes());
        assert_eq!(decode_snapshot(&malformed), Err(CodecError::InvalidState));
    }

    #[test]
    fn mock_host_keeps_viewers_isolated_across_revoke_and_stale_delivery() {
        let now = Instant::now();
        let mut host = GamepadControllers::default();
        let a_fence = fence(1);
        let b_fence = fence(2);
        let a = host.grant(a_fence, now).unwrap();
        let b = host.grant(b_fence, now).unwrap();
        assert_ne!(a.slot, b.slot);

        let a_wire = encode_snapshot(
            a,
            1,
            ControllerState {
                buttons: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let b_wire = encode_snapshot(
            b,
            1,
            ControllerState {
                buttons: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let a_decoded = decode_snapshot(&a_wire).unwrap();
        let b_decoded = decode_snapshot(&b_wire).unwrap();
        assert!(matches!(
            host.snapshot(a_fence, a_decoded.lease, a_decoded.sequence, a_decoded.state, now),
            Some(Action::Apply { lease, .. }) if lease == a
        ));
        assert!(matches!(
            host.snapshot(b_fence, b_decoded.lease, b_decoded.sequence, b_decoded.state, now),
            Some(Action::Apply { lease, .. }) if lease == b
        ));

        host.revoke(a_fence).unwrap();
        assert_eq!(
            host.snapshot(a_fence, a_decoded.lease, 2, ControllerState::neutral(), now),
            None
        );
        let b_next =
            decode_snapshot(&encode_snapshot(b, 2, ControllerState::neutral()).unwrap()).unwrap();
        assert_eq!(
            host.snapshot(b_fence, b_next.lease, b_next.sequence, b_next.state, now),
            Some(Action::Apply {
                lease: b,
                state: ControllerState::neutral()
            })
        );
    }
}
