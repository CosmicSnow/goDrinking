//! Production gamepad command seam: capability probing, explicit consent,
//! and typed input over already-attached guarded channels.
//!
//! Play Together contract:
//! - [`AppState::gamepad_capability`] reports whether a provisioned native
//!   backend can actuate controllers on this host. Controls must never show
//!   when it reports unavailable.
//! - [`AppState::gamepad_provision`] is the single explicit broadcaster
//!   opt-in. It binds exactly one native-sink [`GamepadOwner`] to this share
//!   and refuses everywhere the capability probe fails.
//! - [`AppState::gamepad_grant_player`] / [`AppState::gamepad_revoke_player`]
//!   grant or revoke exactly one current watcher. The owner fence is resolved
//!   under a short lock, the native wait runs with no app locks held (never
//!   the app-wide `operations` mutex, never across the `inner` guard), and the
//!   exact fence is re-validated before acting on the result — stale attempts
//!   fail closed and roll back instead of landing on a replacement link.
//! - [`AppState::gamepad_player_input`] sends one normalized
//!   [`ControllerState`](golive_core::gamepad::ControllerState) snapshot for
//!   the watcher's *active* lease over the already-attached channel. State is
//!   validated before touching the wire; button values are never logged.
//! - [`AppState::gamepad_viewer_arm`] opts a viewer in to channel attach at
//!   answer time. Attaching is transport only: no input flows without a host
//!   grant, and grants require a provisioned owner.
//!
//! The diagnostic mock path (`gamepad-diagnostics`) is untouched by this seam
//! except where the pump must pick exactly one owner per link (provisioned
//! wins when present, diagnostic otherwise). Tests drive the seam over the
//! real guarded WSS loopback with a mock sink standing in for hardware.
//!
//! Play-together roster binding: [`AppState::gamepad_snapshot`] is the
//! explicit read-only pull a future popup binds to — one row per currently
//! watched member with an opaque `snapshot_id` that freezes the member's
//! exact fence at snapshot time, plus the authoritative optional grant state
//! (`granted`) and a point-in-time liveness hint (`live`).
//! [`AppState::gamepad_grant_all`] takes exactly those `snapshot_id`s back
//! and grants only the ones still bound to the same member's current fence:
//! a re-watch between snapshot and grant fails that target closed instead of
//! silently resolving the old member to its replacement link. Requests are
//! size-bounded, slots stay within the 4-controller owner cap, every target
//! reports its own result (partial failures never abort siblings), and no
//! app-wide lock is ever held across the native backend ack.
//!
//! Host Tauri hookup (Play Together popup):
//! host paths live in `lib.rs` — `gamepad_capability` reports
//! `{supported, reason?}`, `gamepad_snapshot` returns the rows above,
//! `gamepad_provision` arms the backend, `gamepad_grant_all` takes
//! `{snapshotIds}` (individual grants reuse it with one id), and
//! `gamepad_revoke_player` takes `{snapshotId}` and revokes only that exact
//! fence. The mock entry points stay Rust-only.

/// Max `snapshot_id`s accepted per [`AppState::gamepad_grant_all`] call.
/// Slots are further bounded by the owner's 4-controller cap.
pub const MAX_GRANT_ALL_TARGETS: usize = 8;

/// One roster row for the future Play Together popup. Explicit pull only —
/// the UI never polls; it re-pulls on entry and after each grant/revoke.
/// `snapshot_id` is opaque to the UI (round-trip it into `gamepad_grant_all`
/// verbatim); `member`/`nickname` identify the row; `granted` is the
/// authoritative owner-side lease state; `live` is a point-in-time hint only
/// (grant decisions re-resolve the fence regardless).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct GamepadPlayerRow {
    pub snapshot_id: String,
    pub member: String,
    pub nickname: String,
    pub granted: bool,
    pub live: bool,
}

/// Per-target result of [`AppState::gamepad_grant_all`], in request order.
/// `slot` is `Some` only on success; `error` carries the typed static reason
/// otherwise. Siblings are unaffected by any single target's outcome.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct GamepadGrantOutcome {
    pub snapshot_id: String,
    pub member: String,
    pub slot: Option<u8>,
    pub error: Option<String>,
}

