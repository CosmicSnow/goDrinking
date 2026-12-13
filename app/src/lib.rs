//! Thin Tauri shell over `golive-core`.
//!
//! Rules enforced here:
//! - No product logic: commands validate input, drive the core, and return.
//!   Sala/video decisions live in the core; orchestration between signal and
//!   media lives in [`pump`] (a future `core::runtime` candidate).
//! - Core events become Tauri events (`signal-event`, `media-event`) for the
//!   future UI. Commands never poll.
//! - Errors are redacted Strings. Passwords, tokens and SDP/candidates never
//!   reach logs or the frontend (envelopes carry kinds only).
//! - Locks are held briefly; never across `.await` (media sessions sit
//!   behind `tokio::sync::Mutex`, the sync core behind short std locks).

pub mod audio;
/// Production gamepad command seam (capability probe, explicit provisioned
/// consent, typed input, snapshot/grant-all roster binding). Compiled for the
/// headless diagnostics lane and the native Windows lane; absent by default.
/// Host popup paths are bound to Tauri in `lib.rs` (`gamepad_capability`,
/// `gamepad_snapshot`, `gamepad_provision`, `gamepad_grant_all`,
/// `gamepad_revoke_player`); every one rejects while the capability gate
/// reports unsupported, and the mock entry stays Rust-only. Viewer
/// input/focus stays a separate future API.
#[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
pub(crate) mod gamepad_control;
/// Native Windows gamepad sink (worker + LvH backend). Compiled only on
/// Windows/MSVC with the experimental lane enabled; referenced solely by the
/// production provision path after explicit consent. No other host compiles
/// this module at all.
#[cfg(all(
    target_os = "windows",
    target_env = "msvc",
    feature = "gamepad-lvh-experimental"
))]
pub(crate) mod gamepad_host;
/// Gamepad owner wiring (see `gamepad-diagnostics` and
/// `gamepad-lvh-experimental` features). The diagnostic recording sink stays
/// behind `gamepad-diagnostics`; the owner itself compiles for either lane so
/// the provisioned native lane can use it without test hooks. Unwired builds
/// do not compile this module at all.
#[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
pub(crate) mod gamepad_owner;
pub mod p2p_host;
/// Pure bounded discovery contract and loopback-only transport tests. Not
/// registered in production builds; no discovery socket or UI is exposed.
#[cfg(test)]
mod p2p_locate;
pub mod player;
/// Explicit local-route sockets (selected interface + address) for the P2P
/// lane. Owned by fix-5; the WSS/media integration consumes only its seam
/// (`PrivateRoute`, `GuardedUdp`). No routes or firewall state are changed.
pub mod private_net;
pub mod pump;
pub mod pyrowave;
pub mod screen;
pub mod session_log;
pub mod video;

use crate::private_net::PrivateRoute;
use golive_core::media::{
    EngineKind, ExternalFrame, ExternalSource, MediaEvent, NativeViewer, Publisher, Quality,
    QualityProfile, VideoSource,
};
use golive_core::owner::{Fence, Owner, OwnerSnapshot};
use golive_core::room_invite::{RoomInvite, RoomShortCode};
use golive_core::signal::SignalClient;
use golive_platform::AudioApp;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::mpsc;

pub const DEFAULT_SERVER: &str = "https://together.jouymaker.com";

struct StartupCancelGuard {
    cancel: Arc<AtomicBool>,
    armed: bool,
}

impl StartupCancelGuard {
    fn new(cancel: Arc<AtomicBool>) -> Self {
        Self {
            cancel,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartupCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.store(true, Ordering::Release);
        }
    }
}

async fn start_capture_for_blocking(
    kind: golive_platform::SourceKind,
    id: String,
    profile: QualityProfile,
    live: Arc<Mutex<QualityProfile>>,
    cancel: Arc<AtomicBool>,
) -> Result<
    (
        std::sync::mpsc::Receiver<ExternalFrame>,
        screen::BridgeHandle,
        String,
    ),
    golive_platform::PlatformError,
> {
    tokio::task::spawn_blocking(move || {
        screen::start_capture_for_with_cancel(kind, &id, profile, live, cancel)
    })
    .await
    .map_err(|_| {
        golive_platform::PlatformError::Internal("inicialização de captura cancelada".into())
    })?
}

async fn start_capture_combo_blocking(
    screen_kind: golive_platform::SourceKind,
    screen_id: String,
    camera_id: String,
    profile: QualityProfile,
    live: Arc<Mutex<QualityProfile>>,
    cancel: Arc<AtomicBool>,
) -> Result<
    (
        std::sync::mpsc::Receiver<ExternalFrame>,
        screen::BridgeHandle,
        String,
    ),
    golive_platform::PlatformError,
> {
    tokio::task::spawn_blocking(move || {
        screen::start_capture_combo_with_cancel(
            screen_kind,
            &screen_id,
            &camera_id,
            profile,
            live,
            cancel,
        )
    })
    .await
    .map_err(|_| {
        golive_platform::PlatformError::Internal("inicialização de captura cancelada".into())
    })?
}

/// Share source selector. Screen capture arrives via the platform bridge
/// (`display:<id>` / `window:<id>`); synthetic + movie stay untouched.
/// `camera:<id>` streams a webcam alone; `combo:display:<id>+camera:<cid>`
/// (or `combo:window:…`) composites screen + webcam corner overlay into one
/// feed (single publisher, protocol-unchanged).
#[derive(Clone, Debug)]
pub enum ShareSource {
    Synthetic,
    Movie(String),
    Display(String),
    Window(String),
    Camera(String),
    Combo {
        screen: Box<ShareSource>,
        camera: String,
    },
}

pub(crate) fn initial_share_profile(
    profile: Option<QualityProfile>,
) -> Result<QualityProfile, String> {
    match profile {
        Some(profile) => {
            profile.validate().map_err(|e| format!("qualidade: {e}"))?;
            Ok(profile)
        }
        None => Ok(Quality::P720.profile()),
    }
}

pub(crate) fn window_audio_id(source: &ShareSource) -> Option<&str> {
    match source {
        ShareSource::Window(id) => Some(id.as_str()),
        ShareSource::Combo { screen, .. } => window_audio_id(screen),
        _ => None,
    }
}

impl ShareSource {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw == "synthetic" {
            Ok(Self::Synthetic)
        } else if let Some(path) = raw.strip_prefix("movie:") {
            if path.is_empty() {
                Err("movie: needs a path".into())
            } else {
                Ok(Self::Movie(path.to_owned()))
            }
        } else if let Some(id) = raw.strip_prefix("display:") {
            if id.trim().is_empty() {
                Err("display: needs an id (list sources first)".into())
            } else {
                Ok(Self::Display(id.trim().to_owned()))
            }
        } else if let Some(id) = raw.strip_prefix("window:") {
            if id.trim().is_empty() {
                Err("window: needs an id (list sources first)".into())
            } else {
                Ok(Self::Window(id.trim().to_owned()))
            }
        } else if let Some(id) = raw.strip_prefix("camera:") {
            if id.trim().is_empty() {
                Err("camera: needs an id (list sources first)".into())
            } else {
                Ok(Self::Camera(id.trim().to_owned()))
            }
        } else if let Some(rest) = raw.strip_prefix("combo:") {
            Self::parse_combo(rest)
        } else {
            Err("fonte: 'synthetic', 'movie:/caminho', 'display:<id>', 'window:<id>', 'camera:<id>' ou 'combo:display:<id>+camera:<cid>'".into())
        }
    }

    /// Parses `display:<sid>+camera:<cid>` / `window:<sid>+camera:<cid>`.
    /// The screen half reuses the single-source rules (OS handles never
    /// contain `+camera:`); anything else is a typed error, never a guess.
    fn parse_combo(rest: &str) -> Result<Self, String> {
        let (screen_part, camera_id) = rest.split_once("+camera:").ok_or_else(|| {
            "combo: use 'combo:display:<id>+camera:<cid>' ou 'combo:window:<id>+camera:<cid>'"
                .to_owned()
        })?;
        if camera_id.trim().is_empty() {
            return Err("combo: camera: needs an id (list sources first)".into());
        }
        let screen = if let Some(id) = screen_part.strip_prefix("display:") {
            if id.trim().is_empty() {
                return Err("combo: display: needs an id (list sources first)".into());
            }
            Self::Display(id.trim().to_owned())
        } else if let Some(id) = screen_part.strip_prefix("window:") {
            if id.trim().is_empty() {
                return Err("combo: window: needs an id (list sources first)".into());
            }
            Self::Window(id.trim().to_owned())
        } else {
            return Err(
                "combo: a tela é 'display:<id>' ou 'window:<id>' (synthetic/movie/camera não combinam)"
                    .into(),
            );
        };
        Ok(Self::Combo {
            screen: Box::new(screen),
            camera: camera_id.trim().to_owned(),
        })
    }
}

/// `set_quality` payload (UI lane builds it via `resolveDesired`).
/// Numerics are authoritative; `preset`, when present, must name a known
/// preset (`low|medium|high`) and is echoed for display only.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct SetQualityArgs {
    pub w: u32,
    pub h: u32,
    /// Accepts the canonical snake_case and the legacy camelCase spelling
    /// (older packaged frontends send `bitrateKbps`); both bind here so a
    /// stale UI never fails deserialization against a new backend.
    #[serde(alias = "bitrateKbps")]
    pub bitrate_kbps: u32,
    pub fps: u32,
    #[serde(default)]
    pub preset: Option<String>,
}

/// Redacted media counters observed by forward tasks (pollable fallback
/// next to push events; kinds and counts only).
#[derive(Clone, Default, Debug, serde::Serialize)]
pub struct MediaCounters {
    pub connected: bool,
    pub frames: u64,
    pub keyframes: u64,
    pub keyframes_seen: bool,
    /// Frames actually presented in native windows (acks from helpers).
    /// Distinct from `frames` (decoded): this is the presentation evidence.
    pub presented: u64,
    /// Per-link transmission stats (one entry per watched member with a
    /// native window). Consumed by the future UI lane; empty when idle.
    #[serde(default)]
    pub links: Vec<video::LinkStats>,
    /// Effective share quality (authoritative snapshot for the UI lane).
    /// `None` when not sharing. Generation bumps async via `media-event`.
    #[serde(default)]
    pub effective: Option<EffectiveQuality>,
    /// Live encode backend (`videotoolbox`/`nvenc`/`openh264`) for the UI badge
    /// and diagnostics. First publisher reporting wins; `None` until the
    /// encode thread finishes its first build. Read on snapshot/event —
    /// never polled.
    #[serde(default)]
    pub backend: Option<String>,
    /// Why the software fallback, when `backend` is `openh264`.
    /// Triaged in-app (deterministic, no probe access needed): test hook,
    /// platform without VideoToolbox, or a failed probe (details in the
    /// session log). `None` for hardware or when there is no backend yet.
    #[serde(default)]
    pub backend_note: Option<String>,
    /// Live guarded media links bound to an attributed direct peer
    /// (publishers + presented viewers with `direct_peer` set). Redacted
    /// route evidence for tests/diagnostics: counts only, never addresses.
    /// Central rooms always report 0.
    #[serde(default)]
    pub guarded: u64,
    /// Received gathering-complete envelopes (trickle closure per link,
    /// both roles, all codecs). Redacted count only; reset with the frame
    /// counters on unwatch/leave.
    #[serde(default)]
    pub ice_complete: u64,
}

/// Fallback reason for the UI badge. Deterministic triage from facts the
/// app owns (no probe access needed): test hook, platform, else the probe
/// itself failed (exact status lives in the session log). Pure + tested.
pub fn backend_note_for(backend: Option<&str>) -> Option<String> {
    match backend {
        None | Some("videotoolbox") | Some("nvenc") | Some("qsv") | Some("amf") | Some("mfhw") => {
            None
        }
        Some("openh264") => Some(if cfg!(target_os = "windows") {
            if std::env::var_os("GOLIVE_DISABLE_HW").is_some() {
                "hardware desabilitado (GOLIVE_DISABLE_HW)".to_owned()
            } else {
                "NVENC indisponível — usando OpenH264 (software)".to_owned()
            }
        } else if cfg!(not(target_os = "macos")) {
            "sem aceleração de hardware nesta plataforma".to_owned()
        } else if std::env::var_os("GOLIVE_DISABLE_HW").is_some() {
            "hardware desabilitado (GOLIVE_DISABLE_HW)".to_owned()
        } else {
            "probe de hardware falhou — ver log de sessão".to_owned()
        }),
        Some(_) => None,
    }
}

/// Effective share quality: the last profile accepted by `set_quality`
/// (or the `start_share` default) plus the encode generation fence.
/// Generation counts APPLIED reconfigs (rollbacks included) and arrives
/// async — see the `quality` media-event.
///
/// Note: odd requested dims are accepted and floored to even inside the
/// encoder (see `normalize_dims`) — the stored profile echoes the request.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct EffectiveQuality {
    pub profile: QualityProfile,
    pub generation: u64,
}
/// Roster member in the exact `RoomMember {id, nickname, master, share}`
/// shape the UI consumes. Same mapping `pump` uses for the roster
/// signal-event (`pump.rs` `Incoming::Roster`): fields copied verbatim from
/// the stored `signal.roster()` entries — no derivation from the owner
/// snapshot or links anywhere.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RosterMember {
    pub id: String,
    pub nickname: String,
    pub master: bool,
    pub share: bool,
}

/// Share-modal thumbnail (lazy one-shot pull, never polled). Always
/// succeeds at the command boundary: capture failures (denial, gone
/// source, encode) come back as a null `data_url` — the modal lists
/// sources regardless. Never carries titles or pixels except inside the
/// data URL itself.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SourcePreview {
    pub data_url: Option<String>,
    pub w: u32,
    pub h: u32,
}

/// Wire ids as decimal strings (adopted from envelopes, never logged).
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct WireIds {
    pub session: String,
    pub share: String,
    pub link: String,
    pub attempt: String,
}

/// Resolved share source: playable video (+ capture bridge when the OS
/// had to be opened). Built by [`AppState::resolve_share_source`] at the
/// share gesture; the peer connection is built separately (central template
/// immediately, direct rooms only on first attributed watch).
struct ResolvedShare {
    video: VideoSource,
    bridge: Option<screen::BridgeHandle>,
}

/// Staged direct-room share source: the resolved capture/bridge (or
/// synthetic/movie direct source) held without any peer connection until
/// the first attributed watch builds the guarded publisher. Preflight and
/// the OS gesture stay at share time; the PC waits for attribution.
struct StagedDirect {
    video: VideoSource,
    bridge: Option<screen::BridgeHandle>,
}

/// Per-room network mode, retained for BOTH host and guest. Server
/// ownership (`p2p_host.is_some()`) is a separate fact: only the host runs
/// the WSS acceptor, but guests in the same room are direct too. (Prior
/// gate finding: gating media on host ownership silently gave guests
/// CENTRAL ICE despite their WSS signaling.) Direct carries the selected
/// route; central carries nothing. Reset to Central on leave.
#[derive(Clone)]
pub(crate) enum RoomMode {
    Central,
    Direct { route: PrivateRoute },
}

/// One queued remote candidate with its full wire identity: the exact link
/// attempt, the attributed peer IP, and the intended recipient. Drains only
/// on the exact attempt after offer/answer; duplicates are ignored; a new
/// attempt rebuilds its guard instead of reusing stale entries.
///
/// Queue capacity is bounded per link ([`MAX_PENDING_CANDIDATES`]);
/// see `queue_pending`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCandidate {
    pub candidate: String,
    pub wire: WireIds,
    pub ip: Option<IpAddr>,
    pub from: String,
    pub to: String,
}

/// Maximum queued early candidates per link. Trickle bursts are small;
/// beyond the cap the oldest entry is evicted (bounded memory, newest win).
pub const MAX_PENDING_CANDIDATES: usize = 64;

/// One host link: its own PeerConnection + fences + trickle queue.
pub struct PublishSession {
    pub publisher: Arc<tokio::sync::Mutex<Publisher>>,
    pub owner_fence: Fence,
    pub wire: WireIds,
    pub remote_ready: bool,
    pub pending_remote: Vec<PendingCandidate>,
    /// Host-observed source of the watcher (direct P2P rooms only), bound
    /// into the guarded route at build. `None` on central rooms and until
    /// the first attributed watch on direct rooms. A changed IP on re-watch
    /// refuses the link (fail closed) instead of reusing a stale guard.
    pub direct_peer: Option<IpAddr>,
    /// Sole capture bridge for this shared encoder (Display/Window only).
    /// One live session holds it; unwatch transfers ownership to a survivor.
    /// The last session stops it; a later watch starts a fresh source.
    pub bridge: Option<screen::BridgeHandle>,
}

/// Explicit PyroWave video source recorded at the share gesture (direct
/// rooms only, macOS only). Synthetic plus explicit display/window capture;
/// no audio, no H264. The first attributed watch builds the single guarded
/// bridge publisher; output shape and codec stay module-fixed (640x360@30).
#[cfg(feature = "pyrowave-experimental")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PyroVideoSource {
    Synthetic,
    Display(String),
    Window(String),
    /// Test/private in-process CPU-I420 source (never user-facing: the Tauri
    /// command refuses this spelling and capabilities never advertise it).
    /// Lets headless tests drive the production watch/feed branch with
    /// captured-style frames at non-fixed dims without OS permission.
    /// `finite` bounds the frame budget for ending-source tests (the feeder
    /// thread exits afterwards, closing the receiver like a dead device).
    CaptureTest {
        w: usize,
        h: usize,
        finite: bool,
    },
}

/// Experimental PyroWave share mode (direct rooms only): the source recorded
/// at the share gesture without opening any socket. Cleared on stop/leave
/// with the publishers.
#[cfg(feature = "pyrowave-experimental")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PyroShareMode {
    pub(crate) source: PyroVideoSource,
    pub(crate) profile: golive_core::pyrowave_profile::PyrowaveProfile,
    pub(crate) profiled: bool,
}

/// Wall-clock budget for the finite (`capture-end:`) fixture: long enough
/// for guarded negotiation plus real flow through the backend before the
/// source ends like a dead device, bounded so the thread always exits.
#[cfg(feature = "pyrowave-experimental")]
const FIXTURE_END_AFTER: std::time::Duration = std::time::Duration::from_secs(15);

/// Parsed PyroWave share request: explicit native source alongside the
/// private test fixture. Display/Window carry the listed OS id; the fixture
/// carries validated even dims. Rejected kinds never reach this type.
#[cfg(feature = "pyrowave-experimental")]
#[derive(Clone, Debug, PartialEq, Eq)]
enum PyroSourceRequest {
    Synthetic,
    Display(String),
    Window(String),
    Fixture { w: usize, h: usize, finite: bool },
}

#[cfg(feature = "pyrowave-experimental")]
impl PyroSourceRequest {
    /// Stored mode descriptor for watch-time builds and re-watch rebuilds.
    fn kind(&self) -> PyroVideoSource {
        match self {
            Self::Synthetic => PyroVideoSource::Synthetic,
            Self::Display(id) => PyroVideoSource::Display(id.clone()),
            Self::Window(id) => PyroVideoSource::Window(id.clone()),
            Self::Fixture { w, h, finite } => PyroVideoSource::CaptureTest {
                w: *w,
                h: *h,
                finite: *finite,
            },
        }
    }

    /// Redacted milestone label: kind only, never ids, dims, or pixels.
    fn kind_name(&self) -> &'static str {
        match self {
            Self::Synthetic => "synthetic",
            Self::Display(_) => "display",
            Self::Window(_) => "window",
            Self::Fixture { .. } => "fixture",
        }
    }
}

/// Pure watch-time capture decision for a PyroWave (re)watch: no OS
/// contact, no allocation — the pump executes it. Synthetic needs nothing;
/// the private fixture may be rebuilt in-process (no native contact);
/// display/window consume the gesture staging ONLY — a remote path never
/// opens or reopens OS capture, and rewatch without staged capture refuses
/// closed instead of prompting.
#[cfg(feature = "pyrowave-experimental")]
pub(crate) enum PyroWatchPlan {
    Synthetic,
    ConsumeStaged,
    RebuildFixture,
    RefuseNoStage,
}

#[cfg(feature = "pyrowave-experimental")]
pub(crate) fn plan_pyrowave_watch(source: &PyroVideoSource, staged: bool) -> PyroWatchPlan {
    match source {
        PyroVideoSource::Synthetic => PyroWatchPlan::Synthetic,
        PyroVideoSource::CaptureTest { .. } => {
            if staged {
                PyroWatchPlan::ConsumeStaged
            } else {
                PyroWatchPlan::RebuildFixture
            }
        }
        PyroVideoSource::Display(_) | PyroVideoSource::Window(_) => {
            if staged {
                PyroWatchPlan::ConsumeStaged
            } else {
                PyroWatchPlan::RefuseNoStage
            }
        }
    }
}

/// Staged PyroWave capture held from the share gesture (OS permission +
/// bridge open, or the private in-process fixture) until the first
/// attributed watch consumes it into the guarded publisher. Same ownership
/// contract as the H264 staged direct source: consumed once, rebuilt on
/// re-watch, stopped with stop_share/leave.
#[cfg(feature = "pyrowave-experimental")]
pub(crate) struct PyroStagedCapture {
    pub(crate) rx: std::sync::mpsc::Receiver<ExternalFrame>,
    pub(crate) bridge: Option<screen::BridgeHandle>,
}

/// One experimental PyroWave host link: its own guarded PeerConnection +
/// fence + trickle queue, mirroring [`PublishSession`] lifecycle (same
/// room, same cleanup sites) without sharing its types. First version:
/// single watcher; a second attributed watch is refused with a typed log.
#[cfg(feature = "pyrowave-experimental")]
pub(crate) struct PyroPublishSession {
    pub publisher: Arc<tokio::sync::Mutex<pyrowave::bridge::Publisher>>,
    pub owner_fence: Fence,
    pub wire: WireIds,
    pub remote_ready: bool,
    pub pending_remote: Vec<PendingCandidate>,
    pub direct_peer: Option<IpAddr>,
    pub feed_started: bool,
    /// Capture receiver staged at the gesture (or rebuilt on re-watch),
    /// consumed once by the answer-time feed start. `None` for synthetic
    /// shares (the feed generates its own frames).
    pub capture_rx: Option<std::sync::mpsc::Receiver<ExternalFrame>>,
    /// Sole capture bridge for this link (Display/Window/fixture staging
    /// hold none for synthetic). Stopped on unwatch/stop/leave with the
    /// publisher; a later watch rebuilds a fresh source.
    pub bridge: Option<screen::BridgeHandle>,
}

/// Experimental viewer sidecar on a [`WatchSession`]: the guarded bridge
/// viewer plus its present pump. Adoption, pending queue, peer pinning and
/// teardown are the shared session's (no parallel lifecycle); only the
/// viewer object and its task differ from H264.
#[cfg(feature = "pyrowave-experimental")]
pub(crate) struct PyroWatchSlot {
    pub viewer: Option<Arc<tokio::sync::Mutex<pyrowave::bridge::Viewer>>>,
    pub task: Option<tokio::task::JoinHandle<()>>,
    pub alive: Arc<std::sync::atomic::AtomicBool>,
    pub profile: golive_core::pyrowave_profile::PyrowaveProfile,
}

pub(crate) struct WatchSession {
    /// Independent output stream; the OS mixes simultaneous watched hosts.
    playback: Option<audio::ViewerPlayback>,
    pub fence: Fence,
    pub viewer: Option<Arc<tokio::sync::Mutex<NativeViewer>>>,
    pub adopted: Option<WireIds>,
    pub alive: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub remote_ready: bool,
    pub pending_remote: Vec<PendingCandidate>,
    /// Host-attested source of the watched member (direct P2P rooms only),
    /// bound into the guarded route at build. Same fail-closed semantics as
    /// the host side: a changed IP on restart refuses instead of reusing a
    /// stale guard. `None` on central rooms.
    pub direct_peer: Option<IpAddr>,
    /// Experimental PyroWave viewer sidecar (feature only). Shares the
    /// session's adoption/pending/peer lifecycle; only the viewer object
    /// and its present task differ. Never coexists with an H264 viewer.
    #[cfg(feature = "pyrowave-experimental")]
    pub pyro: Option<PyroWatchSlot>,
}

/// True when a watch session is already being torn down (window-close
/// auto-unwatch flipped liveness; teardown queued or done). Fresh intents
/// (`alive: None`, pre-adoption) and live sessions are NOT dying: only an
/// explicit `Some(false)` counts, so a re-watch replaces exactly the
/// sessions the death path abandoned — never a live viewer. Pure.
pub(crate) fn watch_session_is_dying(session: &WatchSession) -> bool {
    session
        .alive
        .as_ref()
        .is_some_and(|flag| !flag.load(std::sync::atomic::Ordering::Acquire))
}

/// Shared shell state. Managed as `Arc<AppState>` so background tasks and
/// tests can hold it without a Tauri app.
pub struct AppState {
    inner: Mutex<Inner>,
    /// Serialize command/signal operations across awaits; media callbacks and
    /// snapshots still use only the short Inner lock, so reconfig Stats can land.
    operations: tokio::sync::Mutex<()>,
    /// Session file log (packaged verification). Disabled until `run_with`
    /// inits it from the platform log dir; silent no-op before that (and
    /// in every unit test).
    session_log: Mutex<session_log::SessionLog>,
}

/// Self-driving test plan. ONLY constructible from the `--e2e-plan` CLI
/// flag: without it the app has zero test behavior (normal UI path).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct E2ePlan {
    /// "host" or "viewer".
    pub role: String,
    /// Rendezvous base, e.g. https://together.jouymaker.com.
    pub server: String,
    /// Room password for the run (local test only).
    pub password: String,
    /// Display name for the run.
    pub nickname: String,
    /// File where the host publishes the room code.
    pub code_file: String,
    /// File where this instance reports JSON status.
    pub status_file: String,
    /// Share source selector ("synthetic" default | "movie:<path>" |
    /// "display:<id>" | "window:<id>" | "camera:<id>" |
    /// "combo:display:<id>+camera:<cid>"). Optional so existing plans keep
    /// working unchanged (absent == synthetic). The viewer ignores it.
    #[serde(default)]
    pub share: Option<String>,
    /// Optional quality for the mid-share E2E check; absent preserves 360p15.
    #[serde(default)]
    pub quality: Option<QualityProfile>,
}

