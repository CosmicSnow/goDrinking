//! Experimental bounded framing for native Pyrowave packet output.
//!
//! This is a transport primitive only: it does not negotiate codecs, create
//! RTP/WebRTC tracks, or promise a frame rate. Each complete frame contains a
//! u16 packet count followed by `(u32 byte length, packet bytes)` records.

use std::time::{Duration, Instant};

pub const VERSION: u8 = 1;
pub const MTU_BYTES: usize = 1100;
pub const HEADER_BYTES: usize = 13;
pub const FRAGMENT_BYTES: usize = MTU_BYTES - HEADER_BYTES;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PACKETS: usize = 8192;
pub const FRAME_DEADLINE: Duration = Duration::from_millis(200);
const FRAME_PACKET_COUNT_BYTES: usize = 2;
const RECORD_HEADER_BYTES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    EmptyFrame,
    EmptyPacket,
    TooManyPackets,
    FrameTooLarge,
    Malformed,
    StaleTimestamp,
    ConflictingDuplicate,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub timestamp: u32,
    pub index: u16,
    pub count: u16,
    pub frame_len: u32,
    pub payload: Vec<u8>,
}

/// Encode complete native packets into bounded RTP payload-sized fragments.
/// The timestamp is caller-supplied RTP time and is copied to every fragment.
pub fn encode_frame(timestamp: u32, packets: &[&[u8]]) -> Result<Vec<Vec<u8>>, Error> {
    if packets.is_empty() {
        return Err(Error::EmptyFrame);
    }
    if packets.len() > MAX_PACKETS {
        return Err(Error::TooManyPackets);
    }
    let mut frame_len = FRAME_PACKET_COUNT_BYTES;
    for packet in packets {
        if packet.is_empty() {
            return Err(Error::EmptyPacket);
        }
        let _ = u32::try_from(packet.len()).map_err(|_| Error::FrameTooLarge)?;
        frame_len = frame_len
            .checked_add(RECORD_HEADER_BYTES)
            .and_then(|n| n.checked_add(packet.len()))
            .ok_or(Error::FrameTooLarge)?;
        if frame_len > MAX_FRAME_BYTES {
            return Err(Error::FrameTooLarge);
        }
    }
    let frame_len_u32 = u32::try_from(frame_len).map_err(|_| Error::FrameTooLarge)?;
    let mut frame = Vec::with_capacity(frame_len);
    frame.extend_from_slice(&(packets.len() as u16).to_le_bytes());
    for packet in packets {
        frame.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        frame.extend_from_slice(packet);
    }
    let count = frame.len().div_ceil(FRAGMENT_BYTES);
    let count_u16 = u16::try_from(count).map_err(|_| Error::FrameTooLarge)?;
    let mut fragments = Vec::with_capacity(count);
    for (index, payload) in frame.chunks(FRAGMENT_BYTES).enumerate() {
        let mut fragment = Vec::with_capacity(HEADER_BYTES + payload.len());
        fragment.push(VERSION);
        fragment.extend_from_slice(&timestamp.to_be_bytes());
        fragment.extend_from_slice(&(index as u16).to_be_bytes());
        fragment.extend_from_slice(&count_u16.to_be_bytes());
        fragment.extend_from_slice(&frame_len_u32.to_be_bytes());
        fragment.extend_from_slice(payload);
        fragments.push(fragment);
    }
    Ok(fragments)
}

pub fn decode_fragment(bytes: &[u8]) -> Result<Fragment, Error> {
    if bytes.len() < HEADER_BYTES || bytes.len() > MTU_BYTES || bytes[0] != VERSION {
        return Err(Error::Malformed);
    }
    let timestamp = u32::from_be_bytes(bytes[1..5].try_into().map_err(|_| Error::Malformed)?);
    let index = u16::from_be_bytes(bytes[5..7].try_into().map_err(|_| Error::Malformed)?);
    let count = u16::from_be_bytes(bytes[7..9].try_into().map_err(|_| Error::Malformed)?);
    let frame_len = u32::from_be_bytes(bytes[9..13].try_into().map_err(|_| Error::Malformed)?);
    let frame_len = usize::try_from(frame_len).map_err(|_| Error::Malformed)?;
    let count_expected = frame_len.div_ceil(FRAGMENT_BYTES);
    if frame_len < FRAME_PACKET_COUNT_BYTES
        || frame_len > MAX_FRAME_BYTES
        || count == 0
        || usize::from(count) != count_expected
        || index >= count
    {
        return Err(Error::Malformed);
    }
    let payload = &bytes[HEADER_BYTES..];
    let expected_payload = if usize::from(index) + 1 == usize::from(count) {
        frame_len - usize::from(index) * FRAGMENT_BYTES
    } else {
        FRAGMENT_BYTES
    };
    if payload.len() != expected_payload {
        return Err(Error::Malformed);
    }
    Ok(Fragment {
        timestamp,
        index,
        count,
        frame_len: frame_len as u32,
        payload: payload.to_vec(),
    })
}