/// Freeze a member's exact fence into an opaque UI token. The fence values
/// are in-memory only (same exposure as the existing owner snapshot, which
/// already serializes full ids to the UI); logs and errors never carry them.
fn encode_snapshot_id(member: &str, fence: &Fence) -> String {
    format!(
        "gp1.{:032x}.{:032x}.{:032x}.{:032x}.{}",
        fence.session.raw(),
        fence.share.map(|id| id.raw()).unwrap_or(0),
        fence.link.map(|id| id.raw()).unwrap_or(0),
        fence.attempt.raw(),
        member
    )
}

/// Strict inverse of [`encode_snapshot_id`]: canonical lowercase hex, exact
/// part counts, sanitized member charset. Anything else is not a target.
fn decode_snapshot_id(input: &str) -> Option<(String, Fence)> {
    if input.len() > 224 {
        return None;
    }
    let rest = input.strip_prefix("gp1.")?;
    let mut parts = rest.split('.');
    let (session, share, link, attempt, member) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    );
    if parts.next().is_some() {
        return None;
    }
    fn hex(value: &str) -> Option<u128> {
        if value.len() == 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            u128::from_str_radix(value, 16).ok()
        } else {
            None
        }
    }
    if member.is_empty()
        || member.len() > 64
        || !member
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    let share = hex(share)?;
    let link = hex(link)?;
    Some((
        member.to_string(),
        Fence {
            session: SessionId(hex(session)?),
            share: if share == 0 {
                None
            } else {
                Some(ShareId(share))
            },
            link: if link == 0 { None } else { Some(LinkId(link)) },
            attempt: AttemptId(hex(attempt)?),
        },
    ))
}

use crate::gamepad_owner::{GamepadOwner, OwnerError};
use crate::AppState;
use golive_core::ids::{AttemptId, LinkId, SessionId, ShareId};
use golive_core::owner::Fence;
use std::sync::Arc;

/// Production gamepad capability on this host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GamepadCapability {
    /// True only when a provisioned native backend can actuate controllers.
    pub available: bool,
    /// Static, user-safe reason. Never a token, never backend internals.
    pub reason: &'static str,
}

/// Availability for the current share, independent of viewer input support.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct GamepadCapabilityDto {
    pub supported: bool,
    pub needs_ojd: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ojd_running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Probe whether this host can actuate controllers through a provisioned
/// native backend. Never activates, installs, or prompts for anything: on
/// unsupported hosts it answers from compile-time facts alone, and on
/// Windows MSVC it only asks the already-installed backend whether it is
/// ready (see `golive_platform_windows::gamepad_lvh::probe_available`).
pub fn probe_capability() -> GamepadCapability {
    #[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
    {
        let available = golive_platform_macos::gamepad::available();
        return GamepadCapability {
            available,
            reason: if available {
                "ready"
            } else {
                "Instale o OpenJoystickDriver 0.8.0 em Aplicativos, abra-o e reinicie o compartilhamento."
            },
        };
    }
    #[cfg(all(
        target_os = "windows",
        target_env = "msvc",
        feature = "gamepad-lvh-experimental"
    ))]
    {
        return probe_provisioned_backend();
    }
    #[cfg(not(any(
        all(target_os = "macos", feature = "gamepad-ojd"),
        all(
            target_os = "windows",
            target_env = "msvc",
            feature = "gamepad-lvh-experimental"
        )
    )))]
    {
        return GamepadCapability {
            available: false,
            reason: unsupported_reason(),
        };
    }

    const fn unsupported_reason() -> &'static str {
        if cfg!(not(target_os = "windows")) {
            "unsupported host"
        } else if cfg!(not(target_env = "msvc")) {
            "unsupported toolchain"
        } else {
            "backend not enabled"
        }
    }
}

/// Ask the already-installed Windows backend whether it can actuate.
/// Non-activating: no device, driver, or installation is touched.
#[cfg(all(
    target_os = "windows",
    target_env = "msvc",
    feature = "gamepad-lvh-experimental"
))]
fn probe_provisioned_backend() -> GamepadCapability {
    use golive_platform_windows::gamepad_lvh::{probe_available, Status};
    match probe_available() {
        Ok(true) => GamepadCapability {
            available: true,
            reason: "ready",
        },
        Ok(false) => GamepadCapability {
            available: false,
            reason: "no provisioned backend",
        },
        Err(status) => GamepadCapability {
            available: false,
            reason: match status {
                Status::Unsupported => "unsupported host",
                Status::Unavailable => "backend unavailable",
                Status::NotLicensed => "not licensed",
                Status::Denied => "access denied",
                Status::Closed => "backend closed",
                Status::InvalidInput => "invalid backend input",
                Status::BackendFailure => "backend failure",
            },
        },
    }
}