impl E2ePlan {
    /// Parses `--e2e-plan '<json>'` from process args. Returns `None` when
    /// the flag is absent (normal app). Errors on malformed plan/role.
    pub fn from_args(args: impl Iterator<Item = String>) -> Result<Option<Self>, String> {
        let args: Vec<String> = args.collect();
        let Some(pos) = args.iter().position(|a| a == "--e2e-plan") else {
            return Ok(None);
        };
        let raw = args
            .get(pos + 1)
            .ok_or_else(|| "--e2e-plan needs a JSON argument".to_string())?;
        let plan: E2ePlan =
            serde_json::from_str(raw).map_err(|e| format!("bad --e2e-plan JSON: {e}"))?;
        if plan.role != "host" && plan.role != "viewer" {
            return Err("e2e plan role must be 'host' or 'viewer'".to_string());
        }
        for (name, value) in [
            ("server", &plan.server),
            ("password", &plan.password),
            ("nickname", &plan.nickname),
            ("code_file", &plan.code_file),
            ("status_file", &plan.status_file),
        ] {
            if value.trim().is_empty() {
                return Err(format!("e2e plan field '{name}' must not be empty"));
            }
        }
        if let Some(share) = plan.share.as_deref() {
            if share.trim().is_empty() {
                return Err("e2e plan field 'share' must not be empty".to_string());
            }
            // Early rejection: the host passes this straight to start_share,
            // so a typo here must fail at plan parse, not mid-run.
            ShareSource::parse(share).map_err(|e| format!("e2e plan field 'share': {e}"))?;
        }
        if let Some(quality) = plan.quality {
            quality
                .validate()
                .map_err(|e| format!("e2e quality: {e}"))?;
        }
        Ok(Some(plan))
    }
}

/// Info returned by `p2p_start_host` (also the `api.ts` `P2pHostInfo`
/// shape: `bindIp`/`invite` are camelCase on the wire for the banner).
/// The UI exclusively uses `invite` (a `gdvpn1.` string for exactly the
/// bound address + actual port); `room`/`port`/`bind_ip` are informational.
/// No raw addresses or `ws://` URLs are advertised anymore (WSS only).
#[derive(Clone, serde::Serialize)]
pub struct P2pHostInfo {
    pub room: String,
    pub port: u16,
    #[serde(rename = "bindIp")]
    pub bind_ip: String,
    pub invite: String,
    #[serde(rename = "shortCode")]
    pub short_code: String,
    /// Actual bound literal endpoint for independent IP + code sharing.
    pub endpoint: String,
}

impl std::fmt::Debug for P2pHostInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("P2pHostInfo")
            .field("room", &self.room)
            .field("bind_ip", &self.bind_ip)
            .field("invite", &"[redacted]")
            .field("short_code", &"[redacted]")
            .field("endpoint", &"[redacted]")
            .finish_non_exhaustive()
    }
}

/// Codec choices exposed to clients without activating an unavailable path.
#[derive(Clone, Debug, serde::Serialize)]
pub struct VideoCodecCapabilities {
    pub h264: bool,
    pub pyrowave: bool,
    pub pyrowave_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pyrowave_profiles: Option<Vec<PyrowaveProfileDto>>,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize)]
pub struct PyrowaveProfileDto {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// Live P2P host server owned by the state. Dropped only via
/// [`AppState::take_p2p_host`] (graceful server shutdown), never by going
/// out of scope. No beacon/discovery tasks exist in exact-bind mode.
#[allow(dead_code)]
pub struct P2pHostHandle {
    room: String,
    port: u16,
    bind_ip: String,
    server: Option<p2p_host::HostServer>,
}

impl P2pHostHandle {
    fn shutdown(mut self) {
        if let Some(server) = self.server.take() {
            server.stop();
        }
    }
}

struct Inner {
    desktop: Option<AppHandle>,
    players: HashMap<String, player::Surface>,
    player_mute_all: bool,
    server_base: String,
    owner: Owner,
    signal: Option<SignalClient>,
    publishers: HashMap<String, PublishSession>,
    viewers: HashMap<String, WatchSession>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Present only when launched with `--e2e-plan`. Gates every test-only
    /// command; the normal UI path never sees it.
    e2e_plan: Option<E2ePlan>,
    /// Stored share source descriptor (set at start_share, cleared on
    /// stop/leave). Lets late watches (re-watch after unwatch, a second
    /// concurrent peer) build a FRESH publisher + bridge instead of reusing
    /// the single-shot idle template. Kind + id/path only — never titles,
    /// pixels, or tokens.
    share_source: Option<ShareSource>,
    /// Per-room network mode (see [`RoomMode`]): Central for rendezvous
    /// rooms, Direct with the selected route for P2P rooms — for BOTH host
    /// and guest. Server ownership (`p2p_host`) is tracked separately.
    room_mode: RoomMode,
    /// Staged direct-room share (P2P only): resolved source + capture bridge
    /// held from the share gesture until the first watch builds the guarded
    /// publisher. No placeholder PC exists in this state (a guarded PC
    /// cannot be built before the first attributed watcher). `None` on
    /// central rooms and after the first watch consumes it.
    staged_direct: Option<StagedDirect>,
    /// Backend-observed media counters (forward tasks bump these).
    media_counters: MediaCounters,
    /// One native video window (+ its latest-only feed) per watched member.
    /// N links mean N independent windows; a dead helper fails one link.
    video_windows: HashMap<String, video::VideoWindow>,
    video_feeds: HashMap<String, video::FramePush>,
    /// Per-link present-window sequence, assigned at every spawn and logged
    /// on respawn so interleaved links stay distinguishable from one
    /// flapping link. Numeric only — never names, titles, or nicknames.
    video_seq: HashMap<String, u64>,
    /// Next present-window sequence number (starts at 1; 0 never appears).
    next_video_seq: u64,
    /// Per-link decode observations (bumped in the `on_frame` callback:
    /// decoded count + latest dims). Joined with the windows above into
    /// [`video::LinkStats`] on snapshot/emit — no polling anywhere.
    link_tracks: HashMap<String, LinkTrack>,
    /// Effective share quality (last accepted `set_quality` profile, or the
    /// `start_share` default). `None` when not sharing; generation bumps
    /// async as the encode thread applies reconfigs (see `media-event`
    /// `quality`). Cleared on stop/leave with the publishers.
    share_profile: Option<EffectiveQuality>,
    /// Live capture profile shared with the screen bridge (fps clamp +
    /// target dims, re-clamped by `set_quality` without restarting the OS
    /// stream). `None` for synthetic/movie (no bridge) and when idle.
    share_capture: Option<Arc<Mutex<QualityProfile>>>,
    /// System-audio tap + Opus fanout for the live share (Display/Window).
    audio: Option<audio::ShareAudio>,
    /// Session-log dedupe: last backend name logged + whether the ICE
    /// census line went out (log once per process, not per Stats event).
    last_logged_backend: Option<String>,
    census_logged: bool,
    /// Live modal previews by token (see `preview_start`). Own OS reads,
    /// independent from share bridges; stopped explicitly (modal close,
    /// blur, share confirm) and swept on stop_share/leave. Kind + id only.
    previews: PreviewRegistry,
    /// Stage self-view sessions by token (see `selfview_start`). Each owns
    /// its tap-forwarder stop flag; stopped explicitly (tile hide, share
    /// stop) and swept on stop_share/leave.
    selfviews: HashMap<String, SelfviewSession>,
    /// Live P2P host server (when this instance hosts a direct room).
    /// Present exactly while `p2p_start_host` is active; cleared by
    /// `p2p_stop_host`/`leave`. Central commands refuse while set.
    p2p_host: Option<P2pHostHandle>,
    /// Experimental PyroWave fixed-mode share (direct rooms only): recorded
    /// at the share gesture without opening any socket. The first
    /// attributed watch builds the single guarded bridge publisher.
    /// Cleared on stop/leave with the publishers.
    #[cfg(feature = "pyrowave-experimental")]
    pyrowave_share: Option<PyroShareMode>,
    /// Staged PyroWave capture (gesture-time OS bridge or private fixture),
    /// consumed once by the first attributed watch. `None` for synthetic
    /// shares and after consumption; rebuilts happen on re-watch.
    #[cfg(feature = "pyrowave-experimental")]
    staged_pyrowave: Option<PyroStagedCapture>,
    /// Experimental PyroWave host links, keyed by watcher like
    /// `publishers`. Same room lifecycle and cleanup sites; never shares
    /// the H264 session types. First version holds at most one link.
    #[cfg(feature = "pyrowave-experimental")]
    pyrowave_publishers: HashMap<String, PyroPublishSession>,
    /// Diagnostic gamepad owner (headless integration only): created by the
    /// explicit opt-in arm on a live H264 direct share, torn down with the
    /// share/room. Never present in default builds.
    #[cfg(feature = "gamepad-diagnostics")]
    gamepad_owner: Option<Arc<gamepad_owner::GamepadOwner>>,
    /// Recording log paired with `gamepad_owner` (diagnostic observation
    /// only; never sent anywhere).
    #[cfg(feature = "gamepad-diagnostics")]
    gamepad_record_log: Option<Arc<std::sync::Mutex<Vec<golive_core::gamepad::Action>>>>,
    /// Diagnostic viewer opt-in for gamepad channels. Set explicitly before
    /// the offer is answered; central rooms, browsers and PyroWave shares
    /// never set it.
    #[cfg(feature = "gamepad-diagnostics")]
    gamepad_diag_viewer: bool,
    /// Per-host viewer input sequence numbers for diagnostic snapshots.
    /// Removed on unwatch/leave with the session.
    #[cfg(feature = "gamepad-diagnostics")]
    gamepad_viewer_seq: HashMap<String, u64>,
    /// Production gamepad owner with a provisioned native sink (never the
    /// diagnostic recording sink). `None` until explicit provisioning, which
    /// refuses unless the capability probe passes. Torn down with the share
    /// and room like the diagnostic owner, but never mixed with it.
    #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
    provisioned_gamepad: Option<Arc<gamepad_owner::GamepadOwner>>,
    /// Per-host viewer input sequence numbers for the production seam.
    /// Separate from the diagnostic counter so the lanes never share
    /// sequence space. Removed on unwatch, cleared on leave.
    #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
    gamepad_control_seq: HashMap<String, u64>,
    /// Production viewer opt-in for gamepad channel attach at answer time.
    /// Transport only: attaches channels but grants nothing and actuates
    /// nothing — sends still require a host grant on a provisioned owner.
    #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
    gamepad_control_viewer: bool,
}

enum GuestTls {
    Invite(RoomInvite),
    ShortCode(RoomShortCode),
}

/// One stage self-view session: owns the tap-forwarder stop flag so
/// `selfview_stop` joins promptly instead of stranding a thread in `recv`.
struct SelfviewSession {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct PendingPreview {
    cancel: Arc<AtomicBool>,
}

struct ActivePreview {
    cancel: Arc<AtomicBool>,
    handle: screen::PreviewHandle,
}

#[derive(Default)]
struct PreviewRegistry {
    pending: HashMap<String, PendingPreview>,
    active: HashMap<String, ActivePreview>,
}

impl PreviewRegistry {
    fn register(&mut self, token: String, cancel: Arc<AtomicBool>) -> bool {
        if self.pending.contains_key(&token) || self.active.contains_key(&token) {
            return false;
        }
        self.pending.insert(token, PendingPreview { cancel });
        true
    }

    fn promote(
        &mut self,
        token: &str,
        cancel: &Arc<AtomicBool>,
        handle: screen::PreviewHandle,
    ) -> Result<(), screen::PreviewHandle> {
        let is_current = self
            .pending
            .get(token)
            .map(|pending| Arc::ptr_eq(&pending.cancel, cancel))
            .unwrap_or(false);
        if !is_current || cancel.load(Ordering::Acquire) {
            return Err(handle);
        }
        self.pending.remove(token);
        self.active.insert(
            token.to_owned(),
            ActivePreview {
                cancel: Arc::clone(cancel),
                handle,
            },
        );
        Ok(())
    }

    fn remove_pending(&mut self, token: &str, cancel: &Arc<AtomicBool>) {
        if self
            .pending
            .get(token)
            .map(|pending| Arc::ptr_eq(&pending.cancel, cancel))
            .unwrap_or(false)
        {
            self.pending.remove(token);
        }
    }

    fn is_pending(&self, token: &str, cancel: &Arc<AtomicBool>) -> bool {
        !cancel.load(Ordering::Acquire)
            && self
                .pending
                .get(token)
                .map(|pending| Arc::ptr_eq(&pending.cancel, cancel))
                .unwrap_or(false)
    }

    fn take(&mut self, token: &str) -> Option<screen::PreviewHandle> {
        if let Some(pending) = self.pending.remove(token) {
            pending.cancel.store(true, Ordering::Release);
        }
        self.active.remove(token).map(|entry| {
            entry.cancel.store(true, Ordering::Release);
            entry.handle
        })
    }

    fn is_active(&self, token: &str, cancel: &Arc<AtomicBool>) -> bool {
        self.active
            .get(token)
            .map(|active| Arc::ptr_eq(&active.cancel, cancel) && !cancel.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    fn sweep(&mut self) -> Vec<screen::PreviewHandle> {
        for (_, pending) in self.pending.drain() {
            pending.cancel.store(true, Ordering::Release);
        }
        self.active
            .drain()
            .map(|(_, active)| {
                active.cancel.store(true, Ordering::Release);
                active.handle
            })
            .collect()
    }
}

impl SelfviewSession {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Decode-side observation for one watched member.
#[derive(Clone, Debug, Default)]
pub struct LinkTrack {
    pub title: String,
    pub decoded: u64,
    pub w: u32,
    pub h: u32,
}

/// Replacement gap: how long a self-view forwarder waits for the NEW bridge
/// after its feed disconnects (stop-first restarts, rewatch rebuilds) before
/// concluding the share ended. Stop-responsive slices; the sweep ends it
/// immediately on share stop.
const SELFVIEW_REATTACH_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// Self-view feed poll budget: the tile idles here, stop-responsive.
const SELFVIEW_RECV_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

/// Packs one tap frame as GLP2/format-1 (contiguous I420, player-compatible).
/// `None` on odd dims or bad length — the forwarder skips the frame instead
/// of breaking the tile (the frontend rejects odd dims the same way).
fn pack_selfview_frame(frame: &golive_core::media::I420Frame, seq: u32) -> Option<Vec<u8>> {
    if frame.w < 2 || frame.h < 2 || frame.w % 2 != 0 || frame.h % 2 != 0 {
        return None;
    }
    if frame.data.len() != frame.w * frame.h * 3 / 2 {
        return None;
    }
    let mut bytes = Vec::with_capacity(20 + frame.data.len());
    bytes.extend_from_slice(b"GLP2");
    bytes.extend_from_slice(&seq.to_le_bytes());
    bytes.extend_from_slice(&(frame.w as u32).to_le_bytes());
    bytes.extend_from_slice(&(frame.h as u32).to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&frame.data);
    Some(bytes)
}

/// Stage self-view forwarder: drains the current tap feed, surviving bridge
/// replacement without frontend action. On feed disconnect it re-resolves the
/// live bridge's tap (`reattach`; `None` = no share) — immediately, then
/// across `grace` while the share restarts — and only ends when no bridge
/// comes back, `stop` fires, or `send` fails. Sequence numbers continue
/// across reattachment (one tile stream, never restarted).
fn forward_selfview(
    mut feed: std::sync::mpsc::Receiver<golive_core::media::I420Frame>,
    stop: &AtomicBool,
    grace: std::time::Duration,
    reattach: &mut dyn FnMut() -> Option<std::sync::mpsc::Receiver<golive_core::media::I420Frame>>,
    send: &mut dyn FnMut(Vec<u8>) -> bool,
) {
    let mut seq = 0u32;
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match feed.recv_timeout(SELFVIEW_RECV_BUDGET) {
            Ok(frame) => {
                if let Some(bytes) = pack_selfview_frame(&frame, seq) {
                    seq = seq.wrapping_add(1);
                    if !send(bytes) {
                        return;
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // Bridge replaced (restart/rebuild) or share ended: give the
                // new bridge its grace, stop-responsive, then conclude.
                let deadline = std::time::Instant::now() + grace;
                let mut replacement = reattach();
                while replacement.is_none() {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    if std::time::Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    replacement = reattach();
                }
                feed = replacement.expect("reattach just resolved");
            }
        }
    }
}

impl AppState {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                desktop: None,
                players: HashMap::new(),
                player_mute_all: false,
                server_base: DEFAULT_SERVER.to_owned(),
                owner: Owner::new(),
                signal: None,
                publishers: HashMap::new(),
                viewers: HashMap::new(),
                tasks: Vec::new(),
                e2e_plan: None,
                media_counters: MediaCounters::default(),
                video_windows: HashMap::new(),
                video_feeds: HashMap::new(),
                video_seq: HashMap::new(),
                next_video_seq: 1,
                link_tracks: HashMap::new(),
                share_profile: None,
                share_capture: None,
                audio: None,
                last_logged_backend: None,
                census_logged: false,
                share_source: None,
                room_mode: RoomMode::Central,
                staged_direct: None,
                previews: PreviewRegistry::default(),
                selfviews: HashMap::new(),
                p2p_host: None,
                #[cfg(feature = "pyrowave-experimental")]
                pyrowave_share: None,
                #[cfg(feature = "pyrowave-experimental")]
                staged_pyrowave: None,
                #[cfg(feature = "pyrowave-experimental")]
                pyrowave_publishers: HashMap::new(),
                #[cfg(feature = "gamepad-diagnostics")]
                gamepad_owner: None,
                #[cfg(feature = "gamepad-diagnostics")]
                gamepad_record_log: None,
                #[cfg(feature = "gamepad-diagnostics")]
                gamepad_diag_viewer: false,
                #[cfg(feature = "gamepad-diagnostics")]
                gamepad_viewer_seq: HashMap::new(),
                #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
                provisioned_gamepad: None,
                #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
                gamepad_control_seq: HashMap::new(),
                #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
                gamepad_control_viewer: false,
            }),
            session_log: Mutex::new(session_log::SessionLog::disabled()),
            operations: tokio::sync::Mutex::new(()),
        }
    }

    /// Installs the session file log (called once from `run_with` setup).
    pub fn set_session_log(&self, log: session_log::SessionLog) {
        if let Ok(mut slot) = self.session_log.lock() {
            *slot = log;
        }
    }

    /// One redacted milestone line (no-op until `set_session_log`).
    pub fn session_log(&self, line: String) {
        if let Ok(guard) = self.session_log.lock() {
            guard.log(&line);
        }
    }

    /// Installs the self-driving plan (called once at startup from CLI args).
    pub fn set_e2e_plan(&self, plan: E2ePlan) -> Result<(), String> {
        self.inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?
            .e2e_plan = Some(plan);
        Ok(())
    }

    fn require_e2e_plan(&self) -> Result<E2ePlan, String> {
        self.inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?
            .e2e_plan
            .clone()
            .ok_or_else(|| "e2e not active".to_string())
    }

    /// Sets the rendezvous base URL (`http(s)://host:port`). Validated.
    pub fn set_server(&self, base: &str) -> Result<String, String> {
        let base = base.trim().trim_end_matches('/').to_owned();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err("server must start with http:// or https://".into());
        }
        if base.len() > 256 {
            return Err("server URL too long".into());
        }
        self.inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?
            .server_base = base.clone();
        Ok(base)
    }

    fn base(&self) -> Result<String, String> {
        self.inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())
            .map(|inner| inner.server_base.clone())
    }

