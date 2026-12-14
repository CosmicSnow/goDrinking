//! Stage 1 experimental guarded PyroWave stream library (opt-in proto only).
//!
//! A small usable sender + receiver over the PRODUCTION guarded PC factory:
//! [`super::build_api_with_codec`] (same settings/IP-filter/mux wiring as the
//! app path), [`super::new_guarded_pc`] + [`super::GuardedSetup`] ownership,
//! candidate-free SDP gates ([`super::check_private_description`]) with native
//! private-MIME proof on offer AND answer, and exact-port trickle
//! ([`super::add_private_remote_candidate`]). No separate PC factory, no plain
//! transport, no app hooks.
//!
//! Backend contract is the actual OS-free
//! `golive-platform::pyrowave::{Backend, CodecConfig, CodecError, Encoder,
//! Decoder}` API, re-exported here (plain function-pointer factories,
//! packed-I420 in / native packets out, decoded planes out). Factories run — and their products drop —
//! exclusively inside dedicated native worker threads (one per direction);
//! channels crossing threads carry only owned bytes on independently bounded
//! queues (sender inbox cap 1, receiver packet inbox cap 1, decoded outbox
//! cap 2). No unbounded raw-frame queues anywhere.
//!
//! Trust posture: exact per-attempt data, fail closed. Config validates typed
//! before any PC exists; handshake refuses H264/unsupported SDP (private-MIME
//! proof required both ways) before any media can flow — there is no
//! downgrade path. Malformed SDP/candidates are typed errors and the session
//! stays stoppable; teardown is bounded and idempotent. Errors are redacted
//! (static reasons + parent redacted strings; never SDP/candidates/pixels).

use super::{
    add_private_remote_candidate, build_api_with_codec, check_private_description, new_guarded_pc,
    GuardedNet, GuardedSetup, IceRoutePolicy, MediaError,
};
use crate::pyrowave_profile::PyrowaveProfile;
use crate::pyrowave_rtc::Error as RtcSendError;
use crate::pyrowave_rtc::{
    ProfileDescriptionError, PyrowaveReceiver, PyrowaveTrack, CLOCK_RATE, MIME_TYPE_PYROWAVE,
    PAYLOAD_TYPE_PYROWAVE,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::mpsc;
use webrtc::ice_transport::ice_candidate::RTCIceCandidate;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

// ---------------------------------------------------------------------------
// Backend contract: the actual OS-free `golive-platform::pyrowave` API.
// Factories run — and their products drop — exclusively inside dedicated
// native worker threads (one per direction); channels crossing threads carry
// only owned bytes on independently bounded queues (sender inbox cap 1,
// receiver packet inbox cap 1, decoded outbox cap 2). No unbounded
// raw-frame queues anywhere.
// ---------------------------------------------------------------------------

/// Re-export of the real platform contract (single definition — no drift).
pub use golive_platform::pyrowave::{Backend, CodecConfig, CodecError, Decoder, Encoder};

/// Bytes of one packed I420 frame at the config dims.
fn packed_len(config: &CodecConfig) -> usize {
    config.width as usize * config.height as usize * 3 / 2
}

/// Typed validation before any PC or worker exists. Returns the expected
/// packed-plane length so call sites prevalidate exactly. The budget is
/// independent of the raw plane size: a real codec compresses, so a budget
/// below the raw size is legitimate — only encoded overflow fails.
fn validated_packed_len(config: &CodecConfig) -> Result<usize, CodecError> {
    config.validate()?;
    Ok(packed_len(config))
}

// ---------------------------------------------------------------------------
// Library errors / events / stats
// ---------------------------------------------------------------------------

/// Typed library failures. `Negotiation` reasons are static strings (never
/// the SDP); `Transport` carries the parent's already-redacted detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamError {
    Codec(CodecError),
    Negotiation(&'static str),
    Transport(String),
    Backpressure,
    Closed,
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::Codec(e) => write!(f, "codec: {e}"),
            StreamError::Negotiation(reason) => write!(f, "negotiation refused: {reason}"),
            StreamError::Transport(detail) => write!(f, "transport: {detail}"),
            StreamError::Backpressure => write!(f, "frame inbox full"),
            StreamError::Closed => write!(f, "stream closed"),
        }
    }
}

impl std::error::Error for StreamError {}

impl From<CodecError> for StreamError {
    fn from(e: CodecError) -> Self {
        StreamError::Codec(e)
    }
}

fn transport(e: MediaError) -> StreamError {
    StreamError::Transport(e.to_string())
}

/// Raw WebRTC operation failures (prefixed, redacted like the parent: the
/// prefix names the operation, never the SDP or candidate).
fn webrtc_err(prefix: &'static str) -> impl Fn(webrtc::Error) -> StreamError {
    move |e| StreamError::Transport(format!("{prefix}: {e}"))
}

/// Owner-visible events. Candidates cross on the owner's signaling path and
/// re-enter via `add_remote_candidate` (exact bytes, validated inside).
#[derive(Clone, Debug)]
pub enum StreamEvent {
    LocalCandidate(String),
    /// Emitted once after all local ICE candidates for this connection.
    IceGatheringComplete,
    IceConnected,
    Error(String),
    Stats(StreamStats),
}

/// Redacted counters only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub packets_sent: u64,
    pub frames_received: u64,
    pub bytes_received: u64,
    pub dropped_inbox: u64,
    pub encode_errors: u64,
    pub decode_errors: u64,
}

#[derive(Debug, Default)]
struct Counters {
    frames_sent: AtomicU64,
    bytes_sent: AtomicU64,
    packets_sent: AtomicU64,
    frames_received: AtomicU64,
    bytes_received: AtomicU64,
    dropped_inbox: AtomicU64,
    encode_errors: AtomicU64,
    decode_errors: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> StreamStats {
        StreamStats {
            frames_sent: self.frames_sent.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            packets_sent: self.packets_sent.load(Ordering::Relaxed),
            frames_received: self.frames_received.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            dropped_inbox: self.dropped_inbox.load(Ordering::Relaxed),
            encode_errors: self.encode_errors.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
        }
    }
}

/// One verified decoded picture at the fixed config dims (tightly packed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Shared internals
// ---------------------------------------------------------------------------

/// Native private-MIME proof, parsed exactly (not substring-matched): the
/// description must carry exactly one video section whose every `rtpmap`
/// is precisely `124 x-godrinking-pyrowave/90000`. H264/unsupported/mixed
/// codecs, wrong payload types or clocks, zero or several video sections
/// are refused HERE, before any media — there is no downgrade path. Audio
/// or data sections are out of scope and never satisfy the proof. Unparsable
/// input is refused (fail closed). Static reasons only, never the SDP.
///
/// The SDP-visible token is the subtype: `rtpmap` lines carry it without the
/// `video/` major type (`a=rtpmap:124 x-godrinking-pyrowave/90000`).
const PROTO_SDP_TOKEN: &str = "x-godrinking-pyrowave";

fn refuse(side: &str, kind: &str) -> StreamError {
    StreamError::Negotiation(match (side, kind) {
        ("offer", "malformed") => "malformed offer SDP",
        (_, "malformed") => "malformed answer SDP",
        ("offer", "missing") => "offer carries no exact video track",
        (_, "missing") => "answer carries no exact video track",
        ("offer", "multi") => "offer must carry exactly one video section",
        (_, "multi") => "answer must carry exactly one video section",
        ("offer", _) => "offer carries unsupported video codec: proto only",
        (_, _) => "answer carries unsupported video codec: proto only",
    })
}

fn require_private_mime(sdp: &str, side: &'static str) -> Result<(), StreamError> {
    use webrtc::sdp::description::session::SessionDescription;
    debug_assert!(MIME_TYPE_PYROWAVE.ends_with(PROTO_SDP_TOKEN));
    let mut cursor = std::io::Cursor::new(sdp.as_bytes());
    let parsed =
        SessionDescription::unmarshal(&mut cursor).map_err(|_| refuse(side, "malformed"))?;
    let expected_pt = PAYLOAD_TYPE_PYROWAVE.to_string();
    let expected_rtpmap = format!("{PROTO_SDP_TOKEN}/{CLOCK_RATE}");
    let mut video_sections = 0u32;
    for media in &parsed.media_descriptions {
        if !media.media_name.media.eq_ignore_ascii_case("video") {
            continue;
        }
        video_sections += 1;
        let mut saw_proto = false;
        for attr in &media.attributes {
            if !attr.key.eq_ignore_ascii_case("rtpmap") {
                continue;
            }
            let value = attr.value.as_deref().unwrap_or("");
            let mut parts = value.split_whitespace();
            let (pt, codec) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if pt == expected_pt && codec.eq_ignore_ascii_case(&expected_rtpmap) {
                saw_proto = true;
            } else {
                return Err(refuse(side, "codec"));
            }
        }
        if !saw_proto {
            return Err(refuse(side, "codec"));
        }
    }
    if video_sections == 0 {
        return Err(refuse(side, "missing"));
    }
    if video_sections != 1 {
        return Err(refuse(side, "multi"));
    }
    Ok(())
}

fn require_profile(sdp: &str, profile: PyrowaveProfile) -> Result<(), StreamError> {
    super::super::pyrowave_rtc::require_profile_description(sdp, profile)
        .map(|_| ())
        .map_err(|error| {
            StreamError::Negotiation(match error {
                ProfileDescriptionError::Malformed => "malformed profiled SDP",
                ProfileDescriptionError::MissingVideo => "profiled SDP has no video section",
                ProfileDescriptionError::MultipleVideo => {
                    "profiled SDP has multiple video sections"
                }
                ProfileDescriptionError::Codec => "profiled SDP has unsupported codec mapping",
                ProfileDescriptionError::MissingProfile => "profiled SDP has no exact fmtp profile",
                ProfileDescriptionError::Profile(_) => "profiled SDP has invalid fmtp profile",
                ProfileDescriptionError::ProfileMismatch => "profiled SDP profile mismatch",
            })
        })
}