fn map_grant_error(error: OwnerError) -> String {
    match error {
        OwnerError::Timeout => "gamepad grant timed out",
        OwnerError::QueueFull => "gamepad busy; retry grant",
        OwnerError::Stopped | OwnerError::RuntimeUnavailable => "gamepad unavailable",
        OwnerError::InvalidFence => "stale fence; re-watch required",
        OwnerError::DuplicateFence | OwnerError::Full | OwnerError::SessionFailure => {
            "gamepad grant refused"
        }
    }
    .to_string()
}

fn map_revoke_error(error: OwnerError) -> String {
    match error {
        OwnerError::Timeout => "gamepad revoke timed out",
        OwnerError::QueueFull => "gamepad busy; retry revoke",
        OwnerError::Stopped | OwnerError::RuntimeUnavailable => "gamepad unavailable",
        OwnerError::InvalidFence => "stale fence; re-watch required",
        OwnerError::DuplicateFence | OwnerError::Full | OwnerError::SessionFailure => {
            "gamepad revoke refused"
        }
    }
    .to_string()
}

/// Stand the native backend up on the calling thread (never under app
/// locks). Bounded by the worker handshake; the media pump is unaffected.
#[cfg(any(
    all(target_os = "macos", feature = "gamepad-ojd"),
    all(
        target_os = "windows",
        target_env = "msvc",
        feature = "gamepad-lvh-experimental"
    )
))]
async fn build_native_sink() -> Result<crate::gamepad_host::NativeSink, &'static str> {
    match tokio::task::spawn_blocking(crate::gamepad_host::NativeSink::start).await {
        Ok(Ok(sink)) => Ok(sink),
        #[cfg(target_os = "macos")]
        _ => Err("ojd unavailable"),
        #[cfg(not(target_os = "macos"))]
        _ => Err("gamepad backend unavailable"),
    }
}

/// Both codecs use the same per-watch authorization fence.
fn publisher_fences(inner: &crate::Inner) -> impl Iterator<Item = (&String, Fence)> {
    let publishers = inner.publishers.iter().map(|(id, s)| (id, s.owner_fence));
    #[cfg(feature = "pyrowave-experimental")]
    let publishers = publishers.chain(
        inner
            .pyrowave_publishers
            .iter()
            .map(|(id, s)| (id, s.owner_fence)),
    );
    publishers
}

fn publisher_fence(inner: &crate::Inner, member: &str) -> Option<Fence> {
    publisher_fences(inner).find_map(|(id, fence)| (id == member).then_some(fence))
}

fn provision_preconditions(inner: &crate::Inner) -> Result<(), String> {
    if !matches!(inner.room_mode, crate::RoomMode::Direct { .. }) {
        return Err("gamepad requires a guarded direct room".to_string());
    }
    let sharing = inner.share_source.is_some();
    #[cfg(feature = "pyrowave-experimental")]
    let sharing = sharing || inner.pyrowave_share.is_some();
    if inner.owner.snapshot().share.state != golive_core::state::ShareState::Live || !sharing {
        return Err("gamepad requires a live share".to_string());
    }
    if inner.provisioned_gamepad.is_some() {
        return Err("gamepad already provisioned".to_string());
    }
    #[cfg(feature = "gamepad-diagnostics")]
    if inner.gamepad_owner.is_some() {
        return Err("gamepad diagnostics already armed".to_string());
    }
    Ok(())
}

impl AppState {
    /// Production capability probe. Pure and lock-free; safe to call from
    /// UI code paths to decide whether controls may show.
    pub fn gamepad_capability(&self) -> GamepadCapability {
        probe_capability()
    }

