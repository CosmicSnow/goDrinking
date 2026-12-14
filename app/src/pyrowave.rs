//! App-level capability reporting for the experimental PyroWave lane.
//!
//! Only guarded direct rooms can negotiate the native codec.

pub const WIDTH: u32 = 640;
pub const HEIGHT: u32 = 360;
pub const FPS: u32 = 30;
pub const FRAME_BUDGET_BYTES: usize = 96 * 1024;
pub const PRIVATE_MIME_V1: &str = "video/x-godrinking-pyrowave";
pub const NATIVE: bool = cfg!(all(
    feature = "pyrowave-experimental",
    any(
        target_os = "macos",
        all(
            target_os = "windows",
            target_env = "msvc",
            target_arch = "x86_64"
        )
    )
));

pub fn capabilities(direct_room: bool) -> crate::VideoCodecCapabilities {
    let reason = if !cfg!(feature = "pyrowave-experimental") {
        Some("PyroWave experimental feature is disabled")
    } else if !NATIVE {
        Some("PyroWave requires macOS or Windows x64 MSVC")
    } else if !direct_room {
        Some("PyroWave requires a guarded direct room")
    } else {
        None
    };
    crate::VideoCodecCapabilities {
        gamepad_transport: direct_room && cfg!(feature = "gamepad-transport"),
        h264: true,
        pyrowave: reason.is_none(),
        pyrowave_reason: reason,
        pyrowave_profiles: reason.is_none().then(|| {
            [
                (640, 360, 15),
                (640, 360, 30),
                (960, 540, 15),
                (960, 540, 30),
            ]
            .into_iter()
            .map(|(width, height, fps)| crate::PyrowaveProfileDto { width, height, fps })
            .collect()
        }),
    }
}

pub fn validate_requested_codec(codec: Option<&str>) -> Result<(), &'static str> {
    match codec.unwrap_or("h264") {
        "h264" => Ok(()),
        // Admission only: the share command enforces the explicit native
        // source list (synthetic/display/window, plus the test/private
        // fixture) on direct-room macOS before anything is built.
        "pyrowave" if NATIVE => Ok(()),
        "pyrowave" => Err("PyroWave experimental app streaming is not available yet"),
        _ => Err("unsupported video codec"),
    }
}

/// Routing-only pre-check for the app offer branch: does this SDP carry the
/// exact legacy v1 subtype? The v2 subtype is deliberately excluded so it
/// cannot be sent through the fixed v1 receiver path.
pub fn looks_like_pyrowave_offer(sdp: &str) -> bool {
    looks_like_codec_offer(sdp, "x-godrinking-pyrowave")
}

/// Routing-only recognizer for v2. Recognition is by the exact codec subtype,
/// not fmtp validity: malformed v2 offers still route to the v2 validator and
/// cannot accidentally fall through to H.264 or the fixed v1 path.
pub fn looks_like_pyrowave_v2_offer(sdp: &str) -> bool {
    looks_like_codec_offer(sdp, "x-godrinking-pyrowave-v2")
}

/// Validate a recognized v2 offer and return its profile. This requires the
/// canonical bounded profile fmtp and delegates exact video-section/PT/clock/
/// subtype validation to the core SDP gate.
pub fn validate_pyrowave_v2_offer(
    sdp: &str,
) -> Result<golive_core::pyrowave_profile::PyrowaveProfile, &'static str> {
    use golive_core::pyrowave_profile::PyrowaveProfile;
    if sdp.len() > 64 * 1024 || !looks_like_pyrowave_v2_offer(sdp) {
        return Err("invalid PyroWave v2 offer");
    }
    let mut video = false;
    let mut fmtp = None;
    for line in sdp.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with("m=") {
            video = line
                .strip_prefix("m=")
                .and_then(|value| value.split_ascii_whitespace().next())
                == Some("video");
        } else if video {
            if let Some(value) = line.strip_prefix("a=fmtp:") {
                let (pt, params) = value
                    .split_once(char::is_whitespace)
                    .ok_or("invalid PyroWave v2 fmtp")?;
                if pt == "124" {
                    if fmtp.replace(params).is_some() {
                        return Err("invalid PyroWave v2 fmtp");
                    }
                }
            }
        }
    }
    let profile = PyrowaveProfile::parse_fmtp(fmtp.ok_or("missing PyroWave v2 fmtp")?)
        .map_err(|_| "invalid PyroWave v2 fmtp")?;
    golive_core::pyrowave_rtc::require_profile_description(sdp, profile)
        .map_err(|_| "invalid PyroWave v2 offer")?;
    Ok(profile)
}

fn looks_like_codec_offer(sdp: &str, expected_subtype: &str) -> bool {
    let mut video = false;
    for line in sdp.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with("m=") {
            video = line
                .strip_prefix("m=")
                .and_then(|value| value.split_ascii_whitespace().next())
                == Some("video");
        } else if video {
            let Some(value) = line.strip_prefix("a=rtpmap:") else {
                continue;
            };
            let mut fields = value.split_ascii_whitespace();
            let (Some(_pt), Some(codec)) = (fields.next(), fields.next()) else {
                continue;
            };
            if codec.split('/').next() == Some(expected_subtype) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_remains_default_and_pyrowave_gate_follows_feature_and_room() {
        assert!(validate_requested_codec(None).is_ok());
        assert!(validate_requested_codec(Some("h264")).is_ok());
        assert!(validate_requested_codec(Some("other")).is_err());
        // Without the experimental macOS feature the gate stays closed.
        if !NATIVE {
            assert!(validate_requested_codec(Some("pyrowave")).is_err());
            for direct in [false, true] {
                let caps = capabilities(direct);
                assert!(caps.h264);
                assert!(!caps.pyrowave);
                assert!(caps.pyrowave_reason.is_some());
            }
            return;
        }
        // Feature + macOS: admission only; product surface opens exclusively
        // for guarded direct rooms.
        assert!(validate_requested_codec(Some("pyrowave")).is_ok());
        let central = capabilities(false);
        assert!(central.h264);
        assert!(!central.pyrowave);
        assert!(central.pyrowave_reason.is_some());
        let direct = capabilities(true);
        assert!(direct.h264);
        assert!(direct.pyrowave);
        assert!(direct.pyrowave_reason.is_none());
        // Routing helper is token-only; exactness is enforced downstream.
        assert!(looks_like_pyrowave_offer(
            "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 124\r\na=rtpmap:124 x-godrinking-pyrowave/90000\r\n"
        ));
        assert!(!looks_like_pyrowave_offer(
            "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 125\r\na=rtpmap:125 H264/90000\r\n"
        ));
    }
}

#[cfg(test)]
mod offer_routing_tests {
    use super::*;

    fn v2_offer(fmtp: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 124\r\nc=IN IP4 0.0.0.0\r\n\
a=rtpmap:124 x-godrinking-pyrowave-v2/90000\r\na=fmtp:124 {fmtp}\r\n"
        )
    }

    #[test]
    fn v1_and_v2_routing_subtypes_are_disjoint() {
        let v1 = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 124\r\na=rtpmap:124 x-godrinking-pyrowave/90000\r\n";
        let v2 = v2_offer("version=2;width=960;height=540;fps=15");
        assert!(looks_like_pyrowave_offer(v1));
        assert!(!looks_like_pyrowave_v2_offer(v1));
        assert!(looks_like_pyrowave_v2_offer(&v2));
        assert!(!looks_like_pyrowave_offer(&v2));
    }

    #[test]
    fn v2_routing_recognizes_bad_fmtp_but_validation_rejects_it() {
        let bad = v2_offer("version=1");
        assert!(looks_like_pyrowave_v2_offer(&bad));
        assert!(!looks_like_pyrowave_offer(&bad));
        assert!(validate_pyrowave_v2_offer(&bad).is_err());
        assert_eq!(
            validate_pyrowave_v2_offer(&v2_offer("version=2;width=960;height=540;fps=15")).unwrap(),
            golive_core::pyrowave_profile::PyrowaveProfile::new(960, 540, 15).unwrap()
        );
        assert!(validate_pyrowave_v2_offer(&v2_offer(
            "version=2;width=960;height=540;fps=15;fps=15"
        ))
        .is_err());
    }
}