    /// Creates a room on the rendezvous and starts the signal pump.
    /// Returns the room code (not a secret).
    pub async fn create_room(
        self: &Arc<Self>,
        app: Option<AppHandle>,
        nickname: &str,
        password: &str,
    ) -> Result<String, String> {
        let _operation = self.operations.lock().await;
        if self.p2p_host_active() {
            return Err("host P2P ativo (p2p_stop_host antes)".into());
        }
        let base = self.base()?;
        let join = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.owner.begin_join().map_err(redact_owner)?
        };
        let mut signal = match SignalClient::create_room(&base, nickname, password, false) {
            Ok(signal) => signal,
            Err(e) => {
                self.abort_join_fence(&join);
                return Err(format!("create room: {e}"));
            }
        };
        let code = signal.code().to_owned();
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if let Err(e) = inner.owner.complete_opened(&join).map_err(redact_owner) {
                drop(inner);
                signal.leave();
                signal.shutdown();
                self.abort_join_fence(&join);
                return Err(e);
            }
            inner.signal = Some(signal);
            inner.room_mode = RoomMode::Central;
            // Test-only handoff: publish the room code where the plan says,
            // so a second self-driven instance can join without humans.
            if let Some(plan) = inner.e2e_plan.clone() {
                if let Some(parent) = std::path::Path::new(&plan.code_file).parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                }
                let _ = std::fs::write(&plan.code_file, &code);
            }
            inner.tasks.push(pump::spawn_pump(Arc::clone(self), app));
        }
        Ok(code)
    }

    /// Joins a room by code. Returns our member id (not a secret).
    pub async fn join_room(
        self: &Arc<Self>,
        app: Option<AppHandle>,
        code: &str,
        nickname: &str,
        password: &str,
    ) -> Result<String, String> {
        let _operation = self.operations.lock().await;
        if self.p2p_host_active() {
            return Err("host P2P ativo (p2p_stop_host antes)".into());
        }
        let base = self.base()?;
        let join = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.owner.begin_join().map_err(redact_owner)?
        };
        let mut signal = match SignalClient::join_room(&base, code, nickname, password) {
            Ok(signal) => signal,
            Err(e) => {
                self.abort_join_fence(&join);
                return Err(format!("join room: {e}"));
            }
        };
        let member_id = signal.member_id().to_owned();
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if let Err(e) = inner.owner.complete_opened(&join).map_err(redact_owner) {
                drop(inner);
                signal.leave();
                signal.shutdown();
                self.abort_join_fence(&join);
                return Err(e);
            }
            inner.signal = Some(signal);
            inner.room_mode = RoomMode::Central;
            inner.tasks.push(pump::spawn_pump(Arc::clone(self), app));
        }
        Ok(member_id)
    }

    fn abort_join_fence(&self, fence: &golive_core::owner::Fence) {
        if let Ok(inner) = self.inner.lock() {
            let _ = inner.owner.abort_join(fence);
        }
    }

    // -- P2P direct rooms (host = local signaling server) ------------------

    fn p2p_host_active(&self) -> bool {
        self.inner
            .lock()
            .map(|inner| inner.p2p_host.is_some())
            .unwrap_or(false)
    }

    /// Crate-visible direct-room check for the pump's attribution gates.
    /// Keyed on the retained per-room mode — NOT on server ownership — so
    /// guests in a direct room also take the guarded path (central rooms
    /// never consult it).
    pub(crate) fn in_direct_room(&self) -> bool {
        self.inner
            .lock()
            .map(|inner| matches!(inner.room_mode, RoomMode::Direct { .. }))
            .unwrap_or(false)
    }

    fn in_any_room(&self) -> bool {
        self.inner
            .lock()
            .map(|inner| inner.signal.is_some() || inner.p2p_host.is_some())
            .unwrap_or(false)
    }

    fn take_p2p_host(&self) -> Option<P2pHostHandle> {
        self.inner.lock().ok()?.p2p_host.take()
    }

    /// Starts a P2P room as host on the EXACT interface `bind_ip` (a literal
    /// IPv4 unicast; `127.0.0.1` is the loopback test path): ephemeral
    /// per-room TLS identity is minted, the WSS server binds, the invite is
    /// minted for the bound address, and the host self-joins through the
    /// same invite path as guests (same pump as central). No beacon, no
    /// discovery side-effects. Returns the invite + actual bound port.
    pub async fn p2p_start_host(
        self: &Arc<Self>,
        bind_ip: &str,
        nickname: &str,
        room_name: Option<String>,
        password: &str,
    ) -> Result<P2pHostInfo, String> {
        self.p2p_start_host_on_port(
            bind_ip,
            nickname,
            room_name,
            password,
            p2p_host::DEFAULT_P2P_PORT,
            None,
        )
        .await
    }

    async fn p2p_start_host_on_port(
        self: &Arc<Self>,
        bind_ip: &str,
        nickname: &str,
        room_name: Option<String>,
        password: &str,
        port: u16,
        app: Option<AppHandle>,
    ) -> Result<P2pHostInfo, String> {
        let bind_ip = p2p_host::validate_bind_ip(bind_ip)?;
        let nickname = p2p_host::validate_nickname(nickname)?;
        p2p_host::validate_password(password)?;
        let room_name = p2p_host::normalize_room_name(room_name.as_deref())?;
        let _operation = self.operations.lock().await;
        if self.in_any_room() {
            return Err("já está numa sala (saia primeiro)".into());
        }
        // Trust + route BEFORE the join fence: select the local route for
        // the bind address now (typed error, no socket yet), so every later
        // failure rolls back a fenced join instead of wedging the session.
        let route =
            PrivateRoute::for_local(bind_ip).map_err(|_| "p2p: sem rota local".to_string())?;
        let join = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.owner.begin_join().map_err(redact_owner)?
        };
        let room = room_name.unwrap_or_else(p2p_host::generate_room_code);
        // Hash off the async worker (argon2id is deliberately expensive).
        let password_owned = password.to_owned();
        let password_hash =
            tokio::task::spawn_blocking(move || p2p_host::hash_password(&password_owned))
                .await
                .map_err(|e| format!("p2p host: {e}"))??;
        let server = match p2p_host::start_server(&room, &password_hash, bind_ip, port).await {
            Ok(server) => server,
            Err(e) => {
                self.abort_join_fence(&join);
                return Err(e);
            }
        };
        let bound_port = server.port;
        let bind_text = bind_ip.to_string();
        // The host self-joins through the SAME invite path as guests (same
        // WSS + TLS trust + password channel — no loopback shortcut), PLUS
        // the one-use creator token (moved out of the server exactly once,
        // never logged, never shared): only the self-join may redeem the
        // first-master insert.
        // Captured before the move: the invite leaves with the UI, never logs.
        let invite = server.invite.clone();
        let short_code = server.short_code.clone();
        let endpoint_text = format!("{bind_text}:{bound_port}");
        let mut server = server;
        let creator_token = match server.take_creator_token() {
            Some(token) => token,
            None => {
                server.stop();
                self.abort_join_fence(&join);
                return Err("p2p host: sem credencial de criador".into());
            }
        };
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.p2p_host = Some(P2pHostHandle {
                room: room.clone(),
                port: bound_port,
                bind_ip: bind_text.clone(),
                server: Some(server),
            });
        }
        // Self-join through the invite on the SELECTED route (blocking
        // sockets: off the async worker). Route-pinned only — no ordinary
        // default-route dial. The endpoint must be on-link for the route
        // (same-interface policy, loopback explicitly allowed); after
        // connect the actual sender is revalidated against the route before
        // any password crosses. A failed create leaves no side effects: the
        // server is shut down and the join fence aborted below.
        let invite_parsed = RoomInvite::parse(&invite).map_err(|e| format!("p2p host: {e}"))?;
        let endpoint = invite_parsed.socket_addr();
        crate::private_net::check_peer_on_link(route.local_ip(), *endpoint.ip())
            .map_err(|_| "p2p host: par fora da rota".to_string())?;
        let route_ip = route.local_ip();
        let route_for_mode = route.clone();
        let nickname_owned = nickname.clone();
        let password_owned = password.to_owned();
        let joined = tokio::task::spawn_blocking(move || {
            let stream = route
                .connect(endpoint, std::time::Duration::from_secs(8))
                .map_err(|_| "p2p: sem rota direta".to_string())?;
            SignalClient::connect_direct_creator_with_stream(
                &invite_parsed,
                &nickname_owned,
                &password_owned,
                &creator_token,
                stream,
            )
            .map_err(|e| format!("p2p host: {e}"))
        })
        .await
        .map_err(|e| format!("p2p host: {e}"))?;
        let mut signal = match joined {
            Ok(signal) => signal,
            Err(e) => {
                if let Some(handle) = self.take_p2p_host() {
                    handle.shutdown();
                }
                self.abort_join_fence(&join);
                return Err(format!("p2p host: {e}"));
            }
        };
        // Prove the actual sender: the connected socket's local address must
        // be the route's address (no implicit switch underneath us).
        if signal.direct_local_addr().map(|addr| addr.ip()) != Some(std::net::IpAddr::V4(route_ip))
        {
            signal.leave();
            signal.shutdown();
            if let Some(handle) = self.take_p2p_host() {
                handle.shutdown();
            }
            self.abort_join_fence(&join);
            return Err("p2p host: rota direta inválida".into());
        }
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if let Err(e) = inner.owner.complete_opened(&join).map_err(redact_owner) {
                drop(inner);
                signal.leave();
                signal.shutdown();
                if let Some(handle) = self.take_p2p_host() {
                    handle.shutdown();
                }
                self.abort_join_fence(&join);
                return Err(e);
            }
            inner.signal = Some(signal);
            inner.room_mode = RoomMode::Direct {
                route: route_for_mode,
            };
            inner.tasks.push(pump::spawn_pump(Arc::clone(self), app));
        }
        // Redacted: never the room password, the invite, or tokens — the
        // banner shows the invite itself, the log keeps counts only.
        self.session_log(format!("p2p host start {bind_text} port={bound_port}"));
        Ok(P2pHostInfo {
            room,
            port: bound_port,
            bind_ip: bind_text,
            invite,
            short_code,
            endpoint: endpoint_text,
        })
    }

    /// Stops the P2P host server (if any) and leaves the room. Idempotent.
    /// Never touches a non-host session: with no live P2P host (central
    /// room, plain guest, or idle) this is a no-op — it must NOT `leave()`
    /// a central session. (Fixes the old take-then-leave-anyway path, which
    /// also dropped a live server handle without shutting it down.)
    pub async fn p2p_stop_host(self: &Arc<Self>) -> Result<(), String> {
        if !self.p2p_host_active() {
            return Ok(());
        }
        self.leave().await
    }

    /// Assignable bind addresses for the host picker: exact IPv4 literals
    /// with the OS interface label. Never errors, never empty (loopback
    /// test path is always last). The guest dials `bind_ip:port` by hand —
    /// no discovery side-effects here either.
    pub fn p2p_list_addresses(&self) -> Vec<p2p_host::P2pAddressInfo> {
        p2p_host::list_assignable_addresses()
    }

    /// Local address of this instance's direct WSS leg (`None` for central
    /// rooms or before joining). Redacted route evidence for tests and
    /// diagnostics: on loopback it is the advertised bind address, proving
    /// the leg went through the selected route. Never a peer address.
    pub fn p2p_direct_local(&self) -> Option<String> {
        self.inner.lock().ok().and_then(|inner| {
            inner
                .signal
                .as_ref()
                .and_then(|signal| signal.direct_local_addr())
                .map(|addr| addr.ip().to_string())
        })
    }

    /// Joins a P2P room as guest with the host's `invite` string
    /// (`gdvpn1.…`, WSS + invite-CA trust) plus the separate room password.
    /// Returns our member id (same shape as central `join_room`).
    pub async fn p2p_join_guest(
        self: &Arc<Self>,
        invite: &str,
        nickname: &str,
        password: &str,
    ) -> Result<String, String> {
        self.p2p_join_guest_with_app(invite, nickname, password, None)
            .await
    }

    async fn p2p_join_guest_with_app(
        self: &Arc<Self>,
        invite: &str,
        nickname: &str,
        password: &str,
        app: Option<AppHandle>,
    ) -> Result<String, String> {
        // Strict invite shape is enforced by the core parser (prefix, size,
        // endpoint, CA, expiry); hostnames/DNS never exist on this path.
        // Trust + route BEFORE the join fence: the invite is parsed, the
        // source route for its endpoint is selected, and the endpoint must
        // be on-link for that route (same-interface policy). Only then does
        // begin_join run; every later failure rolls the fence back.
        if invite.trim().is_empty() {
            return Err("convite vazio".into());
        }
        let invite_parsed = RoomInvite::parse(invite).map_err(|e| format!("p2p join: {e}"))?;
        let endpoint = invite_parsed.socket_addr();
        self.p2p_join_guest_endpoint_with_app(
            endpoint,
            GuestTls::Invite(invite_parsed),
            nickname,
            password,
            app,
        )
        .await
    }

    /// IP + independently delivered code join. Code parsing happens before
    /// route selection, lifecycle mutation, or any socket attempt.
    pub async fn p2p_join_guest_ip(
        self: &Arc<Self>,
        endpoint: &str,
        nickname: &str,
        password: &str,
        short_code: &str,
    ) -> Result<String, String> {
        self.p2p_join_guest_ip_with_app(endpoint, nickname, password, short_code, None)
            .await
    }

    async fn p2p_join_guest_ip_with_app(
        self: &Arc<Self>,
        endpoint: &str,
        nickname: &str,
        password: &str,
        short_code: &str,
        app: Option<AppHandle>,
    ) -> Result<String, String> {
        let code: RoomShortCode = short_code
            .parse()
            .map_err(|_| "p2p join: código inválido".to_string())?;
        let endpoint = p2p_host::parse_ip_endpoint(endpoint)?;
        self.p2p_join_guest_endpoint_with_app(
            endpoint,
            GuestTls::ShortCode(code),
            nickname,
            password,
            app,
        )
        .await
    }

    async fn p2p_join_guest_endpoint_with_app(
        self: &Arc<Self>,
        endpoint: SocketAddrV4,
        tls: GuestTls,
        nickname: &str,
        password: &str,
        app: Option<AppHandle>,
    ) -> Result<String, String> {
        let nickname = p2p_host::validate_nickname(nickname)?;
        p2p_host::validate_password(password)?;
        let route = PrivateRoute::for_remote(*endpoint.ip())
            .map_err(|_| "p2p: sem rota direta".to_string())?;
        crate::private_net::check_peer_on_link(route.local_ip(), *endpoint.ip())
            .map_err(|_| "p2p join: par fora da rota".to_string())?;
        let route_ip = route.local_ip();
        let route_for_mode = route.clone();
        let _operation = self.operations.lock().await;
        if self.in_any_room() {
            return Err("já está numa sala (saia primeiro)".into());
        }
        let join = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.owner.begin_join().map_err(redact_owner)?
        };
        let nickname_owned = nickname.clone();
        let password_owned = password.to_owned();
        // Route-pinned dial only, then the invite handshake over the
        // connected stream. No ordinary default-route socket anywhere.
        let joined = tokio::task::spawn_blocking(move || {
            let stream = route
                .connect(endpoint, std::time::Duration::from_secs(8))
                .map_err(|_| "p2p: sem rota direta".to_string())?;
            match tls {
                GuestTls::Invite(invite) => SignalClient::connect_direct_invite_with_stream(
                    &invite,
                    &nickname_owned,
                    &password_owned,
                    stream,
                ),
                GuestTls::ShortCode(code) => SignalClient::connect_direct_guest_with_stream(
                    endpoint,
                    code,
                    &nickname_owned,
                    &password_owned,
                    stream,
                ),
            }
            .map_err(|e| format!("p2p join: {e}"))
        })
        .await
        .map_err(|e| format!("p2p join: {e}"))?;
        let mut signal = match joined {
            Ok(signal) => signal,
            Err(e) => {
                self.abort_join_fence(&join);
                return Err(format!("p2p join: {e}"));
            }
        };
        // Prove the actual sender: the connected socket's local address must
        // be the selected route's address (no implicit switch underneath us).
        if signal.direct_local_addr().map(|addr| addr.ip()) != Some(std::net::IpAddr::V4(route_ip))
        {
            signal.leave();
            signal.shutdown();
            self.abort_join_fence(&join);
            return Err("p2p join: rota direta inválida".into());
        }
        let member_id = signal.member_id().to_owned();
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if let Err(e) = inner.owner.complete_opened(&join).map_err(redact_owner) {
                drop(inner);
                signal.leave();
                signal.shutdown();
                self.abort_join_fence(&join);
                return Err(e);
            }
            inner.signal = Some(signal);
            inner.room_mode = RoomMode::Direct {
                route: route_for_mode,
            };
            inner.tasks.push(pump::spawn_pump(Arc::clone(self), app));
        }
        self.session_log("p2p guest join".to_string());
        Ok(member_id)
    }

    /// Leaves the room: tasks aborted, media stopped, session closed
    /// best-effort. Idempotent. Also stops a live P2P host server (so
    /// `leave` from the UI never strands guests on a dead room).
    pub async fn leave(self: &Arc<Self>) -> Result<(), String> {
        let operation = self.operations.lock().await;
        self.leave_inner(operation).await
    }

    /// Conditional leave for the DirectTerminated path: verifies, UNDER the
    /// held operations lock, that the live session is still the expected
    /// room + member, then tears down under that SAME lock hold. A stale
    /// termination (or one racing a fresh join) is a no-op — it can never
    /// kill a new room. No reentrant locking; no pump self-abort (the
    /// caller is a detached task, never the pump itself).
    pub(crate) async fn leave_if_direct_session(
        self: &Arc<Self>,
        code: String,
        member_id: String,
    ) -> bool {
        let operation = self.operations.lock().await;
        let same = self
            .inner
            .lock()
            .map(|inner| {
                inner
                    .signal
                    .as_ref()
                    .map(|signal| (signal.code().to_owned(), signal.member_id().to_owned()))
                    == Some((code, member_id))
            })
            .unwrap_or(false);
        if !same {
            return false;
        }
        let _ = self.leave_inner(operation).await;
        true
    }

    /// Teardown body shared by [`AppState::leave`] and
    /// [`AppState::leave_if_direct_session`]. The caller holds the
    /// operations serialization; this function never re-acquires it.
    async fn leave_inner(
        self: &Arc<Self>,
        _operation: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), String> {
        self.stop_all_previews();
        self.stop_all_selfviews();
        if let Some(handle) = self.take_p2p_host() {
            handle.shutdown();
        }
        let (signal, publishers, viewers, audio, staged_bridge) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            for task in inner.tasks.drain(..) {
                task.abort();
            }
            inner.share_profile = None;
            inner.share_capture = None;
            inner.share_source = None;
            inner.room_mode = RoomMode::Central;
            #[cfg(feature = "pyrowave-experimental")]
            {
                inner.pyrowave_share = None;
            }
            let staged_bridge = inner.staged_direct.take().and_then(|staged| staged.bridge);
            for session in inner.viewers.values() {
                if let Some(alive) = session.alive.as_ref() {
                    alive.store(false, std::sync::atomic::Ordering::Release);
                }
            }
            let audio = inner.audio.take();
            (
                inner.signal.take(),
                std::mem::take(&mut inner.publishers),
                std::mem::take(&mut inner.viewers),
                audio,
                staged_bridge,
            )
        };
        #[cfg(feature = "gamepad-diagnostics")]
        let gamepad_owner = match self.inner.lock() {
            Ok(mut inner) => {
                inner.gamepad_viewer_seq.clear();
                std::mem::take(&mut inner.gamepad_owner)
            }
            Err(_) => return Err("state lock poisoned".to_string()),
        };
        #[cfg(feature = "gamepad-diagnostics")]
        if let Some(owner) = gamepad_owner {
            let _ = owner.stop().await;
        }
        #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
        let provisioned = match self.inner.lock() {
            Ok(mut inner) => {
                inner.gamepad_control_seq.clear();
                inner.gamepad_control_viewer = false;
                inner.provisioned_gamepad.take()
            }
            Err(_) => return Err("state lock poisoned".to_string()),
        };
        #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
        if let Some(owner) = provisioned {
            let _ = owner.stop().await;
        }
        #[cfg(feature = "pyrowave-experimental")]
        let pyro_publishers = match self.inner.lock() {
            Ok(mut inner) => std::mem::take(&mut inner.pyrowave_publishers),
            Err(_) => return Err("state lock poisoned".to_string()),
        };
        drop(audio);
        if let Some(mut bridge) = staged_bridge {
            bridge.stop();
        }
        #[cfg(feature = "pyrowave-experimental")]
        let staged_pyro_bridge = match self.inner.lock() {
            Ok(mut inner) => inner
                .staged_pyrowave
                .take()
                .and_then(|staged| staged.bridge),
            Err(_) => return Err("state lock poisoned".to_string()),
        };
        #[cfg(feature = "pyrowave-experimental")]
        if let Some(mut bridge) = staged_pyro_bridge {
            bridge.stop();
        }
        if let Some(mut signal) = signal {
            signal.leave();
            signal.shutdown();
        }
        for (_, mut session) in publishers {
            session.publisher.lock().await.stop().await;
            if let Some(bridge) = session.bridge.as_mut() {
                bridge.stop();
            }
        }
        #[cfg(feature = "pyrowave-experimental")]
        for (_, mut session) in pyro_publishers {
            session.publisher.lock().await.stop().await;
            if let Some(bridge) = session.bridge.as_mut() {
                bridge.stop();
            }
        }
        for (_, mut session) in viewers {
            if let Some(viewer) = session.viewer {
                viewer.lock().await.stop().await;
            }
            #[cfg(feature = "pyrowave-experimental")]
            if let Some(pyro) = session.pyro {
                pyro.alive.store(false, std::sync::atomic::Ordering::SeqCst);
                if let Some(task) = pyro.task {
                    task.abort();
                    let _ = task.await;
                }
                if let Some(viewer) = pyro.viewer {
                    viewer.lock().await.stop().await;
                }
            }
        }
        self.close_all_video_windows();
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?;
        // Best-effort close; absence of a session is not an error here.
        if let Ok(close) = inner.owner.begin_close() {
            let _ = inner.owner.complete_closed(&close);
        }
        drop(inner);
        self.session_log("leave".to_string());
        Ok(())
    }

    /// Starts sharing. One encode pipeline per watcher is created lazily on
    /// watch intents (fanout-via-shared-track is the next core refactor).
    pub async fn start_share(
        self: &Arc<Self>,
        app: Option<AppHandle>,
        source: &str,
        profile: Option<QualityProfile>,
    ) -> Result<(), String> {
        self.start_share_with_cancel(app, source, profile, Arc::new(AtomicBool::new(false)))
            .await
    }

    /// Starts an experimental PyroWave share (direct rooms only, macOS
    /// only): synthetic plus explicit display/window sources, fixed
    /// 640x360@30, video-only, one watcher, no reconfig, no fallback.
    /// Gesture-time resolution (OS permission + bridge open, or the private
    /// in-process fixture) stages the capture without opening any socket;
    /// the first attributed watch builds the single guarded bridge publisher
    /// and the answer starts the feed. Fails typed at the gesture, before
    /// any owner or network state changes.
    #[cfg(feature = "pyrowave-experimental")]
    pub async fn start_pyrowave_share(self: &Arc<Self>, source: &str) -> Result<(), String> {
        self.start_pyrowave_share_mode(
            source,
            golive_core::pyrowave_profile::PyrowaveProfile::new(
                crate::pyrowave::WIDTH,
                crate::pyrowave::HEIGHT,
                crate::pyrowave::FPS,
            )
            .expect("legacy profile is supported"),
            false,
        )
        .await
    }

    #[cfg(feature = "pyrowave-experimental")]
    pub async fn start_pyrowave_share_profile(
        self: &Arc<Self>,
        source: &str,
        profile: golive_core::pyrowave_profile::PyrowaveProfile,
    ) -> Result<(), String> {
        self.start_pyrowave_share_mode(source, profile, true).await
    }

    #[cfg(feature = "pyrowave-experimental")]
    async fn start_pyrowave_share_mode(
        self: &Arc<Self>,
        source: &str,
        profile: golive_core::pyrowave_profile::PyrowaveProfile,
        profiled: bool,
    ) -> Result<(), String> {
        let _operation = self.operations.lock().await;
        if !cfg!(target_os = "macos") {
            return Err("pyrowave experimental share is macOS only".into());
        }
        let request = Self::parse_pyrowave_source(source)?;
        if !self.in_direct_room() {
            return Err("pyrowave experimental share requires a guarded direct room".into());
        }
        {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if inner.pyrowave_share.is_some()
                || inner.share_source.is_some()
                || !inner.publishers.is_empty()
                || inner.staged_direct.is_some()
            {
                return Err("already sharing (stop_share first)".into());
            }
            if inner.signal.is_none() {
                return Err("not in a room".to_owned());
            }
        }
        // Gesture-time resolution (OS permission + bridge open, or the
        // private fixture): pre-flight, so a failure leaves no half-started
        // share behind — the owner fence moves only after this succeeds.
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cancel_guard = StartupCancelGuard::new(Arc::clone(&cancel));
        let staged = Self::resolve_pyrowave_capture(&request, profile, cancel).await?;
        let start = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if inner.signal.is_none() {
                Err("not in a room".to_owned())
            } else {
                match inner.owner.begin_share_start() {
                    Ok(start) => Ok(start),
                    Err(e) => Err(redact_owner(e)),
                }
            }
        };
        let start = match start {
            Ok(start) => start,
            Err(e) => {
                drop(staged);
                return Err(e);
            }
        };
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner
                .owner
                .complete_share_live(&start)
                .map_err(redact_owner)?;
            if let Some(signal) = inner.signal.as_ref() {
                let _ = signal.announce_share(true);
            }
            inner.pyrowave_share = Some(PyroShareMode {
                source: request.kind(),
                profile,
                profiled,
            });
            inner.staged_pyrowave = staged;
        }
        cancel_guard.disarm();
        // Milestone: source KIND only (never ids, dims, or pixels).
        if matches!(request, PyroSourceRequest::Synthetic) {
            self.session_log(format!(
                "share start pyrowave synthetic {}x{}@{}",
                profile.width(),
                profile.height(),
                profile.fps()
            ));
        } else {
            self.session_log(format!(
                "share start pyrowave kind={} {}x{}@{}",
                request.kind_name(),
                profile.width(),
                profile.height(),
                profile.fps()
            ));
        }
        Ok(())
    }

    /// Ends a PyroWave share whose staged capture is gone (exhausted device
    /// on rewatch, no staged OS source to consume): clears the mode, stops
    /// the owner share fence and announces the end, so the local UI shows
    /// not-sharing and the user can restart with a fresh explicit gesture.
    /// Sync with one short lock and no awaits — safe to call with the
    /// operations mutex already held (never recursive). Callers fail the
    /// remote path closed first (no offer on a stageless actual source).
    #[cfg(feature = "pyrowave-experimental")]
    pub(crate) fn end_pyrowave_share_exhausted(&self) {
        match self.inner.lock() {
            Ok(mut inner) => {
                if inner.pyrowave_share.take().is_none() {
                    return;
                }
                if inner.owner.snapshot().share.id.is_some() {
                    if let Ok(stop) = inner.owner.begin_share_stop() {
                        let _ = inner.owner.complete_share_stopped(&stop);
                    }
                }
                if let Some(signal) = inner.signal.as_ref() {
                    let _ = signal.announce_share(false);
                }
            }
            Err(_) => return,
        }
        self.session_log("pyrowave share ended (capture exhausted)".to_string());
    }

    /// Parses an explicit PyroWave source: `synthetic`, `display:<id>`,
    /// `window:<id>`, or the test/private `capture-test:<WxH>` /
    /// `capture-end:<WxH>` fixture spellings (the latter bounds the frame
    /// budget so the source ends like a dead device). Anything else
    /// (movie/camera/combo/empty) is refused typed with no socket opened.
    /// The fixture spellings are not user-facing: the Tauri command refuses
    /// them and capabilities never advertise them.
    #[cfg(feature = "pyrowave-experimental")]
    fn parse_pyrowave_source(source: &str) -> Result<PyroSourceRequest, String> {
        for (prefix, finite) in [("capture-test:", false), ("capture-end:", true)] {
            if let Some(dims) = source.strip_prefix(prefix) {
                let bad = || format!("pyrowave fixture is '{prefix}<even-W>x<even-H>'");
                let (w, h) = dims.split_once('x').ok_or_else(bad)?;
                let w: usize = w.parse().map_err(|_| bad())?;
                let h: usize = h.parse().map_err(|_| bad())?;
                if w < 2 || h < 2 || w > 1920 || h > 1080 || w % 2 != 0 || h % 2 != 0 {
                    return Err(format!(
                        "pyrowave fixture dims must be even, 2..=1920 x 2..=1080"
                    ));
                }
                return Ok(PyroSourceRequest::Fixture { w, h, finite });
            }
        }
        match ShareSource::parse(source)? {
            ShareSource::Synthetic => Ok(PyroSourceRequest::Synthetic),
            ShareSource::Display(id) => Ok(PyroSourceRequest::Display(id)),
            ShareSource::Window(id) => Ok(PyroSourceRequest::Window(id)),
            _ => Err(
                "pyrowave share supports 'synthetic', 'display:<id>' or 'window:<id>' only".into(),
            ),
        }
    }

    /// Rewatch capture rebuild (in-process only — never a background OS
    /// surprise). Synthetic needs nothing; the private fixture respawns its
    /// in-process source. Display/window return `None` by construction: a
    /// remote path never opens or reopens OS capture, only the gesture-time
    /// staging is ever consumed (see [`plan_pyrowave_watch`]).
    #[cfg(feature = "pyrowave-experimental")]
    pub(crate) async fn build_pyrowave_capture(
        source: &PyroVideoSource,
        profile: golive_core::pyrowave_profile::PyrowaveProfile,
    ) -> Option<PyroStagedCapture> {
        match source {
            PyroVideoSource::Synthetic => None,
            // Privacy: no remote reopen of OS capture, ever.
            PyroVideoSource::Display(_) | PyroVideoSource::Window(_) => None,
            PyroVideoSource::CaptureTest { w, h, finite } => Some(PyroStagedCapture {
                rx: Self::spawn_pyrowave_fixture_frames(*w, *h, *finite, profile.fps()),
                bridge: None,
            }),
        }
    }

    /// Gesture-time capture resolution for a fresh share (same constructor
    /// as the rewatch rebuild above, on the caller's cancel token).
    #[cfg(feature = "pyrowave-experimental")]
    async fn resolve_pyrowave_capture(
        request: &PyroSourceRequest,
        pyro_profile: golive_core::pyrowave_profile::PyrowaveProfile,
        cancel: Arc<AtomicBool>,
    ) -> Result<Option<PyroStagedCapture>, String> {
        match request {
            PyroSourceRequest::Synthetic => Ok(None),
            PyroSourceRequest::Display(id) | PyroSourceRequest::Window(id) => {
                let kind = if matches!(request, PyroSourceRequest::Display(_)) {
                    golive_platform::SourceKind::Display
                } else {
                    golive_platform::SourceKind::Window
                };
                let id = id.clone();
                let profile = QualityProfile {
                    w: pyro_profile.width(),
                    h: pyro_profile.height(),
                    bitrate_kbps: 2000,
                    fps: pyro_profile.fps(),
                };
                let live = Arc::new(Mutex::new(profile));
                let built = tokio::task::spawn_blocking(move || {
                    screen::start_capture_cpu_i420_for_with_cancel(kind, &id, profile, live, cancel)
                })
                .await
                .map_err(|e| format!("pyrowave capture: {e}"))?
                .map_err(|e| format!("pyrowave capture: {e}"))?;
                Ok(Some(PyroStagedCapture {
                    rx: built.0,
                    bridge: Some(built.1),
                }))
            }
            PyroSourceRequest::Fixture { w, h, finite } => Ok(Some(PyroStagedCapture {
                rx: Self::spawn_pyrowave_fixture_frames(*w, *h, *finite, pyro_profile.fps()),
                bridge: None,
            })),
        }
    }

    /// Private in-process CPU-I420 source at fixture dims: 30fps changing
    /// non-black frames (gradient + moving block + per-frame counter bar),
    /// latest-only bounded delivery, no OS contact. The feeder drains the
    /// newest frame per tick; a full queue drops (never blocks); the thread
    /// exits once the receiver is gone (unwatch/stop/leave/rebuild), or
    /// after the wall-clock budget when `finite` (the drop reads as a dead
    /// device downstream).
    #[cfg(feature = "pyrowave-experimental")]
    fn spawn_pyrowave_fixture_frames(
        w: usize,
        h: usize,
        finite: bool,
        fps: u32,
    ) -> std::sync::mpsc::Receiver<ExternalFrame> {
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        let _ = std::thread::Builder::new()
            .name("golive-pyro-fixture".into())
            .spawn(move || {
                let mut n: u64 = 0;
                let tick = std::time::Duration::from_micros(1_000_000 / fps as u64);
                let end = finite.then(|| {
                    std::time::Instant::now()
                        .checked_add(FIXTURE_END_AFTER)
                        .expect("fixture budget fits in Instant")
                });
                loop {
                    if end.is_some_and(|end| std::time::Instant::now() >= end) {
                        break;
                    }
                    let frame = Self::pyrowave_fixture_frame(w, h, n);
                    n = n.wrapping_add(1);
                    match tx.try_send(ExternalFrame::Cpu(frame)) {
                        Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                    }
                    std::thread::sleep(tick);
                }
            });
        rx
    }

    /// One captured-style CPU-I420 frame: luma gradient, a moving bright
    /// block, and a bottom counter bar changing every frame; flat neutral
    /// chroma. Deliberately at fixture (non-fixed) dims so the feed proves
    /// the letterbox fit into the exact 640x360 output.
    #[cfg(feature = "pyrowave-experimental")]
    fn pyrowave_fixture_frame(w: usize, h: usize, n: u64) -> golive_core::media::I420Frame {
        let y_len = w * h;
        let mut data = vec![0u8; y_len * 3 / 2];
        let shift = (n.wrapping_mul(7) % 48) as u8;
        for (row, chunk) in data[..y_len].chunks_mut(w).enumerate() {
            for (col, pixel) in chunk.iter_mut().enumerate() {
                *pixel = 32u8
                    .saturating_add((col * 160 / w.max(1)) as u8)
                    .saturating_add((row * 32 / h.max(1)) as u8)
                    .saturating_add(shift)
                    .min(208);
            }
        }
        let size = 40.min(w / 4).min(h / 4).max(8).min(w).min(h);
        let x = ((n * 8) % (w - size).max(1) as u64) as usize;
        let yy = ((n * 5) % (h - size).max(1) as u64) as usize;
        for row in yy..(yy + size).min(h) {
            for col in x..(x + size).min(w) {
                data[row * w + col] = 235;
            }
        }
        let bar_h = 10.min(h / 8).max(6).min(h);
        for (b, chunk) in data[(h - bar_h) * w..y_len]
            .chunks_mut((w / 32).max(1))
            .enumerate()
        {
            let v = if (n >> (b % 16)) & 1 == 1 { 200 } else { 60 };
            chunk.fill(v);
        }
        for b in &mut data[y_len..] {
            *b = 128;
        }
        golive_core::media::I420Frame { w, h, data }
    }

    /// Explicit diagnostic opt-in for the headless gamepad path (broadcaster
    /// and/or viewer on this state). Requires a guarded direct room; never
    /// arms on central rooms, browsers, or PyroWave shares. On a host with a
    /// live H264 share this also starts the recording owner; a second arm
    /// while armed is refused. No input is granted, injected, or actuated.
    #[cfg(feature = "gamepad-diagnostics")]
    pub async fn gamepad_diag_arm(&self) -> Result<(), String> {
        let _operation = self.operations.lock().await;
        if !self.in_direct_room() {
            return Err("gamepad diagnostics require a guarded direct room".into());
        }
        let hosting = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            #[cfg(feature = "pyrowave-experimental")]
            if inner.pyrowave_share.is_some() {
                return Err("gamepad diagnostics unavailable for pyro shares".into());
            }
            inner.gamepad_diag_viewer = true;
            let hosting = inner.owner.snapshot().share.state
                == golive_core::state::ShareState::Live
                && inner.share_source.is_some();
            if hosting && inner.gamepad_owner.is_some() {
                return Err("gamepad diagnostics already armed".into());
            }
            if hosting && inner.provisioned_gamepad.is_some() {
                return Err("gamepad already provisioned".into());
            }
            hosting
        };
        if hosting {
            let (sink, log) = crate::gamepad_owner::RecordingSink::new();
            let owner = crate::gamepad_owner::GamepadOwner::start_with(move || sink)
                .await
                .map_err(|e| format!("gamepad owner unavailable: {e:?}"))?;
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.gamepad_owner = Some(std::sync::Arc::new(owner));
            inner.gamepad_record_log = Some(log);
        }
        self.session_log("gamepad diagnostics armed".to_string());
        Ok(())
    }

    /// Broadcaster-only explicit grant: resolves the member's exact current
    /// watch internally and grants it. Stale or replaced fences (no live
    /// session, link no longer current) are refused with a typed error;
    /// nothing is ever auto-granted. Returns the granted slot (a small
    /// number, never a token).
    #[cfg(feature = "gamepad-diagnostics")]
    pub async fn gamepad_grant(&self, member: &str) -> Result<u8, String> {
        let _operation = self.operations.lock().await;
        let (owner, fence) = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let owner = inner
                .gamepad_owner
                .clone()
                .ok_or_else(|| "gamepad diagnostics not armed".to_string())?;
            let Some(session) = inner.publishers.get(member) else {
                return Err("unknown watcher".to_string());
            };
            let fence = session.owner_fence;
            if !inner.owner.link_is_current(&fence) {
                return Err("stale fence; re-watch required".to_string());
            }
            (owner, fence)
        };
        owner
            .grant(fence)
            .await
            .map_err(|e| format!("gamepad grant refused: {e:?}"))
            .map(|lease| lease.slot)
    }

    /// Broadcaster-only explicit revoke for the member's exact current
    /// watch. Stale fences are refused, never applied to a replacement.
    #[cfg(feature = "gamepad-diagnostics")]
    pub async fn gamepad_revoke(&self, member: &str) -> Result<(), String> {
        let _operation = self.operations.lock().await;
        let (owner, fence) = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let owner = inner
                .gamepad_owner
                .clone()
                .ok_or_else(|| "gamepad diagnostics not armed".to_string())?;
            let Some(session) = inner.publishers.get(member) else {
                return Err("unknown watcher".to_string());
            };
            let fence = session.owner_fence;
            if !inner.owner.link_is_current(&fence) {
                return Err("stale fence; re-watch required".to_string());
            }
            (owner, fence)
        };
        owner
            .revoke(fence)
            .await
            .map_err(|e| format!("gamepad revoke refused: {e:?}"))
    }

    /// Diagnostic observation only: cloned recording-sink log. Never sent
    /// anywhere; the frontend has no accessor for it.
    #[cfg(feature = "gamepad-diagnostics")]
    pub async fn gamepad_recorded_actions(&self) -> Vec<golive_core::gamepad::Action> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.gamepad_record_log.clone())
            .and_then(|log| log.lock().ok().map(|log| log.clone()))
            .unwrap_or_default()
    }

    /// Viewer-side diagnostic input: sends one synthetic snapshot over this
    /// watcher's attached gamepad channel. Requires the channel (opt-in
    /// attach at answer time) and an active grant — anything else, including
    /// pre-grant and post-revoke sends, fails typed with no packets on the
    /// wire. Never blocks on a shared executor: a contended viewer lock
    /// reports busy instead of waiting.
    #[cfg(feature = "gamepad-diagnostics")]
    pub async fn gamepad_viewer_snapshot(&self, host: &str, buttons: u32) -> Result<(), String> {
        let viewer = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner
                .viewers
                .get(host)
                .and_then(|session| session.viewer.clone())
                .ok_or_else(|| "no watched host".to_string())?
        };
        let Some(viewer) = viewer.try_lock().ok() else {
            return Err("viewer busy".to_string());
        };
        let channels = viewer
            .gamepad_channels()
            .ok_or_else(|| "no gamepad channel".to_string())?;
        let lease = channels
            .active_lease()
            .ok_or_else(|| "gamepad input not granted".to_string())?;
        let seq = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let next = inner.gamepad_viewer_seq.get(host).copied().unwrap_or(1);
            inner
                .gamepad_viewer_seq
                .insert(host.to_owned(), next.wrapping_add(1));
            next
        };
        let state = golive_core::gamepad::ControllerState {
            buttons,
            ..golive_core::gamepad::ControllerState::neutral()
        };
        channels
            .send_snapshot(lease, seq, state)
            .await
            .map_err(|e| match e {
                golive_core::gamepad::rtc::ChannelError::NoGrant
                | golive_core::gamepad::rtc::ChannelError::LeaseMismatch => {
                    "gamepad input not granted".to_string()
                }
                golive_core::gamepad::rtc::ChannelError::Backpressure => {
                    "gamepad snapshot backpressure".to_string()
                }
                _ => "gamepad snapshot refused".to_string(),
            })
    }

    async fn start_share_with_cancel(
        self: &Arc<Self>,
        app: Option<AppHandle>,
        source: &str,
        profile: Option<QualityProfile>,
        startup_cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let _operation = self.operations.lock().await;
        #[cfg(feature = "pyrowave-experimental")]
        if self
            .inner
            .lock()
            .map(|inner| inner.pyrowave_share.is_some())
            .unwrap_or(false)
        {
            return Err("pyrowave share is live (stop_share first)".into());
        }
        let source = ShareSource::parse(source)?;
        let start_profile = initial_share_profile(profile)?;
        let live_profile = Arc::new(Mutex::new(start_profile));
        let mut share_audio = match window_audio_id(&source) {
            Some(id) => audio::ShareAudio::start_for_window(id).ok(),
            None if matches!(source, ShareSource::Display(_)) => {
                // Display share starts with the default audio exclusions
                // (Discord + our own app/helper); the host can untoggle any
                // of them via set_audio_exclusions.
                audio::ShareAudio::start(golive_platform::default_excluded_tokens()).ok()
            }
            None if matches!(
                &source,
                ShareSource::Combo { screen, .. }
                    if matches!(screen.as_ref(), ShareSource::Display(_))
            ) =>
            {
                // Combo over a display: same default exclusions as a plain
                // display share (the webcam has no system-audio tap).
                audio::ShareAudio::start(golive_platform::default_excluded_tokens()).ok()
            }
            None => None,
        };
        let audio_rx = share_audio.as_ref().map(|session| session.subscribe());
        // Direct P2P rooms stage the resolved source WITHOUT any peer
        // connection: a guarded PC cannot exist before the first attributed
        // watcher, and an unguarded placeholder would use public ICE.
        // Media needs a bound route with a strict ingress path here and now
        // (fail typed at the gesture, never stage-then-silence when no
        // guarded PC can follow).
        let direct = self.in_direct_room();
        if direct {
            // Media needs the retained room route with a strict ingress
            // path (Darwin binding, or Windows with the platform verifier
            // enforced again at guard build). Anything else fails typed at
            // the gesture — never stage-then-silence when no guarded PC can
            // follow. Works for host and guest alike (never server
            // ownership).
            let supported = self
                .inner
                .lock()
                .ok()
                .and_then(|inner| match &inner.room_mode {
                    RoomMode::Direct { route } => Some(route.capability()),
                    _ => None,
                })
                .is_some_and(|capability| {
                    matches!(
                        capability,
                        crate::private_net::RouteCapability::DarwinInterfaceBound
                            | crate::private_net::RouteCapability::WindowsOutboundAffinityOnly
                    )
                });
            if !supported {
                return Err("mídia P2P: rota protegida indisponível nesta plataforma".into());
            }
        }
        // OS contact (bridge preflight) still happens here, at the share
        // gesture — only the PC waits for attribution.
        if direct {
            let ResolvedShare { video, bridge } = match Self::resolve_share_source(
                &source,
                start_profile,
                &live_profile,
                Arc::clone(&startup_cancel),
            )
            .await
            {
                Ok(resolved) => resolved,
                Err(e) => return Err(e),
            };
            let has_bridge = bridge.is_some();
            let start = {
                let inner = self
                    .inner
                    .lock()
                    .map_err(|_| "state lock poisoned".to_string())?;
                if inner.signal.is_none() {
                    Err("not in a room".to_owned())
                } else {
                    match inner.owner.begin_share_start() {
                        Ok(start) => Ok(start),
                        Err(e) => Err(redact_owner(e)),
                    }
                }
            };
            let start = match start {
                Ok(start) => start,
                Err(e) => {
                    if let Some(mut bridge) = bridge {
                        bridge.stop();
                    }
                    return Err(e);
                }
            };
            {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "state lock poisoned".to_string())?;
                inner
                    .owner
                    .complete_share_live(&start)
                    .map_err(redact_owner)?;
                if let Some(signal) = inner.signal.as_ref() {
                    let _ = signal.announce_share(true);
                }
                // Staged, not published: the first attributed watch consumes
                // this into a guarded publisher (see `adopt_fresh_session`).
                inner.staged_direct = Some(StagedDirect { video, bridge });
                inner.share_profile = Some(EffectiveQuality {
                    profile: start_profile,
                    generation: 0,
                });
                inner.share_source = Some(source.clone());
                inner.share_capture = has_bridge.then(|| Arc::clone(&live_profile));
                inner.audio = share_audio.take();
            }
            self.session_log(format!(
                "share start direct kind={} profile={}x{}@{}",
                match &source {
                    ShareSource::Synthetic => "synthetic",
                    ShareSource::Movie(_) => "movie",
                    ShareSource::Display(_) => "display",
                    ShareSource::Window(_) => "window",
                    ShareSource::Camera(_) => "camera",
                    ShareSource::Combo { .. } => "combo",
                },
                start_profile.w,
                start_profile.h,
                start_profile.fps,
            ));
            return Ok(());
        }
        // Build the template session BEFORE touching lifecycle (pre-flight):
        // bridge setup may prompt/fail, and a failure must leave no
        // half-started share behind (Starting has no path back to Stopped).
        let (mut template, mut template_bridge, event_rx) = match Self::build_source_session(
            &source,
            start_profile,
            &live_profile,
            audio_rx,
            Arc::clone(&startup_cancel),
        )
        .await
        {
            Ok(built) => built,
            Err(e) => return Err(e),
        };
        // From here on, every failure path stops the template pieces.
        // Gate under one short lock (no await inside — a std guard must
        // never cross one); refusals stop the built pieces outside it.
        let start = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if inner.signal.is_none() {
                Err("not in a room".to_owned())
            } else {
                match inner.owner.begin_share_start() {
                    Ok(start) => Ok(start),
                    Err(e) => Err(redact_owner(e)),
                }
            }
        };
        let start = match start {
            Ok(start) => start,
            Err(e) => {
                template.stop().await;
                if let Some(bridge) = template_bridge.as_mut() {
                    bridge.stop();
                }
                return Err(e);
            }
        };
        let template = Arc::new(tokio::sync::Mutex::new(template));
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner
                .owner
                .complete_share_live(&start)
                .map_err(redact_owner)?;
            if let Some(signal) = inner.signal.as_ref() {
                let _ = signal.announce_share(true);
            }
            inner.tasks.push(pump::spawn_forward(
                Arc::clone(self),
                app,
                event_rx,
                pump::ForwardTarget::Share,
                Some(Arc::downgrade(&template)),
                None,
                None,
            ));
            // Stash the idle publisher as the template for the first watch.
            // Single-shot: adopting moves it to the watcher; later watches
            // rebuild fresh from `share_source` (see pump `on_watch`).
            let has_bridge = template_bridge.is_some();
            inner.publishers.insert(
                String::new(),
                PublishSession {
                    publisher: template,
                    owner_fence: start,
                    wire: WireIds::default(),
                    remote_ready: false,
                    pending_remote: Vec::new(),
                    direct_peer: None,
                    bridge: template_bridge,
                },
            );
            inner.share_profile = Some(EffectiveQuality {
                profile: start_profile,
                generation: 0,
            });
            // Remember the source descriptor + shared live profile so late
            // watches can rebuild (re-watch after unwatch, second peer).
            inner.share_source = Some(source.clone());
            inner.share_capture = has_bridge.then(|| Arc::clone(&live_profile));
            inner.audio = share_audio.take();
        }
        // Milestone: source KIND only (never paths/ids) + start profile.
        let kind = match &source {
            ShareSource::Synthetic => "synthetic",
            ShareSource::Movie(_) => "movie",
            ShareSource::Display(_) => "display",
            ShareSource::Window(_) => "window",
            ShareSource::Camera(_) => "camera",
            ShareSource::Combo { .. } => "combo",
        };
        let audio_live = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner
                .audio
                .as_ref()
                .map(|session| session.live())
                .unwrap_or(false)
        };
        self.session_log(format!(
            "share start kind={kind} profile={}x{}@{} audio={}",
            start_profile.w, start_profile.h, start_profile.fps, audio_live as u8
        ));
        Ok(())
    }

    /// Builds one publisher session from a share source at `profile`.
    /// Display/Window open a fresh OS stream bridged into the publisher's
    /// External feed (sharing `live` for capture clamping); Synthetic/Movie
    /// resolve directly (Movie pre-flights the path, as before). Pre-flight
    /// safe: on `Err` nothing was started and nothing leaks.
    ///
    /// CENTRAL path only (public ICE template): direct rooms never build an
    /// unguarded placeholder — they stage via `resolve_share_source` and
    /// build per-watcher with `build_direct_session`.
    /// Resolves a share source to a playable video source (+ capture bridge
    /// when the OS must be opened). Pre-flight only: no peer connection is
    /// built here. The OS contact for capture kinds happens at this point —
    /// call it from the share gesture (or an explicit user action), never
    /// from a remote request alone.
    async fn resolve_share_source(
        source: &ShareSource,
        profile: QualityProfile,
        live: &Arc<Mutex<QualityProfile>>,
        startup_cancel: Arc<AtomicBool>,
    ) -> Result<ResolvedShare, String> {
        let resolved = match source {
            ShareSource::Synthetic => ResolvedShare {
                video: VideoSource::SyntheticBall,
                bridge: None,
            },
            ShareSource::Movie(path) => {
                if !std::path::Path::new(path).exists() {
                    return Err("movie file not found".into());
                }
                ResolvedShare {
                    video: VideoSource::MovieFile(path.into()),
                    bridge: None,
                }
            }
            ShareSource::Display(id) => {
                let (rx, bridge, label) = start_capture_for_blocking(
                    golive_platform::SourceKind::Display,
                    id.clone(),
                    profile,
                    Arc::clone(live),
                    Arc::clone(&startup_cancel),
                )
                .await
                .map_err(|e| e.to_string())?;
                ResolvedShare {
                    video: VideoSource::External(ExternalSource { rx, label }),
                    bridge: Some(bridge),
                }
            }
            ShareSource::Window(id) => {
                let (rx, bridge, label) = start_capture_for_blocking(
                    golive_platform::SourceKind::Window,
                    id.clone(),
                    profile,
                    Arc::clone(live),
                    Arc::clone(&startup_cancel),
                )
                .await
                .map_err(|e| e.to_string())?;
                ResolvedShare {
                    video: VideoSource::External(ExternalSource { rx, label }),
                    bridge: Some(bridge),
                }
            }
            ShareSource::Camera(id) => {
                let (rx, bridge, label) = start_capture_for_blocking(
                    golive_platform::SourceKind::Camera,
                    id.clone(),
                    profile,
                    Arc::clone(live),
                    Arc::clone(&startup_cancel),
                )
                .await
                .map_err(|e| e.to_string())?;
                ResolvedShare {
                    video: VideoSource::External(ExternalSource { rx, label }),
                    bridge: Some(bridge),
                }
            }
            ShareSource::Combo { screen, camera } => {
                let (screen_kind, screen_id) = match screen.as_ref() {
                    ShareSource::Display(id) => (golive_platform::SourceKind::Display, id),
                    ShareSource::Window(id) => (golive_platform::SourceKind::Window, id),
                    _ => return Err("combo: a tela é display ou window".into()),
                };
                let (rx, bridge, label) = start_capture_combo_blocking(
                    screen_kind,
                    screen_id.clone(),
                    camera.clone(),
                    profile,
                    Arc::clone(live),
                    Arc::clone(&startup_cancel),
                )
                .await
                .map_err(|e| e.to_string())?;
                ResolvedShare {
                    video: VideoSource::External(ExternalSource { rx, label }),
                    bridge: Some(bridge),
                }
            }
        };
        let ResolvedShare {
            video: video_source,
            bridge,
        } = resolved;
        Ok(ResolvedShare {
            video: video_source,
            bridge,
        })
    }

    /// Builds one publisher session from a share source at `profile`.
    /// CENTRAL path only: resolve first, then the public-ICE template
    /// publisher. Direct rooms never call this — they stage via
    /// `resolve_share_source` and build per-watcher with
    /// `build_direct_session`.
    async fn build_source_session(
        source: &ShareSource,
        profile: QualityProfile,
        live: &Arc<Mutex<QualityProfile>>,
        audio_rx: Option<std::sync::mpsc::Receiver<golive_platform::EncodedAudioPacket>>,
        startup_cancel: Arc<AtomicBool>,
    ) -> Result<
        (
            Publisher,
            Option<screen::BridgeHandle>,
            mpsc::UnboundedReceiver<MediaEvent>,
        ),
        String,
    > {
        let ResolvedShare {
            video: video_source,
            mut bridge,
        } = Self::resolve_share_source(source, profile, live, startup_cancel).await?;
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        // `Publisher::start` pins Quality::P720; late watches rebuild at the
        // CURRENT effective profile, so both go through `start_with_profile`
        // (Auto engine == `start`'s engine — identical behavior at P720).
        match Publisher::start_with_profile_and_audio(
            video_source,
            profile,
            EngineKind::Auto,
            None,
            event_tx,
            audio_rx,
        )
        .await
        {
            Ok(publisher) => Ok((publisher, bridge, event_rx)),
            Err(e) => {
                if let Some(bridge) = bridge.as_mut() {
                    bridge.stop();
                }
                Err(format!("publisher: {e}"))
            }
        }
    }

    /// Route-pinned UDP guard for one direct-room peer connection, built
    /// from the RETAINED room route: the interface is re-selected and must
    /// still match (no implicit switch after DHCP renumbering, flaps, or
    /// VPN changes), then the exact local address binds.
    /// - macOS: Darwin interface binding + standard socket path.
    /// - Windows: route-selected socket + the platform packet-info verifier
    ///   (`into_parts` → core `from_std_with_receiver` with the verifier
    ///   present, else fail closed). No native Windows test exists for this
    ///   leg; TCP/TLS signaling is unchanged by it.
    /// - Elsewhere: typed unsupported.
    /// Fails closed (never falls back to central ICE) whenever the route
    /// moved, is missing, or (on Windows) the verifier is absent.
    pub(crate) fn direct_media_guard(
        route: &crate::private_net::PrivateRoute,
    ) -> Result<golive_core::media::GuardedUdp, String> {
        let fresh = PrivateRoute::for_local(route.local_ip())
            .map_err(|_| "mídia P2P: sem rota local".to_string())?;
        if !fresh.same_interface(route) {
            return Err("mídia P2P: rota alterada".to_string());
        }
        #[cfg(target_os = "macos")]
        {
            if fresh.capability() != crate::private_net::RouteCapability::DarwinInterfaceBound {
                return Err("mídia P2P: rota protegida indisponível nesta plataforma".into());
            }
            let staged = fresh
                .bind_media_socket()
                .map_err(|_| "mídia P2P: socket indisponível".to_string())?;
            golive_core::media::GuardedUdp::from_std(staged.into_inner())
                .map_err(|_| "mídia P2P: socket inválido".into())
        }
        #[cfg(target_os = "windows")]
        {
            // Native ingress path only: without the platform verifier there
            // is no strict receive, so an absent verifier fails closed here.
            let (socket, verifier) = fresh
                .bind_media_socket()
                .map(|bound| bound.into_parts())
                .map_err(|_| "mídia P2P: socket indisponível".to_string())?;
            let verifier = verifier.ok_or("mídia P2P: sem verificador de ingresso".to_string())?;
            golive_core::media::GuardedUdp::from_std_with_receiver(socket, Some(verifier))
                .map_err(|_| "mídia P2P: socket inválido".into())
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = &fresh;
            Err("mídia P2P: rota protegida indisponível nesta plataforma".into())
        }
    }

    /// Builds one guarded publisher for a direct-room watcher: fresh guard
    /// on the selected route, expected peer bound BEFORE any PC exists
    /// (core refuses unadopted guards fail-closed), then the route-enabled
    /// publisher. No public ICE anywhere on this path. On error the bridge
    /// is stopped (nothing leaks, nothing half-built).
    async fn build_direct_session(
        video: VideoSource,
        bridge: Option<screen::BridgeHandle>,
        profile: QualityProfile,
        audio_rx: Option<std::sync::mpsc::Receiver<golive_platform::EncodedAudioPacket>>,
        peer_ip: std::net::Ipv4Addr,
        route: &crate::private_net::PrivateRoute,
    ) -> Result<
        (
            Publisher,
            Option<screen::BridgeHandle>,
            mpsc::UnboundedReceiver<MediaEvent>,
        ),
        String,
    > {
        let guard = Self::direct_media_guard(route)?;
        guard
            .bind_peer_ip(peer_ip)
            .map_err(|_| "mídia P2P: par inválido".to_string())?;
        let route = golive_core::media::IceRoutePolicy::guarded_udp4(std::sync::Arc::new(guard))
            .map_err(|e| format!("mídia P2P: {e}"))?;
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        match Publisher::start_with_profile_and_audio_route(
            video,
            profile,
            EngineKind::Auto,
            route,
            event_tx,
            audio_rx,
        )
        .await
        {
            Ok(publisher) => Ok((publisher, bridge, event_rx)),
            Err(e) => {
                if let Some(mut bridge) = bridge {
                    bridge.stop();
                }
                Err(format!("publisher: {e}"))
            }
        }
    }

    /// Adopts an independent peer connection for a late watcher. Concurrent
    /// watchers share the existing capture and encoder; after the last one
    /// leaves, a re-watch opens a fresh source at the current profile. Also
    /// spawns the session's Share forward task. Returns false when sharing
    /// is no longer live or construction fails; the wire protocol is unchanged.
    pub(crate) async fn adopt_fresh_session(
        self: &Arc<Self>,
        app: Option<AppHandle>,
        watcher: &str,
        fence: Fence,
        wire: WireIds,
        peer_ip: Option<IpAddr>,
    ) -> bool {
        // Caller on_watch holds operations across this build/adoption.
        // Gate + snapshot under one short lock; the build runs outside it.
        // Direct rooms additionally require the host-attributed watcher IP
        // (no guard can be bound without it) and the host bind IP.
        let (source, live, profile, audio_rx, direct) = {
            let inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return false,
            };
            if inner.owner.snapshot().share.state != golive_core::state::ShareState::Live
                || !inner.owner.link_is_current(&fence)
            {
                return false;
            }
            let Some(source) = inner.share_source.clone() else {
                return false;
            };
            let profile = inner
                .share_profile
                .map(|s| s.profile)
                .unwrap_or_else(|| Quality::P720.profile());
            // Display/Window/Camera/Combo share the stored live Arc; its
            // absence alongside a capture source is inconsistent — refuse
            // rather than fork it.
            let live = match &source {
                ShareSource::Display(_)
                | ShareSource::Window(_)
                | ShareSource::Camera(_)
                | ShareSource::Combo { .. } => match inner.share_capture.clone() {
                    Some(live) => live,
                    None => return false,
                },
                ShareSource::Synthetic | ShareSource::Movie(_) => Arc::new(Mutex::new(profile)),
            };
            let audio_rx = inner.audio.as_ref().map(|session| session.subscribe());
            // Direct-room guard endpoints: the attributed watcher IP plus the
            // RETAINED room route (host and guest alike — server ownership is
            // never consulted). The on-link check pins the pair to the same
            // interface before any guard exists.
            let direct = match (&inner.room_mode, peer_ip) {
                (RoomMode::Direct { route }, Some(IpAddr::V4(watcher_ip))) => {
                    if crate::private_net::check_peer_on_link(route.local_ip(), watcher_ip).is_err()
                    {
                        return false;
                    }
                    Some((watcher_ip, route.clone()))
                }
                (RoomMode::Direct { .. }, _) => return false,
                _ => None,
            };
            (source, live, profile, audio_rx, direct)
        };
        // Existing viewers already own a capture/encoder for this share.
        // Fork only transport; the single bridge remains with one live session.
        let existing = self.inner.lock().ok().and_then(|inner| {
            inner
                .publishers
                .values()
                .next()
                .map(|s| s.publisher.clone())
        });
        let (publisher, mut bridge, event_rx) = if let Some(existing) = existing {
            let (tx, rx) = mpsc::unbounded_channel();
            if let Some((watcher_ip, route)) = &direct {
                // Fresh guard per fork, bound to this watcher's attributed
                // IP: a guarded parent can never fork to a shared route.
                let guard = match Self::direct_media_guard(route).and_then(|guard| {
                    guard
                        .bind_peer_ip(*watcher_ip)
                        .map(|_| guard)
                        .map_err(|_| "mídia P2P: par inválido".to_string())
                }) {
                    Ok(guard) => std::sync::Arc::new(guard),
                    Err(_) => return false,
                };
                match existing
                    .lock()
                    .await
                    .fork_with_guard(guard, tx, audio_rx)
                    .await
                {
                    Ok(publisher) => (publisher, None, rx),
                    Err(_) => return false,
                }
            } else {
                match existing.lock().await.fork(None, tx, audio_rx).await {
                    Ok(publisher) => (publisher, None, rx),
                    Err(_) => return false,
                }
            }
        } else if let Some((watcher_ip, route)) = &direct {
            // First direct watch consumes the staged source (gesture-time
            // preflight, no placeholder PC until now); a missing stage (all
            // links left and a new watch arrives) rebuilds fresh at the
            // current profile, exactly like the central path.
            let staged = self.inner.lock().ok().and_then(|mut inner| {
                if inner.publishers.values().next().is_some() {
                    None
                } else {
                    inner.staged_direct.take()
                }
            });
            let (video, staged_bridge) = match staged {
                Some(staged) => (staged.video, staged.bridge),
                None => {
                    match Self::resolve_share_source(
                        &source,
                        profile,
                        &live,
                        Arc::new(AtomicBool::new(false)),
                    )
                    .await
                    {
                        Ok(resolved) => (resolved.video, resolved.bridge),
                        Err(_) => return false,
                    }
                }
            };
            match Self::build_direct_session(
                video,
                staged_bridge,
                profile,
                audio_rx,
                *watcher_ip,
                route,
            )
            .await
            {
                Ok(built) => built,
                Err(_) => return false,
            }
        } else {
            match Self::build_source_session(
                &source,
                profile,
                &live,
                audio_rx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            {
                Ok(built) => built,
                Err(_) => return false,
            }
        };
        let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
        // Decide + insert under one short lock with NO await inside (a std
        // guard must never cross an await — it would poison Send for every
        // caller: pump spawn, Tauri commands). Teardown runs outside.
        enum FreshDecision {
            Inserted,
            ShareGone,
            Taken,
        }
        let decision = match self.inner.lock().ok() {
            // `ok()` drops a PoisonError (which owns the guard) at once, so
            // only a live guard enters the Some arm — and no await runs
            // inside either arm.
            Some(mut inner) => {
                // The share may have died while the build ran: refuse instead
                // of resurrecting anything.
                if inner.owner.snapshot().share.state != golive_core::state::ShareState::Live
                    || !inner.owner.link_is_current(&fence)
                {
                    FreshDecision::ShareGone
                // A concurrent watch may have adopted first: keep the winner
                // and drop the spare (a session IS live, so the caller still
                // proceeds to offer from it).
                } else if inner.publishers.contains_key(watcher) {
                    FreshDecision::Taken
                } else {
                    inner.publishers.insert(
                        watcher.to_owned(),
                        PublishSession {
                            publisher: Arc::clone(&publisher),
                            owner_fence: fence,
                            wire,
                            remote_ready: false,
                            pending_remote: Vec::new(),
                            // Direct links pin the attributed watcher IP;
                            // central links carry none.
                            direct_peer: direct
                                .as_ref()
                                .map(|(watcher_ip, _)| IpAddr::V4(*watcher_ip)),
                            // `take` keeps `bridge` initialized on every path
                            // (None after a successful insert) so the teardown
                            // below stays well-formed.
                            bridge: bridge.take(),
                        },
                    );
                    inner.tasks.push(pump::spawn_forward(
                        Arc::clone(self),
                        app,
                        event_rx,
                        pump::ForwardTarget::Share,
                        Some(Arc::downgrade(&publisher)),
                        None,
                        None,
                    ));
                    FreshDecision::Inserted
                }
            }
            // Poisoned lock: no guard was ever acquired; the spare dies
            // outside the lock below.
            None => FreshDecision::ShareGone,
        };
        match decision {
            FreshDecision::Inserted => {}
            // Spare / stillborn build: stop it outside the lock.
            FreshDecision::ShareGone => {
                stop_fresh_parts(&publisher, &mut bridge).await;
                return false;
            }
            FreshDecision::Taken => {
                stop_fresh_parts(&publisher, &mut bridge).await;
            }
        }
        // Milestone: source KIND only (never watcher ids, paths, or tokens).
        let kind = match &source {
            ShareSource::Synthetic => "synthetic",
            ShareSource::Movie(_) => "movie",
            ShareSource::Display(_) => "display",
            ShareSource::Window(_) => "window",
            ShareSource::Camera(_) => "camera",
            ShareSource::Combo { .. } => "combo",
        };
        self.session_log(format!("watch fresh kind={kind}"));
        true
    }

    /// Stops sharing: media stopped, bridges torn down, links cleared
    /// deterministically.
    pub async fn stop_share(self: &Arc<Self>) -> Result<(), String> {
        let operation = self.operations.lock().await;
        self.stop_share_locked(operation).await
    }

    /// Share-stop body with the operations serialization already held
    /// (passed as proof): lets an error forwarder that validated an exact
    /// origin under the same acquisition end the share without re-locking
    /// (a recursive operations lock would deadlock).
    pub(crate) async fn stop_share_locked(
        self: &Arc<Self>,
        _operation: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), String> {
        self.stop_all_previews();
        self.stop_all_selfviews();
        #[cfg(feature = "gamepad-diagnostics")]
        let gamepad_owner = {
            match self.inner.lock() {
                Ok(mut inner) => inner.gamepad_owner.take(),
                Err(_) => return Err("state lock poisoned".to_string()),
            }
        };
        #[cfg(feature = "gamepad-diagnostics")]
        if let Some(owner) = gamepad_owner {
            let _ = owner.stop().await;
        }
        #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
        let provisioned = match self.inner.lock() {
            Ok(mut inner) => inner.provisioned_gamepad.take(),
            Err(_) => return Err("state lock poisoned".to_string()),
        };
        #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
        if let Some(owner) = provisioned {
            let _ = owner.stop().await;
        }
        #[cfg(feature = "pyrowave-experimental")]
        let (pyro_publishers, staged_pyrowave) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return Err("state lock poisoned".to_string()),
            };
            inner.pyrowave_share = None;
            (
                std::mem::take(&mut inner.pyrowave_publishers),
                inner.staged_pyrowave.take(),
            )
        };
        #[cfg(feature = "pyrowave-experimental")]
        for (_, mut session) in pyro_publishers {
            session.publisher.lock().await.stop().await;
            if let Some(bridge) = session.bridge.as_mut() {
                bridge.stop();
            }
        }
        #[cfg(feature = "pyrowave-experimental")]
        if let Some(mut staged) = staged_pyrowave {
            if let Some(bridge) = staged.bridge.as_mut() {
                bridge.stop();
            }
        }
        let (publishers, audio, staged_bridge) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.share_profile = None;
            inner.share_capture = None;
            inner.share_source = None;
            // A staged direct share dies with the share: stop its bridge
            // outside the lock like every other session piece.
            let staged_bridge = inner.staged_direct.take().and_then(|staged| staged.bridge);
            let publishers = std::mem::take(&mut inner.publishers);
            let audio = inner.audio.take();
            (publishers, audio, staged_bridge)
        };
        #[cfg(feature = "pyrowave-experimental")]
        let staged_pyro_bridge = match self.inner.lock() {
            Ok(mut inner) => inner
                .staged_pyrowave
                .take()
                .and_then(|staged| staged.bridge),
            Err(_) => return Err("state lock poisoned".to_string()),
        };
        drop(audio);
        if let Some(mut bridge) = staged_bridge {
            bridge.stop();
        }
        #[cfg(feature = "pyrowave-experimental")]
        if let Some(mut bridge) = staged_pyro_bridge {
            bridge.stop();
        }
        for (_, mut session) in publishers {
            session.publisher.lock().await.stop().await;
            if let Some(bridge) = session.bridge.as_mut() {
                bridge.stop();
            }
        }
        let inner = self
            .inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?;
        // Idempotent: completing an already-stopped share is a no-op.
        if inner.owner.snapshot().share.id.is_some() {
            if let Ok(stop) = inner.owner.begin_share_stop() {
                let _ = inner.owner.complete_share_stopped(&stop);
            }
        } else {
            let _ = inner.owner.complete_share_stopped(&Fence::idle());
        }
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.announce_share(false);
        }
        drop(inner);
        self.session_log("share stop".to_string());
        Ok(())
    }

    /// Live quality switch without re-signaling.
    ///
    /// Why a separate command (and `start_share` keeps its `{source}`-only
    /// wire shape): starting owns irreversible lifecycle pre-flight (owner
    /// fence Starting→Live has no path back, bridge acquisition, atomic
    /// teardown on failure). Quality is a property of a LIVE share; mixing
    /// profile validation into start would entangle it with those teardown
    /// paths. `set_quality` covers both the pre-watch template publisher
    /// and adopted per-watcher links.
    ///
    /// Semantics: validate-first via [`QualityProfile::validate`] (typed,
    /// redacted — numbers only), then transactional reconfig on every live
    /// publisher (core rebuilds + forces IDR + bumps the generation fence;
    /// same m-line, no re-signaling). Core apply is atomic per encoder
    /// (build-new-then-swap: a failed rebuild keeps the old encoder
    /// running). On partial multi-publisher failure this rolls back the
    /// ones that succeeded (best-effort, each rollback is itself a fenced
    /// reconfig) and leaves `share_profile` untouched — the encoder is
    /// never left in an intermediate state.
    ///
    /// Returns the stored effective profile (never older than the observed
    /// generation); the authoritative generation arrives async via
    /// `media-event` `quality` (emitted here optimistically and again by
    /// the forward task when it observes the fence bump) and via
    /// `get_media_counters.effective`.
    pub async fn set_quality(
        self: &Arc<Self>,
        app: Option<AppHandle>,
        args: SetQualityArgs,
    ) -> Result<EffectiveQuality, String> {
        let _operation = self.operations.lock().await;
        #[cfg(feature = "pyrowave-experimental")]
        if self
            .inner
            .lock()
            .map(|inner| inner.pyrowave_share.is_some())
            .unwrap_or(false)
        {
            return Err("pyrowave uses fixed mode".into());
        }
        if let Some(preset) = args.preset.as_deref() {
            match preset {
                "low" | "medium" | "high" => {}
                _ => return Err(format!("unknown preset '{preset}' (low|medium|high)")),
            }
        }
        let profile = QualityProfile {
            w: args.w,
            h: args.h,
            bitrate_kbps: args.bitrate_kbps,
            fps: args.fps,
        };
        profile.validate().map_err(|e| format!("qualidade: {e}"))?;
        // Snapshot publishers + previous effective under one short lock;
        // no lock is held across the awaits below.
        let (publishers, previous) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if inner.publishers.is_empty() {
                // Direct rooms stage the source without any publisher until
                // the first attributed watch: a staged share IS sharing, so
                // record the new profile (+ re-clamp the staged capture)
                // instead of erroring. First watch builds at this profile.
                // Room mode — never server ownership (guests stage too).
                let staged_live = matches!(inner.room_mode, RoomMode::Direct { .. })
                    && inner.owner.snapshot().share.state == golive_core::state::ShareState::Live;
                if !staged_live {
                    return Err("not sharing".into());
                }
                let staged_bridge = inner
                    .staged_direct
                    .as_mut()
                    .and_then(|staged| staged.bridge.take());
                let generation = inner.share_profile.map(|s| s.generation).unwrap_or(0);
                inner.share_profile = Some(EffectiveQuality {
                    profile,
                    generation,
                });
                if let Some(live) = inner.share_capture.clone() {
                    if let Ok(mut live) = live.lock() {
                        *live = profile;
                    }
                }
                drop(inner);
                if let Some(mut bridge) = staged_bridge {
                    if let Err(e) = bridge.reconfigure(profile) {
                        if let Ok(mut inner) = self.inner.lock() {
                            if let Some(staged) = inner.staged_direct.as_mut() {
                                staged.bridge = Some(bridge);
                            }
                        }
                        return Err(format!("qualidade: captura: {e}"));
                    }
                    if let Ok(mut inner) = self.inner.lock() {
                        if let Some(staged) = inner.staged_direct.as_mut() {
                            staged.bridge = Some(bridge);
                        }
                    }
                }
                let effective = self
                    .inner
                    .lock()
                    .map(|inner| {
                        inner.share_profile.unwrap_or(EffectiveQuality {
                            profile,
                            generation: 0,
                        })
                    })
                    .unwrap_or(EffectiveQuality {
                        profile,
                        generation: 0,
                    });
                return Ok(effective);
            }
            let publishers: Vec<Arc<tokio::sync::Mutex<Publisher>>> = inner
                .publishers
                .values()
                .map(|session| Arc::clone(&session.publisher))
                .collect();
            let previous = inner.share_profile.unwrap_or(EffectiveQuality {
                profile: Quality::P720.profile(),
                generation: 0,
            });
            (publishers, previous)
        };
        // Apply to every live publisher (template + adopted links).
        let mut applied = 0usize;
        let mut apply_error: Option<String> = None;
        for publisher in &publishers {
            match publisher.lock().await.reconfigure(profile) {
                Ok(()) => applied += 1,
                Err(e) => {
                    apply_error = Some(format!("qualidade: {e}"));
                    break;
                }
            }
        }
        if let Some(error) = apply_error {
            // Best-effort rollback: restore the previous profile on the
            // publishers that already moved (each rollback is fenced too).
            for publisher in publishers.iter().take(applied) {
                let _ = publisher.lock().await.reconfigure(previous.profile);
            }
            return Err(error);
        }
        // Restart the capture streams at the new profile (if bridged).
        // One live session owns the shared bridge. Visiting all sessions
        // finds that owner even after the original watcher has left. Transactional per stream (the new
        // OS stream starts first; a failure leaves the old one running)
        // with best-effort rollback of the streams that already moved plus
        // the publishers that already applied. Handles leave Inner for the
        // blocking calls (no long-held lock) and are restored after, unless
        // the share died under us (stop instead of resurrecting) or a
        // session turned over mid-switch (stop the orphan).
        let mut bridges: Vec<(String, screen::BridgeHandle)> = match self.inner.lock() {
            Ok(mut inner) => inner
                .publishers
                .iter_mut()
                .filter_map(|(watcher, session)| {
                    session
                        .bridge
                        .take()
                        .map(|bridge| (watcher.clone(), bridge))
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        if !bridges.is_empty() {
            let mut moved = 0usize;
            let mut bridge_error: Option<String> = None;
            for (_, handle) in bridges.iter_mut() {
                match handle.reconfigure(profile) {
                    Ok(()) => moved += 1,
                    Err(e) => {
                        bridge_error = Some(format!("qualidade: captura: {e}"));
                        break;
                    }
                }
            }
            if let Some(error) = bridge_error {
                for publisher in publishers.iter().take(applied) {
                    let _ = publisher.lock().await.reconfigure(previous.profile);
                }
                for (_, handle) in bridges.iter_mut().take(moved) {
                    let _ = handle.reconfigure(previous.profile);
                }
                if let Ok(mut inner) = self.inner.lock() {
                    restore_bridges(&mut inner, bridges);
                } else {
                    // Wedged lock: stop everything taken rather than leak OS
                    // streams with no owner.
                    for (_, mut handle) in bridges {
                        let _ = handle.stop();
                    }
                }
                return Err(error);
            }
        }
        let mut effective = EffectiveQuality {
            profile,
            generation: previous.generation,
        };
        {
            if let Ok(mut inner) = self.inner.lock() {
                if inner.publishers.is_empty() {
                    // Share died mid-switch: stop the (reconfigured) bridges
                    // instead of resurrecting them, report cleanly.
                    for (_, mut handle) in bridges {
                        let _ = handle.stop();
                    }
                    return Err("not sharing".into());
                }
                // Never write the generation backwards: the encode loop may
                // have applied the reconfig (and the forward task the fence
                // bump) while the bridge reconfigure awaited above. Re-read
                // under this same lock and take the max.
                let observed = inner.share_profile.map(|s| s.generation).unwrap_or(0);
                effective.generation = effective.generation.max(observed);
                inner.share_profile = Some(effective);
                // Re-clamp capture in place (every live bridge reads it per tick).
                if let Some(live) = inner.share_capture.as_ref() {
                    if let Ok(mut guard) = live.lock() {
                        *guard = profile;
                    }
                }
                restore_bridges(&mut inner, bridges);
            }
        }
        if let Some(app) = app {
            let _ = app.emit(
                "media-event",
                &serde_json::json!({
                    "kind": "quality",
                    "profile": profile,
                    "generation": effective.generation,
                }),
            );
        }
        self.session_log(format!(
            "quality profile={}x{}@{} generation={}",
            profile.w, profile.h, profile.fps, effective.generation
        ));
        Ok(effective)
    }

    /// Registers watch intent for a member (viewer side).
    pub async fn watch(self: &Arc<Self>, member: &str) -> Result<Fence, String> {
        let _operation = self.operations.lock().await;
        if member.trim().is_empty() {
            return Err("member must not be empty".into());
        }
        let (fence, old) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if inner.signal.is_none() {
                return Err("not in a room".into());
            }
            // Repeated UI/roster intent is idempotent. Replacing this entry
            // loses ownership of the live viewer and its callbacks.
            if let Some(session) = inner.viewers.get(member) {
                if !watch_session_is_dying(session) {
                    return Ok(session.fence);
                }
                // A window-close auto-unwatch is still tearing this session
                // down (or queued it): take the dying entry out for teardown
                // below and start a fresh intent, instead of adopting a
                // fence with no live viewer behind it. The queued teardown
                // stands down on the fresh entry (see push_present_frame).
                // Same attempt-advance semantics as a normal intent: the
                // owner link is advanced, never re-rolled.
                let old = inner.viewers.remove(member);
                let fence = inner.owner.watch_remote(member).map_err(redact_owner)?;
                (fence, old)
            } else {
                let fence = inner.owner.watch_remote(member).map_err(redact_owner)?;
                (fence, None)
            }
        };
        // Retire the dying session outside the lock: stop its viewer (core
        // stop is idempotent) and forget its window/feed/track entries so
        // no ghost pipeline survives. Playback dies with the session value.
        if let Some(old) = old {
            if let Some(viewer) = old.viewer {
                viewer.lock().await.stop().await;
            }
            self.close_video_window(member);
        }
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.viewers.insert(
                member.to_owned(),
                WatchSession {
                    playback: None,
                    fence,
                    viewer: None,
                    adopted: None,
                    alive: None,
                    remote_ready: false,
                    pending_remote: Vec::new(),
                    direct_peer: None,
                    #[cfg(feature = "pyrowave-experimental")]
                    pyro: None,
                },
            );
            if let Some(signal) = inner.signal.as_ref() {
                signal
                    .watch(member, true)
                    .map_err(|e| format!("watch: {e}"))?;
            } else {
                return Err("not in a room".into());
            }
        }
        self.session_log(format!("watch member={}", session_log::short_id(member)));
        Ok(fence)
    }

    /// Removes our watch intent and tears down viewer media.
    pub async fn unwatch(self: &Arc<Self>, member: &str) -> Result<(), String> {
        let _operation = self.operations.lock().await;
        // Stop the experimental PyroWave present pump FIRST (flip liveness,
        // abort, join): its decoded-frame bumps would otherwise land after
        // the counter reset below. Bounded: the pump parks at most one
        // cadence tick after abort. The lock scope ends before the join so
        // the future stays Send (std guards never cross an await).
        #[cfg(feature = "pyrowave-experimental")]
        let pyro_present = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return Err("state lock poisoned".to_string()),
            };
            inner.viewers.get_mut(member).and_then(|session| {
                session.pyro.as_mut().and_then(|pyro| {
                    pyro.alive.store(false, std::sync::atomic::Ordering::SeqCst);
                    pyro.task.take()
                })
            })
        };
        #[cfg(feature = "pyrowave-experimental")]
        if let Some(task) = pyro_present {
            task.abort();
            let _ = task.await;
        }
        let session = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if let Some(signal) = inner.signal.as_ref() {
                let _ = signal.watch(member, false);
            }
            let session = inner.viewers.remove(member);
            if let Some(alive) = session.as_ref().and_then(|item| item.alive.as_ref()) {
                alive.store(false, std::sync::atomic::Ordering::Release);
            }
            if inner.viewers.is_empty() {
                inner.media_counters.connected = false;
                inner.media_counters.frames = 0;
                inner.media_counters.keyframes = 0;
                inner.media_counters.keyframes_seen = false;
                inner.media_counters.ice_complete = 0;
            }
            #[cfg(feature = "gamepad-diagnostics")]
            inner.gamepad_viewer_seq.remove(member);
            #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
            inner.gamepad_control_seq.remove(member);
            session
        };
        if let Some(session) = session {
            if let Some(viewer) = session.viewer {
                viewer.lock().await.stop().await;
            }
            #[cfg(feature = "pyrowave-experimental")]
            if let Some(pyro) = session.pyro {
                if let Some(task) = pyro.task {
                    task.abort();
                }
                if let Some(viewer) = pyro.viewer {
                    viewer.lock().await.stop().await;
                }
            }
        }
        self.close_video_window(member);
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?;
        if let Ok(fence) = inner.owner.unwatch_remote(member) {
            let _ = inner.owner.complete_link_removed(&fence);
        }
        drop(inner);
        self.session_log(format!("unwatch member={}", session_log::short_id(member)));
        Ok(())
    }

    /// Lists capture sources for the UI select. Empty/error surfaces typed
    /// (the UI shows the reason instead of failing mute). May trigger the
    /// OS permission prompt on first use — call from explicit user action.
    pub async fn list_sources(&self) -> Result<Vec<screen::ListedSource>, String> {
        // enumerate() can block on the OS (prompt wait); keep it off the
        // async worker via spawn_blocking.
        tokio::task::spawn_blocking(screen::enumerate_sources)
            .await
            .map_err(|e| format!("listagem: {e}"))?
            .map_err(|e| e.to_string())
    }

    /// Compile-time capture capabilities (UI disable-with-reason).
    /// No OS contact: safe to call any time, never prompts.
    pub fn source_capabilities(&self) -> screen::Capabilities {
        screen::capabilities()
    }

    pub async fn list_audio_apps(&self) -> Vec<AudioApp> {
        tokio::task::spawn_blocking(audio::list_apps)
            .await
            .unwrap_or_default()
    }

    pub async fn set_audio_exclusions(self: &Arc<Self>, apps: Vec<String>) -> Result<(), String> {
        let _operation = self.operations.lock().await;
        let mut audio = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.audio.take()
        };
        let Some(mut session) = audio.take() else {
            return Err("not sharing".into());
        };
        let result = session.set_exclusions(apps);
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            inner.audio = Some(session);
        }
        result
    }

    /// Immutable snapshot for the UI. Locks only to clone.
    pub fn get_snapshot(&self) -> Result<OwnerSnapshot, String> {
        self.inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())
            .map(|inner| inner.owner.snapshot())
    }

    /// Rich roster pull for the UI (explicit callers only — never polled).
    /// Reads the same stored `signal.roster()` the pump maps into the
    /// `roster` signal-event, so a UI that mounted after that emit (listeners
    /// attach on room entry; Tauri events have no backlog) still sees
    /// nicknames on entry. Empty when offline (no signal client yet) or when
    /// the lock is poisoned — the event listener fills it in later.
    pub fn get_roster(&self) -> Vec<RosterMember> {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return Vec::new(),
        };
        match inner.signal.as_ref() {
            Some(signal) => signal
                .roster()
                .entries
                .iter()
                .map(|e| RosterMember {
                    id: e.id.clone(),
                    nickname: e.nickname.clone(),
                    master: e.master,
                    share: e.share,
                })
                .collect(),
            None => Vec::new(),
        }
    }

    /// One-shot source thumbnail for the share modal (explicit UI pull,
    /// never polled). Infallible at the boundary: unknown kind and every
    /// backend failure (denial, gone source, empty grab, encode) come back
    /// as a null `data_url` with 0x0 dims — the modal lists sources
    /// regardless. Never logs titles or pixels.
    pub fn preview_source(&self, kind: &str, id: &str) -> SourcePreview {
        let kind = match kind {
            "display" => golive_platform::SourceKind::Display,
            "window" => golive_platform::SourceKind::Window,
            "camera" => golive_platform::SourceKind::Camera,
            _ => {
                return SourcePreview {
                    data_url: None,
                    w: 0,
                    h: 0,
                };
            }
        };
        match screen::preview_source(kind, id) {
            Ok(preview) => SourcePreview {
                data_url: Some(preview.data_url),
                w: preview.w,
                h: preview.h,
            },
            Err(_) => SourcePreview {
                data_url: None,
                w: 0,
                h: 0,
            },
        }
    }

    /// Starts a live modal preview for one listed source. Returns an opaque
    /// token; frames flow as GLP2/format-0 (player-compatible) on `channel`
    /// until `preview_stop`, modal close/blur (frontend), share confirm
    /// (which stops first, then shares), or stop_share/leave (sweep).
    /// Own OS reads, independent from share bridges — a busy device (e.g.
    /// already shared elsewhere) fails typed, never silently.
    pub fn preview_start(&self, kind: &str, id: &str, channel: Channel) -> Result<String, String> {
        self.preview_start_with_cancel(kind, id, channel, Arc::new(AtomicBool::new(false)))
    }

    fn preview_start_with_cancel(
        &self,
        kind: &str,
        id: &str,
        channel: Channel,
        cancel: Arc<AtomicBool>,
    ) -> Result<String, String> {
        let kind = match kind {
            "display" => golive_platform::SourceKind::Display,
            "window" => golive_platform::SourceKind::Window,
            "camera" => golive_platform::SourceKind::Camera,
            _ => return Err("preview: fonte é display, window ou camera".into()),
        };
        let token = {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            format!(
                "pv-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )
        };
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if !inner.previews.register(token.clone(), Arc::clone(&cancel)) {
                return Err("preview: registro ocupado".into());
            }
        }
        let still_pending = self
            .inner
            .lock()
            .map(|inner| inner.previews.is_pending(&token, &cancel))
            .unwrap_or(false);
        if !still_pending {
            return Err("preview: inicialização cancelada".into());
        }
        let (rx, handle) =
            match screen::start_preview_stream_with_cancel(kind, id, Arc::clone(&cancel)) {
                Ok(started) => started,
                Err(error) => {
                    cancel.store(true, Ordering::Release);
                    if let Ok(mut inner) = self.inner.lock() {
                        inner.previews.remove_pending(&token, &cancel);
                    }
                    return Err(error.to_string());
                }
            };
        let promoted = match self.inner.lock() {
            Ok(mut inner) => inner.previews.promote(&token, &cancel, handle),
            Err(_) => Err(handle),
        };
        if let Err(mut stale_handle) = promoted {
            cancel.store(true, Ordering::Release);
            let _ = stale_handle.stop();
            return Err("preview: inicialização cancelada".into());
        }
        // Forwarder: packets → GLP2 → Channel; exits when the pump ends
        // (stop or device failure) or the webview stops receiving. The pump
        // owns the lifetime (its end drops the channel side); explicit stops
        // and the stop_share/leave sweep bound everything else.
        if std::thread::Builder::new()
            .name("golive-preview-send".into())
            .spawn(move || {
                for packet in rx {
                    if channel
                        .send(InvokeResponseBody::Raw(packet.glp2_bytes()))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .is_err()
        {
            self.preview_stop(&token);
            return Err("preview: sem thread de envio".into());
        }
        if !self
            .inner
            .lock()
            .map(|inner| inner.previews.is_active(&token, &cancel))
            .unwrap_or(false)
        {
            self.preview_stop(&token);
            return Err("preview: inicialização cancelada".into());
        }
        // Milestone: kind only (never ids).
        let kind_name = match kind {
            golive_platform::SourceKind::Display => "display",
            golive_platform::SourceKind::Window => "window",
            golive_platform::SourceKind::Camera => "camera",
        };
        self.session_log(format!("preview start kind={kind_name}"));
        Ok(token)
    }

    /// Stops one live preview. Idempotent; unknown tokens are Ok. Takes the
    /// handle out of the registry under one short lock and joins it (bounded
    /// ~2 s) AFTER the lock is released — never a join under the mutex.
    pub fn preview_stop(&self, token: &str) {
        let handle = self
            .inner
            .lock()
            .ok()
            .and_then(|mut inner| inner.previews.take(token));
        if let Some(mut handle) = handle {
            let _ = handle.stop();
        }
    }

    /// Stops every live preview (stop_share/leave sweep).
    pub fn stop_all_previews(&self) {
        let handles: Vec<screen::PreviewHandle> = match self.inner.lock() {
            Ok(mut inner) => inner.previews.sweep(),
            Err(_) => Vec::new(),
        };
        for mut handle in handles {
            let _ = handle.stop();
        }
    }

    /// Attaches to the live share bridge's self-view tap (`None` when
    /// nothing capturable is shared). One short lock; the self-view
    /// forwarder calls this on start and on every bridge replacement.
    fn current_tap(&self) -> Option<std::sync::mpsc::Receiver<golive_core::media::I420Frame>> {
        let inner = self.inner.lock().ok()?;
        inner
            .publishers
            .values()
            .find_map(|session| session.bridge.as_ref().map(|bridge| bridge.attach_tap()))
    }

    /// Starts the stage self-view: mirrors the LIVE share bridge feed into
    /// `channel` as GLP2/format-1 (contiguous I420, player-compatible) until
    /// `selfview_stop`, share stop, or leave. No second OS open — the local
    /// tile reuses the exact frames the encoder gets. Fails honestly when
    /// nothing is shared (no bridge to tap). Survives bridge replacement
    /// (quality restarts, rewatch rebuilds): the forwarder re-attaches to
    /// the new bridge's tap on its own — no frontend resubscribe, no param
    /// changes.
    pub fn selfview_start(self: &Arc<Self>, channel: Channel) -> Result<String, String> {
        let initial = self.current_tap().ok_or_else(|| {
            let sharing = self
                .inner
                .lock()
                .map(|inner| !inner.publishers.is_empty())
                .unwrap_or(false);
            // Sem bridge com share no ar = fonte sem captura (synthetic ou
            // movie): erro próprio, nunca "inicie o compartilhamento".
            if sharing {
                "prévia local só para tela, janela ou webcam".to_string()
            } else {
                "inicie o compartilhamento para ver seu vídeo".to_string()
            }
        })?;
        let token = {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            format!(
                "sv-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ = Arc::clone(&stop);
        let state = Arc::clone(self);
        let thread = std::thread::Builder::new()
            .name("golive-selfview-send".into())
            .spawn(move || {
                let mut reattach = move || state.current_tap();
                let mut send =
                    move |bytes: Vec<u8>| channel.send(InvokeResponseBody::Raw(bytes)).is_ok();
                forward_selfview(
                    initial,
                    &stop_,
                    SELFVIEW_REATTACH_WAIT,
                    &mut reattach,
                    &mut send,
                );
            })
            .map_err(|_| "prévia local: sem thread de envio".to_string())?;
        self.session_log("selfview start".to_string());
        self.inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?
            .selfviews
            .insert(
                token.clone(),
                SelfviewSession {
                    stop,
                    thread: Some(thread),
                },
            );
        Ok(token)
    }

    /// Stops one stage self-view. Idempotent; unknown tokens are Ok.
    pub fn selfview_stop(&self, token: &str) {
        let session = match self.inner.lock() {
            Ok(mut inner) => inner.selfviews.remove(token),
            Err(_) => None,
        };
        if let Some(mut session) = session {
            session.stop();
        }
    }

    /// Stops every stage self-view (stop_share/leave sweep).
    pub fn stop_all_selfviews(&self) {
        let sessions: Vec<SelfviewSession> = match self.inner.lock() {
            Ok(mut inner) => inner.selfviews.drain().map(|(_, s)| s).collect(),
            Err(_) => Vec::new(),
        };
        for mut session in sessions {
            session.stop();
        }
    }

    /// Backend-observed media counters (observational, redacted). Pollable
    /// fallback next to push events. `presented` is summed live from the
    /// native windows (acks), the rest is bumped by forward tasks.
    pub fn get_media_counters(&self) -> Result<MediaCounters, String> {
        self.inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())
            .map(|inner| {
                let mut counters = inner.media_counters.clone();
                counters.presented = inner
                    .video_windows
                    .values()
                    .map(|w| w.presented())
                    .sum::<u64>()
                    + inner.players.values().map(|p| p.presented).sum::<u64>();
                counters.links = Self::link_stats_locked(&inner);
                counters.effective = inner.share_profile;
                counters.backend = Self::encode_backend_locked(&inner);
                counters.backend_note = backend_note_for(counters.backend.as_deref());
                // Guarded-link evidence: live sessions pinned to an
                // attributed direct peer (counts only, never addresses).
                // Experimental PyroWave links count identically.
                counters.guarded = inner
                    .publishers
                    .values()
                    .filter(|session| session.direct_peer.is_some())
                    .count() as u64
                    + inner
                        .viewers
                        .values()
                        .filter(|session| session.viewer.is_some() && session.direct_peer.is_some())
                        .count() as u64
                    + {
                        #[cfg(feature = "pyrowave-experimental")]
                        {
                            inner
                                .pyrowave_publishers
                                .values()
                                .filter(|session| session.direct_peer.is_some())
                                .count() as u64
                                + inner
                                    .viewers
                                    .values()
                                    .filter(|session| {
                                        session.pyro.as_ref().is_some_and(|pyro| {
                                            pyro.viewer.is_some() && session.direct_peer.is_some()
                                        })
                                    })
                                    .count() as u64
                        }
                        #[cfg(not(feature = "pyrowave-experimental"))]
                        {
                            0
                        }
                    };
                counters
            })
    }

    /// First live encoder backend across publishers (non-blocking read;
    /// `None` until a build lands). All publishers share the engine, so
    /// first-reporter is representative.
    fn encode_backend_locked(inner: &Inner) -> Option<String> {
        inner
            .publishers
            .values()
            .filter_map(|session| session.publisher.try_lock().ok())
            .filter_map(|publisher| publisher.backend())
            .map(|name| name.to_owned())
            .next()
    }

    /// Builds per-link stats from decode tracks + native windows. Sorted by
    /// member for stable snapshots.
    fn link_stats_locked(inner: &Inner) -> Vec<video::LinkStats> {
        let mut links: Vec<video::LinkStats> = inner
            .video_windows
            .iter()
            .map(|(member, window)| {
                let track = inner.link_tracks.get(member);
                let decoded = track.map(|t| t.decoded).unwrap_or_else(|| window.pushed());
                let presented = window.presented();
                let (w, h) = window.resolution();
                video::LinkStats {
                    member: member.clone(),
                    title: track
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| window.title().to_owned()),
                    codec: video::LINK_CODEC.to_owned(),
                    width: track.map(|t| t.w).filter(|w| *w > 0).unwrap_or(w),
                    height: track.map(|t| t.h).filter(|h| *h > 0).unwrap_or(h),
                    decoded,
                    presented,
                    dropped: decoded.saturating_sub(presented),
                    render_fps: window.render_fps(),
                    bitrate_bps: window.bitrate_bps(),
                    bitrate_note: video::BITRATE_NOTE.to_owned(),
                    delay_estimate_ms: None,
                    delay_note: video::DELAY_NOTE.to_owned(),
                    dropped_note: video::DROPPED_NOTE.to_owned(),
                }
            })
            .collect();
        links.extend(inner.players.iter().filter_map(|(member, surface)| {
            let track = inner.link_tracks.get(member)?;
            let mut stats = surface.stats.lock().ok()?;
            let now = std::time::Instant::now();
            Some(video::LinkStats {
                member: member.clone(),
                title: track.title.clone(),
                codec: video::LINK_CODEC.into(),
                width: track.w,
                height: track.h,
                decoded: track.decoded,
                presented: surface.presented,
                dropped: track.decoded.saturating_sub(surface.presented),
                render_fps: stats.render_fps(now),
                bitrate_bps: stats.bitrate_bps(now),
                bitrate_note: video::BITRATE_NOTE.into(),
                delay_estimate_ms: None,
                delay_note: video::DELAY_NOTE.into(),
                dropped_note: video::DROPPED_NOTE.into(),
            })
        }));
        links.sort_by(|a, b| a.member.cmp(&b.member));
        links
    }

    /// Per-link stats for one member (used by the stats event emit).
    pub fn link_stats_for(&self, member: &str) -> Option<video::LinkStats> {
        self.inner.lock().ok().and_then(|inner| {
            Self::link_stats_locked(&inner)
                .into_iter()
                .find(|l| l.member == member)
        })
    }

    /// Records one decoded frame for a watched member (called from the
    /// `on_frame` present callback: event-driven, never polled).
    pub fn note_link_frame(
        &self,
        member: &str,
        title: &str,
        w: u32,
        h: u32,
        alive: &std::sync::atomic::AtomicBool,
    ) {
        if let Ok(mut inner) = self.inner.lock() {
            if !alive.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let track = inner.link_tracks.entry(member.to_owned()).or_default();
            track.decoded += 1;
            if track.title.is_empty() {
                track.title = title.to_owned();
            }
            if w > 0 && h > 0 {
                track.w = w;
                track.h = h;
            }
        }
    }

    /// Tears down (and forgets) the video window + feed for one member.
    /// Idempotent; bounded (feeder joins promptly, child reaped).
    pub fn close_video_window(&self, member: &str) {
        self.remove_player(member);
        let mut window = {
            match self.inner.lock() {
                Ok(mut inner) => {
                    inner.video_feeds.remove(member);
                    inner.link_tracks.remove(member);
                    inner.video_seq.remove(member);
                    inner.video_windows.remove(member)
                }
                Err(_) => None,
            }
        };
        if let Some(window) = window.as_mut() {
            window.stop();
        }
    }

    /// Tears down all video windows. Idempotent; bounded.
    pub fn close_all_video_windows(&self) {
        let members = self
            .inner
            .lock()
            .map(|inner| inner.players.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for member in members {
            self.remove_player(&member);
        }
        if let Ok(mut inner) = self.inner.lock() {
            inner.player_mute_all = false;
        }
        let mut windows = match self.inner.lock() {
            Ok(mut inner) => {
                inner.video_feeds.clear();
                inner.link_tracks.clear();
                inner.video_seq.clear();
                std::mem::take(&mut inner.video_windows)
            }
            Err(_) => return,
        };
        for (_, mut window) in windows.drain() {
            window.stop();
        }
    }

    // -- test-only e2e surface (all gated on the CLI plan) ----------------

    /// Returns the active self-driving plan, or `None` in normal runs.
    /// The frontend boots the e2e driver only when this is `Some`.
    pub fn get_e2e_plan(&self) -> Option<E2ePlan> {
        self.inner.lock().ok()?.e2e_plan.clone()
    }

    /// Writes a JSON status payload to the plan's status file. Gated on the
    /// plan; payloads carrying secret-looking keys are refused so artifacts
    /// stay clean even if the driver has a bug.
    pub fn e2e_status(&self, payload: &str) -> Result<(), String> {
        let plan = self.require_e2e_plan()?;
        if payload.len() > 4096 {
            return Err("e2e status payload too large".into());
        }
        let value: serde_json::Value =
            serde_json::from_str(payload).map_err(|_| "e2e status must be JSON".to_string())?;
        if !value.is_object() {
            return Err("e2e status must be a JSON object".into());
        }
        let lowered = payload.to_ascii_lowercase();
        for banned in ["password", "token", "sdp", "candidate"] {
            if lowered.contains(banned) {
                return Err(format!("e2e status must not contain '{banned}'"));
            }
        }
        let path = std::path::Path::new(&plan.status_file);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| format!("e2e status dir: {e}"))?;
            }
        }
        std::fs::write(path, payload).map_err(|e| format!("e2e status write: {e}"))?;
        Ok(())
    }

    /// Reads the room code file published by the host run. Gated on the
    /// plan; the code must look like a room code or it is rejected.
    pub fn e2e_read_code(&self) -> Result<String, String> {
        let plan = self.require_e2e_plan()?;
        let raw = std::fs::read_to_string(&plan.code_file)
            .map_err(|_| "e2e code not published yet".to_string())?;
        let code = raw.trim().to_owned();
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err("e2e code malformed".into());
        }
        Ok(code.to_uppercase())
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// Owner errors rendered without internals (states are enums, safe to show).
fn redact_owner(e: golive_core::owner::OwnerError) -> String {
    format!("{e:?}")
}

/// Stops spare fresh-build pieces (publisher behind its Arc + optional
/// bridge) when they lose a race (lock poisoned, share died, concurrent
/// adopt). Bounded; never resurrects anything.
async fn stop_fresh_parts(
    publisher: &Arc<tokio::sync::Mutex<Publisher>>,
    bridge: &mut Option<screen::BridgeHandle>,
) {
    publisher.lock().await.stop().await;
    if let Some(bridge) = bridge.as_mut() {
        bridge.stop();
    }
}

/// Puts taken bridge handles back on their sessions. A session that vanished
/// or turned over mid-reconfigure (fresh bridge already in place) releases
/// the orphan instead of resurrecting anything.
fn restore_bridges(inner: &mut Inner, bridges: Vec<(String, screen::BridgeHandle)>) {
    for (watcher, mut handle) in bridges {
        match inner.publishers.get_mut(&watcher) {
            Some(session) if session.bridge.is_none() => {
                session.bridge = Some(handle);
            }
            _ => {
                let _ = handle.stop();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tauri commands: validated pass-through only.
// ---------------------------------------------------------------------------

#[tauri::command]
async fn create_room(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    nickname: String,
    password: String,
) -> Result<String, String> {
    state.create_room(Some(app), &nickname, &password).await
}

#[tauri::command]
async fn join_room(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    code: String,
    nickname: String,
    password: String,
) -> Result<String, String> {
    state
        .join_room(Some(app), &code, &nickname, &password)
        .await
}

#[tauri::command]
async fn leave(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.leave().await
}

#[tauri::command]
async fn start_share(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    source: String,
    w: Option<u32>,
    h: Option<u32>,
    bitrate_kbps: Option<u32>,
    fps: Option<u32>,
    codec: Option<String>,
    codec_profile: Option<PyrowaveProfileDto>,
) -> Result<(), String> {
    pyrowave::validate_requested_codec(codec.as_deref()).map_err(str::to_owned)?;
    #[cfg(feature = "pyrowave-experimental")]
    if codec.as_deref() == Some("pyrowave")
        && (source.starts_with("capture-test:") || source.starts_with("capture-end:"))
    {
        return Err("pyrowave test fixture is not user-facing".into());
    }
    let profile = match (w, h, bitrate_kbps, fps) {
        (None, None, None, None) => None,
        (Some(w), Some(h), Some(bitrate_kbps), Some(fps)) => Some(QualityProfile {
            w,
            h,
            bitrate_kbps,
            fps,
        }),
        _ => return Err("qualidade inicial incompleta".into()),
    };
    #[cfg(feature = "pyrowave-experimental")]
    if codec.as_deref() == Some("pyrowave") {
        if profile.is_some() {
            return Err("pyrowave profile uses codecProfile".into());
        }
        return match codec_profile {
            Some(profile) => {
                let selected = golive_core::pyrowave_profile::PyrowaveProfile::new(
                    profile.width,
                    profile.height,
                    profile.fps,
                )
                .map_err(|_| "unsupported PyroWave profile")?;
                state.start_pyrowave_share_profile(&source, selected).await
            }
            None => state.start_pyrowave_share(&source).await,
        };
    }
    if codec_profile.is_some() {
        return Err("codecProfile is only valid for PyroWave".into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cancel_guard = StartupCancelGuard::new(Arc::clone(&cancel));
    let result = state
        .start_share_with_cancel(Some(app), &source, profile, cancel)
        .await;
    if result.is_ok() {
        cancel_guard.disarm();
    }
    result
}

#[tauri::command]
fn video_codec_capabilities(state: State<'_, Arc<AppState>>) -> VideoCodecCapabilities {
    pyrowave::capabilities(state.in_direct_room())
}

#[tauri::command]
async fn stop_share(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.stop_share().await
}

#[tauri::command]
async fn set_quality(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    w: u32,
    h: u32,
    bitrate_kbps: u32,
    fps: u32,
    preset: Option<String>,
) -> Result<EffectiveQuality, String> {
    state
        .set_quality(
            Some(app),
            SetQualityArgs {
                w,
                h,
                bitrate_kbps,
                fps,
                preset,
            },
        )
        .await
}

#[tauri::command]
async fn list_sources(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<screen::ListedSource>, String> {
    state.list_sources().await
}

#[tauri::command]
fn source_capabilities(state: State<'_, Arc<AppState>>) -> screen::Capabilities {
    state.source_capabilities()
}

#[tauri::command]
async fn list_audio_apps(state: State<'_, Arc<AppState>>) -> Result<Vec<AudioApp>, String> {
    Ok(state.list_audio_apps().await)
}

#[tauri::command]
async fn set_audio_exclusions(
    state: State<'_, Arc<AppState>>,
    apps: Vec<String>,
) -> Result<(), String> {
    state.set_audio_exclusions(apps).await
}

#[tauri::command]
async fn watch(state: State<'_, Arc<AppState>>, member: String) -> Result<(), String> {
    let _fence = state.watch(&member).await?;
    Ok(())
}

#[tauri::command]
async fn unwatch(state: State<'_, Arc<AppState>>, member: String) -> Result<(), String> {
    state.unwatch(&member).await
}

#[tauri::command]
fn get_snapshot(state: State<'_, Arc<AppState>>) -> Result<OwnerSnapshot, String> {
    state.get_snapshot()
}

#[tauri::command]
fn get_roster(state: State<'_, Arc<AppState>>) -> Vec<RosterMember> {
    state.get_roster()
}

// ---------------------------------------------------------------------------
// Play Together host gamepad (mock-approved only). Exactly the four host UI
// paths; every one rejects through `require_gamepad_supported` before acting
// while no product path is validated, so all mutation branches stay dormant.
// The mock entry stays Rust-only (never bound here): no Tauri diagnostic
// bypass. Viewer input/focus is a separate future API.
// ---------------------------------------------------------------------------

#[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
#[tauri::command]
fn gamepad_capability(
    state: State<'_, Arc<AppState>>,
) -> crate::gamepad_control::GamepadCapabilityDto {
    state.gamepad_capability_dto()
}

#[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
#[tauri::command]
async fn gamepad_snapshot(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<crate::gamepad_control::GamepadPlayerRow>, String> {
    state.require_gamepad_supported()?;
    state.gamepad_snapshot().await
}

#[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
#[tauri::command]
async fn gamepad_provision(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.require_gamepad_supported()?;
    state.gamepad_provision().await
}

#[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
#[tauri::command]
#[allow(non_snake_case)]
async fn gamepad_grant_all(
    state: State<'_, Arc<AppState>>,
    snapshotIds: Vec<String>,
) -> Result<Vec<crate::gamepad_control::GamepadGrantOutcome>, String> {
    state.require_gamepad_supported()?;
    if snapshotIds.len() > crate::gamepad_control::MAX_GRANT_ALL_TARGETS {
        return Err("too many targets".to_string());
    }
    state.gamepad_grant_all(snapshotIds).await
}

#[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
#[tauri::command]
#[allow(non_snake_case)]
async fn gamepad_revoke_player(
    state: State<'_, Arc<AppState>>,
    snapshotId: String,
) -> Result<(), String> {
    state.require_gamepad_supported()?;
    state.gamepad_revoke_bound(&snapshotId).await
}

#[tauri::command]
async fn preview_source(
    state: State<'_, Arc<AppState>>,
    kind: String,
    id: String,
) -> Result<SourcePreview, String> {
    let owned = Arc::clone(&state);
    tokio::task::spawn_blocking(move || owned.preview_source(&kind, &id))
        .await
        .map_err(|e| format!("preview: {e}"))
}

#[tauri::command]
async fn preview_start(
    state: State<'_, Arc<AppState>>,
    kind: String,
    id: String,
    channel: Channel,
) -> Result<String, String> {
    // Device open rendezvouses (camera permission/first frame): never block
    // the async runtime on it.
    let owned = Arc::clone(&state);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cancel_guard = StartupCancelGuard::new(Arc::clone(&cancel));
    let result = tokio::task::spawn_blocking(move || {
        owned.preview_start_with_cancel(&kind, &id, channel, cancel)
    })
    .await
    .map_err(|e| format!("preview: {e}"))?;
    if result.is_ok() {
        cancel_guard.disarm();
    }
    result
}

#[tauri::command]
async fn preview_stop(state: State<'_, Arc<AppState>>, token: String) -> Result<(), String> {
    // Stopping joins the worker (bounded ~2 s): never on the synchronous
    // UI-command path — the token shape is unchanged, and stops stay
    // idempotent (unknown tokens are Ok).
    let owned = Arc::clone(&state);
    let _ = tokio::task::spawn_blocking(move || owned.preview_stop(&token)).await;
    Ok(())
}

#[tauri::command]
async fn selfview_start(
    state: State<'_, Arc<AppState>>,
    channel: Channel,
) -> Result<String, String> {
    // Attaching the tap is instant (no device open), but keep the async
    // shape for forward-compatibility with the preview commands.
    let owned = Arc::clone(&state);
    tokio::task::spawn_blocking(move || owned.selfview_start(channel))
        .await
        .map_err(|e| format!("prévia local: {e}"))?
}

#[tauri::command]
fn selfview_stop(state: State<'_, Arc<AppState>>, token: String) {
    state.selfview_stop(&token);
}

#[tauri::command]
fn get_media_counters(state: State<'_, Arc<AppState>>) -> Result<MediaCounters, String> {
    state.get_media_counters()
}

#[tauri::command]
fn set_server(state: State<'_, Arc<AppState>>, base: String) -> Result<String, String> {
    state.set_server(&base)
}

#[tauri::command]
fn get_e2e_plan(state: State<'_, Arc<AppState>>) -> Option<E2ePlan> {
    state.get_e2e_plan()
}

#[tauri::command]
fn e2e_status(state: State<'_, Arc<AppState>>, payload: String) -> Result<(), String> {
    state.e2e_status(&payload)
}

#[tauri::command]
fn e2e_read_code(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    state.e2e_read_code()
}

// ---------------------------------------------------------------------------
// P2P direct rooms (WSS + invite). Param spellings accept BOTH snake_case
// (Rust contract) and camelCase (the `api.ts` caller); the first `Some`
// wins, absent means default/empty. Guests join with `invite` only (the
// `gdvpn1.` string) plus the separate room `password` — no addresses.
// ---------------------------------------------------------------------------

#[tauri::command]
#[allow(non_snake_case)]
async fn p2p_start_host(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    nickname: String,
    password: String,
    room_name: Option<String>,
    roomName: Option<String>,
    bind_ip: Option<String>,
    bindIp: Option<String>,
) -> Result<P2pHostInfo, String> {
    let room = room_name.or(roomName);
    let bind = bind_ip
        .or(bindIp)
        .filter(|bind| !bind.trim().is_empty())
        .ok_or_else(|| "bind_ip obrigatório: use o IP exato da interface".to_string())?;
    state
        .p2p_start_host_on_port(
            &bind,
            &nickname,
            room,
            &password,
            p2p_host::DEFAULT_P2P_PORT,
            Some(app),
        )
        .await
}

#[tauri::command]
async fn p2p_stop_host(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.p2p_stop_host().await
}

#[tauri::command]
fn p2p_list_addresses(state: State<'_, Arc<AppState>>) -> Vec<p2p_host::P2pAddressInfo> {
    state.p2p_list_addresses()
}

#[tauri::command]
async fn p2p_join_guest(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    invite: String,
    nickname: String,
    password: String,
) -> Result<String, String> {
    state
        .p2p_join_guest_with_app(&invite, &nickname, &password, Some(app))
        .await
}

#[tauri::command]
async fn p2p_join_guest_ip(
    state: State<'_, Arc<AppState>>,
    app: AppHandle,
    endpoint: String,
    nickname: String,
    password: String,
    short_code: String,
) -> Result<String, String> {
    state
        .p2p_join_guest_ip_with_app(&endpoint, &nickname, &password, &short_code, Some(app))
        .await
}

#[tauri::command]
fn p2p_ip_join_available() -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
}

/// Tauri entry point with an explicit state (tests inject their own).
pub fn run_with(state: Arc<AppState>) {
    screen::install_decoder_backend();
    let log_state = Arc::clone(&state);
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .setup(move |app| {
            if let Ok(mut inner) = log_state.inner.lock() {
                inner.desktop = Some(app.handle().clone());
            }
            match app.path().app_log_dir() {
                Ok(dir) => log_state.set_session_log(session_log::SessionLog::init_in(&dir)),
                Err(e) => eprintln!("golive: log dir unavailable: {e}"),
            }
            log_state.session_log("session start".to_string());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            player::player_attach,
            player::player_detach,
            player::player_ack,
            player::player_context,
            player::player_audio,
            player::player_mute_all,
            player::player_popup,
            create_room,
            join_room,
            leave,
            start_share,
            video_codec_capabilities,
            stop_share,
            set_quality,
            list_sources,
            source_capabilities,
            list_audio_apps,
            set_audio_exclusions,
            watch,
            unwatch,
            get_snapshot,
            get_roster,
            #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
            gamepad_capability,
            #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
            gamepad_snapshot,
            #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
            gamepad_provision,
            #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
            gamepad_grant_all,
            #[cfg(any(feature = "gamepad-diagnostics", feature = "gamepad-lvh-experimental"))]
            gamepad_revoke_player,
            preview_source,
            preview_start,
            preview_stop,
            selfview_start,
            selfview_stop,
            get_media_counters,
            set_server,
            get_e2e_plan,
            e2e_status,
            e2e_read_code,
            p2p_start_host,
            p2p_stop_host,
            p2p_list_addresses,
            p2p_join_guest,
            p2p_join_guest_ip,
            p2p_ip_join_available,
        ])
        .run(tauri::generate_context!())
        .expect("tauri runtime");
}

/// Tauri entry point. Parses `--e2e-plan '<json>'` (absent = normal app).
pub fn run() {
    let state = Arc::new(AppState::new());
    match E2ePlan::from_args(std::env::args()) {
        Ok(Some(plan)) => {
            if let Err(e) = state.set_e2e_plan(plan) {
                eprintln!("e2e plan install failed: {e}");
                std::process::exit(2);
            }
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
    run_with(state);
}

#[cfg(test)]
mod e2e_plan_tests {
    use super::*;

    fn args(extra: &[&str]) -> impl Iterator<Item = String> {
        let mut v = vec!["goDrinking".to_owned()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v.into_iter()
    }

    const PLAN: &str = r#"{"role":"host","server":"http://127.0.0.1:1","password":"pw","nickname":"n","code_file":"c","status_file":"s"}"#;

    #[test]
    fn absent_flag_means_normal_app() {
        assert_eq!(E2ePlan::from_args(args(&[])).unwrap(), None);
        assert_eq!(E2ePlan::from_args(args(&["--other"])).unwrap(), None);
    }

    #[test]
    fn parses_host_and_viewer() {
        let plan = E2ePlan::from_args(args(&["--e2e-plan", PLAN]))
            .unwrap()
            .unwrap();
        assert_eq!(plan.role, "host");
        let viewer = PLAN.replace("\"host\"", "\"viewer\"");
        let plan = E2ePlan::from_args(args(&["--e2e-plan", &viewer]))
            .unwrap()
            .unwrap();
        assert_eq!(plan.role, "viewer");
    }

    #[test]
    fn e2e_quality_is_optional_and_validated() {
        let mut raw: serde_json::Value = serde_json::from_str(PLAN).unwrap();
        assert_eq!(
            E2ePlan::from_args(args(&["--e2e-plan", PLAN]))
                .unwrap()
                .unwrap()
                .quality,
            None
        );
        raw["quality"] = serde_json::json!({"w":1920,"h":1080,"bitrate_kbps":6000,"fps":60});
        let encoded = raw.to_string();
        assert_eq!(
            E2ePlan::from_args(args(&["--e2e-plan", &encoded]))
                .unwrap()
                .unwrap()
                .quality
                .unwrap()
                .fps,
            60
        );
        raw["quality"]["fps"] = serde_json::json!(0);
        assert!(E2ePlan::from_args(args(&["--e2e-plan", &raw.to_string()])).is_err());
    }

    #[test]
    fn share_defaults_to_none_and_accepts_display() {
        // Absent == synthetic (existing plans keep working unchanged).
        let plan = E2ePlan::from_args(args(&["--e2e-plan", PLAN]))
            .unwrap()
            .unwrap();
        assert_eq!(plan.share, None);
        // display:<id> passes through; empty/unknown share rejects at parse.
        let display = PLAN.replace('}', r#","share":"display:3"}"#);
        let plan = E2ePlan::from_args(args(&["--e2e-plan", &display]))
            .unwrap()
            .unwrap();
        assert_eq!(plan.share.as_deref(), Some("display:3"));
        let empty = PLAN.replace('}', r#","share":""}"#);
        assert!(E2ePlan::from_args(args(&["--e2e-plan", &empty])).is_err());
        let bogus = PLAN.replace('}', r#","share":"screen"}"#);
        assert!(E2ePlan::from_args(args(&["--e2e-plan", &bogus])).is_err());
    }

    #[test]
    fn rejects_bad_role_json_and_empty_fields() {
        assert!(E2ePlan::from_args(args(&["--e2e-plan"])).is_err());
        assert!(E2ePlan::from_args(args(&["--e2e-plan", "{}"])).is_err());
        let bad_role = PLAN.replace("\"host\"", "\"cameraman\"");
        assert!(E2ePlan::from_args(args(&["--e2e-plan", &bad_role])).is_err());
        let empty = PLAN.replace("\"n\"", "\"\"");
        assert!(E2ePlan::from_args(args(&["--e2e-plan", &empty])).is_err());
    }

    #[test]
    fn test_only_commands_need_a_plan() {
        let state = AppState::new();
        assert_eq!(state.get_e2e_plan(), None);
        assert_eq!(state.e2e_status("{}"), Err("e2e not active".to_string()));
        assert_eq!(state.e2e_read_code(), Err("e2e not active".to_string()));
    }

    #[test]
    fn status_refuses_secrets_and_non_objects() {
        let state = AppState::new();
        state
            .set_e2e_plan(
                E2ePlan::from_args(args(&["--e2e-plan", PLAN]))
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
        assert!(state.e2e_status("[1,2]").is_err());
        assert!(state.e2e_status(r#"{"token":"x"}"#).is_err());
        assert!(state.e2e_status(r#"{"sdp":"v=0"}"#).is_err());
        // Clean payloads to a temp file succeed.
        let dir = std::env::temp_dir().join("golive-e2e-unit");
        let _ = std::fs::create_dir_all(&dir);
        let status = dir.join("s.json");
        let mut plan = E2ePlan::from_args(args(&["--e2e-plan", PLAN]))
            .unwrap()
            .unwrap();
        plan.status_file = status.to_string_lossy().into_owned();
        let state = AppState::new();
        state.set_e2e_plan(plan).unwrap();
        state.e2e_status(r#"{"state":"ok"}"#).unwrap();
        assert_eq!(
            std::fs::read_to_string(&status).unwrap(),
            r#"{"state":"ok"}"#
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod preview_command_tests {
    use super::*;
    use tauri::ipc::{Channel, InvokeResponseBody};

    #[test]
    fn preview_start_rejects_unknown_kind_without_touching_os() {
        let state = Arc::new(AppState::new());
        assert!(state
            .preview_start("screen", "1", Channel::new(|_| Ok(())))
            .is_err());
        assert!(state
            .preview_start("", "", Channel::new(|_| Ok(())))
            .is_err());
        // Unknown tokens stop silently (idempotent by design).
        state.preview_stop("pv-nope");
        state.stop_all_previews();
    }

    #[test]
    #[ignore]
    fn hw_preview_command_streams_glp2_to_channel() {
        // Real webcam through the Tauri command layer (no webview involved).
        // Run explicitly, serially (single-open device):
        // cargo test -p golive-app --lib hw_preview_command -- --ignored --nocapture --test-threads=1
        use std::time::Duration;
        let listed = screen::enumerate_sources().expect("real enumerate");
        let cams: Vec<_> = listed
            .iter()
            .filter(|s| s.kind == golive_platform::SourceKind::Camera)
            .collect();
        if cams.is_empty() {
            eprintln!("no camera on this machine; skipping");
            return;
        }
        let state = Arc::new(AppState::new());
        for cam in cams {
            // A device may open yet never deliver frames (virtual cameras) —
            // only received bytes prove a previewable webcam.
            let (tx_one, rx_one) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
            let channel = Channel::new(move |body| {
                if let InvokeResponseBody::Raw(bytes) = body {
                    let _ = tx_one.try_send(bytes);
                }
                Ok(())
            });
            let token = match state.preview_start("camera", &cam.id, channel) {
                Ok(token) => token,
                Err(e) => {
                    eprintln!("preview skipping camera: {e}");
                    continue;
                }
            };
            let mut frames = Vec::new();
            let mut live = true;
            for _ in 0..3 {
                match rx_one.recv_timeout(Duration::from_secs(12)) {
                    Ok(bytes) => {
                        assert!(bytes.len() > 20 && &bytes[..4] == b"GLP2");
                        frames.push(bytes);
                    }
                    Err(e) => {
                        eprintln!("preview camera without frames: {e}");
                        live = false;
                        break;
                    }
                }
            }
            // Stop is idempotent; the sweep covers the rest.
            state.preview_stop(&token);
            state.preview_stop(&token);
            if live {
                assert_eq!(frames.len(), 3);
                state.stop_all_previews();
                return;
            }
        }
        state.stop_all_previews();
        panic!("a previewable webcam");
    }
}

#[cfg(test)]
mod share_source_tests {
    use super::*;

    #[test]
    fn parses_all_four_kinds() {
        assert!(matches!(
            ShareSource::parse("synthetic").unwrap(),
            ShareSource::Synthetic
        ));
        assert!(matches!(
            ShareSource::parse("movie:/tmp/a.mp4").unwrap(),
            ShareSource::Movie(_)
        ));
        assert!(matches!(
            ShareSource::parse("display:1").unwrap(),
            ShareSource::Display(_)
        ));
        assert!(matches!(
            ShareSource::parse("window:42").unwrap(),
            ShareSource::Window(_)
        ));
        assert!(matches!(
            ShareSource::parse("camera:0").unwrap(),
            ShareSource::Camera(_)
        ));
    }

    #[test]
    fn parses_combo_screen_plus_camera() {
        match ShareSource::parse("combo:display:1+camera:0").unwrap() {
            ShareSource::Combo { screen, camera } => {
                assert!(matches!(*screen, ShareSource::Display(_)));
                assert_eq!(camera, "0");
            }
            other => panic!("expected combo, got {other:?}"),
        }
        match ShareSource::parse("combo:window:42+camera:1").unwrap() {
            ShareSource::Combo { screen, camera } => {
                assert!(matches!(*screen, ShareSource::Window(_)));
                assert_eq!(camera, "1");
            }
            other => panic!("expected combo, got {other:?}"),
        }
        // Screen half must be display/window; camera id must exist.
        assert!(ShareSource::parse("combo:camera:0+camera:1").is_err());
        assert!(ShareSource::parse("combo:synthetic+camera:0").is_err());
        assert!(ShareSource::parse("combo:display:1+camera:").is_err());
        assert!(ShareSource::parse("combo:display:1").is_err());
        assert!(ShareSource::parse("combo:").is_err());
    }

    #[test]
    fn rejects_empty_ids_and_unknown() {
        assert!(ShareSource::parse("display:").is_err());
        assert!(ShareSource::parse("display:   ").is_err());
        assert!(ShareSource::parse("window:").is_err());
        assert!(ShareSource::parse("camera:").is_err());
        assert!(ShareSource::parse("camera:   ").is_err());
        assert!(ShareSource::parse("movie:").is_err());
        assert!(ShareSource::parse("screen").is_err());
        assert!(ShareSource::parse("").is_err());
    }

    #[test]
    fn window_share_uses_window_audio_display_does_not() {
        let window = ShareSource::parse("window:42").unwrap();
        let display = ShareSource::parse("display:\\\\.\\DISPLAY1").unwrap();
        let camera = ShareSource::parse("camera:0").unwrap();
        let combo_window = ShareSource::parse("combo:window:42+camera:0").unwrap();
        let combo_display = ShareSource::parse("combo:display:1+camera:0").unwrap();
        assert_eq!(window_audio_id(&window), Some("42"));
        assert_eq!(window_audio_id(&display), None);
        assert_eq!(window_audio_id(&camera), None);
        // Combo inherits the screen half's audio: window taps, display ducks.
        assert_eq!(window_audio_id(&combo_window), Some("42"));
        assert_eq!(window_audio_id(&combo_display), None);
        assert_eq!(window_audio_id(&ShareSource::Synthetic), None);
    }

    #[test]
    fn initial_share_profile_keeps_requested_high_not_720p() {
        let high = Quality::P1080.profile();
        let got = initial_share_profile(Some(high)).expect("high");
        assert_eq!((got.w, got.h, got.fps), (1920, 1080, 60));
        let default = initial_share_profile(None).expect("default");
        assert_eq!((default.w, default.h, default.fps), (1280, 720, 30));
        assert!(initial_share_profile(Some(QualityProfile {
            w: 1,
            h: 1,
            bitrate_kbps: 10,
            fps: 0,
        }))
        .is_err());
    }

    // NOTE: Display/Window must never resolve to synthetic silently. That
    // invariant holds structurally: start_share matches ShareSource
    // exhaustively with no wildcard arm, and both capture arms go through
    // screen::start_capture_for (OS-backed, typed errors). A silent fallback
    // cannot compile here without touching that match.
}

#[cfg(test)]
mod roster_tests {
    use super::*;

    #[test]
    fn offline_roster_pull_is_empty_never_errors() {
        // No signal client yet (fresh state): pull returns empty instead of
        // erroring — the event listener fills the roster in once WS connects.
        let state = AppState::new();
        assert!(state.get_roster().is_empty());
    }

    #[test]
    fn preview_unknown_kind_is_null_never_errors() {
        // No OS contact on this path: unknown kind short-circuits to a null
        // thumbnail (the modal lists sources regardless).
        let state = AppState::new();
        let preview = state.preview_source("bogus", "1");
        assert!(preview.data_url.is_none());
        assert_eq!((preview.w, preview.h), (0, 0));
    }
}

#[cfg(test)]
mod quality_tests {
    use super::*;
    use golive_core::media::EngineKind;
    use std::time::Duration;

    fn args(w: u32, h: u32, bitrate_kbps: u32, fps: u32) -> SetQualityArgs {
        SetQualityArgs {
            w,
            h,
            bitrate_kbps,
            fps,
            preset: None,
        }
    }

    /// Wire regression: canonical snake_case and legacy camelCase spellings
    /// deserialize to the same args struct (kept tolerant for any caller).

    /// Payload tolerance: flat snake and legacy camel spellings bind.

    /// Seeds one live software publisher (synthetic) + default effective,
    /// bypassing room/signal: `set_quality` only touches publishers.
    /// Returns the state plus the publisher's event channel (proves IDR +
    /// fence without any forward task).
    async fn live_state() -> (
        Arc<AppState>,
        tokio::sync::mpsc::UnboundedReceiver<golive_core::media::MediaEvent>,
    ) {
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let publisher = Publisher::start_with_profile(
            VideoSource::SyntheticBall,
            Quality::P720.profile(),
            EngineKind::Software,
            None,
            event_tx,
        )
        .await
        .expect("test publisher starts");
        let state = Arc::new(AppState::new());
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.publishers.insert(
                "watcher".into(),
                PublishSession {
                    publisher: Arc::new(tokio::sync::Mutex::new(publisher)),
                    owner_fence: Fence::idle(),
                    wire: WireIds::default(),
                    remote_ready: false,
                    pending_remote: Vec::new(),
                    direct_peer: None,
                    bridge: None,
                },
            );
            inner.share_profile = Some(EffectiveQuality {
                profile: Quality::P720.profile(),
                generation: 0,
            });
        }
        (state, event_rx)
    }

    async fn recv_timeout(
        event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<golive_core::media::MediaEvent>,
        secs: u64,
    ) -> Option<golive_core::media::MediaEvent> {
        tokio::time::timeout(Duration::from_secs(secs), event_rx.recv())
            .await
            .ok()
            .flatten()
    }

    #[tokio::test]
    async fn valid_applies_with_idr_and_fence_snapshot_reflects() {
        let (state, mut event_rx) = live_state().await;
        // Liveness first (initial IDR), so the post-reconfig IDR is
        // attributable below.
        let mut live = false;
        for _ in 0..150 {
            match recv_timeout(&mut event_rx, 1).await {
                Some(golive_core::media::MediaEvent::Keyframe) => {
                    live = true;
                    break;
                }
                Some(golive_core::media::MediaEvent::Error(detail)) => {
                    panic!("encode failed: {detail}")
                }
                _ => {}
            }
        }
        assert!(live, "stream alive before set_quality");
        // Valid profile applies through the command method (no AppHandle).
        let effective = state
            .set_quality(None, args(640, 360, 1000, 15))
            .await
            .expect("valid profile applies");
        assert_eq!((effective.profile.w, effective.profile.h), (640, 360));
        assert_eq!(effective.profile.bitrate_kbps, 1000);
        // Fence + forced IDR land on the publisher's own channel.
        let mut gen_seen = false;
        let mut post_idr = false;
        for _ in 0..200 {
            match recv_timeout(&mut event_rx, 1).await {
                Some(golive_core::media::MediaEvent::Stats(stats)) => {
                    if stats.generation == 1 {
                        gen_seen = true;
                    }
                }
                Some(golive_core::media::MediaEvent::Keyframe) => {
                    if gen_seen {
                        post_idr = true;
                        break;
                    }
                }
                _ => {}
            }
            if gen_seen && post_idr {
                break;
            }
        }
        assert!(gen_seen, "generation fence bumps");
        assert!(post_idr, "forced IDR after apply");
        // Snapshot reflects the effective profile (generation follows via
        // the forward task; the stored profile is authoritative here) plus
        // the live encode backend for the UI badge/diagnostics.
        let counters = state.get_media_counters().expect("counters");
        let stored = counters.effective.expect("effective present");
        assert_eq!((stored.profile.w, stored.profile.h), (640, 360));
        assert_eq!(counters.backend.as_deref(), Some("openh264"));
        // Teardown: stop the publisher explicitly (encode thread joins).
        let publisher = {
            state
                .inner
                .lock()
                .expect("state lock")
                .publishers
                .remove("watcher")
                .map(|session| session.publisher)
        };
        if let Some(publisher) = publisher {
            publisher.lock().await.stop().await;
        }
    }

    #[tokio::test]
    async fn set_quality_never_writes_generation_backwards() {
        // Race: set_quality snapshots previous (gen 0), then parks on the
        // publisher/bridge awaits while the encode loop applies the reconfig
        // and the forward task bumps share_profile.generation to 1. The
        // final store must take the max, never erase the observed bump.
        // No real bridge in unit tests (needs OS capture), so the publisher
        // mutex is held to open the same await window deterministically.
        let (state, _event_rx) = live_state().await;
        let publisher = {
            state
                .inner
                .lock()
                .expect("state lock")
                .publishers
                .get("watcher")
                .expect("watcher")
                .publisher
                .clone()
        };
        let guard = publisher.lock().await;
        let parked = Arc::clone(&state);
        let task =
            tokio::spawn(async move { parked.set_quality(None, args(640, 360, 1000, 15)).await });
        // The parked call can only have snapshotted previous (gen 0) by now:
        // it cannot proceed past the held publisher lock.
        tokio::time::sleep(Duration::from_millis(100)).await;
        {
            let mut inner = state.inner.lock().expect("state lock");
            if let Some(share) = inner.share_profile.as_mut() {
                share.generation = 1;
            }
        }
        drop(guard);
        let effective = task.await.expect("join").expect("set_quality applies");
        assert!(
            effective.generation >= 1,
            "stale snapshot must not clobber the observed bump (got {})",
            effective.generation
        );
        let stored = state
            .get_media_counters()
            .expect("counters")
            .effective
            .expect("effective present");
        assert_eq!((stored.profile.w, stored.profile.h), (640, 360));
        assert!(
            stored.generation >= 1,
            "stored generation keeps the bump (got {})",
            stored.generation
        );
        // Teardown: stop the publisher explicitly (encode thread joins).
        let publisher = {
            state
                .inner
                .lock()
                .expect("state lock")
                .publishers
                .remove("watcher")
                .map(|session| session.publisher)
        };
        if let Some(publisher) = publisher {
            publisher.lock().await.stop().await;
        }
    }

    #[tokio::test]
    async fn invalid_rejects_without_touching_stream() {
        let (state, _event_rx) = live_state().await;
        // Odd dims are ACCEPTED (core floors to even in the encoder); only
        // ranges + unknown presets reject. Errors are typed + redacted.
        let odd = state
            .set_quality(None, args(641, 360, 1000, 15))
            .await
            .expect("odd dims accepted, normalized downstream");
        assert_eq!(odd.profile.w, 641);
        // Out-of-range bitrate/fps + unknown preset reject without touching
        // the stream.
        let err = state
            .set_quality(None, args(640, 360, 50, 15))
            .await
            .expect_err("bitrate range rejected");
        assert!(err.starts_with("qualidade:"), "{err}");
        assert!(state
            .set_quality(None, args(640, 360, 50, 15))
            .await
            .is_err());
        assert!(state
            .set_quality(None, args(640, 360, 1000, 0))
            .await
            .is_err());
        assert!(state
            .set_quality(
                None,
                SetQualityArgs {
                    preset: Some("ultra".into()),
                    ..args(640, 360, 1000, 15)
                }
            )
            .await
            .is_err());
        // Effective tracks the last ACCEPTED profile (odd included); the
        // rejects above left it untouched, and the encoder still runs:
        // a later valid switch applies cleanly.
        let stored = state
            .get_media_counters()
            .expect("counters")
            .effective
            .expect("effective present");
        assert_eq!((stored.profile.w, stored.profile.h), (641, 360));
        assert_eq!(stored.generation, 0);
        state
            .set_quality(None, args(480, 270, 800, 15))
            .await
            .expect("encoder alive: later valid applies");
        let stored = state
            .get_media_counters()
            .expect("counters")
            .effective
            .expect("effective present");
        assert_eq!((stored.profile.w, stored.profile.h), (480, 270));
        let publisher = {
            state
                .inner
                .lock()
                .expect("state lock")
                .publishers
                .remove("watcher")
                .map(|session| session.publisher)
        };
        if let Some(publisher) = publisher {
            publisher.lock().await.stop().await;
        }
    }

    #[tokio::test]
    async fn rejects_when_not_sharing() {
        let state = Arc::new(AppState::new());
        let err = state
            .set_quality(None, args(640, 360, 1000, 15))
            .await
            .expect_err("no publishers");
        assert_eq!(err, "not sharing");
        assert!(state
            .get_media_counters()
            .expect("counters")
            .effective
            .is_none());
    }

    #[test]
    fn backend_note_triages_fallback_deterministically() {
        // Hardware and absence carry no note.
        assert_eq!(backend_note_for(None), None);
        assert_eq!(backend_note_for(Some("videotoolbox")), None);
        assert_eq!(backend_note_for(Some("nvenc")), None);
        assert_eq!(backend_note_for(Some("whatever")), None);
        // Software fallback always explains itself, never with secrets.
        let hook_was_set = std::env::var_os("GOLIVE_DISABLE_HW").is_some();
        std::env::set_var("GOLIVE_DISABLE_HW", "1");
        let hooked = backend_note_for(Some("openh264")).expect("note");
        assert!(hooked.contains("GOLIVE_DISABLE_HW"), "{hooked}");
        if hook_was_set {
            std::env::set_var("GOLIVE_DISABLE_HW", "1");
        } else {
            std::env::remove_var("GOLIVE_DISABLE_HW");
        }
        let plain = backend_note_for(Some("openh264")).expect("note");
        assert!(!plain.is_empty());
        for note in [hooked, plain] {
            let lower = note.to_lowercase();
            for banned in ["sdp", "candidate", "token", "password", "192.168"] {
                assert!(!lower.contains(banned), "secret-adjacent in note: {note}");
            }
        }
    }
}

#[cfg(test)]
mod operation_tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[tokio::test]
    async fn unwatch_cannot_clear_fences_during_another_operation() {
        let state = Arc::new(AppState::new());
        {
            let mut inner = state.inner.lock().unwrap();
            let join = inner.owner.begin_join().unwrap();
            inner.owner.complete_opened(&join).unwrap();
            let fence = inner.owner.watch_remote("ana").unwrap();
            inner.viewers.insert(
                "ana".into(),
                WatchSession {
                    playback: None,
                    fence,
                    viewer: None,
                    adopted: None,
                    alive: None,
                    remote_ready: false,
                    pending_remote: Vec::new(),
                    direct_peer: None,
                    #[cfg(feature = "pyrowave-experimental")]
                    pyro: None,
                },
            );
        }
        let operation = state.operations.lock().await;
        let mut unwatch = Box::pin(state.unwatch("ana"));
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(unwatch.as_mut().poll(&mut context), Poll::Pending));
        assert!(state.inner.lock().unwrap().viewers.contains_key("ana"));
        drop(operation);
        unwatch.await.unwrap();
        assert!(!state.inner.lock().unwrap().viewers.contains_key("ana"));
    }

    #[tokio::test]
    async fn watch_two_hosts_keeps_independent_sessions() {
        let state = Arc::new(AppState::new());
        {
            let mut inner = state.inner.lock().unwrap();
            let join = inner.owner.begin_join().unwrap();
            inner.owner.complete_opened(&join).unwrap();
            for host in ["host-a", "host-b"] {
                let fence = inner.owner.watch_remote(host).unwrap();
                inner.viewers.insert(
                    host.into(),
                    WatchSession {
                        playback: None,
                        fence,
                        viewer: None,
                        adopted: None,
                        alive: None,
                        remote_ready: false,
                        pending_remote: Vec::new(),
                        direct_peer: None,
                        #[cfg(feature = "pyrowave-experimental")]
                        pyro: None,
                    },
                );
            }
        }
        {
            let inner = state.inner.lock().unwrap();
            assert_eq!(inner.viewers.len(), 2);
            assert!(inner.viewers.contains_key("host-a"));
            assert!(inner.viewers.contains_key("host-b"));
            let mut names = inner.owner.watchers();
            names.sort();
            assert_eq!(names, vec!["host-a".to_owned(), "host-b".to_owned()]);
        }
        state.unwatch("host-a").await.unwrap();
        {
            let inner = state.inner.lock().unwrap();
            assert!(!inner.viewers.contains_key("host-a"));
            assert!(inner.viewers.contains_key("host-b"));
            assert_eq!(inner.owner.watchers(), vec!["host-b".to_owned()]);
        }
    }

    #[test]
    fn watch_session_dying_only_counts_explicit_teardown() {
        // The re-watch replace path must fire exactly for sessions the
        // window-death path abandoned — never for fresh intents (alive None,
        // pre-adoption) or live sessions.
        fn session(alive: Option<bool>) -> WatchSession {
            WatchSession {
                playback: None,
                fence: Fence::idle(),
                viewer: None,
                adopted: None,
                alive: alive.map(|flag| Arc::new(std::sync::atomic::AtomicBool::new(flag))),
                remote_ready: false,
                pending_remote: Vec::new(),
                direct_peer: None,
                #[cfg(feature = "pyrowave-experimental")]
                pyro: None,
            }
        }
        assert!(
            !watch_session_is_dying(&session(None)),
            "fresh intent is not dying"
        );
        assert!(
            !watch_session_is_dying(&session(Some(true))),
            "live session is not dying"
        );
        assert!(
            watch_session_is_dying(&session(Some(false))),
            "torn-down session is dying"
        );
    }

    #[tokio::test]
    async fn unwatch_one_host_does_not_wipe_the_other_session_or_counters() {
        let state = Arc::new(AppState::new());
        {
            let mut inner = state.inner.lock().unwrap();
            let join = inner.owner.begin_join().unwrap();
            inner.owner.complete_opened(&join).unwrap();
            for host in ["host-a", "host-b"] {
                let fence = inner.owner.watch_remote(host).unwrap();
                inner.viewers.insert(
                    host.into(),
                    WatchSession {
                        playback: None,
                        fence,
                        viewer: None,
                        adopted: Some(WireIds {
                            session: "1".into(),
                            share: "2".into(),
                            link: host.into(),
                            attempt: "1".into(),
                        }),
                        alive: None,
                        remote_ready: true,
                        pending_remote: vec![PendingCandidate {
                            candidate: "cand".into(),
                            wire: WireIds {
                                session: "1".into(),
                                share: "2".into(),
                                link: host.into(),
                                attempt: "1".into(),
                            },
                            ip: None,
                            from: "host-a".into(),
                            to: "self".into(),
                        }],
                        direct_peer: None,
                        #[cfg(feature = "pyrowave-experimental")]
                        pyro: None,
                    },
                );
            }
            inner.media_counters.connected = true;
            inner.media_counters.frames = 40;
        }
        state.unwatch("host-a").await.unwrap();
        let inner = state.inner.lock().unwrap();
        let other = inner.viewers.get("host-b").expect("host-b remains");
        assert_eq!(
            other.adopted.as_ref().map(|ids| ids.link.as_str()),
            Some("host-b")
        );
        assert!(other.remote_ready);
        assert_eq!(other.pending_remote.len(), 1);
        assert!(inner.media_counters.connected);
        assert_eq!(inner.media_counters.frames, 40);
    }
}

#[cfg(test)]
mod selfview_resubscribe_tests {
    use super::*;

    fn i420(w: usize, h: usize, fill: u8) -> golive_core::media::I420Frame {
        golive_core::media::I420Frame {
            w,
            h,
            data: vec![fill; w * h * 3 / 2],
        }
    }

    #[test]
    fn pack_selfview_frame_is_glp2_format1_and_skips_odd() {
        let bytes = pack_selfview_frame(&i420(4, 2, 7), 9).expect("even packs");
        assert_eq!(&bytes[..4], b"GLP2");
        assert_eq!(&bytes[4..8], &9u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &4u32.to_le_bytes());
        assert_eq!(&bytes[12..16], &2u32.to_le_bytes());
        assert_eq!(&bytes[16..20], &1u32.to_le_bytes(), "self-view is I420");
        assert_eq!(&bytes[20..], vec![7u8; 12].as_slice());
        // Odd dims and bad lengths skip (frontend rejects odd the same way).
        assert!(pack_selfview_frame(&i420(3, 2, 0), 0).is_none());
        let mut bad = i420(4, 2, 0);
        bad.data.pop();
        assert!(pack_selfview_frame(&bad, 0).is_none());
    }

    #[test]
    fn forwarder_survives_bridge_replacement_with_continuous_seq() {
        // Bridge 1 delivers one frame, then is replaced: the forwarder picks
        // up bridge 2's feed on its own, seq continuing (one tile stream).
        let (tx1, rx1) = std::sync::mpsc::channel();
        tx1.send(i420(2, 2, 10)).unwrap();
        drop(tx1);
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(i420(2, 2, 20)).unwrap();
        drop(tx2);
        let mut slot = Some(rx2);
        let mut reattach = move || slot.take();
        let stop = AtomicBool::new(false);
        let mut sent = Vec::new();
        let mut send = |bytes: Vec<u8>| {
            sent.push(bytes);
            true
        };
        forward_selfview(
            rx1,
            &stop,
            std::time::Duration::from_millis(200),
            &mut reattach,
            &mut send,
        );
        assert_eq!(sent.len(), 2, "both bridges delivered");
        assert_eq!(&sent[0][4..8], &0u32.to_le_bytes());
        assert_eq!(&sent[1][4..8], &1u32.to_le_bytes(), "seq continues");
        for bytes in &sent {
            assert_eq!(&bytes[..4], b"GLP2");
            assert_eq!(&bytes[16..20], &1u32.to_le_bytes());
        }
        // Payloads prove the handoff: bridge 1 filled 10s, bridge 2 20s.
        assert!(sent[0][20..].iter().all(|b| *b == 10));
        assert!(sent[1][20..].iter().all(|b| *b == 20));
    }

    #[test]
    fn forwarder_ends_on_stop_without_a_bridge() {
        // Share ended (no bridge to reattach) and the tile hid: prompt end,
        // nothing shipped.
        let (_tx, rx) = std::sync::mpsc::channel::<golive_core::media::I420Frame>();
        let stop = AtomicBool::new(true);
        let mut reattach = || None;
        let mut sent = Vec::new();
        let mut send = |bytes: Vec<u8>| {
            sent.push(bytes);
            true
        };
        forward_selfview(
            rx,
            &stop,
            std::time::Duration::from_secs(5),
            &mut reattach,
            &mut send,
        );
        assert!(sent.is_empty());
    }

    #[test]
    fn forwarder_ends_when_downstream_dies() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(i420(2, 2, 1)).unwrap();
        let stop = AtomicBool::new(false);
        let mut reattach = || None;
        let mut send = |_: Vec<u8>| false;
        forward_selfview(
            rx,
            &stop,
            std::time::Duration::from_millis(10),
            &mut reattach,
            &mut send,
        );
    }
}

#[cfg(test)]
mod pending_preview_tests {
    use super::*;

    #[test]
    fn sweep_cancels_pending_authorization_before_late_grant_can_open() {
        let registry = Arc::new(Mutex::new(PreviewRegistry::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let token = "pending-preview".to_owned();
        registry
            .lock()
            .unwrap()
            .register(token.clone(), Arc::clone(&cancel));
        let (auth_tx, auth_rx) = std::sync::mpsc::channel::<bool>();
        let opens = Arc::new(AtomicU64::new(0));
        let previews = Arc::new(AtomicU64::new(0));
        let worker_registry = Arc::clone(&registry);
        let worker_cancel = Arc::clone(&cancel);
        let worker_opens = Arc::clone(&opens);
        let worker_previews = Arc::clone(&previews);
        let worker_token = token.clone();
        let worker = std::thread::spawn(move || {
            assert!(auth_rx.recv().unwrap());
            let may_start = worker_registry
                .lock()
                .unwrap()
                .is_pending(&worker_token, &worker_cancel);
            if !may_start {
                return;
            }
            worker_opens.fetch_add(1, Ordering::Relaxed);
            worker_previews.fetch_add(1, Ordering::Relaxed);
        });
        // Startup is paused at its authorization callback while leave/sweep
        // removes and cancels the pending registration.
        let handles = registry.lock().unwrap().sweep();
        assert!(handles.is_empty());
        auth_tx.send(true).unwrap(); // delayed grant
        worker.join().unwrap();
        assert_eq!(opens.load(Ordering::Relaxed), 0);
        assert_eq!(previews.load(Ordering::Relaxed), 0);
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn cancel_after_readiness_before_promotion_disposes_stale_handle() {
        let mut registry = PreviewRegistry::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = "ready-but-swept".to_owned();
        registry.register(token.clone(), Arc::clone(&cancel));
        let handle = screen::preview_handle_for_test(Arc::clone(&cancel));
        let handles = registry.sweep();
        assert!(handles.is_empty());
        let mut stale_handle = match registry.promote(&token, &cancel, handle) {
            Ok(()) => panic!("swept preview must not become active"),
            Err(handle) => handle,
        };
        // The production caller owns and tears down the rejected handle after
        // releasing the registry lock.
        assert!(stale_handle.stop().is_ok());
        assert!(!registry.is_active(&token, &cancel));
    }

    #[test]
    fn take_returns_handle_without_joining_worker() {
        // take() marks cancel and hands the handle out; the bounded join
        // happens in stop(), outside any registry lock — take itself must
        // never block on the worker. The test handle only exits once its
        // stop flag is set, so a join inside take would hang this test; a
        // prompt return plus a successful outside stop pins the split.
        let mut registry = PreviewRegistry::default();
        let cancel = Arc::new(AtomicBool::new(false));
        registry.register("pv-1".into(), Arc::clone(&cancel));
        let handle = screen::preview_handle_for_test(Arc::clone(&cancel));
        registry
            .promote("pv-1", &cancel, handle)
            .ok()
            .expect("promotion");
        let start = std::time::Instant::now();
        let mut handle = registry.take("pv-1").expect("handle out");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "take must not join the worker"
        );
        assert!(cancel.load(Ordering::Acquire));
        assert!(!registry.is_active("pv-1", &cancel));
        assert!(handle.stop().is_ok());
    }

    #[test]
    fn sweeping_active_and_pending_previews_cancels_both_and_returns_handles() {
        let mut registry = PreviewRegistry::default();
        let active_cancel = Arc::new(AtomicBool::new(false));
        let active_token = "active".to_owned();
        registry.register(active_token.clone(), Arc::clone(&active_cancel));
        let handle = screen::preview_handle_for_test(Arc::clone(&active_cancel));
        registry
            .promote(&active_token, &active_cancel, handle)
            .ok()
            .expect("promotion");
        let pending_cancel = Arc::new(AtomicBool::new(false));
        registry.register("pending".into(), Arc::clone(&pending_cancel));
        let handles = registry.sweep();
        assert_eq!(handles.len(), 1);
        assert!(active_cancel.load(Ordering::Acquire));
        assert!(pending_cancel.load(Ordering::Acquire));
        assert!(!registry.is_active(&active_token, &active_cancel));
        for mut handle in handles {
            assert!(handle.stop().is_ok());
        }
    }
}

#[cfg(test)]
mod p2p_command_tests {
    use super::*;
    use golive_core::room_invite::HostVpnCredentials;
    use std::net::{Ipv4Addr, SocketAddrV4};

    /// Mint an invite for a DIFFERENT room CA but the live endpoint: the
    /// guest TLS handshake must fail (exclusive trust, no cross-room CA).
    fn wrong_ca_invite_for(port: u16) -> String {
        HostVpnCredentials::generate(Ipv4Addr::LOCALHOST)
            .expect("room creds")
            .invite_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
            .expect("invite")
    }

    /// Direct-room staged share builds a REAL guarded publisher (route-bound
    /// UDP + expected peer + route-enabled PC) on first attributed watch —
    /// with no roster, no signal, and no placeholder PC. A second watcher
    /// forks a fresh guard (never shares one). This executes the whole
    /// delta-3 build path headlessly (synthetic source, loopback route).
    #[tokio::test]
    async fn direct_staged_share_builds_guarded_publishers() {
        use crate::private_net::PrivateRoute;

        let state = Arc::new(AppState::new());
        let local = Ipv4Addr::LOCALHOST;
        {
            let inner = state.inner.lock().expect("state lock");
            let join = inner.owner.begin_join().expect("begin join");
            inner.owner.complete_opened(&join).expect("opened");
            let start = inner.owner.begin_share_start().expect("begin share");
            inner.owner.complete_share_live(&start).expect("live");
        }
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.room_mode = RoomMode::Direct {
                route: PrivateRoute::for_local(local).expect("loopback route"),
            };
            inner.share_source = Some(ShareSource::Synthetic);
            inner.share_profile = Some(EffectiveQuality {
                profile: Quality::P720.profile(),
                generation: 0,
            });
            inner.staged_direct = Some(StagedDirect {
                video: VideoSource::SyntheticBall,
                bridge: None,
            });
        }
        // No publisher exists before the first attributed watch.
        assert_eq!(state.get_media_counters().expect("counters").guarded, 0);
        for watcher in ["bravo", "charlie"] {
            let fence = {
                let inner = state.inner.lock().expect("state lock");
                inner.owner.watch(watcher).expect("watch fence")
            };
            let wire = WireIds {
                session: "1".into(),
                share: "2".into(),
                link: watcher.into(),
                attempt: "1".into(),
            };
            assert!(
                state
                    .adopt_fresh_session(
                        None,
                        watcher,
                        fence,
                        wire,
                        Some(std::net::IpAddr::V4(local))
                    )
                    .await,
                "{watcher} must adopt"
            );
        }
        let counters = state.get_media_counters().expect("counters");
        assert_eq!(counters.guarded, 2, "one fresh guard per watcher");
        // Every adopted link pins the attributed watcher IP.
        {
            let inner = state.inner.lock().expect("state lock");
            assert_eq!(inner.publishers.len(), 2);
            for session in inner.publishers.values() {
                assert_eq!(session.direct_peer, Some(std::net::IpAddr::V4(local)));
            }
        }
        state.leave().await.expect("leave cleans staged state");
        assert!(state.inner.lock().unwrap().staged_direct.is_none());
    }

    #[tokio::test]
    async fn guest_rejects_garbage_invites_before_network() {
        // Invite shape is enforced by the core parser: hostnames, raw
        // addresses and truncated strings never reach a socket.
        for bad in [
            "",
            "   ",
            "overlay.local",
            "127.0.0.1:18790",
            "ws://127.0.0.1:18790/ws",
            "gdvpn1.",
            "gdvpn1.!!!not-base64!!!",
            "gdvpn2.e30",
        ] {
            let guest = Arc::new(AppState::new());
            assert!(
                guest
                    .p2p_join_guest(bad, "Guest", "senha-forte")
                    .await
                    .is_err(),
                "{bad:?} must not dial"
            );
            assert!(guest.get_roster().is_empty());
        }
    }

    #[tokio::test]
    async fn leave_if_direct_session_ignores_stale_and_stays_usable() {
        // A stale (or absent) session must be a safe no-op: no teardown,
        // no reentrant lock, no wedged serialization — the state stays
        // usable afterwards (a fresh validation still rejects cleanly
        // instead of hanging).
        let state = Arc::new(AppState::new());
        assert!(
            !state
                .leave_if_direct_session("room".into(), "m-stale".into())
                .await
        );
        assert!(state
            .p2p_start_host("127.0.0.1", "a", None, "x")
            .await
            .is_err());
        state.leave().await.expect("leave stays idempotent");
    }

    #[test]
    fn address_listing_always_offers_loopback() {
        let state = AppState::new();
        let addrs = state.p2p_list_addresses();
        assert!(!addrs.is_empty());
        let last = addrs.last().expect("non-empty");
        assert_eq!(last.ip, "127.0.0.1");
        assert!(last.loopback);
    }

    #[tokio::test]
    async fn start_host_validates_before_touching_network() {
        let state = Arc::new(AppState::new());
        // Bind validation runs before any bind or join fence.
        assert!(state
            .p2p_start_host("0.0.0.0", "Host", None, "senha-forte")
            .await
            .is_err());
        assert!(state
            .p2p_start_host("overlay.local", "Host", None, "senha-forte")
            .await
            .is_err());
        // Valid-but-unassigned literal passes validation yet has no local
        // route: typed refusal, no fallback, no side effects.
        assert!(state
            .p2p_start_host("192.0.2.1", "Host", None, "senha-forte")
            .await
            .is_err());
        assert!(state.get_roster().is_empty());
        // Nickname/password rules reject before any bind or join fence.
        assert!(state
            .p2p_start_host("127.0.0.1", "a", None, "senha-forte")
            .await
            .is_err());
        assert!(state
            .p2p_start_host("127.0.0.1", "Host", None, "abc")
            .await
            .is_err());
        assert!(state
            .p2p_start_host("127.0.0.1", "Host", Some("sala/ruim".into()), "senha-forte")
            .await
            .is_err());
        // Nothing started: no server, no signal, owner still idle.
        assert!(!state.p2p_host_active());
        assert!(state.get_roster().is_empty());
    }

    #[tokio::test]
    async fn host_and_guest_admit_over_loopback_with_roster() {
        let host = Arc::new(AppState::new());
        // Exact loopback bind, ephemeral port (0): hermetic even with a
        // rendezvous on 18790. No beacon/discovery side-effects.
        let info = host
            .p2p_start_host_on_port(
                "127.0.0.1",
                "Host",
                Some("sala-teste".into()),
                "senha-forte",
                0,
                None,
            )
            .await
            .expect("host starts");
        assert_eq!(info.room, "sala-teste");
        assert_eq!(info.bind_ip, "127.0.0.1");
        assert!(!info.invite.is_empty());
        assert!(info.invite.starts_with("gdvpn1."));
        assert_ne!(info.port, 0);
        // Second room on the same state refuses (host or guest alike).
        assert!(host
            .p2p_start_host("127.0.0.1", "Outro", None, "senha-forte")
            .await
            .is_err());
        assert!(host
            .p2p_join_guest("gdvpn1.e30", "Outro", "senha-forte")
            .await
            .is_err());
        // Central refuses while hosting (rooms are exclusive).
        assert!(host.create_room(None, "Host", "senha-forte").await.is_err());

        // Wrong password is denied (uniform error, no roster entry).
        let intruder = Arc::new(AppState::new());
        let denied = intruder
            .p2p_join_guest(&info.invite, "Intruso", "senha-errada")
            .await;
        assert!(denied.is_err(), "wrong password must not admit");

        // Wrong CA for the live endpoint fails the TLS handshake (exclusive
        // trust: a different room's invite never opens this room).
        let stranger = Arc::new(AppState::new());
        assert!(
            stranger
                .p2p_join_guest(&wrong_ca_invite_for(info.port), "Estranho", "senha-forte")
                .await
                .is_err(),
            "wrong CA must fail TLS"
        );
        stranger.leave().await.ok();

        // Correct guest joins: admitted + roster on both sides.
        let guest = Arc::new(AppState::new());
        let member_id = guest
            .p2p_join_guest(&info.invite, "Guest", "senha-forte")
            .await
            .expect("guest joins");
        assert!(!member_id.is_empty());
        let mut seen = false;
        for _ in 0..50 {
            let guest_roster = guest.get_roster();
            let host_roster = host.get_roster();
            if guest_roster.len() == 2 && host_roster.len() == 2 {
                assert!(guest_roster.iter().any(|e| e.master));
                assert!(host_roster.iter().any(|e| e.nickname == "Guest"));
                seen = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(seen, "both sides converge on a 2-member roster");

        // Teardown: guest leaves, host stops (server gone afterwards).
        guest.leave().await.expect("guest leaves");
        host.p2p_stop_host().await.expect("host stops");
        assert!(!host.p2p_host_active());
        let refused = guest
            .p2p_join_guest(&info.invite, "Guest", "senha-forte")
            .await;
        assert!(refused.is_err(), "stopped host refuses");
        intruder.leave().await.ok();

        // A non-host's p2p_stop_host is a no-op: it must not kill sessions.
        let lone_guest = Arc::new(AppState::new());
        lone_guest
            .p2p_join_guest(&info.invite, "Lone", "senha-forte")
            .await
            .expect_err("room is dead, join must fail");
        lone_guest
            .p2p_stop_host()
            .await
            .expect("noop when not hosting");

        // Rebind: the same state hosts again on loopback and serves a guest.
        let rebound = host
            .p2p_start_host(
                "127.0.0.1",
                "Host",
                Some("sala-rebind".into()),
                "senha-forte",
            )
            .await
            .expect("host rebinds after stop");
        assert_eq!(rebound.bind_ip, "127.0.0.1");
        assert_ne!(rebound.port, 0);
        assert!(!rebound.invite.is_empty());
        let fresh = Arc::new(AppState::new());
        fresh
            .p2p_join_guest(&rebound.invite, "Fresh", "senha-forte")
            .await
            .expect("guest joins rebound host");
        // Guest-side p2p_stop_host never tears the guest's own session down.
        fresh
            .p2p_stop_host()
            .await
            .expect("guest stop-host is noop");
        for _ in 0..50 {
            if fresh.get_roster().len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(fresh.get_roster().len(), 2, "guest session survives");
        fresh.leave().await.expect("fresh leaves");
        host.p2p_stop_host().await.expect("host stops again");
        host.leave().await.expect("host leaves");
    }
}

/// Watch-time capture policy: no OS contact on any remote path, staged
/// actual-source capture is consumed exactly once, and rewatch without
/// staged capture fails closed instead of prompting.
#[cfg(all(test, feature = "pyrowave-experimental"))]
mod pyrowave_capture_policy_tests {
    use super::*;

    #[test]
    fn watch_plan_never_reopens_os_capture() {
        use PyroWatchPlan::*;
        // Synthetic: nothing to stage, always proceeds.
        assert!(matches!(
            plan_pyrowave_watch(&PyroVideoSource::Synthetic, false),
            Synthetic
        ));
        assert!(matches!(
            plan_pyrowave_watch(&PyroVideoSource::Synthetic, true),
            Synthetic
        ));
        // Private fixture: first watch consumes, rewatch rebuilds
        // in-process (no native contact either way).
        assert!(matches!(
            plan_pyrowave_watch(
                &PyroVideoSource::CaptureTest {
                    w: 320,
                    h: 180,
                    finite: false
                },
                true
            ),
            ConsumeStaged
        ));
        assert!(matches!(
            plan_pyrowave_watch(
                &PyroVideoSource::CaptureTest {
                    w: 320,
                    h: 180,
                    finite: true
                },
                false
            ),
            RebuildFixture
        ));
        // Actual sources: first watch consumes the staged gesture capture;
        // rewatch with no stage refuses — no OS reopen, ever.
        assert!(matches!(
            plan_pyrowave_watch(&PyroVideoSource::Display("d1".into()), true),
            ConsumeStaged
        ));
        assert!(matches!(
            plan_pyrowave_watch(&PyroVideoSource::Window("w9".into()), true),
            ConsumeStaged
        ));
        assert!(matches!(
            plan_pyrowave_watch(&PyroVideoSource::Display("d1".into()), false),
            RefuseNoStage
        ));
        assert!(matches!(
            plan_pyrowave_watch(&PyroVideoSource::Window("w9".into()), false),
            RefuseNoStage
        ));
    }

    #[test]
    fn fixture_spelling_parses_and_refuses_typed() {
        // Private fixture spellings parse to staged in-process sources.
        assert_eq!(
            AppState::parse_pyrowave_source("capture-test:320x180"),
            Ok(PyroSourceRequest::Fixture {
                w: 320,
                h: 180,
                finite: false
            })
        );
        assert_eq!(
            AppState::parse_pyrowave_source("capture-end:320x180"),
            Ok(PyroSourceRequest::Fixture {
                w: 320,
                h: 180,
                finite: true
            })
        );
        // Odd and absurd dims are refused without touching anything.
        for bad in [
            "capture-test:321x180",
            "capture-test:0x0",
            "capture-end:7x7",
            "capture-end:99999x9",
            "capture-end:640",
        ] {
            assert!(
                AppState::parse_pyrowave_source(bad).is_err(),
                "{bad} must be refused typed"
            );
        }
    }
}