    pub fn gamepad_capability_dto(&self) -> GamepadCapabilityDto {
        let cap = probe_capability();
        let eligible = self.inner.lock().is_ok_and(|inner| {
            #[cfg(feature = "gamepad-diagnostics")]
            if inner
                .provisioned_gamepad
                .as_ref()
                .is_some_and(|owner| inner.mock_gamepad.ptr_eq(&Arc::downgrade(owner)))
            {
                return false;
            }
            inner.provisioned_gamepad.is_some() || provision_preconditions(&inner).is_ok()
        });
        let supported = cap.available && eligible;
        GamepadCapabilityDto {
            supported,
            ojd_running: None,
            needs_ojd: cfg!(all(target_os = "macos", feature = "gamepad-ojd"))
                && eligible
                && !cap.available,
            reason: (!supported).then(|| {
                if !eligible {
                    "gamepad unavailable".to_owned()
                } else {
                    cap.reason.to_owned()
                }
            }),
        }
    }

    /// Explicit status pull, separate from the cheap synchronous command gate.
    pub async fn gamepad_status(&self) -> GamepadCapabilityDto {
        let dto = self.gamepad_capability_dto();
        #[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
        if dto.supported {
            let running = tokio::task::spawn_blocking(|| {
                golive_platform_macos::gamepad::check_service().is_ok()
            })
            .await
            .unwrap_or(false);
            return GamepadCapabilityDto {
                ojd_running: Some(running),
                ..dto
            };
        }
        dto
    }