#[derive(Debug)]
struct PendingFrame {
    timestamp: u32,
    frame_len: usize,
    count: usize,
    bytes: Vec<u8>,
    received: Vec<bool>,
    received_count: usize,
    deadline: Instant,
}

/// One-frame assembler. Timestamp comparisons use RFC-style 32-bit serial
/// arithmetic: a positive wrapping difference below 2^31 is newer.
#[derive(Default)]
pub struct FrameAssembler {
    pending: Option<PendingFrame>,
    newest_timestamp: Option<u32>,
    expired_timestamp: Option<u32>,
}

impl FrameAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accept one fragment. Returns packet records only once the entire frame
    /// arrived and its record accounting validates.
    pub fn push(&mut self, bytes: &[u8], now: Instant) -> Result<Option<Vec<Vec<u8>>>, Error> {
        let fragment = decode_fragment(bytes)?;
        if let Some(pending) = self.pending.as_ref() {
            if now >= pending.deadline {
                let expired_timestamp = pending.timestamp;
                self.pending = None;
                self.expired_timestamp = Some(expired_timestamp);
                if fragment.timestamp == expired_timestamp
                    || !timestamp_newer(fragment.timestamp, expired_timestamp)
                {
                    return Err(Error::Expired);
                }
            }
        }

        match self.pending.as_mut() {
            Some(pending) if pending.timestamp == fragment.timestamp => {
                if pending.frame_len != fragment.frame_len as usize
                    || pending.count != usize::from(fragment.count)
                {
                    self.pending = None;
                    return Err(Error::Malformed);
                }
                let index = usize::from(fragment.index);
                let offset = index * FRAGMENT_BYTES;
                let end = offset + fragment.payload.len();
                if pending.received[index] {
                    if pending.bytes[offset..end] != fragment.payload {
                        self.pending = None;
                        return Err(Error::ConflictingDuplicate);
                    }
                    return Ok(None);
                }
                pending.bytes[offset..end].copy_from_slice(&fragment.payload);
                pending.received[index] = true;
                pending.received_count += 1;
                if pending.received_count != pending.count {
                    return Ok(None);
                }
                let complete = self.pending.take().expect("pending frame").bytes;
                decode_records(&complete).map(Some)
            }
            Some(pending) => {
                if !timestamp_newer(fragment.timestamp, pending.timestamp) {
                    return Err(Error::StaleTimestamp);
                }
                self.pending = None;
                self.start(fragment, now)
            }
            None => {
                if self.expired_timestamp == Some(fragment.timestamp) {
                    return Err(Error::Expired);
                }
                if let Some(newest) = self.newest_timestamp {
                    if !timestamp_newer(fragment.timestamp, newest) {
                        return Err(Error::StaleTimestamp);
                    }
                }
                self.start(fragment, now)
            }
        }
    }

    /// Drop an incomplete frame at/after its fixed deadline. Its timestamp
    /// remains consumed, so later packets cannot revive the expired frame.
    pub fn expire(&mut self, now: Instant) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|frame| now >= frame.deadline)
        {
            self.expired_timestamp = self.pending.as_ref().map(|frame| frame.timestamp);
            self.pending = None;
            true
        } else {
            false
        }
    }

    fn start(&mut self, fragment: Fragment, now: Instant) -> Result<Option<Vec<Vec<u8>>>, Error> {
        let frame_len = fragment.frame_len as usize;
        let count = usize::from(fragment.count);
        let mut bytes = vec![0; frame_len];
        let offset = usize::from(fragment.index) * FRAGMENT_BYTES;
        bytes[offset..offset + fragment.payload.len()].copy_from_slice(&fragment.payload);
        let mut received = vec![false; count];
        received[usize::from(fragment.index)] = true;
        self.newest_timestamp = Some(fragment.timestamp);
        self.expired_timestamp = None;
        if count == 1 {
            return decode_records(&bytes).map(Some);
        }
        self.pending = Some(PendingFrame {
            timestamp: fragment.timestamp,
            frame_len,
            count,
            bytes,
            received,
            received_count: 1,
            deadline: now + FRAME_DEADLINE,
        });
        Ok(None)
    }
}

fn timestamp_newer(candidate: u32, previous: u32) -> bool {
    let delta = candidate.wrapping_sub(previous);
    delta != 0 && delta < (1 << 31)
}

