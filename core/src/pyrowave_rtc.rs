//! Experimental WebRTC RTP wrapper for the native Pyrowave wire format.
//!
//! The sender transports opaque native packet bytes only. No codec decoding,
//! pixel conversion, native media/UI integration, or frame-rate guarantee is
//! provided here. Applications must explicitly register this private MIME on
//! both peers; it is not added to the default media engine.

use crate::pyrowave_profile::{ProfileError, PyrowaveProfile};
use crate::pyrowave_wire::{self, Error as WireError, FrameAssembler};
use bytes::Bytes;
use std::sync::Arc;
use std::time::Instant;
use webrtc::api::media_engine::MediaEngine;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

pub const MIME_TYPE_PYROWAVE: &str = "video/x-godrinking-pyrowave";
/// Version 2 has a distinct subtype so the fixed v1 backend cannot accept it
/// through generic fmtp echo/negotiation.
pub const MIME_TYPE_PYROWAVE_V2: &str = "video/x-godrinking-pyrowave-v2";
/// Unused by the pinned webrtc 0.14 default codec set; reserve it for this
/// explicit experimental codec when registering additional local codecs.
pub const PAYLOAD_TYPE_PYROWAVE: u8 = 124;
pub const CLOCK_RATE: u32 = 90_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Wire(WireError),
    InvalidPayloadType,
    InvalidDuration,
    TimestampDiscontinuity,
    WrongPayloadType,
    RtpWrite,
    PartialWrite { sent: usize },
}

impl From<WireError> for Error {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

pub fn codec_capability() -> RTCRtpCodecCapability {
    RTCRtpCodecCapability {
        mime_type: MIME_TYPE_PYROWAVE.to_owned(),
        clock_rate: CLOCK_RATE,
        channels: 0,
        sdp_fmtp_line: "version=1".to_owned(),
        rtcp_feedback: Vec::new(),
    }
}

pub fn codec_capability_v2(profile: PyrowaveProfile) -> RTCRtpCodecCapability {
    RTCRtpCodecCapability {
        mime_type: MIME_TYPE_PYROWAVE_V2.to_owned(),
        clock_rate: CLOCK_RATE,
        channels: 0,
        sdp_fmtp_line: profile.fmtp(),
        rtcp_feedback: Vec::new(),
    }
}

/// Inspect an offer/answer's sole video section and bind its exact PT, codec,
/// and canonical profile. No decoder or native allocation belongs before this
/// check succeeds.
pub fn require_profile_description(
    sdp: &str,
    expected: PyrowaveProfile,
) -> Result<PyrowaveProfile, ProfileDescriptionError> {
    use webrtc::sdp::description::session::SessionDescription;
    let mut cursor = std::io::Cursor::new(sdp.as_bytes());
    let parsed = SessionDescription::unmarshal(&mut cursor)
        .map_err(|_| ProfileDescriptionError::Malformed)?;
    let mut video_count = 0;
    let mut found_rtpmap = false;
    let mut found_fmtp = false;
    let mut parsed_profile = None;
    let expected_pt = PAYLOAD_TYPE_PYROWAVE.to_string();
    let expected_rtpmap = format!("x-godrinking-pyrowave-v2/{CLOCK_RATE}");
    for media in &parsed.media_descriptions {
        if !media.media_name.media.eq_ignore_ascii_case("video") {
            continue;
        }
        video_count += 1;
        if media.media_name.formats.len() != 1 || media.media_name.formats[0] != expected_pt {
            return Err(ProfileDescriptionError::Codec);
        }
        for attr in &media.attributes {
            if attr.key.eq_ignore_ascii_case("rtpmap") {
                let value = attr.value.as_deref().unwrap_or("");
                let mut parts = value.split_whitespace();
                if parts.next() != Some(expected_pt.as_str())
                    || parts.next() != Some(expected_rtpmap.as_str())
                    || parts.next().is_some()
                    || found_rtpmap
                {
                    return Err(ProfileDescriptionError::Codec);
                }
                found_rtpmap = true;
            } else if attr.key.eq_ignore_ascii_case("fmtp") {
                let value = attr.value.as_deref().unwrap_or("");
                let (pt, fmtp) = value
                    .split_once(char::is_whitespace)
                    .ok_or(ProfileDescriptionError::Malformed)?;
                if pt != expected_pt || found_fmtp {
                    return Err(ProfileDescriptionError::Codec);
                }
                let profile =
                    PyrowaveProfile::parse_fmtp(fmtp).map_err(ProfileDescriptionError::Profile)?;
                found_fmtp = true;
                parsed_profile = Some(profile);
            }
        }
    }
    if video_count != 1 {
        return Err(if video_count == 0 {
            ProfileDescriptionError::MissingVideo
        } else {
            ProfileDescriptionError::MultipleVideo
        });
    }
    let profile = parsed_profile.ok_or(ProfileDescriptionError::MissingProfile)?;
    if !found_rtpmap || !found_fmtp {
        return Err(ProfileDescriptionError::MissingProfile);
    }
    if profile != expected {
        return Err(ProfileDescriptionError::ProfileMismatch);
    }
    Ok(profile)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileDescriptionError {
    Malformed,
    MissingVideo,
    MultipleVideo,
    Codec,
    MissingProfile,
    Profile(ProfileError),
    ProfileMismatch,
}

#[cfg(test)]
mod profile_sdp_tests {
    use super::*;

    fn sdp(fmtp: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 124\r\nc=IN IP4 0.0.0.0\r\n\
a=rtpmap:124 x-godrinking-pyrowave-v2/90000\r\na=fmtp:124 {fmtp}\r\n"
        )
    }

    #[test]
    fn profile_sdp_requires_exact_section_mapping_and_canonical_fmtp() {
        let profile = PyrowaveProfile::new(960, 540, 15).unwrap();
        let valid = sdp(&profile.fmtp());
        assert_eq!(require_profile_description(&valid, profile), Ok(profile));
        for bad in [
            "version=1",
            "version=2;width=640;height=360;fps=30",
            "version=2;width=960;height=540;fps=15;fps=15",
            "version=2;width=960;height=540",
        ] {
            assert!(require_profile_description(&sdp(bad), profile).is_err());
        }
        assert!(require_profile_description(
            &valid.replace(
                "124 x-godrinking-pyrowave-v2",
                "125 x-godrinking-pyrowave-v2"
            ),
            profile
        )
        .is_err());
        assert!(require_profile_description(
            &valid.replace(
                "x-godrinking-pyrowave-v2/90000",
                "x-godrinking-pyrowave/90000"
            ),
            profile
        )
        .is_err());
        assert!(
            require_profile_description(&valid.replace("SAVPF 124", "SAVPF 124 125"), profile)
                .is_err()
        );
        let two_video = format!("{valid}{}", valid.split("m=video").nth(1).unwrap());
        assert!(require_profile_description(&two_video, profile).is_err());
    }
}

/// Opt-in registration. In webrtc 0.14 defaults, payload type 124 is unused;
/// `register_codec` remains responsible for surfacing any caller-added clash.
pub fn register_codec(media_engine: &mut MediaEngine) -> Result<(), Error> {
    media_engine
        .register_codec(
            RTCRtpCodecParameters {
                capability: codec_capability(),
                payload_type: PAYLOAD_TYPE_PYROWAVE,
                ..Default::default()
            },
            RTPCodecType::Video,
        )
        .map_err(|_| Error::InvalidPayloadType)
}

/// Sender for an already-negotiated `TrackLocalStaticRTP`. Calls are serialized
/// so sequence numbers never race. Caller supplies RTP timestamp and duration;
/// the next frame must advance by exactly the previous frame's duration.
pub struct PyrowaveTrack {
    track: Arc<TrackLocalStaticRTP>,
    sequence: tokio::sync::Mutex<u16>,
    next_timestamp: tokio::sync::Mutex<Option<u32>>,
}

impl PyrowaveTrack {
    pub fn new(track: Arc<TrackLocalStaticRTP>) -> Self {
        Self {
            track,
            sequence: tokio::sync::Mutex::new(0),
            next_timestamp: tokio::sync::Mutex::new(None),
        }
    }