    /// Start the driver only for a live, explicitly selected player. A watch
    /// can be replaced while macOS opens the app; recheck before granting.
    async fn prepare_grant(
        &self,
        owner: &Arc<GamepadOwner>,
        member: &str,
        fence: Fence,
    ) -> Result<(), &'static str> {
        #[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
        {
            #[cfg(feature = "gamepad-diagnostics")]
            let native = !self
                .inner
                .lock()
                .map_err(|_| "state unavailable")?
                .mock_gamepad
                .ptr_eq(&Arc::downgrade(owner));
            #[cfg(not(feature = "gamepad-diagnostics"))]
            let native = true;
            if native {
                if !matches!(owner.player_status(fence).await, Ok((true, false))) {
                    return Err("gamepad grant refused");
                }
                tokio::task::spawn_blocking(golive_platform_macos::gamepad::ensure_service)
                    .await
                    .map_err(|_| "ojd unavailable")?
                    .map_err(|_| "ojd unavailable")?;
            }
        }
        let inner = self.inner.lock().map_err(|_| "state unavailable")?;
        if !inner
            .provisioned_gamepad
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, owner))
            || publisher_fence(&inner, member) != Some(fence)
            || !inner.owner.link_is_current(&fence)
        {
            return Err("stale fence; re-watch required");
        }
        Ok(())
    }

    /// Command-level gate for every Tauri host path.
    pub fn require_gamepad_supported(&self) -> Result<(), String> {
        if self.gamepad_capability_dto().supported {
            Ok(())
        } else {
            Err("gamepad unavailable".to_string())
        }
    }

    /// Explicit broadcaster opt-in: provision the native backend and bind one
    /// `GamepadOwner` to this share. Refuses unless the capability probe
    /// passes; fails closed everywhere else without touching any driver.
    pub async fn gamepad_provision(&self) -> Result<(), String> {
        // Capability gate first: no locks, no side effects, no OS contact
        // on unsupported hosts.
        let cap = probe_capability();
        if !cap.available {
            return Err(cap.reason.to_string());
        }
        // Phase 1: preconditions under a short lock. No awaits, no backend.
        let share = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if inner.provisioned_gamepad.is_some() {
                return Ok(());
            }
            provision_preconditions(&inner)?;
            inner.owner.snapshot().share.id
        };
        // Phase 2+3: stand the native backend up with no app locks held,
        // then revalidate and install. The owner starts on its own
        // dedicated thread; nothing here holds app locks across awaits.
        // Native-only: on other hosts the capability gate above already
        // refused, so this block is compiled out entirely.
        #[cfg(any(
            all(target_os = "macos", feature = "gamepad-ojd"),
            all(
                target_os = "windows",
                target_env = "msvc",
                feature = "gamepad-lvh-experimental"
            )
        ))]
        {
            let sink = build_native_sink().await?;
            let owner = GamepadOwner::start_with(move || sink)
                .await
                .map_err(|_| "gamepad backend unavailable".to_string())?;
            {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "state lock poisoned".to_string())?;
                // Revalidate: the share may have ended while the worker started.
                if provision_preconditions(&inner).is_ok()
                    && inner.owner.snapshot().share.id == share
                {
                    inner.provisioned_gamepad = Some(Arc::new(owner));
                    drop(inner);
                    self.session_log("gamepad provisioned".to_string());
                    return Ok(());
                }
            }
            let _ = owner.stop().await;
            Err("share ended; retry provision".to_string())
        }
        #[cfg(not(any(
            all(target_os = "macos", feature = "gamepad-ojd"),
            all(
                target_os = "windows",
                target_env = "msvc",
                feature = "gamepad-lvh-experimental"
            )
        )))]
        {
            let _ = share;
            Err("gamepad backend unavailable".to_string())
        }
    }

    /// Test-only mock provision: same gating and install path as native
    /// provisioning, but the sink only records. Never bound to Tauri; the
    /// diagnostics feature (headless integration tests) is the only caller.
    /// Returns the recording log so tests can assert exact enacted actions.
    #[cfg(feature = "gamepad-diagnostics")]
    pub async fn gamepad_provision_mock_sink(
        &self,
    ) -> Result<Arc<std::sync::Mutex<Vec<golive_core::gamepad::Action>>>, String> {
        {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            provision_preconditions(&inner)?;
        }
        let (sink, log) = crate::gamepad_owner::RecordingSink::new();
        let log_view = Arc::clone(&log);
        let owner = GamepadOwner::start_with(move || sink)
            .await
            .map_err(|_| "gamepad owner unavailable".to_string())?;
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if provision_preconditions(&inner).is_err() || inner.provisioned_gamepad.is_some() {
                drop(inner);
                let _ = owner.stop().await;
                return Err("share ended; retry provision".to_string());
            }
            let owner = Arc::new(owner);
            inner.mock_gamepad = Arc::downgrade(&owner);
            inner.provisioned_gamepad = Some(owner);
        }
        self.session_log("gamepad provisioned (mock sink)".to_string());
        Ok(log_view)
    }

    /// Broadcaster-only explicit grant for the member's exact current watch.
    /// Never holds app-wide operations or the inner lock across the native
    /// wait: the fence is resolved, the grant awaited detached, then the
    /// exact fence is re-validated before trusting the slot. Stale attempts
    /// fail closed and roll the just-issued lease back.
    pub async fn gamepad_grant_player(&self, member: &str) -> Result<u8, String> {
        struct Claim {
            owner: Arc<GamepadOwner>,
            fence: golive_core::owner::Fence,
        }
        // Phase 1: detach owner + exact current fence under a short lock.
        let claim = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let owner = inner
                .provisioned_gamepad
                .clone()
                .ok_or_else(|| "gamepad not provisioned".to_string())?;
            let fence =
                publisher_fence(&inner, member).ok_or_else(|| "unknown watcher".to_string())?;
            if !inner.owner.link_is_current(&fence) {
                return Err("stale fence; re-watch required".to_string());
            }
            Claim { owner, fence }
        };
        // Phase 2: native wait with no app locks held; media keeps flowing.
        self.prepare_grant(&claim.owner, member, claim.fence)
            .await?;
        let lease = claim
            .owner
            .grant(claim.fence)
            .await
            .map_err(map_grant_error)?;
        // Phase 3: revalidate the exact fence before trusting the slot. A
        // rewatch in between leaves the just-issued lease revoked here.
        {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let current = publisher_fence(&inner, member);
            if current != Some(claim.fence) || !inner.owner.link_is_current(&claim.fence) {
                drop(inner);
                let _ = claim.owner.revoke(claim.fence).await;
                return Err("stale fence; re-watch required".to_string());
            }
        }
        Ok(lease.slot)
    }

    /// Broadcaster-only explicit revoke for the member's exact current
    /// watch. Same detach/revalidate discipline as grant; a stale fence
    /// never touches a replacement link.
    pub async fn gamepad_revoke_player(&self, member: &str) -> Result<(), String> {
        struct Claim {
            owner: Arc<GamepadOwner>,
            fence: golive_core::owner::Fence,
        }
        let claim = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let owner = inner
                .provisioned_gamepad
                .clone()
                .ok_or_else(|| "gamepad not provisioned".to_string())?;
            let fence =
                publisher_fence(&inner, member).ok_or_else(|| "unknown watcher".to_string())?;
            if !inner.owner.link_is_current(&fence) {
                return Err("stale fence; re-watch required".to_string());
            }
            Claim { owner, fence }
        };
        claim
            .owner
            .revoke(claim.fence)
            .await
            .map_err(map_revoke_error)?;
        Ok(())
    }

    /// Snapshot-bound revoke for the host popup: decodes the UI-supplied
    /// `snapshot_id` and revokes only that exact fence while it is still the
    /// member's current live watch. A re-watch in between (or a forged id
    /// naming a live member under a foreign fence) fails stale instead of
    /// touching the replacement — the opaque id is never resolved to a fresh
    /// member attempt.
    pub async fn gamepad_revoke_bound(&self, snapshot_id: &str) -> Result<(), String> {
        let (member, fence) =
            decode_snapshot_id(snapshot_id).ok_or_else(|| "unknown player target".to_string())?;
        let owner = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let owner = inner
                .provisioned_gamepad
                .clone()
                .ok_or_else(|| "gamepad not provisioned".to_string())?;
            let Some(current) = publisher_fence(&inner, &member) else {
                return Err("unknown watcher".to_string());
            };
            if current != fence || !inner.owner.link_is_current(&fence) {
                return Err("stale fence; re-watch required".to_string());
            }
            owner
        };
        match owner.revoke(fence).await {
            Ok(()) => Ok(()),
            Err(error) => {
                // A concurrent re-watch retires the fence under us; report
                // the exact staleness instead of a generic refusal so the UI
                // re-pulls instead of retrying a dead id.
                let stale = self
                    .inner
                    .lock()
                    .map(|inner| publisher_fence(&inner, &member) != Some(fence))
                    .unwrap_or(false);
                if stale {
                    return Err("stale fence; re-watch required".to_string());
                }
                Err(map_revoke_error(error))
            }
        }
    }

    /// Explicit read-only pull of one row per currently watched member.
    /// Point-in-time: fences are frozen into opaque `snapshot_id`s under a
    /// short lock, then grant state is read owner-side with no app locks
    /// held. Never provisions, never grants, never actuates. Fails closed
    /// when nothing is provisioned (including a host that merely hosts the
    /// room without sharing).
    pub async fn gamepad_snapshot(&self) -> Result<Vec<GamepadPlayerRow>, String> {
        struct Captured {
            member: String,
            nickname: String,
            fence: golive_core::owner::Fence,
            live: bool,
        }
        let (owner, captured) = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            let owner = inner
                .provisioned_gamepad
                .clone()
                .ok_or_else(|| "gamepad not provisioned".to_string())?;
            let mut captured: Vec<Captured> = publisher_fences(&inner)
                .map(|(member, fence)| {
                    let nickname = inner
                        .signal
                        .as_ref()
                        .and_then(|signal| {
                            signal
                                .roster()
                                .entries
                                .iter()
                                .find(|entry| entry.id == *member)
                                .map(|entry| entry.nickname.clone())
                        })
                        .unwrap_or_default();
                    Captured {
                        member: member.clone(),
                        nickname,
                        fence,
                        live: inner.owner.link_is_current(&fence),
                    }
                })
                .collect();
            captured.sort_by(|a, b| a.member.cmp(&b.member));
            (owner, captured)
        };
        let mut rows = Vec::with_capacity(captured.len());
        for row in captured {
            let (ready, granted) = owner
                .player_status(row.fence)
                .await
                .map_err(|_| "gamepad unavailable".to_string())?;
            rows.push(GamepadPlayerRow {
                snapshot_id: encode_snapshot_id(&row.member, &row.fence),
                member: row.member,
                nickname: row.nickname,
                granted,
                live: row.live && (ready || granted),
            });
        }
        Ok(rows)
    }

    /// Broadcaster-only batch grant for UI-supplied `snapshot_id`s (see
    /// [`AppState::gamepad_snapshot`]). Each id is bound to the exact fence
    /// frozen at snapshot time: only a target whose member still holds that
    /// same live fence is granted. Re-watches, unknown ids, malformed ids,
    /// and full slots fail per-target without touching siblings or future
    /// spectators — nothing is ever auto-granted. Returns one outcome per id
    /// in request order.
    pub async fn gamepad_grant_all(
        &self,
        snapshot_ids: Vec<String>,
    ) -> Result<Vec<GamepadGrantOutcome>, String> {
        if snapshot_ids.is_empty() {
            return Err("no targets".to_string());
        }
        if snapshot_ids.len() > MAX_GRANT_ALL_TARGETS {
            return Err("too many targets".to_string());
        }
        // Whole-request gate first: no auto-provision, no partial setup.
        {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if inner.provisioned_gamepad.is_none() {
                return Err("gamepad not provisioned".to_string());
            }
        }
        let mut outcomes = Vec::with_capacity(snapshot_ids.len());
        for snapshot_id in snapshot_ids {
            outcomes.push(self.grant_one_bound(snapshot_id).await);
        }
        Ok(outcomes)
    }

    /// Single bound grant: resolve, detach, await detached, revalidate.
    /// Never holds app-wide operations or the inner lock across the wait.
    async fn grant_one_bound(&self, snapshot_id: String) -> GamepadGrantOutcome {
        let fail = |member: String, error: &str| GamepadGrantOutcome {
            snapshot_id: snapshot_id.clone(),
            member,
            slot: None,
            error: Some(error.to_string()),
        };
        let Some((member, fence)) = decode_snapshot_id(&snapshot_id) else {
            return fail(String::new(), "unknown player target");
        };
        struct Claim {
            owner: Arc<GamepadOwner>,
            fence: golive_core::owner::Fence,
        }
        let claim = {
            let inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return fail(member, "gamepad unavailable"),
            };
            let Some(owner) = inner.provisioned_gamepad.clone() else {
                return fail(member, "gamepad not provisioned");
            };
            let Some(current) = publisher_fence(&inner, &member) else {
                return fail(member, "unknown watcher");
            };
            // Exact binding: the snapshot fence must still be this member's
            // current fence. A replacement link never inherits the grant.
            if current != fence || !inner.owner.link_is_current(&fence) {
                return fail(member, "stale fence; re-watch required");
            }
            Claim { owner, fence }
        };
        if let Err(error) = self.prepare_grant(&claim.owner, &member, claim.fence).await {
            return fail(member, error);
        }
        let lease = match claim.owner.grant(claim.fence).await {
            Ok(lease) => lease,
            Err(error) => return fail(member, &map_grant_error(error)),
        };
        {
            // Revalidate with no awaits under the guard: the exact fence
            // must still be this member's current live fence.
            let revalidated = match self.inner.lock() {
                Ok(inner) => {
                    let current = publisher_fence(&inner, &member);
                    Ok(current == Some(claim.fence) && inner.owner.link_is_current(&claim.fence))
                }
                Err(_) => Err(()),
            };
            match revalidated {
                Ok(true) => {}
                Ok(false) => {
                    let _ = claim.owner.revoke(claim.fence).await;
                    return fail(member, "stale fence; re-watch required");
                }
                Err(()) => {
                    let _ = claim.owner.revoke(claim.fence).await;
                    return fail(member, "gamepad unavailable");
                }
            }
        }
        GamepadGrantOutcome {
            snapshot_id,
            member,
            slot: Some(lease.slot),
            error: None,
        }
    }

    /// Viewer-side input: one normalized controller state for the active
    /// lease over the already-attached channel. Requires a live adopted
    /// watch; anything else (no channel, no grant, stale session) fails
    /// typed with no packets on the wire. Never logs button or axis values.
    pub async fn gamepad_player_input(
        &self,
        host: &str,
        state: golive_core::gamepad::ControllerState,
    ) -> Result<(), String> {
        self.gamepad_input_bound(host, state, None).await
    }

    fn viewer_channels(
        &self,
        host: &str,
    ) -> Result<(Arc<golive_core::gamepad::rtc::ViewerChannels>, Fence), String> {
        let inner = self.inner.lock().map_err(|_| "state unavailable")?;
        let session = inner.viewers.get(host).ok_or("no watch")?;
        if session.adopted.is_none() || crate::watch_session_is_dying(session) {
            return Err("watch not ready".into());
        }
        #[cfg(feature = "pyrowave-experimental")]
        if let Some(pyro) = &session.pyro {
            if !pyro.alive.load(std::sync::atomic::Ordering::Acquire) {
                return Err("watch session ended".into());
            }
            let viewer = pyro
                .viewer
                .as_ref()
                .ok_or("no viewer")?
                .try_lock()
                .map_err(|_| "viewer busy")?;
            return Ok((
                viewer.gamepad_channels().ok_or("no channel")?,
                session.fence,
            ));
        }
        let viewer = session
            .viewer
            .as_ref()
            .ok_or("no viewer")?
            .try_lock()
            .map_err(|_| "viewer busy")?;
        Ok((
            viewer.gamepad_channels().ok_or("no channel")?,
            session.fence,
        ))
    }

    pub async fn gamepad_wait_grant(&self, host: &str) -> Result<String, String> {
        let (channels, fence) = self.viewer_channels(host)?;
        let mut grants = channels.grants();
        drop(channels);
        let lease = tokio::time::timeout(std::time::Duration::from_secs(45), async {
            loop {
                if let Some(lease) = *grants.borrow_and_update() {
                    return Ok::<_, String>(lease);
                }
                grants.changed().await.map_err(|_| "watch ended")?;
            }
        })
        .await
        .map_err(|_| "grant timeout")??;
        Ok(input_binding(host, &fence, lease))
    }

    pub async fn gamepad_input_bound(
        &self,
        host: &str,
        state: golive_core::gamepad::ControllerState,
        binding: Option<&str>,
    ) -> Result<(), String> {
        if !state.is_valid() {
            return Err("invalid controller state".to_string());
        }
        let (channels, fence) = self.viewer_channels(host)?;
        let lease = channels
            .active_lease()
            .ok_or("gamepad input not granted".to_string())?;
        if binding.is_some_and(|key| key != input_binding(host, &fence, lease)) {
            return Err("gamepad grant expired".into());
        }
        // Sequence under a short lock, then send with no app locks held.
        let seq = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if !inner
                .viewers
                .get(host)
                .is_some_and(|s| s.fence == fence && !crate::watch_session_is_dying(s))
            {
                return Err("watch session ended".into());
            }
            let next = inner.gamepad_control_seq.get(host).copied().unwrap_or(1);
            inner
                .gamepad_control_seq
                .insert(host.to_owned(), next.wrapping_add(1));
            next
        };
        channels
            .send_snapshot(lease, seq, state)
            .await
            .map_err(|e| {
                use golive_core::gamepad::rtc::ChannelError;
                match e {
                    ChannelError::NoGrant | ChannelError::LeaseMismatch => {
                        "gamepad input not granted".to_string()
                    }
                    ChannelError::Backpressure => "gamepad snapshot backpressure".to_string(),
                    _ => "gamepad snapshot refused".to_string(),
                }
            })
    }

    /// Explicit viewer opt-in for gamepad channels (production path).
    /// Transport only: attaches at answer time like the diagnostic opt-in,
    /// but grants nothing and actuates nothing — sends still require a host
    /// grant, which requires a provisioned owner.
    pub async fn gamepad_viewer_arm(&self) -> Result<(), String> {
        if !self.in_direct_room() {
            return Err("gamepad viewer requires a direct room".to_string());
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "state lock poisoned".to_string())?;
        inner.gamepad_control_viewer = true;
        Ok(())
    }
}