fn decode_records(frame: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    if frame.len() < FRAME_PACKET_COUNT_BYTES || frame.len() > MAX_FRAME_BYTES {
        return Err(Error::Malformed);
    }
    let count = usize::from(u16::from_le_bytes(
        frame[..2].try_into().map_err(|_| Error::Malformed)?,
    ));
    if count == 0 || count > MAX_PACKETS {
        return Err(Error::Malformed);
    }
    let mut records = Vec::with_capacity(count);
    let mut cursor = FRAME_PACKET_COUNT_BYTES;
    for _ in 0..count {
        let end_header = cursor
            .checked_add(RECORD_HEADER_BYTES)
            .ok_or(Error::Malformed)?;
        if end_header > frame.len() {
            return Err(Error::Malformed);
        }
        let len = usize::try_from(u32::from_le_bytes(
            frame[cursor..end_header]
                .try_into()
                .map_err(|_| Error::Malformed)?,
        ))
        .map_err(|_| Error::Malformed)?;
        if len == 0 {
            return Err(Error::Malformed);
        }
        let end = end_header.checked_add(len).ok_or(Error::Malformed)?;
        if end > frame.len() {
            return Err(Error::Malformed);
        }
        records.push(frame[end_header..end].to_vec());
        cursor = end;
    }
    if cursor != frame.len() {
        return Err(Error::Malformed);
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_roundtrip_mtu_and_reordered_fragments() {
        let first = vec![3; 1800];
        let second = b"native-packet".to_vec();
        let packets: [&[u8]; 2] = [&first, &second];
        let fragments = encode_frame(0x1234_5678, &packets).unwrap();
        assert!(fragments.len() > 1);
        assert!(fragments[..fragments.len() - 1]
            .iter()
            .all(|fragment| fragment.len() == MTU_BYTES));
        assert!(fragments.iter().all(|f| f.len() <= MTU_BYTES));
        let now = Instant::now();
        let mut assembler = FrameAssembler::new();
        let mut output = None;
        for fragment in fragments.iter().rev() {
            output = assembler.push(fragment, now).unwrap().or(output);
        }
        assert_eq!(output, Some(vec![first, second]));
    }

    #[test]
    fn malformed_oversized_duplicate_conflict_and_expiry_fail_closed() {
        let packet = vec![8; FRAGMENT_BYTES * 2];
        let fragments = encode_frame(10, &[&packet]).unwrap();
        let mut malformed = fragments[0].clone();
        malformed[0] = VERSION + 1;
        assert_eq!(decode_fragment(&malformed), Err(Error::Malformed));
        let mut bogus = fragments[0].clone();
        bogus[9..13].copy_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes());
        assert_eq!(decode_fragment(&bogus), Err(Error::Malformed));

        let now = Instant::now();
        let mut assembler = FrameAssembler::new();
        assert_eq!(assembler.push(&fragments[0], now), Ok(None));
        assert_eq!(assembler.push(&fragments[0], now), Ok(None));
        let mut changed_duplicate = fragments[0].clone();
        *changed_duplicate.last_mut().unwrap() ^= 1;
        assert_eq!(
            assembler.push(&changed_duplicate, now),
            Err(Error::ConflictingDuplicate)
        );
        assert_eq!(
            assembler.push(&fragments[1], now),
            Err(Error::StaleTimestamp)
        );

        let fresh = encode_frame(11, &[&packet]).unwrap();
        assert_eq!(assembler.push(&fresh[0], now), Ok(None));
        assert!(assembler.expire(now + FRAME_DEADLINE));
        assert_eq!(
            assembler.push(&fresh[1], now + FRAME_DEADLINE),
            Err(Error::Expired)
        );
        assert_eq!(
            assembler.push(&fresh[0], now + FRAME_DEADLINE),
            Err(Error::Expired)
        );
    }

    #[test]
    fn timestamp_wrap_ordering_and_replay_are_bounded() {
        let a = encode_frame(u32::MAX, &[b"a"]).unwrap();
        let b = encode_frame(0, &[b"b"]).unwrap();
        let now = Instant::now();
        let mut assembler = FrameAssembler::new();
        assert_eq!(
            assembler.push(&a[0], now).unwrap(),
            Some(vec![b"a".to_vec()])
        );
        assert_eq!(
            assembler.push(&b[0], now).unwrap(),
            Some(vec![b"b".to_vec()])
        );
        assert_eq!(assembler.push(&a[0], now), Err(Error::StaleTimestamp));
        assert_eq!(assembler.push(&b[0], now), Err(Error::StaleTimestamp));
    }

    #[test]
    fn packet_and_frame_caps_are_enforced() {
        let too_many = vec![b"x".as_slice(); MAX_PACKETS + 1];
        assert_eq!(encode_frame(0, &too_many), Err(Error::TooManyPackets));
        let huge = vec![0; MAX_FRAME_BYTES];
        assert_eq!(encode_frame(0, &[&huge]), Err(Error::FrameTooLarge));
        assert_eq!(encode_frame(0, &[]), Err(Error::EmptyFrame));
        assert_eq!(encode_frame(0, &[b""]), Err(Error::EmptyPacket));
    }

    #[test]
    fn malformed_record_lengths_never_release_partial_native_packets() {
        let mut fragment = encode_frame(17, &[b"ok"]).unwrap().remove(0);
        fragment[HEADER_BYTES + FRAME_PACKET_COUNT_BYTES
            ..HEADER_BYTES + FRAME_PACKET_COUNT_BYTES + RECORD_HEADER_BYTES]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        let mut assembler = FrameAssembler::new();
        assert_eq!(
            assembler.push(&fragment, Instant::now()),
            Err(Error::Malformed)
        );
    }
}