    /// Send all wire fragments with one RTP timestamp. Duration is a positive
    /// RTP-clock increment (<2^31); no fixed FPS is assumed.
    pub async fn write_frame(
        &self,
        timestamp: u32,
        duration: u32,
        packets: &[&[u8]],
    ) -> Result<usize, Error> {
        if duration == 0 || duration >= (1 << 31) {
            return Err(Error::InvalidDuration);
        }
        let mut next_timestamp = self.next_timestamp.lock().await;
        if let Some(expected) = *next_timestamp {
            if expected != timestamp {
                return Err(Error::TimestampDiscontinuity);
            }
        }
        let fragments = pyrowave_wire::encode_frame(timestamp, packets)?;
        let mut sequence = self.sequence.lock().await;
        let mut sent = 0usize;
        for (index, payload) in fragments.iter().enumerate() {
            let packet = Packet {
                header: Header {
                    version: 2,
                    marker: index + 1 == fragments.len(),
                    sequence_number: *sequence,
                    timestamp,
                    ..Default::default()
                },
                payload: Bytes::copy_from_slice(payload),
            };
            match self.track.write_rtp_with_extensions(&packet, &[]).await {
                Ok(0) => {
                    return if sent == 0 {
                        Err(Error::RtpWrite)
                    } else {
                        Err(Error::PartialWrite { sent })
                    };
                }
                Ok(_) => {
                    *sequence = sequence.wrapping_add(1);
                    sent += 1;
                }
                Err(_) => {
                    return if sent == 0 {
                        Err(Error::RtpWrite)
                    } else {
                        Err(Error::PartialWrite { sent })
                    };
                }
            }
        }
        *next_timestamp = Some(timestamp.wrapping_add(duration));
        Ok(sent)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeFrame {
    pub timestamp: u32,
    pub packets: Vec<Vec<u8>>,
}

/// Bounded receiver for one reassembled native frame. Caller obtains RTP
/// packets from `TrackRemote::read_rtp()` and passes them to `push_rtp`.
pub struct PyrowaveReceiver {
    payload_type: u8,
    assembler: FrameAssembler,
    latest: Option<Arc<NativeFrame>>,
}

impl PyrowaveReceiver {
    pub fn new(payload_type: u8) -> Result<Self, Error> {
        if payload_type != PAYLOAD_TYPE_PYROWAVE {
            return Err(Error::InvalidPayloadType);
        }
        Ok(Self {
            payload_type,
            assembler: FrameAssembler::new(),
            latest: None,
        })
    }

    pub fn push_rtp(
        &mut self,
        packet: &Packet,
        now: Instant,
    ) -> Result<Option<Arc<NativeFrame>>, Error> {
        if packet.header.payload_type != self.payload_type {
            return Err(Error::WrongPayloadType);
        }
        if let Some(packets) = self.assembler.push(&packet.payload, now)? {
            let frame = Arc::new(NativeFrame {
                timestamp: packet.header.timestamp,
                packets,
            });
            self.latest = Some(frame.clone());
            Ok(Some(frame))
        } else {
            Ok(None)
        }
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        self.assembler.expire(now)
    }

    pub fn latest(&self) -> Option<Arc<NativeFrame>> {
        self.latest.clone()
    }
}