fn input_binding(host: &str, fence: &Fence, lease: golive_core::gamepad::Lease) -> String {
    format!(
        "{}.{}.{}",
        encode_snapshot_id(host, fence),
        lease.slot,
        lease.generation
    )
}

/// Which gamepad owner a host attach/register should use: the provisioned
/// native owner when present, otherwise the diagnostic owner when armed.
/// Never both for one link; `None` keeps the media-only path.
#[cfg(feature = "gamepad-transport")]
pub(crate) fn gamepad_host_owner(state: &AppState) -> Option<Arc<GamepadOwner>> {
    let inner = state.inner.lock().ok()?;
    if let Some(owner) = inner.provisioned_gamepad.clone() {
        return Some(owner);
    }
    #[cfg(feature = "gamepad-diagnostics")]
    if let Some(owner) = inner.gamepad_owner.clone() {
        return Some(owner);
    }
    None
}

/// Viewer attach gate: the diagnostic opt-in or the explicit production
/// opt-in. Attaching is transport only — input still needs a grant.
#[cfg(feature = "gamepad-transport")]
pub(crate) fn gamepad_viewer_opted_in(state: &AppState) -> bool {
    let control = state
        .inner
        .lock()
        .map(|inner| inner.gamepad_control_viewer)
        .unwrap_or(false);
    #[cfg(feature = "gamepad-diagnostics")]
    let diagnostic = state
        .inner
        .lock()
        .map(|inner| inner.gamepad_diag_viewer)
        .unwrap_or(false);
    #[cfg(not(feature = "gamepad-diagnostics"))]
    let diagnostic = false;
    control || diagnostic
}