/// Experimental app-level PyroWave stream adapter.
///
/// Default-off (`pyrowave-experimental`): compiled out entirely without the
/// feature. With the feature it wraps the production guarded
/// [`golive_core::media::pyrowave_stream`] sender/receiver — same guarded
/// route, candidate-free SDP gates with exact private-MIME proof, exact-port
/// trickle, bounded queues — preserving the fixed v1 shape and adding
/// explicitly negotiated v2 profiles (640x360 or 960x540 at 15 or 30 fps).
/// Synthetic frames or staged CPU-I420 capture
/// through the aspect-fit letterbox). The guard is supplied already bound to the
/// expected peer ([`crate::AppState::direct_media_guard`] + `bind_peer_ip`
/// by the caller): this adapter performs no network I/O and never builds
/// its own route from addressing.
///
/// Pump wiring order (exact next hooks):
/// publisher v1: `Publisher::start(guard, backend, events)`; v2:
/// `Publisher::start_profiled(guard, backend, profile, events)` → `offer()` →
/// trickle `add_remote_candidate` both ways from `StreamEvent::LocalCandidate`
/// → `set_remote_answer()` → `start_feed()` (explicit local authorization
/// only; never auto-started) → `stop()`.
/// viewer v1: `Viewer::start(guard, backend, events)` → `answer(offer)`;
/// v2: `Viewer::prepare_profiled(guard, backend, profile, offer, events)`
/// validates the profile before optional gamepad attachment and `answer`. Candidates
/// may already be queued on `events` when the answer returns →
/// trickle → `next_presentable()` into the existing presenter →
/// `to_media_event()` for the pump event loop → `stop()`. The publisher
/// feed starts explicitly on answer (`start_feed` for synthetic,
/// `start_captured_feed` for staged capture — never auto-started).
///
/// `capabilities()` gates exposure to guarded direct rooms on macOS and Windows;
/// the Tauri command additionally refuses the test/private fixture
/// spelling, which stays reachable only through the native share call.
#[cfg(feature = "pyrowave-experimental")]
pub mod bridge {
    use super::{FPS, FRAME_BUDGET_BYTES, HEIGHT, WIDTH};
    use golive_core::media::pyrowave_stream::{
        self as stream, CodecConfig, DecodedFrame, StreamError, StreamStats,
    };
    use golive_core::pyrowave_profile::PyrowaveProfile;
    // Re-exported for pump integration (opaque trickle kinds, typed errors,
    // redacted stats) without reaching into core paths.
    use golive_core::media::{
        ExternalFrame, GuardedUdp, I420Frame, IceRoutePolicy, MediaEvent, PixelFormat,
        PresentedFrame,
    };
    use std::sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    };
    pub use stream::{Backend, StreamEvent};
    use tokio::sync::mpsc;

    const MAX_CAPTURE_DRAINS_PER_TICK: usize = 4;
    const MAX_CAPTURE_WIDTH: usize = 1920;
    const MAX_CAPTURE_HEIGHT: usize = 1080;

    /// Static sanitized terminal feed errors: the capture source is gone
    /// (bridge thread exited) or produced an unusable retained frame. Never
    /// internals, never pixels. The pump forwards them through the existing
    /// `MediaEvent::Error` path, which tears the link down (and ends the
    /// share on capture loss) instead of leaving ICE connected with no
    /// frames.
    pub const CAPTURE_ENDED: &str = "pyrowave capture ended";
    pub const CAPTURE_UNSUPPORTED: &str = "pyrowave capture unsupported";

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum FeedInputError {
        UnsupportedGpuFrame,
        InputClosed,
    }

    impl FeedInputError {
        fn from_code(code: u8) -> Option<Self> {
            match code {
                1 => Some(Self::UnsupportedGpuFrame),
                2 => Some(Self::InputClosed),
                _ => None,
            }
        }
    }

    enum FeedPoll {
        Frame(Vec<u8>),
        Idle,
        Closed,
        UnsupportedGpu,
    }

    enum CaptureRead {
        Frame(I420Frame),
        Empty,
        Closed,
        UnsupportedGpu,
    }

    fn valid_i420(frame: &I420Frame) -> bool {
        if frame.w < 2
            || frame.h < 2
            || frame.w % 2 != 0
            || frame.h % 2 != 0
            || frame.w > MAX_CAPTURE_WIDTH
            || frame.h > MAX_CAPTURE_HEIGHT
        {
            return false;
        }
        frame
            .w
            .checked_mul(frame.h)
            .and_then(|y| y.checked_add(y / 2))
            .is_some_and(|expected| frame.data.len() == expected)
    }

    fn latest_cpu_frame(
        frames: &std::sync::mpsc::Receiver<ExternalFrame>,
        dropped: &AtomicU64,
    ) -> CaptureRead {
        let mut latest = None;
        let mut closed = false;
        for _ in 0..MAX_CAPTURE_DRAINS_PER_TICK {
            match frames.try_recv() {
                Ok(ExternalFrame::Cpu(frame)) => {
                    if !valid_i420(&frame) {
                        dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if latest.replace(frame).is_some() {
                        dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(ExternalFrame::Gpu(_)) => {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    return CaptureRead::UnsupportedGpu;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        match latest {
            Some(frame) => CaptureRead::Frame(frame),
            None if closed => CaptureRead::Closed,
            None => CaptureRead::Empty,
        }
    }

    /// Aspect-fit centered I420, never upscaled. Padding is limited-range
    /// black (Y=16, U=V=128); fit sizes and offsets preserve chroma alignment.
    fn fit_i420_letterbox_for(
        frame: &I420Frame,
        target_width: usize,
        target_height: usize,
    ) -> Result<Vec<u8>, FeedInputError> {
        if !valid_i420(frame) {
            return Err(FeedInputError::UnsupportedGpuFrame);
        }
        let (sw, sh) = (frame.w, frame.h);
        let (tw, th) = (target_width, target_height);
        if tw < 2 || th < 2 || tw % 2 != 0 || th % 2 != 0 {
            return Err(FeedInputError::UnsupportedGpuFrame);
        }
        let wider = sw
            .checked_mul(th)
            .ok_or(FeedInputError::UnsupportedGpuFrame)?
            >= sh
                .checked_mul(tw)
                .ok_or(FeedInputError::UnsupportedGpuFrame)?;
        let (fit_w, fit_h) = if sw <= tw && sh <= th {
            (sw, sh)
        } else if wider {
            (tw, (sh * tw / sw).min(th) & !1)
        } else {
            ((sw * th / sh).min(tw) & !1, th)
        };
        if fit_w < 2 || fit_h < 2 || fit_w > tw || fit_h > th {
            return Err(FeedInputError::UnsupportedGpuFrame);
        }
        let (x_off, y_off) = (((tw - fit_w) / 2) & !1, ((th - fit_h) / 2) & !1);
        let y_size = tw
            .checked_mul(th)
            .ok_or(FeedInputError::UnsupportedGpuFrame)?;
        let c_size = y_size / 4;
        let total = y_size
            .checked_add(c_size)
            .and_then(|n| n.checked_add(c_size))
            .ok_or(FeedInputError::UnsupportedGpuFrame)?;
        let mut out = Vec::new();
        out.try_reserve_exact(total)
            .map_err(|_| FeedInputError::UnsupportedGpuFrame)?;
        out.resize(total, 128);
        out[..y_size].fill(16);

        for dy in 0..fit_h {
            let sy = dy * sh / fit_h;
            for dx in 0..fit_w {
                let sx = dx * sw / fit_w;
                out[(y_off + dy) * tw + x_off + dx] = frame.data[sy * sw + sx];
            }
        }
        let src_y = sw * sh;
        let src_c = src_y / 4;
        for plane in 0..2 {
            let src_start = src_y + plane * src_c;
            let dst_start = y_size + plane * c_size;
            let (src_pw, dst_pw) = (sw / 2, tw / 2);
            let (fit_pw, fit_ph) = (fit_w / 2, fit_h / 2);
            for dy in 0..fit_ph {
                let sy = dy * (sh / 2) / fit_ph;
                for dx in 0..fit_pw {
                    let sx = dx * src_pw / fit_pw;
                    out[dst_start + (y_off / 2 + dy) * dst_pw + x_off / 2 + dx] =
                        frame.data[src_start + sy * src_pw + sx];
                }
            }
        }
        Ok(out)
    }

    fn fit_i420_letterbox(frame: &I420Frame) -> Result<Vec<u8>, FeedInputError> {
        fit_i420_letterbox_for(frame, WIDTH as usize, HEIGHT as usize)
    }

    fn profile_config(profile: PyrowaveProfile) -> CodecConfig {
        profile.codec_config()
    }

    fn profile_frame_duration(profile: PyrowaveProfile) -> std::time::Duration {
        std::time::Duration::from_micros(1_000_000 / profile.fps() as u64)
    }

    fn legacy_profile() -> PyrowaveProfile {
        PyrowaveProfile::new(WIDTH, HEIGHT, FPS).expect("fixed profile is allowlisted")
    }

    /// Fixed synthetic stream shape from the module constants.
    pub fn stream_config() -> CodecConfig {
        CodecConfig {
            width: WIDTH,
            height: HEIGHT,
            frame_budget_bytes: FRAME_BUDGET_BYTES,
        }
    }

    /// RTP-clock advance per frame (90 kHz / FPS).
    pub const TIMESTAMP_STEP: u32 = 90_000 / FPS;

    /// Native Metal backend (macOS only). Factories run inside the core
    /// worker threads; the adapter never touches native contexts directly.
    #[cfg(target_os = "macos")]
    pub fn native_backend() -> Backend {
        golive_platform_macos::pyrowave::backend()
    }

    #[cfg(target_os = "windows")]
    pub fn native_backend() -> Backend {
        golive_platform_windows::pyrowave::backend()
    }

    /// Deterministic packed-I420 synthetic frame: luma gradient plus a
    /// per-frame brightness shift, a bouncing bright block, and a bottom
    /// counter bar (changing every frame); flat neutral chroma. Byte 0
    /// varies with `n` so digests detect change.
    pub fn synthetic_frame(n: u64) -> Vec<u8> {
        synthetic_frame_for(legacy_profile(), n)
    }

    pub fn synthetic_frame_for(profile: PyrowaveProfile, n: u64) -> Vec<u8> {
        let w = profile.width() as usize;
        let h = profile.height() as usize;
        let mut data = vec![0u8; w * h * 3 / 2];
        let shift = (n.wrapping_mul(7) % 64) as u8;
        let y = &mut data[..w * h];
        for row in 0..h {
            for col in 0..w {
                y[row * w + col] = 32u8
                    .saturating_add((col * 176 / w.max(1)) as u8)
                    .saturating_add(shift)
                    .min(208);
            }
        }
        let size = 48.min(w / 4).min(h / 4).max(16);
        let x = ((n * 8) % (w - size).max(1) as u64) as usize;
        let yy = ((n * 5) % (h - size).max(1) as u64) as usize;
        for row in yy..(yy + size).min(h) {
            for col in x..(x + size).min(w) {
                y[row * w + col] = 235;
            }
        }
        let bar_h = 12.min(h / 8).max(8);
        for (b, chunk) in y[(h - bar_h) * w..].chunks_mut(w / 32).enumerate() {
            let v = if (n >> (b % 16)) & 1 == 1 { 200 } else { 60 };
            chunk.fill(v);
        }
        for b in &mut data[w * h..] {
            *b = 128;
        }
        data
    }

    /// Validated conversion into the existing presenter shape (tight I420,
    /// fixed experimental dims). Ready for `push_present_frame` and the
    /// frame counters; invalid planes are typed, never panicking.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ConvertError {
        BadDims,
        BadLength,
    }

    impl std::fmt::Display for ConvertError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                ConvertError::BadDims => write!(f, "decoded dims drifted from {WIDTH}x{HEIGHT}"),
                ConvertError::BadLength => write!(f, "decoded plane length mismatch"),
            }
        }
    }

    impl std::error::Error for ConvertError {}

    pub fn to_presented(frame: &DecodedFrame) -> Result<PresentedFrame, ConvertError> {
        to_presented_for(frame, legacy_profile())
    }

    pub fn to_presented_for(
        frame: &DecodedFrame,
        profile: PyrowaveProfile,
    ) -> Result<PresentedFrame, ConvertError> {
        if frame.width != profile.width() || frame.height != profile.height() {
            return Err(ConvertError::BadDims);
        }
        let want = profile.width() as usize * profile.height() as usize * 3 / 2;
        if frame.data.len() != want {
            return Err(ConvertError::BadLength);
        }
        Ok(PresentedFrame {
            w: frame.width as usize,
            h: frame.height as usize,
            data: frame.data.clone(),
            format: PixelFormat::I420,
        })
    }

    /// Luma liveness check for counters (mirrors the core non-black floor).
    pub fn is_non_black(frame: &DecodedFrame) -> bool {
        is_non_black_for(frame, legacy_profile())
    }

    pub fn is_non_black_for(frame: &DecodedFrame, profile: PyrowaveProfile) -> bool {
        let want = profile.width() as usize * profile.height() as usize;
        if frame.width != profile.width()
            || frame.height != profile.height()
            || frame.data.len() < want
        {
            return false;
        }
        let sum: u64 = frame.data[..want].iter().map(|b| *b as u64).sum();
        sum as f64 / want as f64 > 8.0
    }

    /// Pump-loop adaptation of [`StreamEvent`]: only safe kinds cross
    /// (opaque trickle bytes on the established envelope path, connection
    /// state, redacted errors, gathering completion). Telemetry stays behind
    /// `stats()` — core `MediaStats` is the H264-session shape and is not
    /// forced here.
    pub fn to_media_event(event: &StreamEvent) -> Option<MediaEvent> {
        match event {
            StreamEvent::LocalCandidate(candidate) => Some(MediaEvent::IceCandidate {
                candidate: candidate.clone(),
            }),
            StreamEvent::IceGatheringComplete => Some(MediaEvent::IceGatheringComplete),
            StreamEvent::IceConnected => Some(MediaEvent::IceConnected),
            StreamEvent::Error(detail) => Some(MediaEvent::Error(detail.clone())),
            StreamEvent::Stats(_) => None,
        }
    }

    struct FeedTask {
        task: tokio::task::JoinHandle<()>,
        running: Arc<AtomicBool>,
        input_error: Arc<std::sync::atomic::AtomicU8>,
    }

    /// App-level proto publisher: core `Sender` plus one explicit synthetic
    /// feed. The feed starts only on `start_feed` (locally authorized use),
    /// runs a single interval task (no duplicated workers), drops on
    /// backpressure instead of queuing, and dies with the stream: `stop()`
    /// and `Drop` both kill feed and sender atomically.
    pub struct Publisher {
        inner: Arc<tokio::sync::Mutex<stream::Sender>>,
        feed: Option<FeedTask>,
        dropped_frames: Arc<AtomicU64>,
        /// Clone of the core stream event sender, kept so the feed task can
        /// surface terminal input states (capture ended/unsupported) through
        /// the same channel. Unbounded: the send never blocks the task.
        feed_events: mpsc::UnboundedSender<StreamEvent>,
        profile: PyrowaveProfile,
    }

    impl Publisher {
        /// Starts on a guard the caller already bound to the expected peer
        /// (`direct_media_guard` + `bind_peer_ip`). Builds only the route
        /// value — no sockets, no network.
        pub async fn start(
            guard: Arc<GuardedUdp>,
            backend: Backend,
            events: mpsc::UnboundedSender<StreamEvent>,
        ) -> Result<Self, StreamError> {
            let route = IceRoutePolicy::guarded_udp4(guard)
                .map_err(|e| StreamError::Transport(e.to_string()))?;
            let feed_events = events.clone();
            let sender =
                stream::Sender::start(route, backend, stream_config(), TIMESTAMP_STEP, events)
                    .await?;
            Ok(Self {
                inner: Arc::new(tokio::sync::Mutex::new(sender)),
                feed: None,
                dropped_frames: Arc::new(AtomicU64::new(0)),
                feed_events,
                profile: legacy_profile(),
            })
        }

        /// Starts a profile-negotiated v2 sender. Dimensions and frame budget
        /// are derived from the validated local profile.
        pub async fn start_profiled(
            guard: Arc<GuardedUdp>,
            backend: Backend,
            profile: PyrowaveProfile,
            events: mpsc::UnboundedSender<StreamEvent>,
        ) -> Result<Self, StreamError> {
            let route = IceRoutePolicy::guarded_udp4(guard)
                .map_err(|e| StreamError::Transport(e.to_string()))?;
            let feed_events = events.clone();
            let sender = stream::Sender::start_profiled(route, backend, profile, events).await?;
            Ok(Self {
                inner: Arc::new(tokio::sync::Mutex::new(sender)),
                feed: None,
                dropped_frames: Arc::new(AtomicU64::new(0)),
                feed_events,
                profile,
            })
        }

        #[cfg(feature = "gamepad-transport")]
        pub async fn attach_gamepad(
            &self,
            fence: golive_core::owner::Fence,
        ) -> Result<golive_core::gamepad::rtc::HostChannels, StreamError> {
            self.inner.lock().await.attach_gamepad(fence).await
        }

        pub async fn attach_audio(
            &self,
            rx: std::sync::mpsc::Receiver<golive_platform::EncodedAudioPacket>,
        ) -> Result<(), StreamError> {
            self.inner.lock().await.attach_audio(rx).await
        }

        pub async fn offer(&self) -> Result<String, StreamError> {
            self.inner.lock().await.offer().await
        }

        pub async fn set_remote_answer(&self, sdp: &str) -> Result<(), StreamError> {
            self.inner.lock().await.set_remote_answer(sdp).await
        }

        pub async fn add_remote_candidate(&self, candidate: &str) -> Result<(), StreamError> {
            self.inner
                .lock()
                .await
                .add_remote_candidate(candidate)
                .await
        }

        pub async fn is_connected(&self) -> bool {
            self.inner.lock().await.is_connected()
        }

        pub async fn stats(&self) -> StreamStats {
            self.inner.lock().await.stats()
        }

        /// Starts the fixed synthetic feed (timed, non-polling). Explicit
        /// local authorization only: never auto-started. Exactly one feed
        /// per publisher; backpressure drops (counted in
        /// `dropped_frames()`), never queued.
        pub async fn start_feed(&mut self) -> Result<(), &'static str> {
            let mut n = 0u64;
            let profile = self.profile;
            self.start_feed_task(profile, move || {
                FeedPoll::Frame(synthetic_frame_for(profile, {
                    let current = n;
                    n = n.wrapping_add(1);
                    current
                }))
            })
        }

        /// Starts one bounded CPU-capture feed from the existing latest-only
        /// screen bridge receiver. GPU-retained frames fail closed and stop
        /// the feed; callers that need PyroWave must explicitly materialize
        /// them to CPU I420 before this boundary.
        ///
        /// The std channel is never waited on: each cadence tick drains at
        /// most `MAX_CAPTURE_DRAINS_PER_TICK` items via `try_recv`, chooses
        /// the newest valid CPU frame, then converts/sends outside any source
        /// wait. The receiver is already bounded by the capture bridge.
        pub async fn start_captured_feed(
            &mut self,
            frames: std::sync::mpsc::Receiver<ExternalFrame>,
        ) -> Result<(), &'static str> {
            let dropped = Arc::clone(&self.dropped_frames);
            let profile = self.profile;
            self.start_feed_task(profile, move || match latest_cpu_frame(&frames, &dropped) {
                CaptureRead::Frame(frame)
                    if frame.w == profile.width() as usize
                        && frame.h == profile.height() as usize =>
                {
                    FeedPoll::Frame(frame.data)
                }
                CaptureRead::Frame(frame) => match fit_i420_letterbox_for(
                    &frame,
                    profile.width() as usize,
                    profile.height() as usize,
                ) {
                    Ok(packed) => FeedPoll::Frame(packed),
                    Err(_) => {
                        dropped.fetch_add(1, Ordering::Relaxed);
                        FeedPoll::Idle
                    }
                },
                CaptureRead::Empty => FeedPoll::Idle,
                CaptureRead::Closed => FeedPoll::Closed,
                CaptureRead::UnsupportedGpu => FeedPoll::UnsupportedGpu,
            })
        }

        fn start_feed_task(
            &mut self,
            profile: PyrowaveProfile,
            mut next_frame: impl FnMut() -> FeedPoll + Send + 'static,
        ) -> Result<(), &'static str> {
            if self.feed.is_some() {
                return Err("feed already running");
            }
            let running = Arc::new(AtomicBool::new(true));
            let input_error = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let dropped = Arc::clone(&self.dropped_frames);
            let inner = Arc::clone(&self.inner);
            let run = Arc::clone(&running);
            let task_error = Arc::clone(&input_error);
            let task_events = self.feed_events.clone();
            let mut interval = tokio::time::interval(profile_frame_duration(profile));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let task = tokio::spawn(async move {
                loop {
                    interval.tick().await;
                    if !run.load(Ordering::Acquire) {
                        break;
                    }
                    let frame = match next_frame() {
                        FeedPoll::Frame(frame) => frame,
                        FeedPoll::Idle => continue,
                        FeedPoll::Closed => {
                            task_error.store(2, Ordering::Release);
                            // Terminal: the capture source is gone. Surfaced
                            // (static, sanitized) so the pump tears the
                            // link down instead of stranding it.
                            let _ = task_events.send(StreamEvent::Error(CAPTURE_ENDED.into()));
                            break;
                        }
                        FeedPoll::UnsupportedGpu => {
                            task_error.store(1, Ordering::Release);
                            let _ =
                                task_events.send(StreamEvent::Error(CAPTURE_UNSUPPORTED.into()));
                            break;
                        }
                    };
                    let sender = inner.lock().await;
                    match sender.send_owned_frame(frame) {
                        Ok(()) => {}
                        Err(StreamError::Backpressure) => {
                            dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            let _ = task_events
                                .send(StreamEvent::Error("pyrowave sender closed".into()));
                            break;
                        }
                    }
                }
                run.store(false, Ordering::Release);
            });
            self.feed = Some(FeedTask {
                task,
                running,
                input_error,
            });
            Ok(())
        }

        pub fn feed_running(&self) -> bool {
            self.feed
                .as_ref()
                .map(|feed| feed.running.load(Ordering::Acquire))
                .unwrap_or(false)
        }

        pub fn dropped_frames(&self) -> u64 {
            self.dropped_frames.load(Ordering::Relaxed)
        }

        pub fn feed_input_error(&self) -> Option<FeedInputError> {
            self.feed.as_ref().and_then(|feed| {
                FeedInputError::from_code(feed.input_error.load(Ordering::Acquire))
            })
        }

        /// Bounded idempotent stop: feed aborted first, then the core
        /// sender teardown (timed PC close, guarded transport, worker
        /// join). Never wedges.
        pub async fn stop(&mut self) {
            if let Some(feed) = self.feed.take() {
                feed.running.store(false, Ordering::SeqCst);
                feed.task.abort();
            }
            self.inner.lock().await.stop().await;
        }
    }

    impl Drop for Publisher {
        /// Feed aborted synchronously; the inner sender's own `Drop`
        /// revokes the guard and detaches the bounded teardown.
        fn drop(&mut self) {
            if let Some(feed) = self.feed.take() {
                feed.running.store(false, Ordering::SeqCst);
                feed.task.abort();
            }
        }
    }

    /// App-level proto viewer: core `Receiver` plus the validated
    /// presenter-ready converter. `answer()` delegates to the core parsed
    /// exact-MIME gate, so an illegal codec is refused with no fake
    /// fallback; audio-first announcements cannot steal the track.
    pub struct Viewer {
        inner: stream::Receiver,
        profile: PyrowaveProfile,
    }

    impl Viewer {
        /// Starts on a guard the caller already bound to the expected peer.
        /// Builds only the route value — no sockets, no network.
        pub async fn start(
            guard: Arc<GuardedUdp>,
            backend: Backend,
            events: mpsc::UnboundedSender<StreamEvent>,
        ) -> Result<Self, StreamError> {
            let route = IceRoutePolicy::guarded_udp4(guard)
                .map_err(|e| StreamError::Transport(e.to_string()))?;
            let inner = stream::Receiver::start(route, backend, stream_config(), events).await?;
            Ok(Self {
                inner,
                profile: legacy_profile(),
            })
        }

        /// Validates the offer's exact negotiated profile before the core
        /// starts a decoder. Attach optional channels before answering.
        pub async fn prepare_profiled(
            guard: Arc<GuardedUdp>,
            backend: Backend,
            profile: PyrowaveProfile,
            offer_sdp: &str,
            events: mpsc::UnboundedSender<StreamEvent>,
        ) -> Result<Self, StreamError> {
            let route = IceRoutePolicy::guarded_udp4(guard)
                .map_err(|e| StreamError::Transport(e.to_string()))?;
            let inner =
                stream::Receiver::prepare_profiled(route, backend, profile, offer_sdp, events)
                    .await?;
            Ok(Self { inner, profile })
        }

        #[cfg(feature = "gamepad-transport")]
        pub fn attach_gamepad(&mut self) -> Result<(), StreamError> {
            self.inner.attach_gamepad()
        }

        #[cfg(feature = "gamepad-transport")]
        pub fn gamepad_channels(&self) -> Option<Arc<golive_core::gamepad::rtc::ViewerChannels>> {
            self.inner.gamepad_channels()
        }

        /// Answers a proto offer; illegal codecs are refused here (typed,
        /// before any media), never downgraded.
        pub fn set_audio_output(&mut self, output: Arc<dyn Fn(&[f32]) + Send + Sync>) {
            self.inner.set_audio_output(output);
        }

        pub async fn answer(&self, offer_sdp: &str) -> Result<String, StreamError> {
            self.inner.answer(offer_sdp).await
        }

        pub async fn add_remote_candidate(&self, candidate: &str) -> Result<(), StreamError> {
            self.inner.add_remote_candidate(candidate).await
        }

        /// Next verified decoded frame, or `None` once stopped and drained.
        pub async fn recv_frame(&mut self) -> Option<DecodedFrame> {
            self.inner.recv_frame().await
        }

        /// Non-blocking drain of the cap-2 outbox. `None` when empty;
        /// unlike [`Self::recv_frame`] it never parks, so pump loops that
        /// share the viewer lock stay deadlock-free while ICE negotiates.
        pub fn try_recv_frame(&mut self) -> Option<DecodedFrame> {
            self.inner.try_recv_frame()
        }

        pub fn take_frames(&mut self) -> Option<mpsc::Receiver<DecodedFrame>> {
            self.inner.take_frames()
        }

        /// Next frame already converted for the existing presenter/counter
        /// path; `None` on close or on a contract-violating plane (fixed
        /// dims are enforced on both ends, so this is unreachable in a
        /// healthy session).
        pub async fn next_presentable(&mut self) -> Option<PresentedFrame> {
            self.inner
                .recv_frame()
                .await
                .and_then(|frame| to_presented_for(&frame, self.profile).ok())
        }

        pub async fn is_connected(&self) -> bool {
            self.inner.is_connected()
        }

        pub async fn stats(&self) -> StreamStats {
            self.inner.stats()
        }

        /// Bounded idempotent stop. Never wedges.
        pub async fn stop(&mut self) {
            self.inner.stop().await;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::{capabilities, validate_requested_codec};
        use super::*;
        use golive_core::media::pyrowave_stream::{CodecError, Decoder, Encoder};
        use std::net::{Ipv4Addr, SocketAddrV4};

        #[test]
        fn fixed_config_validates_against_platform_contract() {
            let config = stream_config();
            assert_eq!(config.width, super::super::WIDTH);
            assert_eq!(config.height, super::super::HEIGHT);
            assert_eq!(config.frame_budget_bytes, super::super::FRAME_BUDGET_BYTES);
            config.validate().expect("fixed config is platform-valid");
            assert_eq!(
                TIMESTAMP_STEP,
                90_000 / super::super::FPS,
                "one RTP timestamp step per frame"
            );
        }

        #[test]
        fn profiles_drive_codec_config_pacing_and_present_shape() {
            for (width, height, fps, budget) in [
                (640, 360, 15, 96 * 1024),
                (640, 360, 30, 96 * 1024),
                (960, 540, 15, 144 * 1024),
                (960, 540, 30, 144 * 1024),
            ] {
                let profile = PyrowaveProfile::new(width, height, fps).unwrap();
                let config = profile_config(profile);
                assert_eq!((config.width, config.height), (width, height));
                assert_eq!(config.frame_budget_bytes, budget);
                assert_eq!(
                    profile_frame_duration(profile),
                    std::time::Duration::from_micros(1_000_000 / fps as u64)
                );
                assert_eq!(profile.timestamp_step(), 90_000 / fps);
                let pixels = synthetic_frame_for(profile, 4);
                assert_eq!(pixels.len(), width as usize * height as usize * 3 / 2);
                let frame = DecodedFrame {
                    width,
                    height,
                    data: pixels,
                };
                let shown = to_presented_for(&frame, profile).unwrap();
                assert_eq!((shown.w, shown.h), (width as usize, height as usize));
                assert!(is_non_black_for(&frame, profile));
            }
            assert!(PyrowaveProfile::new(960, 540, 24).is_err());
        }

        #[test]
        fn generator_is_deterministic_changing_and_non_black() {
            let packed = WIDTH as usize * HEIGHT as usize * 3 / 2;
            let a = synthetic_frame(0);
            assert_eq!(a.len(), packed);
            assert_eq!(a, synthetic_frame(0));
            let b = synthetic_frame(1);
            assert_ne!(a, b, "every frame changes");
            assert_ne!(a[0], b[0], "byte zero carries the change");
            let y = &a[..WIDTH as usize * HEIGHT as usize];
            assert!(y.iter().any(|p| *p != y[0]), "luma is not constant");
            let mean = y.iter().map(|p| *p as u64).sum::<u64>() as f64 / y.len() as f64;
            assert!(mean > 8.0, "synthetic is non-black");
        }

        fn i420(w: usize, h: usize, y: u8, u: u8, v: u8) -> I420Frame {
            let y_len = w * h;
            let c_len = y_len / 4;
            let mut data = vec![y; y_len];
            data.extend(std::iter::repeat(u).take(c_len));
            data.extend(std::iter::repeat(v).take(c_len));
            I420Frame { w, h, data }
        }

        #[test]
        fn captured_fit_preserves_aspect_and_uses_bounded_even_i420() {
            let cases = [
                (i420(640, 480, 71, 82, 193), (480, 360), (80, 0)),
                (i420(240, 480, 72, 83, 194), (180, 360), (230, 0)),
                (i420(1920, 480, 73, 84, 195), (640, 160), (0, 100)),
                (i420(320, 180, 74, 85, 196), (320, 180), (160, 90)),
                (i420(640, 360, 75, 86, 197), (640, 360), (0, 0)),
            ];
            let (tw, th) = (WIDTH as usize, HEIGHT as usize);
            let y_size = tw * th;
            let c_size = y_size / 4;
            for (source, (fit_w, fit_h), (x_off, y_off)) in cases {
                let packed = fit_i420_letterbox(&source).expect("valid source");
                assert_eq!(packed.len(), y_size + 2 * c_size);
                assert_eq!(fit_w % 2, 0);
                assert_eq!(fit_h % 2, 0);
                assert_eq!(packed[y_off * tw + x_off], source.data[0]);
                assert_eq!(
                    packed[..y_size].iter().filter(|p| **p == 16).count(),
                    y_size - fit_w * fit_h
                );
                let chroma = [
                    source.data[source.w * source.h],
                    *source.data.last().unwrap(),
                ];
                for (plane, content) in packed[y_size..].chunks_exact(c_size).zip(chroma) {
                    for (i, &pixel) in plane.iter().enumerate() {
                        let (x, y) = (i % (tw / 2), i / (tw / 2));
                        let inside = (x_off / 2..(x_off + fit_w) / 2).contains(&x)
                            && (y_off / 2..(y_off + fit_h) / 2).contains(&y);
                        assert_eq!(pixel, if inside { content } else { 128 });
                    }
                }
            }

            let profile = PyrowaveProfile::new(960, 540, 15).unwrap();
            let fitted = fit_i420_letterbox_for(
                &i420(640, 480, 70, 81, 192),
                profile.width() as usize,
                profile.height() as usize,
            )
            .unwrap();
            assert_eq!(fitted.len(), 960 * 540 * 3 / 2);
            // Source is not upscaled: centered 640x480 content in 960x540.
            assert_eq!(fitted[0], 16);
            assert_eq!(fitted[30 * 960 + 160], 70);
        }

        #[test]
        fn captured_input_validation_latest_and_close_are_bounded() {
            let dropped = AtomicU64::new(0);
            let (tx, rx) = std::sync::mpsc::sync_channel(8);
            assert!(tx
                .try_send(ExternalFrame::Cpu(i420(64, 64, 20, 30, 40)))
                .is_ok());
            assert!(tx
                .try_send(ExternalFrame::Cpu(i420(64, 64, 21, 31, 41)))
                .is_ok());
            match latest_cpu_frame(&rx, &dropped) {
                CaptureRead::Frame(frame) => assert_eq!(frame.data[0], 21),
                _ => panic!("latest CPU frame expected"),
            }
            assert_eq!(dropped.load(Ordering::Relaxed), 1);

            let (tx, rx) = std::sync::mpsc::sync_channel(2);
            let mut malformed = i420(64, 64, 1, 2, 3);
            malformed.data.pop();
            assert!(tx.try_send(ExternalFrame::Cpu(malformed)).is_ok());
            assert!(tx
                .try_send(ExternalFrame::Cpu(i420(64, 63, 1, 2, 3)))
                .is_ok());
            assert!(matches!(
                latest_cpu_frame(&rx, &dropped),
                CaptureRead::Empty
            ));
            assert_eq!(dropped.load(Ordering::Relaxed), 3);
            drop(tx);
            assert!(matches!(
                latest_cpu_frame(&rx, &dropped),
                CaptureRead::Closed
            ));
        }

        #[test]
        fn captured_fit_rejects_malformed_shapes() {
            let mut malformed = i420(64, 64, 1, 2, 3);
            malformed.data.pop();
            assert!(!valid_i420(&malformed));
            assert!(fit_i420_letterbox(&malformed).is_err());
            assert!(!valid_i420(&i420(63, 64, 1, 2, 3)));
            assert!(!valid_i420(&i420(2048, 64, 1, 2, 3)));
        }

        #[test]
        fn converter_accepts_exact_planes_and_rejects_the_rest() {
            let good = DecodedFrame {
                width: WIDTH,
                height: HEIGHT,
                data: synthetic_frame(3),
            };
            assert!(is_non_black(&good));
            let presented = to_presented(&good).expect("exact plane converts");
            assert_eq!(
                (presented.w, presented.h),
                (WIDTH as usize, HEIGHT as usize)
            );
            assert_eq!(presented.format, PixelFormat::I420);
            assert_eq!(presented.data, good.data);
            assert_eq!(
                to_presented(&DecodedFrame {
                    width: 1,
                    height: 1,
                    data: vec![0; 2],
                })
                .unwrap_err(),
                ConvertError::BadDims
            );
            assert_eq!(
                to_presented(&DecodedFrame {
                    width: WIDTH,
                    height: HEIGHT,
                    data: vec![0; 8],
                })
                .unwrap_err(),
                ConvertError::BadLength
            );
            assert!(!is_non_black(&DecodedFrame {
                width: WIDTH,
                height: HEIGHT,
                data: vec![0; WIDTH as usize * HEIGHT as usize * 3 / 2],
            }));
        }

        #[test]
        fn media_event_mapping_keeps_only_safe_kinds() {
            assert!(matches!(
                to_media_event(&StreamEvent::LocalCandidate("candidate:1".into())),
                Some(MediaEvent::IceCandidate { .. })
            ));
            assert!(matches!(
                to_media_event(&StreamEvent::IceConnected),
                Some(MediaEvent::IceConnected)
            ));
            assert!(matches!(
                to_media_event(&StreamEvent::Error("x".into())),
                Some(MediaEvent::Error(_))
            ));
            assert!(to_media_event(&StreamEvent::Stats(StreamStats::default())).is_none());
        }

        // -- Seed-digest fake backend (fits the fixed budget) ----------------

        fn fake_backend() -> Backend {
            fn encoder(_: CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
                struct Enc;
                impl Encoder for Enc {
                    fn encode(&mut self, i420: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
                        if i420.is_empty() {
                            return Err(CodecError::InvalidBuffer);
                        }
                        Ok(vec![vec![i420[0]; 1024]])
                    }
                }
                Ok(Box::new(Enc))
            }
            fn decoder(config: CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
                struct Dec(usize);
                impl Decoder for Dec {
                    fn decode(&mut self, packets: &[&[u8]]) -> Result<Vec<u8>, CodecError> {
                        let seed = packets
                            .first()
                            .and_then(|p| p.first())
                            .copied()
                            .ok_or(CodecError::InvalidBuffer)?;
                        Ok(vec![seed; self.0])
                    }
                }
                let want = config.width as usize * config.height as usize * 3 / 2;
                Ok(Box::new(Dec(want)))
            }
            Backend { encoder, decoder }
        }

        fn adopted_guards() -> (Arc<GuardedUdp>, Arc<GuardedUdp>) {
            let host_sock = std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                .expect("host bind");
            let view_sock = std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                .expect("viewer bind");
            let host_guard = Arc::new(GuardedUdp::from_std(host_sock).expect("host guard"));
            let view_guard = Arc::new(GuardedUdp::from_std(view_sock).expect("viewer guard"));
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
            golive_core::media::validate_private_candidate(candidate, Some(Ipv4Addr::LOCALHOST))
                .expect("private grammar");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn guarded_feed_flows_and_viewer_rejects_illegal_offer() {
            let (host_guard, view_guard) = adopted_guards();
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let (vtx, mut vrx) = mpsc::unbounded_channel();
            let mut publisher = Publisher::start(host_guard.clone(), fake_backend(), ptx)
                .await
                .expect("publisher");
            let mut viewer = Viewer::start(view_guard.clone(), fake_backend(), vtx)
                .await
                .expect("viewer");
            // Illegal codec through the app offer branch: refused, no fake
            // fallback, session still stoppable.
            let offer = publisher.offer().await.expect("offer");
            // SDP-visible proof is the subtype (rtpmap omits the major type).
            assert!(offer.contains("x-godrinking-pyrowave/90000"));
            let illegal = offer.replace("x-godrinking-pyrowave/90000", "H264/90000");
            assert!(viewer.answer(&illegal).await.is_err());
            assert!(viewer.answer("not-an-sdp").await.is_err());
            // Exact proto handshake + validated trickle to ICE.
            let answer = viewer.answer(&offer).await.expect("answer");
            publisher
                .set_remote_answer(&answer)
                .await
                .expect("answer applied");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            let mut to_viewer: Vec<String> = Vec::new();
            let mut to_host: Vec<String> = Vec::new();
            while !(publisher.is_connected().await && viewer.is_connected().await) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "ICE never connected over guarded loopback"
                );
                while let Ok(event) = prx.try_recv() {
                    if let StreamEvent::LocalCandidate(candidate) = event {
                        assert_guarded_host_candidate(&candidate);
                        to_viewer.push(candidate);
                    }
                }
                while let Ok(event) = vrx.try_recv() {
                    if let StreamEvent::LocalCandidate(candidate) = event {
                        assert_guarded_host_candidate(&candidate);
                        to_host.push(candidate);
                    }
                }
                let mut still = Vec::new();
                for candidate in to_viewer.drain(..) {
                    if viewer.add_remote_candidate(&candidate).await.is_err() {
                        still.push(candidate);
                    }
                }
                to_viewer = still;
                let mut still = Vec::new();
                for candidate in to_host.drain(..) {
                    if publisher.add_remote_candidate(&candidate).await.is_err() {
                        still.push(candidate);
                    }
                }
                to_host = still;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // Feed starts only on the explicit call; a second call is
            // refused so workers can never duplicate.
            publisher.start_feed().await.expect("feed starts");
            assert!(publisher.feed_running());
            assert!(publisher.start_feed().await.is_err());
            // Two changing non-constant presented frames, converter-clean.
            let mut previous: Option<Vec<u8>> = None;
            for _ in 0..2 {
                let presented = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    viewer.next_presentable(),
                )
                .await
                .expect("frame arrives")
                .expect("stream open");
                assert_eq!(
                    (presented.w, presented.h),
                    (WIDTH as usize, HEIGHT as usize)
                );
                assert_eq!(presented.format, PixelFormat::I420);
                // Seed-digest fake is lossy-flat per frame: assert non-black
                // and changing, not within-frame variance.
                let mean = presented.data.iter().map(|p| *p as u64).sum::<u64>() as f64
                    / presented.data.len() as f64;
                assert!(mean > 8.0, "decoded frame is non-black");
                if let Some(prev) = previous.replace(presented.data.clone()) {
                    assert_ne!(prev, presented.data, "feed changes every frame");
                }
            }
            assert!(publisher.stats().await.frames_sent >= 2);
            assert!(viewer.stats().await.frames_received >= 2);
            assert_eq!(host_guard.authorized_port_count(), 1);
            assert_eq!(view_guard.authorized_port_count(), 1);
            // Stop kills feed and sender atomically; guards close.
            publisher.stop().await;
            assert!(!publisher.feed_running());
            viewer.stop().await;
            drop(publisher);
            assert!(host_guard.is_closed());
            assert!(view_guard.is_closed());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn profiled_viewer_rejects_malformed_offer_before_start() {
            let (_, view_guard) = adopted_guards();
            let profile = PyrowaveProfile::new(960, 540, 15).unwrap();
            let (events, _rx) = mpsc::unbounded_channel();
            let err = Viewer::prepare_profiled(
                view_guard.clone(),
                fake_backend(),
                profile,
                "not-an-sdp",
                events,
            )
            .await
            .err()
            .expect("malformed offer rejected");
            assert!(matches!(err, StreamError::Negotiation(_)));
            assert!(!view_guard.is_closed());
        }
    }
}