fn wire_stream_ice_events(pc: &RTCPeerConnection, event_tx: &mpsc::UnboundedSender<StreamEvent>) {
    {
        let event_tx = event_tx.clone();
        let gathering_complete_sent = Arc::new(AtomicBool::new(false));
        pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
            // Send synchronously from the callback so the unbounded event
            // queue preserves candidate order and places the completion fence
            // strictly after every candidate emitted by this PC.
            if let Some(candidate) = candidate {
                if let Ok(init) = candidate.to_json() {
                    let _ = event_tx.send(StreamEvent::LocalCandidate(init.candidate));
                }
            } else if !gathering_complete_sent.swap(true, Ordering::AcqRel) {
                let _ = event_tx.send(StreamEvent::IceGatheringComplete);
            }
            Box::pin(async {})
        }));
    }
    {
        let event_tx = event_tx.clone();
        let connected = Arc::new(AtomicBool::new(false));
        pc.on_ice_connection_state_change(Box::new(move |state: RTCIceConnectionState| {
            let event_tx = event_tx.clone();
            let connected = Arc::clone(&connected);
            Box::pin(async move {
                use RTCIceConnectionState::*;
                match state {
                    Connected | Completed => {
                        if !connected.swap(true, Ordering::SeqCst) {
                            let _ = event_tx.send(StreamEvent::IceConnected);
                        }
                    }
                    Failed => {
                        let _ = event_tx.send(StreamEvent::Error("ice failed".into()));
                    }
                    _ => {}
                }
            })
        }));
    }
}

fn is_connected(pc: &RTCPeerConnection) -> bool {
    matches!(
        pc.ice_connection_state(),
        RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
    )
}

fn check_remote_description(
    route: &IceRoutePolicy,
    sdp: &str,
    side: &'static str,
) -> Result<(), StreamError> {
    // Candidate-free gate first (exact per-attempt bytes), then MIME proof.
    check_private_description(route, sdp)
        .map_err(|_| StreamError::Negotiation("private description carries candidates"))?;
    require_private_mime(sdp, side)
}

fn check_candidate_description(route: &IceRoutePolicy, sdp: &str) -> Result<(), StreamError> {
    check_private_description(route, sdp)
        .map_err(|_| StreamError::Negotiation("private description carries candidates"))
}

struct EndpointCore {
    pc: Arc<RTCPeerConnection>,
    route: IceRoutePolicy,
    guarded: Option<GuardedNet>,
    stopped: Arc<AtomicBool>,
    counters: Arc<Counters>,
    event_tx: mpsc::UnboundedSender<StreamEvent>,
}

/// Marks a worker thread exited on every path (early factory failure,
/// error break, queue disconnect, stop). Internal observability only.
struct DoneGuard(Arc<AtomicBool>);

impl DoneGuard {
    fn arm(flag: &Arc<AtomicBool>) -> Self {
        Self(Arc::clone(flag))
    }
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl EndpointCore {
    /// Synchronous revoke + release with detached bounded teardown. Shared by
    /// the `Drop` impls so drop-without-stop never blocks the executor and
    /// never strands the transport: the guard refuses traffic immediately,
    /// the PC and mux close on a bounded detached task, worker threads exit
    /// on their disconnected queues. Callers release their own queues and
    /// abort their own tasks first. Idempotent with `stop()`.
    fn detach(&mut self, extra: Vec<std::thread::JoinHandle<()>>) {
        if let Some(net) = self.guarded.as_ref() {
            net.guard.revoke();
        }
        self.stopped.store(true, Ordering::SeqCst);
        let pc = Arc::clone(&self.pc);
        let guarded = self.guarded.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), pc.close()).await;
                if let Some(net) = guarded {
                    net.shutdown().await;
                }
                for handle in extra {
                    let _ = tokio::task::spawn_blocking(move || handle.join()).await;
                }
            });
        }
        // Without a runtime the workers still exit (queues disconnected, stop
        // flag set) and revoked traffic stays refused; the PC close happens
        // on the next runtime-driven teardown.
    }

    async fn shutdown(&mut self, mut extra: Vec<std::thread::JoinHandle<()>>) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(net) = self.guarded.as_ref() {
            net.guard.revoke();
        }
        let pc = Arc::clone(&self.pc);
        let guarded = self.guarded.take();
        let counters = Arc::clone(&self.counters);
        let event_tx = self.event_tx.clone();
        let teardown = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), pc.close()).await;
            if let Some(net) = guarded {
                net.shutdown().await;
            }
            for handle in extra.drain(..) {
                let _ = tokio::task::spawn_blocking(move || handle.join()).await;
            }
            let _ = event_tx.send(StreamEvent::Stats(counters.snapshot()));
        });
        let _ = teardown.await;
    }

    fn snapshot(&self) -> StreamStats {
        self.counters.snapshot()
    }
}

// ---------------------------------------------------------------------------
// Sender: caller-provided packed I420 in, guarded RTP out
// ---------------------------------------------------------------------------

/// Guarded proto sender. Frames enter via [`Sender::send_frame`] (exact
/// packed length, inbox cap 1 with typed backpressure) and leave as native
/// RTP once the guarded path connects; pre-connect frames retry bounded in
/// the worker (never dropped silently, never sent in the clear), while
/// permanently refused sends are dropped with a sanitized count so a stale
/// frame never blocks the next one.
pub struct Sender {
    audio_attached: bool,
    gamepad_attempted: bool,
    offered: AtomicBool,
    core: EndpointCore,
    inbox: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    worker_error: Arc<Mutex<Option<CodecError>>>,
    worker_alive: Arc<AtomicBool>,
    want: usize,
    profile: Option<PyrowaveProfile>,
}

/// Pre-connect/backpressure retries granted per frame: the transport refuses
/// with `RtpWrite` (nothing sent) until ICE connects. Bounded so a dead path
/// fails closed instead of replaying one stale frame forever.
const MAX_RTP_ATTEMPTS: u32 = 300;

impl Sender {
    pub async fn attach_audio(
        &mut self,
        rx: std::sync::mpsc::Receiver<golive_platform::EncodedAudioPacket>,
    ) -> Result<(), StreamError> {
        if self.audio_attached
            || self.offered.load(Ordering::Acquire)
            || self.core.stopped.load(Ordering::Acquire)
        {
            return Err(StreamError::Negotiation("audio requires a fresh publisher"));
        }
        self.audio_attached = true;
        super::attach_opus(self.pc(), &self.core.stopped, rx)
            .await
            .map_err(transport)?;
        for transceiver in self.pc().get_transceivers().await {
            transceiver
                .set_direction(super::RTCRtpTransceiverDirection::Sendonly)
                .await;
        }
        Ok(())
    }

    pub async fn attach_gamepad(
        &mut self,
        fence: super::Fence,
    ) -> Result<super::HostChannels, StreamError> {
        super::ensure_gamepad_attachable(
            &self.core.route,
            self.core.stopped.load(Ordering::Acquire),
            self.offered.load(Ordering::Acquire),
            self.gamepad_attempted,
            Some(fence),
        )
        .map_err(transport)?;
        self.gamepad_attempted = true;
        super::HostChannels::attach(&self.core.pc, fence)
            .await
            .map_err(super::map_gamepad_channel_error)
            .map_err(transport)
    }
    /// Starts the sender on an adopted guarded route. `timestamp_step` is the
    /// RTP-clock advance per frame (1..2^31, e.g. 3000 for 30 fps at 90 kHz).
    /// Fails typed before any PC exists on bad config; the encoder factory
    /// runs inside the worker thread (failure surfaces as an event and as
    /// typed [`StreamError`] on subsequent sends).
    pub async fn start(
        route: IceRoutePolicy,
        backend: Backend,
        config: CodecConfig,
        timestamp_step: u32,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<Self, StreamError> {
        Self::start_codec(
            route,
            backend,
            config,
            timestamp_step,
            event_tx,
            super::VideoCodec::Pyrowave,
            crate::pyrowave_rtc::codec_capability(),
            None,
        )
        .await
    }

    /// Start the profile-bound v2 subtype. The profile determines both codec
    /// allocation bounds and the RTP timestamp cadence.
    pub async fn start_profiled(
        route: IceRoutePolicy,
        backend: Backend,
        profile: PyrowaveProfile,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<Self, StreamError> {
        Self::start_codec(
            route,
            backend,
            profile.codec_config(),
            profile.timestamp_step(),
            event_tx,
            super::VideoCodec::PyrowaveV2(profile),
            crate::pyrowave_rtc::codec_capability_v2(profile),
            Some(profile),
        )
        .await
    }

    async fn start_codec(
        route: IceRoutePolicy,
        backend: Backend,
        config: CodecConfig,
        timestamp_step: u32,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
        video_codec: super::VideoCodec,
        capability: webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability,
        profile: Option<PyrowaveProfile>,
    ) -> Result<Self, StreamError> {
        let want = validated_packed_len(&config)?;
        if timestamp_step == 0 || timestamp_step >= (1 << 31) {
            return Err(StreamError::Transport(
                "timestamp step out of range 1..2^31".into(),
            ));
        }
        let built = build_api_with_codec(&route, video_codec).map_err(transport)?;
        let (pc, guarded) = new_guarded_pc(&built.api, &route, built.guarded)
            .await
            .map_err(transport)?;
        let setup = GuardedSetup::new(guarded);
        let track = Arc::new(TrackLocalStaticRTP::new(
            capability,
            "pyrowave-native".into(),
            "pyrowave-stream".into(),
        ));
        pc.add_track(track.clone())
            .await
            .map_err(webrtc_err("add track"))?;
        wire_stream_ice_events(&pc, &event_tx);
        let stopped = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::default());
        let worker_error = Arc::new(Mutex::new(None));
        let worker_alive = Arc::new(AtomicBool::new(true));
        let (inbox_tx, inbox_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        let sender_track = PyrowaveTrack::new(track);
        let handle = tokio::runtime::Handle::current();
        let worker = std::thread::Builder::new()
            .name("pyrowave-encode".into())
            .spawn({
                let stop = Arc::clone(&stopped);
                let counters = Arc::clone(&counters);
                let event_tx = event_tx.clone();
                let worker_error = Arc::clone(&worker_error);
                let worker_alive = Arc::clone(&worker_alive);
                move || {
                    // Owning thread: the encoder is created AND dropped here.
                    let mut encoder = match (backend.encoder)(config) {
                        Ok(encoder) => encoder,
                        Err(e) => {
                            *worker_error.lock().unwrap() = Some(e);
                            let _ = event_tx.send(StreamEvent::Error(e.to_string()));
                            worker_alive.store(false, Ordering::Release);
                            return;
                        }
                    };
                    let mut timestamp: u32 = 0;
                    while !stop.load(Ordering::Acquire) {
                        let frame = match inbox_rx.recv() {
                            Ok(frame) => frame,
                            // Owner disconnected: shutdown.
                            Err(_) => break,
                        };
                        if frame.len() != want {
                            counters.encode_errors.fetch_add(1, Ordering::Relaxed);
                            *worker_error.lock().unwrap() = Some(CodecError::InvalidBuffer);
                            let _ = event_tx
                                .send(StreamEvent::Error("encode: plane length mismatch".into()));
                            break;
                        }
                        let packets = match encoder.encode(&frame) {
                            Ok(packets) => packets,
                            Err(e) => {
                                counters.encode_errors.fetch_add(1, Ordering::Relaxed);
                                *worker_error.lock().unwrap() = Some(e);
                                let _ = event_tx.send(StreamEvent::Error(e.to_string()));
                                break;
                            }
                        };
                        let total: usize = packets.iter().map(|p| p.len()).sum();
                        if packets.is_empty() || total > config.frame_budget_bytes {
                            counters.encode_errors.fetch_add(1, Ordering::Relaxed);
                            let e = if packets.is_empty() {
                                CodecError::CodecFailure
                            } else {
                                CodecError::LimitExceeded
                            };
                            *worker_error.lock().unwrap() = Some(e);
                            let _ = event_tx.send(StreamEvent::Error(e.to_string()));
                            break;
                        }
                        let refs: Vec<&[u8]> = packets.iter().map(|p| p.as_slice()).collect();
                        // Classified send: only the transient pre-connect
                        // refusal (`RtpWrite`, nothing sent) replays the same
                        // frame, bounded per frame. Permanent failures never
                        // replay: a partial send already left fragments (a
                        // replay would duplicate them) and wire errors are
                        // per-frame data faults — the stale frame is dropped
                        // with a sanitized count and the next one flows.
                        let mut attempts: u32 = 0;
                        let fatal = loop {
                            if stop.load(Ordering::Acquire) {
                                break true;
                            }
                            match handle.block_on(sender_track.write_frame(
                                timestamp,
                                timestamp_step,
                                &refs,
                            )) {
                                Ok(sent) => {
                                    timestamp = timestamp.wrapping_add(timestamp_step);
                                    counters.frames_sent.fetch_add(1, Ordering::Relaxed);
                                    counters
                                        .bytes_sent
                                        .fetch_add(total as u64, Ordering::Relaxed);
                                    counters
                                        .packets_sent
                                        .fetch_add(sent as u64, Ordering::Relaxed);
                                    break false;
                                }
                                Err(RtcSendError::RtpWrite) => {
                                    attempts += 1;
                                    if attempts >= MAX_RTP_ATTEMPTS {
                                        counters.encode_errors.fetch_add(1, Ordering::Relaxed);
                                        let _ = event_tx.send(StreamEvent::Error(
                                            "rtp path unavailable".into(),
                                        ));
                                        break true;
                                    }
                                    std::thread::sleep(Duration::from_millis(10));
                                }
                                Err(RtcSendError::PartialWrite { sent }) => {
                                    counters.encode_errors.fetch_add(1, Ordering::Relaxed);
                                    counters
                                        .packets_sent
                                        .fetch_add(sent as u64, Ordering::Relaxed);
                                    let _ = event_tx.send(StreamEvent::Error(
                                        "rtp partial send dropped".into(),
                                    ));
                                    break false;
                                }
                                Err(_) => {
                                    counters.encode_errors.fetch_add(1, Ordering::Relaxed);
                                    let _ = event_tx
                                        .send(StreamEvent::Error("rtp send refused".into()));
                                    break false;
                                }
                            }
                        };
                        if fatal {
                            break;
                        }
                    }
                    worker_alive.store(false, Ordering::Release);
                    // `encoder` drops here, inside its owning thread.
                }
            })
            .map_err(|_| StreamError::Transport("encode worker spawn".into()))?;
        Ok(Self {
            core: EndpointCore {
                pc,
                route,
                guarded: setup.adopt(),
                stopped,
                counters,
                event_tx,
            },
            audio_attached: false,
            gamepad_attempted: false,
            offered: AtomicBool::new(false),
            inbox: Some(inbox_tx),
            worker: Some(worker),
            worker_error,
            worker_alive,
            want,
            profile,
        })
    }

    /// Creates the SDP offer. Carries the native private-MIME proof by
    /// construction (proto-only engine); absence is an internal refusal.
    pub async fn offer(&self) -> Result<String, StreamError> {
        self.offered.store(true, Ordering::Release);
        let offer = self
            .pc()
            .create_offer(None)
            .await
            .map_err(webrtc_err("offer"))?;
        let sdp = offer.sdp.clone();
        self.pc()
            .set_local_description(offer)
            .await
            .map_err(webrtc_err("set local"))?;
        if let Some(profile) = self.profile {
            require_profile(&sdp, profile)?;
        } else {
            require_private_mime(&sdp, "offer")?;
        }
        Ok(sdp)
    }

    /// Applies the remote answer: candidate-free gate + private-MIME proof
    /// (H264/unsupported answers refused here, before any media can flow).
    pub async fn set_remote_answer(&self, sdp: &str) -> Result<(), StreamError> {
        if let Some(profile) = self.profile {
            check_candidate_description(&self.core.route, sdp)?;
            require_profile(sdp, profile)?;
        } else {
            check_remote_description(&self.core.route, sdp, "answer")?;
        }
        let answer = RTCSessionDescription::answer(sdp.to_owned())
            .map_err(|_| StreamError::Negotiation("malformed answer SDP"))?;
        self.pc()
            .set_remote_description(answer)
            .await
            .map_err(webrtc_err("set remote answer"))?;
        Ok(())
    }

    /// Trickled candidate in: grammar + peer pin + exact-port authorize only
    /// after the PC accepts it (parent gate, exact bytes).
    pub async fn add_remote_candidate(&self, candidate: &str) -> Result<(), StreamError> {
        add_private_remote_candidate(self.pc(), &self.core.route, candidate)
            .await
            .map_err(transport)
    }

    /// Enqueues one packed I420 frame (exact `want` bytes). Inbox cap 1:
    /// a full inbox is typed [`StreamError::Backpressure`], never silent
    /// loss. A failed worker surfaces its typed codec error instead.
    pub fn send_frame(&self, i420: &[u8]) -> Result<(), StreamError> {
        self.enqueue_frame(std::borrow::Cow::Borrowed(i420))
    }

    /// Capture owns the packed buffer; move it directly to the encoder.
    pub fn send_owned_frame(&self, i420: Vec<u8>) -> Result<(), StreamError> {
        self.enqueue_frame(std::borrow::Cow::Owned(i420))
    }

    fn enqueue_frame(&self, i420: std::borrow::Cow<'_, [u8]>) -> Result<(), StreamError> {
        if i420.len() != self.want {
            return Err(StreamError::Codec(CodecError::InvalidBuffer));
        }
        if let Some(e) = self.worker_error.lock().unwrap().as_ref() {
            return Err(StreamError::Codec(*e));
        }
        if !self.worker_alive.load(Ordering::Acquire) {
            return Err(StreamError::Closed);
        }
        let inbox = self.inbox.as_ref().ok_or(StreamError::Closed)?;
        match inbox.try_send(i420.into_owned()) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(_)) => Err(StreamError::Backpressure),
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(StreamError::Closed),
        }
    }

    pub fn is_connected(&self) -> bool {
        is_connected(self.pc())
    }

    pub fn stats(&self) -> StreamStats {
        self.core.snapshot()
    }

    fn pc(&self) -> &RTCPeerConnection {
        &self.core.pc
    }

    /// Bounded idempotent stop: worker released (inbox disconnect), timed PC
    /// close, guarded transport teardown, worker join. Never wedges.
    pub async fn stop(&mut self) {
        // Release a worker parked in recv() before any await.
        self.inbox.take();
        let worker = self.worker.take();
        let mut extra = Vec::new();
        if let Some(worker) = worker {
            extra.push(worker);
        }
        self.core.shutdown(extra).await;
    }
}

// ---------------------------------------------------------------------------
// Receiver: guarded RTP in, verified packed I420 out
// ---------------------------------------------------------------------------

type AudioOutput = Arc<dyn Fn(&[f32]) + Send + Sync>;

/// Guarded proto receiver. RTP reassembles in an async read task, native
/// packets cross to the decode worker on a cap-1 queue (overflow counted,
/// never unbounded), and verified fixed-dim planes land on a cap-2 outbox.
pub struct Receiver {
    audio_output: Arc<Mutex<Option<AudioOutput>>>,
    gamepad: Option<Arc<super::ViewerChannels>>,
    answering: AtomicBool,
    core: EndpointCore,
    frames: Option<tokio::sync::mpsc::Receiver<DecodedFrame>>,
    read_task: Option<tokio::task::JoinHandle<()>>,
    packet_tx: Option<std::sync::mpsc::SyncSender<Vec<Vec<u8>>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    config: CodecConfig,
    /// Set when the decode worker thread exits on any path. Internal
    /// observability for drop-without-stop completeness; not product API.
    worker_done: Arc<AtomicBool>,
    profile: Option<PyrowaveProfile>,
}

impl Receiver {
    pub fn set_audio_output(&mut self, output: AudioOutput) {
        if !self.answering.load(Ordering::Acquire) && !self.core.stopped.load(Ordering::Acquire) {
            *self.audio_output.lock().unwrap() = Some(output);
        }
    }

    pub fn attach_gamepad(&mut self) -> Result<(), StreamError> {
        super::ensure_gamepad_attachable(
            &self.core.route,
            self.core.stopped.load(Ordering::Acquire),
            self.answering.load(Ordering::Acquire),
            self.gamepad.is_some(),
            None,
        )
        .map_err(transport)?;
        self.gamepad = Some(Arc::new(super::ViewerChannels::attach(&self.core.pc)));
        Ok(())
    }

    pub fn gamepad_channels(&self) -> Option<Arc<super::ViewerChannels>> {
        self.gamepad.clone()
    }
    /// Starts the receiver on an adopted guarded route. Fails typed before
    /// any PC exists on bad config; the decoder factory runs inside the
    /// decode worker thread.
    pub async fn start(
        route: IceRoutePolicy,
        backend: Backend,
        config: CodecConfig,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<Self, StreamError> {
        Self::start_codec(
            route,
            backend,
            config,
            event_tx,
            super::VideoCodec::Pyrowave,
            None,
        )
        .await
    }

    /// Validate the remote v2 offer (including its exact profile) before any
    /// decoder factory is started, then return the locally matched answer.
    pub async fn start_profiled(
        route: IceRoutePolicy,
        backend: Backend,
        profile: PyrowaveProfile,
        offer_sdp: &str,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<(Self, String), StreamError> {
        let receiver = Self::prepare_profiled(route, backend, profile, offer_sdp, event_tx).await?;
        let answer = receiver.answer_profiled_validated(offer_sdp).await?;
        Ok((receiver, answer))
    }

    /// Validate before decoder creation, allowing optional channels before answer.
    pub async fn prepare_profiled(
        route: IceRoutePolicy,
        backend: Backend,
        profile: PyrowaveProfile,
        offer_sdp: &str,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<Self, StreamError> {
        check_candidate_description(&route, offer_sdp)?;
        require_profile(offer_sdp, profile)?;
        Self::start_codec(
            route,
            backend,
            profile.codec_config(),
            event_tx,
            super::VideoCodec::PyrowaveV2(profile),
            Some(profile),
        )
        .await
    }

    async fn start_codec(
        route: IceRoutePolicy,
        backend: Backend,
        config: CodecConfig,
        event_tx: mpsc::UnboundedSender<StreamEvent>,
        video_codec: super::VideoCodec,
        profile: Option<PyrowaveProfile>,
    ) -> Result<Self, StreamError> {
        let want = validated_packed_len(&config)?;
        let built = build_api_with_codec(&route, video_codec).map_err(transport)?;
        let (pc, guarded) = new_guarded_pc(&built.api, &route, built.guarded)
            .await
            .map_err(transport)?;
        let setup = GuardedSetup::new(guarded);
        wire_stream_ice_events(&pc, &event_tx);
        let stopped = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::default());
        let (packet_tx, packet_rx) = std::sync::mpsc::sync_channel::<Vec<Vec<u8>>>(1);
        let (frame_tx, frame_rx) = tokio::sync::mpsc::channel::<DecodedFrame>(2);
        let worker_done = Arc::new(AtomicBool::new(false));
        // Decode worker: owns the decoder cradle-to-grave on this thread.
        let worker = std::thread::Builder::new()
            .name("pyrowave-decode".into())
            .spawn({
                let stop = Arc::clone(&stopped);
                let counters = Arc::clone(&counters);
                let event_tx = event_tx.clone();
                let worker_done = Arc::clone(&worker_done);
                move || {
                    let _done = DoneGuard::arm(&worker_done);
                    let mut decoder = match (backend.decoder)(config) {
                        Ok(decoder) => decoder,
                        Err(e) => {
                            let _ = event_tx.send(StreamEvent::Error(e.to_string()));
                            return;
                        }
                    };
                    // Guarded idle: timeout keeps closure observable; the
                    // disconnect arm ends the thread on teardown.
                    loop {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let packets = match packet_rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(packets) => packets,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        };
                        let refs: Vec<&[u8]> = packets.iter().map(|p| p.as_slice()).collect();
                        match decoder.decode(&refs) {
                            Ok(plane) => {
                                // Sanitized reply: fixed dims only.
                                if plane.len() != want {
                                    counters.decode_errors.fetch_add(1, Ordering::Relaxed);
                                    let _ = event_tx.send(StreamEvent::Error(
                                        "decode: plane length mismatch".into(),
                                    ));
                                    continue;
                                }
                                counters.frames_received.fetch_add(1, Ordering::Relaxed);
                                counters
                                    .bytes_received
                                    .fetch_add(plane.len() as u64, Ordering::Relaxed);
                                let frame = DecodedFrame {
                                    width: config.width,
                                    height: config.height,
                                    data: plane,
                                };
                                if frame_tx.try_send(frame).is_err() {
                                    counters.dropped_inbox.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            Err(e) => {
                                counters.decode_errors.fetch_add(1, Ordering::Relaxed);
                                let _ = event_tx.send(StreamEvent::Error(e.to_string()));
                            }
                        }
                    }
                    // `decoder` drops here, inside its owning thread.
                }
            })
            .map_err(|_| StreamError::Transport("decode worker spawn".into()))?;
        // RTP read path: reassemble native frames, hand packets to the
        // decode worker. The on_track subscription is installed here so it
        // fires for the impending remote offer's track; packets flow only
        // after answer + trickle.
        let receiver = Arc::new(std::sync::Mutex::new(
            PyrowaveReceiver::new(PAYLOAD_TYPE_PYROWAVE)
                .map_err(|_| StreamError::Negotiation("proto payload type unavailable"))?,
        ));
        // Route Opus separately: audio can arrive before or after video.
        // Take the callback once, without holding a mutex across RTP reads.
        let audio_output = Arc::new(Mutex::new(None::<AudioOutput>));
        let output = Arc::clone(&audio_output);
        let (track_slot_tx, mut track_slot_rx) =
            mpsc::channel::<Arc<webrtc::track::track_remote::TrackRemote>>(2);
        pc.on_track(Box::new(move |track, _, _| {
            let tx = track_slot_tx.clone();
            let output = Arc::clone(&output);
            Box::pin(async move {
                match track.kind() {
                    super::RTPCodecType::Audio => {
                        let callback = output.lock().unwrap().take();
                        if let Some(callback) = callback {
                            super::audio_read_loop(track, callback).await;
                        }
                    }
                    super::RTPCodecType::Video => {
                        let _ = tx.try_send(track);
                    }
                    _ => {}
                }
            })
        }));
        let read_task = {
            let receiver = Arc::clone(&receiver);
            let counters = Arc::clone(&counters);
            let packet_tx = packet_tx.clone();
            tokio::spawn(async move {
                let Some(track) = track_slot_rx.recv().await else {
                    return;
                };
                loop {
                    let packet = match track.read_rtp().await {
                        Ok((packet, _)) => packet,
                        Err(_) => break,
                    };
                    let completed = {
                        let mut guard = receiver.lock().unwrap();
                        match guard.push_rtp(&packet, std::time::Instant::now()) {
                            Ok(frame) => frame,
                            Err(_) => {
                                counters.decode_errors.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        }
                    };
                    if let Some(frame) = completed {
                        if packet_tx.try_send(frame.packets.clone()).is_err() {
                            counters.dropped_inbox.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
        };
        Ok(Self {
            core: EndpointCore {
                pc,
                route,
                guarded: setup.adopt(),
                stopped,
                counters,
                event_tx,
            },
            audio_output,
            gamepad: None,
            answering: AtomicBool::new(false),
            frames: Some(frame_rx),
            read_task: Some(read_task),
            packet_tx: Some(packet_tx),
            worker: Some(worker),
            config,
            worker_done,
            profile,
        })
    }

    /// Answers a proto offer: candidate-free gate + offer-side private-MIME
    /// proof (H264/unsupported offers refused here — no media, no downgrade),
    /// then answers with our own proto proof.
    pub async fn answer(&self, offer_sdp: &str) -> Result<String, StreamError> {
        self.answering.store(true, Ordering::Release);
        if let Some(profile) = self.profile {
            check_candidate_description(&self.core.route, offer_sdp)?;
            require_profile(offer_sdp, profile)?;
            return self.answer_profiled_validated(offer_sdp).await;
        }
        check_remote_description(&self.core.route, offer_sdp, "offer")?;
        let offer = RTCSessionDescription::offer(offer_sdp.to_owned())
            .map_err(|_| StreamError::Negotiation("malformed offer SDP"))?;
        self.pc()
            .set_remote_description(offer)
            .await
            .map_err(webrtc_err("set remote offer"))?;
        let answer = self
            .pc()
            .create_answer(None)
            .await
            .map_err(webrtc_err("answer"))?;
        let sdp = answer.sdp.clone();
        self.pc()
            .set_local_description(answer)
            .await
            .map_err(webrtc_err("set local"))?;
        require_private_mime(&sdp, "answer")?;
        Ok(sdp)
    }

    async fn answer_profiled_validated(&self, offer_sdp: &str) -> Result<String, StreamError> {
        self.answering.store(true, Ordering::Release);
        let profile = self.profile.ok_or(StreamError::Negotiation(
            "profiled answer requires a profile-enabled receiver",
        ))?;
        require_profile(offer_sdp, profile)?;
        let offer = RTCSessionDescription::offer(offer_sdp.to_owned())
            .map_err(|_| StreamError::Negotiation("malformed profiled offer SDP"))?;
        self.pc()
            .set_remote_description(offer)
            .await
            .map_err(webrtc_err("set remote profiled offer"))?;
        let answer = self
            .pc()
            .create_answer(None)
            .await
            .map_err(webrtc_err("profiled answer"))?;
        let sdp = answer.sdp.clone();
        self.pc()
            .set_local_description(answer)
            .await
            .map_err(webrtc_err("set local profiled answer"))?;
        require_profile(&sdp, profile)?;
        Ok(sdp)
    }

    /// Trickled candidate in (parent gate, exact bytes).
    pub async fn add_remote_candidate(&self, candidate: &str) -> Result<(), StreamError> {
        add_private_remote_candidate(self.pc(), &self.core.route, candidate)
            .await
            .map_err(transport)
    }

    /// Next verified decoded frame at the fixed config dims, or `None` once
    /// the stream is stopped and drained.
    pub async fn recv_frame(&mut self) -> Option<DecodedFrame> {
        self.frames.as_mut()?.recv().await
    }

    /// Non-blocking drain of the cap-2 outbox.
    pub fn try_recv_frame(&mut self) -> Option<DecodedFrame> {
        self.frames.as_mut()?.try_recv().ok()
    }

    /// Move the single consumer to the presenter so it can await frames
    /// without blocking trickle ICE or teardown on the signaling mutex.
    pub fn take_frames(&mut self) -> Option<tokio::sync::mpsc::Receiver<DecodedFrame>> {
        self.frames.take()
    }

    pub fn is_connected(&self) -> bool {
        is_connected(self.pc())
    }

    pub fn stats(&self) -> StreamStats {
        self.core.snapshot()
    }

    pub fn config(&self) -> CodecConfig {
        self.config
    }

    fn pc(&self) -> &RTCPeerConnection {
        &self.core.pc
    }

    /// Bounded idempotent stop: read task aborted, decode worker released
    /// (queue disconnect + guarded idle), timed PC close, guarded teardown,
    /// worker join. Never wedges.
    pub async fn stop(&mut self) {
        if let Some(task) = self.read_task.take() {
            task.abort();
        }
        // Release a worker parked in recv(): disconnect first, no await in
        // between, so a cancelled stop cannot strand it.
        self.packet_tx.take();
        let worker = self.worker.take();
        let mut extra = Vec::new();
        if let Some(worker) = worker {
            extra.push(worker);
        }
        self.core.shutdown(extra).await;
        // Joined above: the decode worker must have marked its exit.
        debug_assert!(self.worker_done.load(Ordering::Acquire));
    }
}

impl Drop for Receiver {
    /// RAII without `stop()`: abort the read task (synchronous call),
    /// release the decode worker (queue disconnect lets its parked `recv`
    /// exit and the stop flag is set), synchronously revoke the guard so
    /// traffic fails closed even with no runtime, then detach the bounded
    /// PC + mux teardown so dropping never blocks the executor. Idempotent
    /// with `stop()`.
    fn drop(&mut self) {
        if let Some(task) = self.read_task.take() {
            task.abort();
        }
        self.packet_tx.take();
        let extra = self.worker.take().into_iter().collect();
        self.core.detach(extra);
    }
}

impl Drop for Sender {
    /// RAII without `stop()`: same posture as the receiver — release the
    /// encode worker (inbox disconnect lets its parked `recv` exit),
    /// synchronously revoke the guard, detach the bounded teardown.
    /// Idempotent with `stop()`.
    fn drop(&mut self) {
        self.inbox.take();
        let extra = self.worker.take().into_iter().collect();
        self.core.detach(extra);
    }
}

#[cfg(test)]
mod tests {
    use super::super::GuardedUdp;
    use super::*;
    use std::thread::{current, ThreadId};

    const W: u32 = 160;
    const H: u32 = 120;
    const BUDGET: usize = 64 * 1024;
    const STEP: u32 = 3000;

    fn test_config() -> CodecConfig {
        CodecConfig {
            width: W,
            height: H,
            frame_budget_bytes: BUDGET,
        }
    }

    fn packed_size() -> usize {
        W as usize * H as usize * 3 / 2
    }

    fn synthetic_packed(n: u64) -> Vec<u8> {
        super::super::synthetic_frame(W as usize, H as usize, n).data
    }

    // -- Fake backend (starts on the actual owning threads) -----------------

    static THREAD_MARKS: Mutex<Vec<(&'static str, ThreadId)>> = Mutex::new(Vec::new());
    // Dedicated to guarded_synthetic_frames_round_trip_byte_exact: unlike
    // THREAD_MARKS, no other fixture or parallel test writes this ledger.
    static ROUND_TRIP_THREAD_MARKS: Mutex<Vec<(&'static str, ThreadId)>> = Mutex::new(Vec::new());

    fn mark(role: &'static str) {
        THREAD_MARKS.lock().unwrap().push((role, current().id()));
    }

    fn mark_round_trip(role: &'static str) {
        ROUND_TRIP_THREAD_MARKS
            .lock()
            .unwrap()
            .push((role, current().id()));
    }

    struct FakeEncoder {
        want: usize,
        mark: fn(&'static str),
    }

    impl Encoder for FakeEncoder {
        fn encode(&mut self, i420: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
            (self.mark)("encode");
            if i420.len() != self.want {
                return Err(CodecError::InvalidBuffer);
            }
            // Chunked passthrough: total wire bytes == raw plane size, so a
            // >MTU frame always fragments into several native packets.
            Ok(i420.chunks(1000).map(|c| c.to_vec()).collect())
        }
    }

    impl Drop for FakeEncoder {
        fn drop(&mut self) {
            (self.mark)("encoder_drop");
        }
    }

    struct FakeDecoder {
        want: usize,
        mark: fn(&'static str),
    }

    impl Decoder for FakeDecoder {
        fn decode(&mut self, packets: &[&[u8]]) -> Result<Vec<u8>, CodecError> {
            (self.mark)("decode");
            let mut plane = Vec::new();
            for p in packets {
                plane.extend_from_slice(p);
            }
            if plane.len() != self.want {
                return Err(CodecError::InvalidBuffer);
            }
            Ok(plane)
        }
    }

    impl Drop for FakeDecoder {
        fn drop(&mut self) {
            (self.mark)("decoder_drop");
        }
    }

    fn fake_encoder_factory(config: CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
        mark("encoder_factory");
        let want = validated_packed_len(&config)?;
        Ok(Box::new(FakeEncoder { want, mark }))
    }

    fn fake_decoder_factory(config: CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
        mark("decoder_factory");
        let want = validated_packed_len(&config)?;
        Ok(Box::new(FakeDecoder { want, mark }))
    }

    fn fake_backend() -> Backend {
        Backend {
            encoder: fake_encoder_factory,
            decoder: fake_decoder_factory,
        }
    }

    fn round_trip_encoder_factory(config: CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
        mark_round_trip("encoder_factory");
        let want = validated_packed_len(&config)?;
        Ok(Box::new(FakeEncoder {
            want,
            mark: mark_round_trip,
        }))
    }

    fn round_trip_decoder_factory(config: CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
        mark_round_trip("decoder_factory");
        let want = validated_packed_len(&config)?;
        Ok(Box::new(FakeDecoder {
            want,
            mark: mark_round_trip,
        }))
    }

    fn round_trip_backend() -> Backend {
        Backend {
            encoder: round_trip_encoder_factory,
            decoder: round_trip_decoder_factory,
        }
    }

    static PROFILE_OK_ENCODERS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static PROFILE_OK_DECODERS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static PROFILE_REJECT_DECODERS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    fn profile_ok_encoder(config: CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
        assert_eq!(
            config,
            PyrowaveProfile::new(960, 540, 15).unwrap().codec_config()
        );
        PROFILE_OK_ENCODERS.fetch_add(1, Ordering::SeqCst);
        fake_encoder_factory(config)
    }

    fn profile_ok_decoder(config: CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
        assert_eq!(
            config,
            PyrowaveProfile::new(960, 540, 15).unwrap().codec_config()
        );
        PROFILE_OK_DECODERS.fetch_add(1, Ordering::SeqCst);
        fake_decoder_factory(config)
    }

    fn profile_ok_backend() -> Backend {
        Backend {
            encoder: profile_ok_encoder,
            decoder: profile_ok_decoder,
        }
    }

    fn profile_reject_encoder(config: CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
        assert_eq!(
            config,
            PyrowaveProfile::new(960, 540, 15).unwrap().codec_config()
        );
        fake_encoder_factory(config)
    }

    fn profile_reject_decoder(config: CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
        PROFILE_REJECT_DECODERS.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            config,
            PyrowaveProfile::new(960, 540, 15).unwrap().codec_config()
        );
        fake_decoder_factory(config)
    }

    fn profile_reject_backend() -> Backend {
        Backend {
            encoder: profile_reject_encoder,
            decoder: profile_reject_decoder,
        }
    }

    fn refusing_backend() -> Backend {
        Backend {
            encoder: |_| Err(CodecError::CodecFailure),
            decoder: |_| Err(CodecError::CodecFailure),
        }
    }

    fn adopted_guards() -> (Arc<GuardedUdp>, Arc<GuardedUdp>) {
        use std::net::{Ipv4Addr, SocketAddrV4};
        let host_sock = std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("host bind");
        let view_sock = std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .expect("view bind");
        let host_guard = Arc::new(GuardedUdp::from_std(host_sock).expect("host guard"));
        let view_guard = Arc::new(GuardedUdp::from_std(view_sock).expect("view guard"));
        let host_addr = host_guard.local_ipv4().expect("host addr");
        let view_addr = view_guard.local_ipv4().expect("view addr");
        host_guard
            .bind_peer_ip(*view_addr.ip())
            .expect("bind viewer ip");
        view_guard
            .bind_peer_ip(*host_addr.ip())
            .expect("bind host ip");
        (host_guard, view_guard)
    }

    fn assert_guarded_host_candidate(candidate: &str) {
        assert!(candidate.contains("typ host"), "host-only path");
        assert!(candidate.contains("127.0.0.1"), "loopback fixture");
        assert!(
            !candidate.contains("srflx")
                && !candidate.contains("relay")
                && !candidate.contains("prflx"),
            "no STUN-derived candidates"
        );
        super::super::validate_private_candidate(candidate, Some(std::net::Ipv4Addr::LOCALHOST))
            .expect("private grammar");
    }

    // -- Config / validation -------------------------------------------------

    #[test]
    fn config_validation_is_typed() {
        assert_eq!(test_config().validate().unwrap(), test_config());
        assert_eq!(validated_packed_len(&test_config()).unwrap(), packed_size());
        assert_eq!(
            validated_packed_len(&CodecConfig {
                width: 161,
                height: 120,
                frame_budget_bytes: BUDGET
            })
            .unwrap_err(),
            CodecError::InvalidDimensions
        );
        assert_eq!(
            validated_packed_len(&CodecConfig {
                width: 0,
                height: 120,
                frame_budget_bytes: BUDGET
            })
            .unwrap_err(),
            CodecError::InvalidDimensions
        );
        // Platform floor is 32 (not 2): tiny dims stay invalid.
        assert_eq!(
            validated_packed_len(&CodecConfig {
                width: 16,
                height: 16,
                frame_budget_bytes: BUDGET
            })
            .unwrap_err(),
            CodecError::InvalidDimensions
        );
        assert_eq!(
            validated_packed_len(&CodecConfig {
                width: W,
                height: H,
                frame_budget_bytes: 0
            })
            .unwrap_err(),
            CodecError::InvalidBudget
        );
        assert_eq!(
            validated_packed_len(&CodecConfig {
                width: W,
                height: H,
                frame_budget_bytes: 8 * 1024 * 1024 + 1
            })
            .unwrap_err(),
            CodecError::InvalidBudget
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_rejects_bad_config_before_any_pc() {
        let (host_guard, _) = adopted_guards();
        let route = IceRoutePolicy::guarded_udp4(host_guard).expect("route");
        let (tx, _rx) = mpsc::unbounded_channel();
        let bad = CodecConfig {
            width: 161,
            height: 120,
            frame_budget_bytes: BUDGET,
        };
        let err = match Sender::start(route.clone(), fake_backend(), bad, STEP, tx).await {
            Ok(_) => panic!("odd dims must fail before any PC"),
            Err(e) => e,
        };
        assert_eq!(err, StreamError::Codec(CodecError::InvalidDimensions));
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = match Sender::start(route, fake_backend(), test_config(), 0, tx).await {
            Ok(_) => panic!("zero timestamp step must fail"),
            Err(e) => e,
        };
        assert_eq!(
            err,
            StreamError::Transport("timestamp step out of range 1..2^31".into())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_frame_rejects_wrong_length_and_failed_backend() {
        let (host_guard, _) = adopted_guards();
        let route = IceRoutePolicy::guarded_udp4(host_guard).expect("route");
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut sender = Sender::start(route, refusing_backend(), test_config(), STEP, tx)
            .await
            .expect("start holds the failing factory for its worker");
        // Wrong length is refused synchronously, before touching the worker.
        let err = sender.send_frame(&[0u8; 10]).expect_err("length mismatch");
        assert_eq!(err, StreamError::Codec(CodecError::InvalidBuffer));
        // The worker thread ran the refusing factory: subsequent sends carry
        // its typed error (or Closed once the worker exits) — never silent.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let frame = synthetic_packed(0);
            match sender.send_frame(&frame) {
                Ok(()) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "refusing backend must surface, not swallow frames"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(StreamError::Codec(_)) | Err(StreamError::Closed) => break,
                Err(e) => panic!("typed codec/closed failure only, got {e}"),
            }
        }
        sender.stop().await;
    }

    // -- Handshake refusal ----------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_sdp_fails_closed_and_stays_stoppable() {
        let (host_guard, view_guard) = adopted_guards();
        let host_route = IceRoutePolicy::guarded_udp4(host_guard).expect("host route");
        let view_route = IceRoutePolicy::guarded_udp4(view_guard).expect("view route");
        let (stx, _srx) = mpsc::unbounded_channel();
        let (rtx, _rrx) = mpsc::unbounded_channel();
        let mut sender = Sender::start(host_route, fake_backend(), test_config(), STEP, stx)
            .await
            .expect("sender");
        let mut receiver = Receiver::start(view_route, fake_backend(), test_config(), rtx)
            .await
            .expect("receiver");
        let err = receiver
            .answer("not-an-sdp")
            .await
            .expect_err("malformed offer refused");
        assert!(matches!(err, StreamError::Negotiation(_)));
        let err = sender
            .set_remote_answer("v=0\r\noops\r\n")
            .await
            .expect_err("malformed answer refused");
        assert!(matches!(err, StreamError::Negotiation(_)));
        // Fail closed: nothing flowed, both ends still stop cleanly.
        assert_eq!(sender.stats().frames_sent, 0);
        assert_eq!(receiver.stats().frames_received, 0);
        sender.stop().await;
        receiver.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn h264_offer_is_refused_with_no_downgrade() {
        // An H264-only (default factory) offer against the proto receiver is
        // refused deterministically — the stream never downgrades to H264.
        let (host_guard, view_guard) = adopted_guards();
        let host_route = IceRoutePolicy::guarded_udp4(host_guard.clone()).expect("host route");
        let view_route = IceRoutePolicy::guarded_udp4(view_guard.clone()).expect("view route");
        // H264 offer from the untouched default factory on its own PC.
        let built = super::super::build_api(&host_route).expect("default api");
        let (h264_pc, h264_guarded) =
            super::super::new_guarded_pc(&built.api, &host_route, built.guarded)
                .await
                .expect("h264 pc");
        let h264_setup = super::super::GuardedSetup::new(h264_guarded);
        let h264_track = Arc::new(super::super::TrackLocalStaticSample::new(
            super::super::video_codec(),
            "video".to_owned(),
            "golive".to_owned(),
        ));
        h264_pc.add_track(h264_track).await.expect("h264 track");
        let offer = h264_pc.create_offer(None).await.expect("h264 offer");
        let h264_sdp = offer.sdp.clone();
        h264_pc
            .set_local_description(offer)
            .await
            .expect("h264 local");
        assert!(h264_sdp.contains("42e01f"), "fixture really is H264");
        let (rtx, _rrx) = mpsc::unbounded_channel();
        let mut receiver = Receiver::start(view_route, fake_backend(), test_config(), rtx)
            .await
            .expect("receiver");
        let err = receiver
            .answer(&h264_sdp)
            .await
            .expect_err("H264 offer must be refused");
        assert!(
            matches!(err, StreamError::Negotiation(_)),
            "typed refusal, got {err}"
        );
        assert_eq!(receiver.stats().frames_received, 0);
        receiver.stop().await;
        let h264_net = h264_setup.adopt();
        h264_pc.close().await.expect("h264 close");
        if let Some(net) = h264_net {
            net.shutdown().await;
        }
        assert!(host_guard.is_closed());
        assert!(view_guard.is_closed());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn profiled_guarded_offer_answer_matches_exact_960x540_at_15() {
        let profile = PyrowaveProfile::new(960, 540, 15).unwrap();
        PROFILE_OK_ENCODERS.store(0, Ordering::SeqCst);
        PROFILE_OK_DECODERS.store(0, Ordering::SeqCst);
        let (host_guard, view_guard) = adopted_guards();
        let host_route = IceRoutePolicy::guarded_udp4(host_guard.clone()).unwrap();
        let view_route = IceRoutePolicy::guarded_udp4(view_guard.clone()).unwrap();
        let (host_tx, _host_rx) = mpsc::unbounded_channel();
        let (view_tx, _view_rx) = mpsc::unbounded_channel();
        let mut sender = Sender::start_profiled(host_route, profile_ok_backend(), profile, host_tx)
            .await
            .unwrap();
        let (_tx, rx) = std::sync::mpsc::sync_channel(1);
        sender.attach_audio(rx).await.unwrap();
        let offer = sender.offer().await.unwrap();
        assert!(offer.contains("m=audio"));
        assert!(offer.contains("x-godrinking-pyrowave-v2/90000"));
        assert!(offer.contains(&profile.fmtp()));
        let (mut receiver, answer) =
            Receiver::start_profiled(view_route, profile_ok_backend(), profile, &offer, view_tx)
                .await
                .unwrap();
        assert!(answer.contains("x-godrinking-pyrowave-v2/90000"));
        assert!(answer.contains("opus/48000/2"));
        assert!(answer.contains(&profile.fmtp()));
        let mismatched_answer =
            answer.replace(&profile.fmtp(), "version=2;width=640;height=360;fps=30");
        assert!(sender.set_remote_answer(&mismatched_answer).await.is_err());
        sender.set_remote_answer(&answer).await.unwrap();
        assert_eq!(sender.profile, Some(profile));
        assert_eq!(receiver.profile, Some(profile));
        assert!(sender.worker_alive.load(Ordering::Acquire));
        assert!(receiver.config == profile.codec_config());
        sender.stop().await;
        receiver.stop().await;
        assert!(host_guard.is_closed());
        assert!(view_guard.is_closed());
        // Stop joins both owning workers, so these counts are observed only
        // after decoder factory scheduling has completed.
        assert_eq!(PROFILE_OK_ENCODERS.load(Ordering::SeqCst), 1);
        assert_eq!(PROFILE_OK_DECODERS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profiled_offer_rejections_precede_decoder_factory() {
        let profile = PyrowaveProfile::new(960, 540, 15).unwrap();
        PROFILE_REJECT_DECODERS.store(0, Ordering::SeqCst);
        let (host_guard, view_guard) = adopted_guards();
        let host_route = IceRoutePolicy::guarded_udp4(host_guard.clone()).unwrap();
        let view_route = IceRoutePolicy::guarded_udp4(view_guard.clone()).unwrap();
        let (host_tx, _host_rx) = mpsc::unbounded_channel();
        let mut sender =
            Sender::start_profiled(host_route, profile_reject_backend(), profile, host_tx)
                .await
                .unwrap();
        let offer = sender.offer().await.unwrap();
        let malformed = "not-an-sdp".to_owned();
        let missing = offer.replace(&profile.fmtp(), "version=2;width=960;height=540");
        let duplicate = offer.replace(
            &profile.fmtp(),
            "version=2;width=960;height=540;fps=15;fps=15",
        );
        let mismatch = offer.replace(&profile.fmtp(), "version=2;width=640;height=360;fps=30");
        let legacy = offer.replace("x-godrinking-pyrowave-v2", "x-godrinking-pyrowave");
        let wrong_section = offer.replacen("m=video", "m=audio", 1);
        for bad in [
            &malformed,
            &missing,
            &duplicate,
            &mismatch,
            &legacy,
            &wrong_section,
        ] {
            let (tx, _rx) = mpsc::unbounded_channel();
            assert!(Receiver::start_profiled(
                view_route.clone(),
                profile_reject_backend(),
                profile,
                bad,
                tx,
            )
            .await
            .is_err());
        }
        sender.stop().await;
        // Invalid offers must fail before allocation, and sender.stop joins
        // the only worker present in this fixture.
        assert_eq!(PROFILE_REJECT_DECODERS.load(Ordering::SeqCst), 0);
        assert!(host_guard.is_closed());
        assert!(!view_guard.is_closed());
        view_guard.revoke();
    }

    // -- Positive: guarded synthetic frames, byte-exact ------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn guarded_synthetic_frames_round_trip_byte_exact() {
        ROUND_TRIP_THREAD_MARKS.lock().unwrap().clear();
        let (host_guard, view_guard) = adopted_guards();
        let host_route = IceRoutePolicy::guarded_udp4(host_guard.clone()).expect("host route");
        let view_route = IceRoutePolicy::guarded_udp4(view_guard.clone()).expect("view route");
        assert!(super::super::rtc_config(&host_route).ice_servers.is_empty());
        assert!(super::super::rtc_config(&view_route).ice_servers.is_empty());
        let (mut sender_events, mut sender_rx) = mpsc::unbounded_channel();
        let (receiver_events, mut receiver_rx) = mpsc::unbounded_channel();
        let _ = &mut sender_events;
        let mut sender = Sender::start(
            host_route,
            round_trip_backend(),
            test_config(),
            STEP,
            sender_events,
        )
        .await
        .expect("sender");
        let mut receiver = Receiver::start(
            view_route,
            round_trip_backend(),
            test_config(),
            receiver_events,
        )
        .await
        .expect("receiver");
        let (audio_tx, audio_rx) = std::sync::mpsc::sync_channel(4);
        sender.attach_audio(audio_rx).await.unwrap();
        let audible = Arc::new(AtomicU64::new(0));
        let received = audible.clone();
        receiver.set_audio_output(Arc::new(move |pcm| {
            if pcm.iter().any(|v| v.abs() > 0.01) {
                received.fetch_add(1, Ordering::Relaxed);
            }
        }));
        // Offer carries the native private-MIME proof both ways.
        let offer = sender.offer().await.expect("offer");
        assert!(offer.contains(PROTO_SDP_TOKEN));
        assert!(!offer.contains("42e01f"));
        let answer = receiver.answer(&offer).await.expect("answer");
        assert!(answer.contains(PROTO_SDP_TOKEN));
        sender
            .set_remote_answer(&answer)
            .await
            .expect("answer applied");
        // Validated trickle until ICE connects and both local gatherers have
        // sent their completion fence. The event channel must place each
        // fence after its side's candidates.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut pending_to_receiver: Vec<String> = Vec::new();
        let mut pending_to_sender: Vec<String> = Vec::new();
        let (mut sender_gathering_complete, mut receiver_gathering_complete) = (false, false);
        let (mut sender_candidate_count, mut receiver_candidate_count) = (0usize, 0usize);
        while !(sender.is_connected()
            && receiver.is_connected()
            && sender_gathering_complete
            && receiver_gathering_complete)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "ICE never connected over guarded loopback"
            );
            while let Ok(event) = sender_rx.try_recv() {
                match event {
                    StreamEvent::LocalCandidate(candidate) => {
                        assert!(
                            !sender_gathering_complete,
                            "candidate after sender completion"
                        );
                        assert_guarded_host_candidate(&candidate);
                        sender_candidate_count += 1;
                        pending_to_receiver.push(candidate);
                    }
                    StreamEvent::IceGatheringComplete => {
                        assert!(
                            !sender_gathering_complete,
                            "sender completion emitted twice"
                        );
                        sender_gathering_complete = true;
                    }
                    _ => {}
                }
            }
            while let Ok(event) = receiver_rx.try_recv() {
                match event {
                    StreamEvent::LocalCandidate(candidate) => {
                        assert!(
                            !receiver_gathering_complete,
                            "candidate after receiver completion"
                        );
                        assert_guarded_host_candidate(&candidate);
                        receiver_candidate_count += 1;
                        pending_to_sender.push(candidate);
                    }
                    StreamEvent::IceGatheringComplete => {
                        assert!(
                            !receiver_gathering_complete,
                            "receiver completion emitted twice"
                        );
                        receiver_gathering_complete = true;
                    }
                    _ => {}
                }
            }
            // Retry queue: a candidate arriving before the remote description
            // exists is refused by ICE itself (authorizing nothing) and
            // retried on the next tick — exact bytes, validated every attempt.
            let mut still_pending = Vec::new();
            for candidate in pending_to_receiver.drain(..) {
                if receiver.add_remote_candidate(&candidate).await.is_err() {
                    still_pending.push(candidate);
                }
            }
            pending_to_receiver = still_pending;
            let mut still_pending = Vec::new();
            for candidate in pending_to_sender.drain(..) {
                if sender.add_remote_candidate(&candidate).await.is_err() {
                    still_pending.push(candidate);
                }
            }
            pending_to_sender = still_pending;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            sender_candidate_count > 0,
            "sender gathered candidates before completion"
        );
        assert!(
            receiver_candidate_count > 0,
            "receiver gathered candidates before completion"
        );
        assert_eq!(host_guard.authorized_port_count(), 1);
        assert_eq!(view_guard.authorized_port_count(), 1);
        // Three synthetic frames in, three verified planes out, byte-exact.
        const FRAMES: u64 = 3;
        for n in 0..FRAMES {
            let frame = synthetic_packed(n);
            assert_eq!(frame.len(), packed_size());
            let mut sent = false;
            let send_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !sent {
                assert!(
                    tokio::time::Instant::now() < send_deadline,
                    "inbox never drained"
                );
                match sender.send_frame(&frame) {
                    Ok(()) => sent = true,
                    // Cap-1 inbox under a serial worker: retry on pressure.
                    Err(StreamError::Backpressure) => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(e) => panic!("send failed: {e}"),
                }
            }
        }
        for n in 0..FRAMES {
            let decoded = tokio::time::timeout(Duration::from_secs(10), receiver.recv_frame())
                .await
                .expect("frame arrives")
                .expect("stream open");
            assert_eq!(decoded.width, W);
            assert_eq!(decoded.height, H);
            assert_eq!(decoded.data, synthetic_packed(n), "byte-exact round trip");
        }
        // The video slot has already been consumed. Opus must still be routed.
        let mut encoder =
            opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
        let tone: Vec<f32> = (0..960)
            .flat_map(|i| {
                let v = (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin() * 0.25;
                [v, v]
            })
            .collect();
        let mut bytes = [0; 4000];
        for _ in 0..150 {
            let len = encoder.encode_float(&tone, &mut bytes).unwrap();
            let _ = audio_tx.try_send(golive_platform::EncodedAudioPacket {
                data: bytes[..len].to_vec(),
                duration: Duration::from_millis(20),
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            if audible.load(Ordering::Relaxed) >= 3 {
                break;
            }
        }
        assert!(
            audible.load(Ordering::Relaxed) >= 3,
            "missing decoded Opus after video"
        );
        // Wire evidence: one RTP timestamp step per frame, multi-packet
        // frames (raw 28800 B >> MTU over 1000 B chunks), no drops.
        let stats = sender.stats();
        assert_eq!(stats.frames_sent, FRAMES);
        assert!(stats.packets_sent > FRAMES, "over-MTU frames fragment");
        assert_eq!(stats.bytes_sent, FRAMES * packed_size() as u64);
        let rstats = receiver.stats();
        assert_eq!(rstats.frames_received, FRAMES);
        assert_eq!(rstats.bytes_received, FRAMES * packed_size() as u64);
        assert_eq!(rstats.dropped_inbox, 0);
        sender.stop().await;
        receiver.stop().await;
        assert!(host_guard.is_closed());
        assert!(view_guard.is_closed());
        // This fixture has its own ledger, so parallel tests cannot inject
        // factory/use/drop marks. Backend creation, use, and destruction all
        // remain asserted on the owning workers.
        let marks = ROUND_TRIP_THREAD_MARKS.lock().unwrap().clone();
        let test_tid = current().id();
        let use_tid = |role: &str| {
            marks
                .iter()
                .find(|(r, _)| *r == role)
                .map(|(_, id)| *id)
                .expect("backend role ran")
        };
        let encode_tid = use_tid("encode");
        let decode_tid = use_tid("decode");
        assert_ne!(encode_tid, test_tid);
        assert_ne!(decode_tid, test_tid);
        assert_ne!(encode_tid, decode_tid);
        for (role, tid) in [
            ("encoder_factory", encode_tid),
            ("encode", encode_tid),
            ("encoder_drop", encode_tid),
            ("decoder_factory", decode_tid),
            ("decode", decode_tid),
            ("decoder_drop", decode_tid),
        ] {
            assert!(
                marks.iter().any(|(r, t)| *r == role && *t == tid),
                "backend create/use/drop share the owning worker thread: {role}"
            );
        }
    }

    // -- Strict SDP gate matrix -------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sdp_gate_accepts_exact_proto_and_refuses_the_rest() {
        let (host_guard, _) = adopted_guards();
        let route = IceRoutePolicy::guarded_udp4(host_guard).expect("route");
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut sender = Sender::start(route.clone(), fake_backend(), test_config(), STEP, tx)
            .await
            .expect("sender");
        let offer = sender.offer().await.expect("offer");
        let accepted = |sdp: &str| check_remote_description(&route, sdp, "offer").is_ok();
        let accepted_answer = |sdp: &str| check_remote_description(&route, sdp, "answer").is_ok();
        // Exact proto shape passes on both sides.
        assert!(accepted(&offer));
        assert!(accepted_answer(&offer));
        // Wrong codec token, wrong payload type, wrong clock: refused.
        assert!(!accepted(
            &offer.replace("x-godrinking-pyrowave/90000", "H264/90000")
        ));
        assert!(!accepted(&offer.replace("a=rtpmap:124 ", "a=rtpmap:125 ")));
        assert!(!accepted(&offer.replace(
            "x-godrinking-pyrowave/90000",
            "x-godrinking-pyrowave/48000"
        )));
        // Mixed: proto plus an H264 line in the same video section.
        let mixed = offer.replacen(
            "a=rtpmap:124 x-godrinking-pyrowave/90000",
            "a=rtpmap:124 x-godrinking-pyrowave/90000\r\na=rtpmap:96 H264/90000",
            1,
        );
        assert!(!accepted(&mixed));
        assert!(!accepted_answer(&mixed));
        // Two video sections: second block appended.
        let idx = offer.find("m=video").expect("video section");
        let doubled = format!("{}{}", offer, &offer[idx..]);
        assert!(!accepted(&doubled));
        // No video section at all: truncated before the m-line.
        assert!(!accepted(&offer[..idx]));
        // Audio section ahead of the exact video section: ignored, accepted.
        let with_audio = offer.replacen(
            "m=video",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\nm=video",
            1,
        );
        assert!(accepted(&with_audio));
        assert!(accepted_answer(&with_audio));
        sender.stop().await;
    }

    // -- Audio-first cannot steal the receiver ----------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn audio_first_announcement_cannot_steal_receiver() {
        // Host announces audio BEFORE video over the same guarded
        // connection; the receiver must skip the audio track and still
        // deliver verified video frames.
        let (host_guard, view_guard) = adopted_guards();
        let host_route = IceRoutePolicy::guarded_udp4(host_guard.clone()).expect("host route");
        let view_route = IceRoutePolicy::guarded_udp4(view_guard.clone()).expect("view route");
        let built =
            super::super::build_api_with_codec(&host_route, super::super::VideoCodec::Pyrowave)
                .expect("host api");
        let (host_pc, host_guarded) =
            super::super::new_guarded_pc(&built.api, &host_route, built.guarded)
                .await
                .expect("host pc");
        let host_setup = super::super::GuardedSetup::new(host_guarded);
        // Trickle tap FIRST (before offer/gathering): loopback gathering can
        // finish before the SDP exchange completes, and pre-registration
        // candidates would be lost forever.
        let (htx, mut hrx) = mpsc::unbounded_channel::<String>();
        host_pc.on_ice_candidate(Box::new(move |candidate| {
            let tx = htx.clone();
            let outgoing = candidate.and_then(|c| c.to_json().ok().map(|init| init.candidate));
            Box::pin(async move {
                if let Some(candidate) = outgoing {
                    let _ = tx.send(candidate);
                }
            })
        }));
        let audio_track = Arc::new(super::super::TrackLocalStaticSample::new(
            super::super::opus_codec(),
            "audio".into(),
            "golive".into(),
        ));
        host_pc.add_track(audio_track).await.expect("audio track");
        let video_track = Arc::new(TrackLocalStaticRTP::new(
            crate::pyrowave_rtc::codec_capability(),
            "pyrowave-native".into(),
            "pyrowave-stream".into(),
        ));
        host_pc
            .add_track(video_track.clone())
            .await
            .expect("video track");
        let (rtx, mut rrx) = mpsc::unbounded_channel();
        let mut receiver = Receiver::start(view_route, fake_backend(), test_config(), rtx)
            .await
            .expect("receiver");
        let offer = host_pc.create_offer(None).await.expect("offer");
        let offer_sdp = offer.sdp.clone();
        host_pc
            .set_local_description(offer)
            .await
            .expect("host local");
        assert!(offer_sdp.contains("m=audio"), "audio announced");
        assert!(offer_sdp.contains(PROTO_SDP_TOKEN), "proto video announced");
        assert!(
            offer_sdp.find("m=audio").unwrap() < offer_sdp.find("m=video").unwrap(),
            "audio-first announcement order"
        );
        let answer = receiver.answer(&offer_sdp).await.expect("answer");
        super::super::check_private_description(&host_route, &answer).expect("candidate-free");
        host_pc
            .set_remote_description(RTCSessionDescription::answer(answer).expect("answer"))
            .await
            .expect("host remote");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut to_receiver: Vec<String> = Vec::new();
        let mut to_host: Vec<String> = Vec::new();
        while !(receiver.is_connected()
            && matches!(
                host_pc.ice_connection_state(),
                RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
            ))
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "ICE never connected over guarded loopback"
            );
            while let Ok(candidate) = hrx.try_recv() {
                assert_guarded_host_candidate(&candidate);
                to_receiver.push(candidate);
            }
            while let Ok(event) = rrx.try_recv() {
                if let StreamEvent::LocalCandidate(candidate) = event {
                    assert_guarded_host_candidate(&candidate);
                    to_host.push(candidate);
                }
            }
            let mut still = Vec::new();
            for candidate in to_receiver.drain(..) {
                if receiver.add_remote_candidate(&candidate).await.is_err() {
                    still.push(candidate);
                }
            }
            to_receiver = still;
            let mut still = Vec::new();
            for candidate in to_host.drain(..) {
                if super::super::add_private_remote_candidate(&host_pc, &host_route, &candidate)
                    .await
                    .is_err()
                {
                    still.push(candidate);
                }
            }
            to_host = still;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(host_guard.authorized_port_count(), 1);
        assert_eq!(view_guard.authorized_port_count(), 1);
        // One real video frame through the audio-first session.
        let sender_track = crate::pyrowave_rtc::PyrowaveTrack::new(video_track);
        let frame = synthetic_packed(0);
        let refs: Vec<&[u8]> = frame.chunks(1000).collect();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match sender_track.write_frame(0, STEP, &refs).await {
                    Ok(_) => break,
                    Err(crate::pyrowave_rtc::Error::RtpWrite) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("send failed: {error:?}"),
                }
            }
        })
        .await
        .expect("frame sent");
        let decoded = tokio::time::timeout(Duration::from_secs(10), receiver.recv_frame())
            .await
            .expect("frame arrives")
            .expect("stream open");
        assert_eq!(decoded.width, W);
        assert_eq!(decoded.height, H);
        assert_eq!(decoded.data, frame, "video flowed despite audio-first");
        assert_eq!(receiver.stats().frames_received, 1);
        let host_net = host_setup.adopt();
        receiver.stop().await;
        host_pc.close().await.expect("host close");
        if let Some(net) = host_net {
            net.shutdown().await;
        }
        assert!(host_guard.is_closed());
        assert!(view_guard.is_closed());
    }

    // -- Drop without stop --------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receiver_drop_without_stop_releases_everything() {
        let (_, view_guard) = adopted_guards();
        let view_route = IceRoutePolicy::guarded_udp4(view_guard.clone()).expect("view route");
        let (rtx, _rrx) = mpsc::unbounded_channel();
        let receiver = Receiver::start(view_route, fake_backend(), test_config(), rtx)
            .await
            .expect("receiver");
        let worker_done = Arc::clone(&receiver.worker_done);
        drop(receiver);
        // Synchronous revoke: closed immediately, no executor involved.
        assert!(view_guard.is_closed(), "guard revoked on drop");
        // Decode worker exits on the disconnected queue (bounded wait, the
        // test never blocks the executor itself).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !worker_done.load(Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "decode worker must exit after drop"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Stop-then-drop is equally quiet: no panic, guard stays closed.
        let (_, view_guard2) = adopted_guards();
        let route2 = IceRoutePolicy::guarded_udp4(view_guard2.clone()).expect("route");
        let (rtx2, _rrx2) = mpsc::unbounded_channel();
        let mut receiver2 = Receiver::start(route2, fake_backend(), test_config(), rtx2)
            .await
            .expect("receiver2");
        receiver2.stop().await;
        drop(receiver2);
        assert!(view_guard2.is_closed());
    }

    // -- Bounded pre-connect retry --------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sender_bounds_pre_connect_retries_and_fails_closed() {
        // No handshake: every RTP write is refused. The worker must retry
        // bounded (~3s at 10ms) then fail closed — never replay forever,
        // never wedge the stream.
        let (host_guard, _) = adopted_guards();
        let route = IceRoutePolicy::guarded_udp4(host_guard.clone()).expect("route");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut sender = Sender::start(route, fake_backend(), test_config(), STEP, tx)
            .await
            .expect("sender");
        sender
            .send_frame(&synthetic_packed(0))
            .expect("inbox accepts");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut saw_unavailable = false;
        loop {
            while let Ok(event) = rx.try_recv() {
                if let StreamEvent::Error(detail) = event {
                    assert_eq!(detail, "rtp path unavailable");
                    saw_unavailable = true;
                }
            }
            match sender.send_frame(&synthetic_packed(1)) {
                Ok(()) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "worker must fail closed, not replay forever"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(StreamError::Backpressure) => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "worker must fail closed, not wedge the inbox"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(StreamError::Closed) => break,
                Err(error) => panic!("closed or backpressure only, got {error}"),
            }
        }
        assert!(saw_unavailable, "sanitized error event emitted");
        assert_eq!(sender.stats().frames_sent, 0);
        sender.stop().await;
        assert!(host_guard.is_closed());
    }
}
