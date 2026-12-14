//! Signal/media orchestration for the shell.
//!
//! The pump drains the core signal inbox on a timer and drives the
//! offer/answer/trickle exchange against per-watcher publishers (host) or
//! the native viewer (watcher). Forward tasks turn core media events into
//! redacted Tauri events. All wire ids stay in memory; emitted payloads
//! carry kinds and counts only — never SDP, candidates, or tokens.
//!
//! One lightweight publisher/PC per watcher shares a single capture and
//! encoder. The shared track fans out packets; ICE and audio stay per link.

use super::{AppState, PendingCandidate, WireIds};
use golive_core::media::{MediaEvent, NativeViewer};
use golive_core::owner::Fence;
use golive_core::signal::{check_envelope, envelope_is_current, Envelope, EnvelopeKind, Incoming};
use std::net::IpAddr;
use std::sync::{Arc, Weak};

use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;

type PublisherOrigin = Weak<tokio::sync::Mutex<super::Publisher>>;
/// Exact origin of a PyroWave share-forward task: the publisher object it
/// was spawned for. Compared with the live map entry (same object, same
/// owner fence, same wire attempt) so a queued event from a replaced link
/// can never tear down its replacement.
#[cfg(feature = "pyrowave-experimental")]
type PyroPublisherOrigin = Weak<tokio::sync::Mutex<crate::pyrowave::bridge::Publisher>>;

const PUMP_INTERVAL: Duration = Duration::from_millis(50);
pub(crate) const NEGOTIATE_TIMEOUT: Duration = Duration::from_secs(12);
pub(crate) const MEDIA_WATCHDOG: Duration = Duration::from_secs(8);

pub(crate) fn negotiate_stale(elapsed: Duration) -> bool {
    elapsed >= NEGOTIATE_TIMEOUT
}

pub(crate) fn media_watchdog_trip(frames: u64, elapsed: Duration) -> bool {
    frames == 0 && elapsed >= MEDIA_WATCHDOG
}

pub(crate) fn watchdog_applies_to(target: ForwardTarget) -> bool {
    matches!(target, ForwardTarget::Watch)
}

/// Which session a forward task serves (for owner fence attribution).
#[derive(Clone, Copy)]
pub enum ForwardTarget {
    Share,
    Watch,
}

/// Starts the signal pump. Cheap when idle (no room = skip).
pub fn spawn_pump(state: Arc<AppState>, app: Option<AppHandle>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PUMP_INTERVAL);
        loop {
            interval.tick().await;
            let messages = {
                let inner = match state.inner.lock() {
                    Ok(inner) => inner,
                    Err(_) => break,
                };
                match inner.signal.as_ref() {
                    Some(signal) => signal.drain(),
                    None => continue,
                }
            };
            for message in messages {
                handle_signal(&state, &app, message).await;
            }
        }
    })
}

fn origin_is_current(inner: &super::Inner, origin: Option<&PublisherOrigin>) -> bool {
    origin.is_some_and(|origin| {
        inner
            .publishers
            .values()
            .any(|session| origin.ptr_eq(&Arc::downgrade(&session.publisher)))
    })
}

/// Forwards one session's media events: owner attribution + redacted emit.
pub fn spawn_forward(
    state: Arc<AppState>,
    app: Option<AppHandle>,
    mut events: mpsc::UnboundedReceiver<MediaEvent>,
    target: ForwardTarget,
    origin: Option<PublisherOrigin>,
    watch_alive: Option<Arc<std::sync::atomic::AtomicBool>>,
    watch_member: Option<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let _viewer_operation = match target {
                ForwardTarget::Watch => Some(state.operations.lock().await),
                ForwardTarget::Share => None,
            };
            if watch_alive
                .as_ref()
                .is_some_and(|alive| !alive.load(std::sync::atomic::Ordering::Acquire))
            {
                continue;
            }
            // A stopped/replaced publisher may still have queued one-shot events.
            if matches!(target, ForwardTarget::Share)
                && !state
                    .inner
                    .lock()
                    .is_ok_and(|inner| origin_is_current(&inner, origin.as_ref()))
            {
                continue;
            }
            let mut fail_member: Option<String> = None;
            match event {
                MediaEvent::IceConnected => {
                    let _first = apply_ice_connected(
                        &state,
                        target,
                        origin.as_ref(),
                        watch_member.as_deref(),
                    );
                    emit(
                        &app,
                        "media-event",
                        &serde_json::json!({"kind": "ice-connected"}),
                    );
                }
                MediaEvent::IceFailed => {
                    emit(
                        &app,
                        "media-event",
                        &serde_json::json!({"kind": "ice-failed"}),
                    );
                    state.session_log("ice failed".to_string());
                    reset_media_counters(&state);
                    fail_member =
                        failed_member(&state, target, origin.as_ref(), watch_member.as_deref());
                }
                MediaEvent::VideoFrame { non_black, motion } => {
                    bump_frame(&state, non_black);
                    emit(
                        &app,
                        "media-event",
                        &serde_json::json!({"kind": "frame", "non_black": non_black, "motion": motion}),
                    );
                }
                MediaEvent::Keyframe => {
                    bump_keyframe(&state);
                    emit(
                        &app,
                        "media-event",
                        &serde_json::json!({"kind": "keyframe"}),
                    );
                }
                MediaEvent::Stats(stats) => {
                    merge_stats(
                        &state,
                        stats.frames_decoded,
                        stats.keyframes_decoded,
                        stats.ice_connected,
                    );
                    // Generation fence (host side): the encode thread bumps
                    // it on every applied reconfig. First observer wins the
                    // authoritative `quality` event; the snapshot
                    // (`get_media_counters.effective`) reflects it too.
                    if matches!(target, ForwardTarget::Share) && stats.generation > 0 {
                        let bumped = {
                            let mut bumped = None;
                            if let Ok(mut inner) = state.inner.lock() {
                                if !origin_is_current(&inner, origin.as_ref()) {
                                    continue;
                                }
                                let current =
                                    inner.share_profile.map(|s| s.generation).unwrap_or(0);
                                if stats.generation > current {
                                    if let Some(share) = inner.share_profile.as_mut() {
                                        share.generation = stats.generation;
                                        bumped = Some(*share);
                                    }
                                }
                            }
                            bumped
                        };
                        if let Some(effective) = bumped {
                            state.session_log(format!(
                                "quality applied generation={} profile={}x{}@{} encode={}x{}",
                                effective.generation,
                                effective.profile.w,
                                effective.profile.h,
                                effective.profile.fps,
                                stats.encode_w,
                                stats.encode_h,
                            ));
                            emit(
                                &app,
                                "media-event",
                                &serde_json::json!({
                                    "kind": "quality",
                                    "profile": effective.profile,
                                    "generation": effective.generation,
                                }),
                            );
                        }
                    }
                    // Presented is summed live from the native windows.
                    let presented = {
                        state
                            .inner
                            .lock()
                            .map(|inner| {
                                inner
                                    .video_windows
                                    .values()
                                    .map(|w| w.presented())
                                    .sum::<u64>()
                                    + inner.players.values().map(|p| p.presented).sum::<u64>()
                            })
                            .unwrap_or(0)
                    };
                    // Per-link transmission stats for the watched member
                    // (viewer side only; the host has no windows).
                    let links = match target {
                        ForwardTarget::Watch => {
                            let member = watch_member.clone().unwrap_or_default();
                            if member.is_empty() {
                                Vec::new()
                            } else {
                                state
                                    .link_stats_for(&member)
                                    .map(|link| vec![link])
                                    .unwrap_or_default()
                            }
                        }
                        ForwardTarget::Share => Vec::new(),
                    };
                    // Live encode backend (host only; the viewer has no
                    // encoder). Best-effort read on the event, never polled.
                    // First sighting (and every change) also lands in the
                    // session file for packaged verification.
                    let backend = match target {
                        ForwardTarget::Share => state.inner.lock().ok().and_then(|inner| {
                            inner
                                .publishers
                                .values()
                                .filter_map(|session| session.publisher.try_lock().ok())
                                .filter_map(|publisher| publisher.backend())
                                .map(|name| name.to_owned())
                                .next()
                        }),
                        ForwardTarget::Watch => None,
                    };
                    if matches!(target, ForwardTarget::Share) {
                        if let Ok(mut inner) = state.inner.lock() {
                            let seen = backend.clone();
                            if seen.is_some() && seen != inner.last_logged_backend {
                                inner.last_logged_backend = seen.clone();
                                if let Some(name) = seen {
                                    state.session_log(format!("backend {name}"));
                                }
                            }
                            // Redacted ICE census, once per process: kinds
                            // and counts only (never addresses — the struct
                            // cannot even hold them).
                            if !inner.census_logged {
                                let total =
                                    stats.census.host + stats.census.srflx + stats.census.other_typ;
                                if total > 0 {
                                    inner.census_logged = true;
                                    state.session_log(format!(
                                        "ice census host={} srflx={} other={} udp={} tcp={} ip4={} ip6={}",
                                        stats.census.host,
                                        stats.census.srflx,
                                        stats.census.other_typ,
                                        stats.census.udp,
                                        stats.census.tcp,
                                        stats.census.ip4,
                                        stats.census.ip6,
                                    ));
                                }
                            }
                        }
                    }
                    let backend_note = super::backend_note_for(backend.as_deref());
                    emit(
                        &app,
                        "media-event",
                        &serde_json::json!({
                            "kind": "stats",
                            "frames": stats.frames_decoded,
                            "keyframes": stats.keyframes_decoded,
                            "ice": stats.ice_connected,
                            "host": stats.census.host,
                            "srflx": stats.census.srflx,
                            "presented": presented,
                            "links": links,
                            "backend": backend,
                            "backend_note": backend_note,
                        }),
                    );
                }
                MediaEvent::LocalSdp(_) => {
                    // Offer/answer SDP travels via explicit envelopes.
                }
                MediaEvent::IceCandidate { candidate } => {
                    // Trickle-out per session: host candidates go to the
                    // adopted watcher; viewer candidates go to our watch
                    // target (adopted fence). Dropping either side stalls
                    // ICE in "negotiating" forever.
                    match target {
                        ForwardTarget::Watch => {
                            forward_viewer_candidate(&state, candidate, watch_member.as_deref())
                                .await;
                        }
                        ForwardTarget::Share => {
                            forward_host_candidate(&state, candidate, origin.as_ref()).await;
                        }
                    }
                }
                MediaEvent::IceGatheringComplete => match target {
                    ForwardTarget::Watch => {
                        forward_viewer_gathering_complete(&state, watch_member.as_deref()).await;
                    }
                    ForwardTarget::Share => {
                        forward_host_gathering_complete(&state, origin.as_ref()).await;
                        emit(
                            &app,
                            "media-event",
                            &serde_json::json!({"kind": "gathering-complete"}),
                        );
                    }
                },
                MediaEvent::Error(_) => {
                    emit(&app, "media-event", &serde_json::json!({"kind": "error"}));
                }
            }
            drop(_viewer_operation);
            if let Some(member) = fail_member {
                match target {
                    ForwardTarget::Watch => {
                        let _ = state.unwatch(&member).await;
                    }
                    ForwardTarget::Share => {
                        on_unwatch(&state, &member).await;
                    }
                }
            }
        }
    })
}

fn emit(app: &Option<AppHandle>, event: &str, payload: &serde_json::Value) {
    if let Some(app) = app {
        if let Err(e) = app.emit(event, payload) {
            eprintln!("[e2e-probe] emit {event} failed: {e}");
        }
    }
}

/// Marks the live link Connected. Share uses the adopted watcher (never the
/// idle template / HashMap::next — that left ICE "negotiating" forever).
fn ice_fence(
    inner: &super::Inner,
    target: ForwardTarget,
    origin: Option<&PublisherOrigin>,
    watch_member: Option<&str>,
) -> Option<Fence> {
    match target {
        ForwardTarget::Watch => inner
            .viewers
            .get(watch_member?)
            .map(|session| session.fence),
        ForwardTarget::Share => {
            let watcher = select_host_trickle_target(
                inner
                    .publishers
                    .iter()
                    .map(|(k, s)| (k.as_str(), &s.wire, &s.publisher)),
                origin?,
            )?
            .0;
            inner
                .publishers
                .get(&watcher)
                .map(|session| session.owner_fence)
        }
    }
}

fn apply_ice_connected(
    state: &Arc<AppState>,
    target: ForwardTarget,
    origin: Option<&PublisherOrigin>,
    watch_member: Option<&str>,
) -> bool {
    let fence = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return false,
        };
        ice_fence(&inner, target, origin, watch_member)
    };
    let Some(fence) = fence else {
        return false;
    };
    let ok = state
        .inner
        .lock()
        .ok()
        .and_then(|inner| inner.owner.link_connected(&fence).ok())
        .is_some();
    if ok {
        bump_connected(state);
        state.session_log("ice connected".to_string());
    }
    ok
}

fn reset_media_counters(state: &Arc<AppState>) {
    if let Ok(mut inner) = state.inner.lock() {
        inner.media_counters.connected = false;
        inner.media_counters.frames = 0;
        inner.media_counters.keyframes = 0;
        inner.media_counters.keyframes_seen = false;
        inner.media_counters.ice_complete = 0;
    }
}

fn failed_member(
    state: &Arc<AppState>,
    target: ForwardTarget,
    origin: Option<&PublisherOrigin>,
    watch_member: Option<&str>,
) -> Option<String> {
    let inner = state.inner.lock().ok()?;
    match target {
        ForwardTarget::Watch => watch_member.map(str::to_owned),
        ForwardTarget::Share => {
            let watcher = select_host_trickle_target(
                inner
                    .publishers
                    .iter()
                    .map(|(k, s)| (k.as_str(), &s.wire, &s.publisher)),
                origin?,
            )?
            .0;
            Some(watcher.to_owned())
        }
    }
}

#[allow(dead_code)]
pub(crate) fn arm_negotiate_timeout(
    state: Arc<AppState>,
    app: Option<AppHandle>,
    member: String,
    fence: Fence,
) {
    tokio::spawn(async move {
        tokio::time::sleep(NEGOTIATE_TIMEOUT).await;
        let stale = {
            let Ok(inner) = state.inner.lock() else {
                return;
            };
            inner.viewers.get(&member).is_some_and(|session| {
                session.fence == fence
                    && inner.owner.snapshot().links.iter().any(|link| {
                        link.watcher == member
                            && link.state == golive_core::state::LinkState::Negotiating
                    })
            })
        };
        if !stale {
            return;
        }
        emit(
            &app,
            "media-event",
            &serde_json::json!({"kind": "ice-failed"}),
        );
        state.session_log("ice timeout".to_string());
        reset_media_counters(&state);
        let _ = state.unwatch(&member).await;
    });
}

#[allow(dead_code)]
fn arm_media_watchdog(
    state: Arc<AppState>,
    app: Option<AppHandle>,
    target: ForwardTarget,
    origin: Option<PublisherOrigin>,
    watch_alive: Option<Arc<std::sync::atomic::AtomicBool>>,
    watch_member: Option<String>,
) {
    tokio::spawn(async move {
        tokio::time::sleep(MEDIA_WATCHDOG).await;
        if watch_alive
            .as_ref()
            .is_some_and(|alive| !alive.load(std::sync::atomic::Ordering::Acquire))
        {
            return;
        }
        let frames = state
            .inner
            .lock()
            .ok()
            .map(|inner| inner.media_counters.frames)
            .unwrap_or(0);
        if !media_watchdog_trip(frames, MEDIA_WATCHDOG) {
            return;
        }
        emit(
            &app,
            "media-event",
            &serde_json::json!({"kind": "ice-failed"}),
        );
        state.session_log("ice watchdog no frames".to_string());
        reset_media_counters(&state);
        if let Some(member) =
            failed_member(&state, target, origin.as_ref(), watch_member.as_deref())
        {
            match target {
                ForwardTarget::Watch => {
                    let _ = state.unwatch(&member).await;
                }
                ForwardTarget::Share => on_unwatch(&state, &member).await,
            }
        }
    });
}

/// Backend-observed counters (polled by `get_media_counters`; kinds only).
fn bump_connected(state: &Arc<AppState>) {
    if let Ok(mut inner) = state.inner.lock() {
        inner.media_counters.connected = true;
    }
}

fn bump_frame(state: &Arc<AppState>, non_black: bool) {
    if !non_black {
        return;
    }
    if let Ok(mut inner) = state.inner.lock() {
        inner.media_counters.frames += 1;
    }
}

fn bump_keyframe(state: &Arc<AppState>) {
    if let Ok(mut inner) = state.inner.lock() {
        inner.media_counters.keyframes += 1;
        inner.media_counters.keyframes_seen = true;
    }
}

fn merge_stats(state: &Arc<AppState>, frames: u64, keyframes: u64, _ice: bool) {
    if let Ok(mut inner) = state.inner.lock() {
        let counters = &mut inner.media_counters;
        counters.frames = counters.frames.max(frames);
        counters.keyframes = counters.keyframes.max(keyframes);
    }
}

/// Viewer trickle-out: adopted fence + our watch target as `to`.
async fn forward_viewer_candidate(state: &Arc<AppState>, candidate: String, host: Option<&str>) {
    let Some(host) = host else {
        return;
    };
    let (to, ids) = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let Some(session) = inner.viewers.get(host) else {
            return;
        };
        let Some(ids) = session.adopted.clone() else {
            return;
        };
        let to = viewer_trickle_to(&inner.owner.watchers(), host).unwrap_or_default();
        (to, ids)
    };
    if to.is_empty() {
        return;
    }
    let envelope = envelope(&ids, EnvelopeKind::Candidate, None, Some(candidate));
    if check_envelope(&envelope).is_ok() {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.send_signal(&to, &envelope);
        }
    }
}

async fn forward_viewer_gathering_complete(state: &Arc<AppState>, host: Option<&str>) {
    let Some(host) = host else {
        return;
    };
    let (to, ids) = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let Some(session) = inner.viewers.get(host) else {
            return;
        };
        let Some(ids) = session.adopted.clone() else {
            return;
        };
        let to = viewer_trickle_to(&inner.owner.watchers(), host).unwrap_or_default();
        (to, ids)
    };
    if to.is_empty() {
        return;
    }
    let envelope = envelope(&ids, EnvelopeKind::IceComplete, None, None);
    if check_envelope(&envelope).is_ok() {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.send_signal(&to, &envelope);
        }
    }
}

/// Address only the publisher that owns this callback; adoption may move its
/// map key from the idle template to a watcher without changing its identity.
pub(crate) fn viewer_trickle_to(watchers: &[String], session_host: &str) -> Option<String> {
    watchers
        .iter()
        .find(|watcher| watcher.as_str() == session_host)
        .cloned()
}

fn select_host_trickle_target<'a, T: 'a>(
    entries: impl Iterator<Item = (&'a str, &'a WireIds, &'a Arc<T>)>,
    origin: &Weak<T>,
) -> Option<(String, WireIds)> {
    entries
        .filter(|(key, ids, publisher)| {
            !key.is_empty() && !ids.session.is_empty() && origin.ptr_eq(&Arc::downgrade(publisher))
        })
        .map(|(key, ids, _)| (key.to_owned(), ids.clone()))
        .next()
}

/// Host trickle-out: adopted per-watcher link's wire ids + watcher as `to`.
/// Mirrors `forward_viewer_candidate` (same envelope shape/validation; the
/// viewer already understands Candidate + ice-complete per PROTOCOL.md).
async fn forward_host_candidate(
    state: &Arc<AppState>,
    candidate: String,
    origin: Option<&PublisherOrigin>,
) {
    let (to, ids) = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        match select_host_trickle_target(
            inner
                .publishers
                .iter()
                .map(|(k, s)| (k.as_str(), &s.wire, &s.publisher)),
            match origin {
                Some(origin) => origin,
                None => return,
            },
        ) {
            Some(target) => target,
            None => return,
        }
    };
    let envelope = envelope(&ids, EnvelopeKind::Candidate, None, Some(candidate));
    if check_envelope(&envelope).is_ok() {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.send_signal(&to, &envelope);
        }
    }
}

/// Host gathering-complete: same `ice-complete` envelope the viewer path
/// already emits (the viewer validates the fence and needs no PC action).
async fn forward_host_gathering_complete(state: &Arc<AppState>, origin: Option<&PublisherOrigin>) {
    let (to, ids) = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        match select_host_trickle_target(
            inner
                .publishers
                .iter()
                .map(|(k, s)| (k.as_str(), &s.wire, &s.publisher)),
            match origin {
                Some(origin) => origin,
                None => return,
            },
        ) {
            Some(target) => target,
            None => return,
        }
    };
    let envelope = envelope(&ids, EnvelopeKind::IceComplete, None, None);
    if check_envelope(&envelope).is_ok() {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.send_signal(&to, &envelope);
        }
    }
}

fn wire_ids(fence: &Fence) -> Option<WireIds> {
    Some(WireIds {
        session: fence.session.raw().to_string(),
        share: fence.share?.raw().to_string(),
        link: fence.link?.raw().to_string(),
        attempt: fence.attempt.raw().to_string(),
    })
}

fn envelope(
    ids: &WireIds,
    kind: EnvelopeKind,
    sdp: Option<String>,
    candidate: Option<String>,
) -> Envelope {
    Envelope {
        kind,
        session: ids.session.clone(),
        share: ids.share.clone(),
        link: ids.link.clone(),
        attempt: ids.attempt.clone(),
        sdp,
        candidate,
    }
}

fn current(ids: &WireIds, payload: &Envelope) -> bool {
    envelope_is_current(payload, &ids.session, &ids.share, &ids.link, &ids.attempt)
}

async fn handle_signal(state: &Arc<AppState>, app: &Option<AppHandle>, message: Incoming) {
    match message {
        Incoming::Admitted { .. } => {
            emit(
                app,
                "signal-event",
                &serde_json::json!({"kind": "admitted"}),
            );
        }
        Incoming::Pending => {
            emit(app, "signal-event", &serde_json::json!({"kind": "pending"}));
        }
        Incoming::Roster => {
            let roster = {
                let inner = match state.inner.lock() {
                    Ok(inner) => inner,
                    Err(_) => return,
                };
                match inner.signal.as_ref() {
                    Some(signal) => signal.roster(),
                    None => return,
                }
            };
            // A departed/kicked peer cannot send an unwatch. Retire both
            // directions from the authoritative roster instead of waiting
            // for an eventual transport failure to release media resources.
            let (departed_viewers, departed_publishers) = {
                let inner = match state.inner.lock() {
                    Ok(inner) => inner,
                    Err(_) => return,
                };
                let absent =
                    |member: &&String| !roster.entries.iter().any(|entry| entry.id == **member);
                (
                    inner
                        .viewers
                        .keys()
                        .filter(absent)
                        .cloned()
                        .collect::<Vec<_>>(),
                    inner
                        .publishers
                        .keys()
                        .filter(|member| !member.is_empty())
                        .filter(absent)
                        .cloned()
                        .collect::<Vec<_>>(),
                )
            };
            for member in departed_viewers {
                let _ = state.unwatch(&member).await;
            }
            for member in departed_publishers {
                on_unwatch(state, &member).await;
            }
            emit(
                app,
                "signal-event",
                &serde_json::json!({
                    "kind": "roster",
                    "entries": roster.entries.iter().map(|e| serde_json::json!({
                        "id": e.id, "nickname": e.nickname,
                        "master": e.master, "share": e.share,
                    })).collect::<Vec<_>>(),
                    "master": roster.master,
                }),
            );
        }
        Incoming::DirectWatch { from, to, from_ip } => {
            // Directed watch: the host attested `from_ip`; recipient and
            // current room generation are validated live (never a cache).
            // Emission shape matches central (no UI change).
            emit(
                app,
                "signal-event",
                &serde_json::json!({"kind": "watch", "from": from}),
            );
            on_direct_watch(state, app, &from, &to, from_ip).await;
        }
        Incoming::DirectUnwatch { from, to, from_ip } => {
            emit(
                app,
                "signal-event",
                &serde_json::json!({"kind": "unwatch", "from": from}),
            );
            on_direct_unwatch(state, &from, &to, from_ip).await;
        }
        Incoming::DirectSignal {
            from,
            to,
            from_ip,
            payload,
        } => {
            if check_envelope(&payload).is_err() {
                return;
            }
            emit(
                app,
                "signal-event",
                &serde_json::json!({"kind": "signal", "from": from, "type": format!("{:?}", payload.kind)}),
            );
            on_direct_envelope(state, app, &from, &to, from_ip, &payload).await;
        }
        Incoming::DirectTerminated => {
            // The direct room is gone (host EOF/write-close/kick, or
            // liveness timeout). Schedule teardown independently of this
            // pump task — but verify-then-teardown atomically inside
            // `leave_if_direct_session`, so a stale termination racing a
            // fresh join can never kill the new room. No UI.
            let guard = state.inner.lock().ok().and_then(|inner| {
                inner
                    .signal
                    .as_ref()
                    .map(|signal| (signal.code().to_owned(), signal.member_id().to_owned()))
            });
            if let Some((code, member)) = guard {
                if tokio::runtime::Handle::try_current().is_ok() {
                    let state = Arc::clone(state);
                    tokio::spawn(async move {
                        let _ = state.leave_if_direct_session(code, member).await;
                    });
                }
            }
        }
        Incoming::Watch { from } => {
            emit(
                app,
                "signal-event",
                &serde_json::json!({"kind": "watch", "from": from}),
            );
            // Central path: no attribution exists (direct rooms arrive as
            // DirectWatch with per-event from_ip instead).
            on_watch(state, app, &from, None).await;
        }
        Incoming::Unwatch { from } => {
            emit(
                app,
                "signal-event",
                &serde_json::json!({"kind": "unwatch", "from": from}),
            );
            on_unwatch(state, &from).await;
        }
        Incoming::Signal { from, payload, .. } => {
            if check_envelope(&payload).is_err() {
                return;
            }
            emit(
                app,
                "signal-event",
                &serde_json::json!({"kind": "signal", "from": from, "type": format!("{:?}", payload.kind)}),
            );
            // Central path: unattributed by construction.
            on_envelope(state, app, &from, &payload, None).await;
        }
        Incoming::Kicked => {
            emit(app, "signal-event", &serde_json::json!({"kind": "kicked"}));
        }
        Incoming::Gone => {
            emit(app, "signal-event", &serde_json::json!({"kind": "gone"}));
        }
    }
}

/// Own member id from the live session (never a cache): direct frames are
/// checked against this recipient. Central frames carry no `to`.
fn own_member_id(state: &Arc<AppState>) -> Option<String> {
    state.inner.lock().ok().and_then(|inner| {
        inner
            .signal
            .as_ref()
            .map(|signal| signal.member_id().to_owned())
    })
}

/// Directed watch: recipient must be us (live session state), peer must be
/// on-link for our route; then the attributed host path runs (guard bound
/// to `from_ip`, never a client declaration).
async fn on_direct_watch(
    state: &Arc<AppState>,
    app: &Option<AppHandle>,
    watcher: &str,
    to: &str,
    peer_ip: std::net::Ipv4Addr,
) {
    if own_member_id(state).as_deref() != Some(to) {
        return;
    }
    on_watch(state, app, watcher, Some(IpAddr::V4(peer_ip))).await;
}

/// Directed unwatch: recipient must be us; teardown is fail-safe either way.
async fn on_direct_unwatch(
    state: &Arc<AppState>,
    watcher: &str,
    to: &str,
    _peer_ip: std::net::Ipv4Addr,
) {
    if own_member_id(state).as_deref() != Some(to) {
        return;
    }
    on_unwatch(state, watcher).await;
}

/// Directed envelope: recipient must be us; the per-event from/from_ip
/// flows into the host/viewer paths (validated against live link state,
/// never a cached map).
async fn on_direct_envelope(
    state: &Arc<AppState>,
    app: &Option<AppHandle>,
    from: &str,
    to: &str,
    peer_ip: std::net::Ipv4Addr,
    payload: &Envelope,
) {
    if own_member_id(state).as_deref() != Some(to) {
        return;
    }
    on_envelope(state, app, from, payload, Some(IpAddr::V4(peer_ip))).await;
}

/// Host path: register the watcher, ensure its publisher, offer.
/// `peer_ip` is the host-observed TCP source of the watcher (direct P2P
/// rooms only; central frames never carry it). Direct rooms refuse
/// unattributed watches fail-closed: no guard can be bound, so no offer.
async fn on_watch(
    state: &Arc<AppState>,
    app: &Option<AppHandle>,
    watcher: &str,
    peer_ip: Option<std::net::IpAddr>,
) {
    let _operation = state.operations.lock().await;
    let fence = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        match inner.owner.watch(watcher) {
            Ok(fence) => fence,
            Err(_) => return,
        }
    };
    let Some(ids) = wire_ids(&fence) else { return };
    // Direct rooms pin every link to the host-observed source: no
    // attribution, no transport (fail closed before any build). A changed
    // IP on re-watch also fails closed — the stale guard is never reused.
    let direct = state.in_direct_room();
    if direct {
        match peer_ip {
            Some(std::net::IpAddr::V4(_)) => {}
            _ => return,
        }
        if let Ok(inner) = state.inner.lock() {
            if let Some(session) = inner.publishers.get(watcher) {
                if session
                    .direct_peer
                    .is_some_and(|bound| Some(bound) != peer_ip)
                {
                    return;
                }
            }
        }
    }
    // Experimental PyroWave share: explicit source on a direct room. The
    // fence above is the same attested ownership; the guarded bridge is
    // built here instead of any H264 session (never both).
    #[cfg(feature = "pyrowave-experimental")]
    if direct
        && state
            .inner
            .lock()
            .is_ok_and(|inner| inner.pyrowave_share.is_some())
    {
        on_watch_pyrowave(state, app, watcher, peer_ip, fence, ids).await;
        return;
    }
    // Ensure an independent transport for this watcher, sharing the encoder.
    let mut has_publisher = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        inner.publishers.contains_key(watcher)
    };
    // Direct re-watch always carries a new wire attempt (the owner advances
    // it on every watch): stop the old guard and rebuild fresh below —
    // never attach the old guard to a new attempt. The capture bridge (if
    // any) transfers to a surviving publisher first, exactly like
    // `on_unwatch` — never stop shared capture with survivors. Central
    // keeps the compatible reuse path (unchanged).
    if direct && has_publisher {
        let old = match state.inner.lock() {
            Ok(mut inner) => inner.publishers.remove(watcher),
            Err(_) => return,
        };
        if let Some(mut session) = old {
            if let Ok(mut inner) = state.inner.lock() {
                retire_bridge(&mut inner, session.bridge.take());
            }
            session.publisher.lock().await.stop().await;
        }
        has_publisher = false;
    }
    if !has_publisher {
        // Single-shot template: the first watch adopts it. Later watches
        // (re-watch after unwatch, a second concurrent peer) build a FRESH
        // session from the stored share source — the template is gone and
        // must never be re-fabricated from thin air (a synthetic fallback
        // here would silently share the wrong source).
        let adopted_template = {
            let mut inner = match state.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if let Some(mut template) = inner.publishers.remove("") {
                template.owner_fence = fence;
                template.wire = ids.clone();
                inner.publishers.insert(watcher.to_owned(), template);
                true
            } else {
                false
            }
        };
        if !adopted_template
            && !state
                .adopt_fresh_session(app.clone(), watcher, fence, ids.clone(), peer_ip)
                .await
        {
            // Share not live (or the rebuild failed): refuse quietly, as
            // before — no offer, no fence advance.
            return;
        }
    } else {
        let mut inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(session) = inner.publishers.get_mut(watcher) {
            session.owner_fence = fence;
            session.wire = ids.clone();
            session.remote_ready = false;
            session.pending_remote.clear();
        }
    }
    // Offer from this watcher's publisher (guard scope ends first).
    let publisher = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let Some(session) = inner.publishers.get(watcher) else {
            return;
        };
        Arc::clone(&session.publisher)
    };
    // Gamepad attach (headless integration + provisioned native): same
    // guarded PC, exact current fence, before the offer. The provisioned
    // owner wins when armed; otherwise the diagnostic owner when armed.
    // Any failure (central room, unarmed, already attached, owner full) is
    // logged and the watch proceeds video-only — a fifth watcher's media
    // is never dropped for input.
    #[cfg(feature = "gamepad-transport")]
    if direct {
        if let Some(owner) = crate::gamepad_control::gamepad_host_owner(&state) {
            let attached = publisher.lock().await.attach_gamepad_channels(fence).await;
            match attached {
                Ok(()) => {
                    if let Some(channels) = publisher.lock().await.take_gamepad_channels() {
                        if let Err(e) = owner.register(channels).await {
                            state.session_log(format!(
                                "gamepad register refused; media-only link: {e:?}"
                            ));
                        }
                    }
                }
                Err(e) => {
                    state.session_log(format!("gamepad attach refused; media-only link: {e:?}"));
                }
            }
        }
    }
    let sdp = {
        match publisher.lock().await.create_offer().await {
            Ok(sdp) => sdp,
            Err(_) => return,
        }
    };
    let envelope = envelope(&ids, EnvelopeKind::Offer, Some(sdp), None);
    if check_envelope(&envelope).is_ok() {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.send_signal(watcher, &envelope);
        }
    }
}

/// Host path: build the single guarded bridge publisher for the first
/// attributed watch, then offer. Synthetic shares need nothing staged;
/// actual sources consume the one gesture-time staging (a remote path never
/// opens or reopens OS capture — rewatch without staged capture fails
/// closed and ends the share so the local user can restart explicitly);
/// the private fixture rebuilds in-process. The answer starts the feed
/// (synthetic generator or the staged capture). A second concurrent watcher
/// is refused with a typed log — no offer, no second guard, no protocol
/// fallback.
#[cfg(feature = "pyrowave-experimental")]
#[allow(clippy::too_many_arguments)]
async fn on_watch_pyrowave(
    state: &Arc<AppState>,
    app: &Option<AppHandle>,
    watcher: &str,
    peer_ip: Option<std::net::IpAddr>,
    fence: Fence,
    wire: WireIds,
) {
    // First version holds one watcher: a second attributed watch is refused
    // with a typed log line — no offer, no second guard, no protocol
    // fallback. (Quiet like the H264 refuse path, but surfaced in the
    // session log instead of silent.)
    if state
        .inner
        .lock()
        .is_ok_and(|inner| !inner.pyrowave_publishers.is_empty())
    {
        state.session_log("pyrowave: second watcher refused (one-watcher v1)".to_string());
        return;
    }
    // Same private route derivation as the H264 direct path: retained room
    // route, on-link check, fresh guard bound to the attributed watcher IP.
    // No central ICE, no unattributed transport, no second route.
    let room_route = match state
        .inner
        .lock()
        .ok()
        .and_then(|inner| match &inner.room_mode {
            crate::RoomMode::Direct { route } => Some(route.clone()),
            _ => None,
        }) {
        Some(route) => route,
        None => return,
    };
    let watcher_ip = match peer_ip {
        Some(std::net::IpAddr::V4(ip)) => ip,
        _ => return,
    };
    if crate::private_net::check_peer_on_link(room_route.local_ip(), watcher_ip).is_err() {
        return;
    }
    let guard = match crate::AppState::direct_media_guard(&room_route).and_then(|guard| {
        guard
            .bind_peer_ip(watcher_ip)
            .map(|_| guard)
            .map_err(|_| "mídia P2P: par inválido".to_string())
    }) {
        Ok(guard) => std::sync::Arc::new(guard),
        Err(_) => return,
    };
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let backend = Some(crate::pyrowave::bridge::native_backend());
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let backend: Option<crate::pyrowave::bridge::Backend> = None;
    let Some(backend) = backend else {
        return;
    };
    // Gesture staging is consumed once; a remote path never opens or
    // reopens OS capture. Display/window rewatch without staged capture
    // fails closed AND ends the share (announced) so the local user can
    // restart explicitly with a fresh gesture. Synthetic needs nothing;
    // the private fixture rebuilds in-process (no native contact).
    let (capture_rx, staged_bridge, profile, profiled) = {
        let (source, profile, profiled, staged) = {
            let mut inner = match state.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            let source = match inner
                .pyrowave_share
                .as_ref()
                .map(|share| share.source.clone())
            {
                Some(source) => source,
                None => return,
            };
            let (profile, profiled) = match inner
                .pyrowave_share
                .as_ref()
                .map(|share| (share.profile, share.profiled))
            {
                Some(profile) => profile,
                None => return,
            };
            (source, profile, profiled, inner.staged_pyrowave.take())
        };
        match crate::plan_pyrowave_watch(&source, staged.is_some()) {
            crate::PyroWatchPlan::Synthetic => (None, None, profile, profiled),
            crate::PyroWatchPlan::ConsumeStaged => match staged {
                Some(staged) => (Some(staged.rx), staged.bridge, profile, profiled),
                None => {
                    // Raced away after planning: same closed end as Refuse.
                    state.session_log("pyrowave capture exhausted; ending share".to_string());
                    state.end_pyrowave_share_exhausted();
                    return;
                }
            },
            crate::PyroWatchPlan::RebuildFixture => {
                match crate::AppState::build_pyrowave_capture(&source, profile).await {
                    Some(staged) => (Some(staged.rx), staged.bridge, profile, profiled),
                    None => return,
                }
            }
            crate::PyroWatchPlan::RefuseNoStage => {
                state.session_log("pyrowave capture exhausted; ending share".to_string());
                state.end_pyrowave_share_exhausted();
                return;
            }
        }
    };
    let publisher = if profiled {
        crate::pyrowave::bridge::Publisher::start_profiled(guard, backend, profile, event_tx).await
    } else {
        crate::pyrowave::bridge::Publisher::start(guard, backend, event_tx).await
    };
    let mut publisher = match publisher {
        Ok(publisher) => publisher,
        Err(_) => {
            drop(capture_rx);
            if let Some(mut bridge) = staged_bridge {
                bridge.stop();
            }
            return;
        }
    };
    let audio_rx = state
        .inner
        .lock()
        .ok()
        .and_then(|inner| inner.audio.as_ref().map(|a| a.subscribe()));
    if let Some(rx) = audio_rx {
        if publisher.attach_audio(rx).await.is_err() {
            state.session_log("pyrowave: could not attach Opus; video only".into());
        }
    }
    #[cfg(feature = "gamepad-transport")]
    let gamepad = if let Some(owner) = crate::gamepad_control::gamepad_host_owner(state) {
        publisher
            .attach_gamepad(fence)
            .await
            .ok()
            .map(|channels| (owner, channels))
    } else {
        None
    };
    let offer = match publisher.offer().await {
        Ok(offer) => offer,
        Err(_) => {
            publisher.stop().await;
            drop(capture_rx);
            if let Some(mut bridge) = staged_bridge {
                bridge.stop();
            }
            return;
        }
    };
    #[cfg(feature = "gamepad-transport")]
    if let Some((owner, channels)) = gamepad {
        if owner.register(channels).await.is_err() {
            state.session_log("pyrowave: gamepad unavailable; video only".into());
        }
    }
    {
        let mut inner = match state.inner.lock() {
            // Lock poisoned: refuse without touching the runtime. Dropping
            // the unpublished bridge publisher revokes its guard and detaches
            // its teardown (no Stats event, no session) — fail closed. The
            // staged capture is stopped here so no OS stream is stranded.
            Ok(inner) => inner,
            Err(_) => {
                drop(capture_rx);
                if let Some(mut bridge) = staged_bridge {
                    bridge.stop();
                }
                return;
            }
        };
        let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
        let origin: PyroPublisherOrigin = Arc::downgrade(&publisher);
        inner.pyrowave_publishers.insert(
            watcher.to_owned(),
            crate::PyroPublishSession {
                publisher: Arc::clone(&publisher),
                owner_fence: fence,
                wire: wire.clone(),
                remote_ready: false,
                pending_remote: Vec::new(),
                direct_peer: Some(std::net::IpAddr::V4(watcher_ip)),
                feed_started: false,
                capture_rx,
                bridge: staged_bridge,
            },
        );
        inner.tasks.push(spawn_pyro_share_forward(
            Arc::clone(state),
            app.clone(),
            event_rx,
            watcher.to_owned(),
            origin,
            fence,
            wire.clone(),
        ));
    }
    let envelope = envelope(&wire, EnvelopeKind::Offer, Some(offer), None);
    if check_envelope(&envelope).is_ok() {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.send_signal(watcher, &envelope);
        }
    }
}

/// Share-side PyroWave forward: trickle-out to the adopted watcher with its
/// wire ids, gathering-complete, connection (owner fence), errors. Every arm
/// is bound to the exact origin this task was spawned for (publisher object
/// identity + owner fence + wire attempt): events queued by a replaced link
/// are dropped instead of acting on the replacement. The Error arm
/// re-validates under the operations mutex together with its mutation, so a
/// rewatch landing in between can neither be killed by a stale terminal
/// event nor miss the teardown it needs.
#[cfg(feature = "pyrowave-experimental")]
fn spawn_pyro_share_forward(
    state: Arc<AppState>,
    app: Option<AppHandle>,
    mut events: mpsc::UnboundedReceiver<crate::pyrowave::bridge::StreamEvent>,
    watcher: String,
    origin: PyroPublisherOrigin,
    fence: Fence,
    wire: WireIds,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let Some(media) = crate::pyrowave::bridge::to_media_event(&event) else {
                continue;
            };
            // Exact-origin gate: a replaced link's publisher was stopped and
            // its map entry is gone or belongs to the replacement. Drop the
            // stale event (and end this task) instead of touching the live
            // session. Current sessions always match (identity is fixed at
            // insert and never mutated), so default behavior is unchanged.
            if !pyro_share_origin_current(&state, &watcher, &origin, fence, &wire) {
                return;
            }
            match media {
                MediaEvent::IceCandidate { candidate } => {
                    let ids = {
                        let inner = match state.inner.lock() {
                            Ok(inner) => inner,
                            Err(_) => return,
                        };
                        match inner.pyrowave_publishers.get(&watcher) {
                            Some(session) => session.wire.clone(),
                            None => return,
                        }
                    };
                    let envelope = envelope(&ids, EnvelopeKind::Candidate, None, Some(candidate));
                    if check_envelope(&envelope).is_ok() {
                        let inner = match state.inner.lock() {
                            Ok(inner) => inner,
                            Err(_) => return,
                        };
                        if let Some(signal) = inner.signal.as_ref() {
                            let _ = signal.send_signal(&watcher, &envelope);
                        }
                    }
                }
                MediaEvent::IceGatheringComplete => {
                    let ids = {
                        let inner = match state.inner.lock() {
                            Ok(inner) => inner,
                            Err(_) => return,
                        };
                        match inner.pyrowave_publishers.get(&watcher) {
                            Some(session) => session.wire.clone(),
                            None => return,
                        }
                    };
                    let envelope = envelope(&ids, EnvelopeKind::IceComplete, None, None);
                    if check_envelope(&envelope).is_ok() {
                        let inner = match state.inner.lock() {
                            Ok(inner) => inner,
                            Err(_) => return,
                        };
                        if let Some(signal) = inner.signal.as_ref() {
                            let _ = signal.send_signal(&watcher, &envelope);
                        }
                    }
                }
                MediaEvent::IceConnected => {
                    let fence = {
                        let inner = match state.inner.lock() {
                            Ok(inner) => inner,
                            Err(_) => return,
                        };
                        inner
                            .pyrowave_publishers
                            .get(&watcher)
                            .map(|session| session.owner_fence)
                    };
                    let Some(fence) = fence else { return };
                    if state
                        .inner
                        .lock()
                        .ok()
                        .and_then(|inner| inner.owner.link_connected(&fence).ok())
                        .is_some()
                    {
                        bump_connected(&state);
                        state.session_log("ice connected".to_string());
                        emit(
                            &app,
                            "media-event",
                            &serde_json::json!({"kind": "ice-connected"}),
                        );
                    }
                }
                MediaEvent::Error(detail) => {
                    emit(&app, "media-event", &serde_json::json!({"kind": "error"}));
                    on_pyro_share_error(&state, &watcher, &origin, fence, &wire, &detail).await;
                    return;
                }
                _ => {}
            }
        }
    })
}

/// Exact-origin check for one PyroWave share-forward event: the live map
/// entry for `watcher` must still be the publisher this task was spawned
/// for, with the same owner fence and wire attempt. Anything else is a
/// stale event from a replaced (or removed) link and must be ignored.
#[cfg(feature = "pyrowave-experimental")]
fn pyro_share_origin_current(
    state: &Arc<AppState>,
    watcher: &str,
    origin: &PyroPublisherOrigin,
    fence: Fence,
    wire: &WireIds,
) -> bool {
    state.inner.lock().is_ok_and(|inner| {
        inner
            .pyrowave_publishers
            .get(watcher)
            .is_some_and(|session| {
                session.owner_fence == fence
                    && session.wire == *wire
                    && origin.ptr_eq(&Arc::downgrade(&session.publisher))
            })
    })
}

/// Handles one PyroWave share-forward error with validation and mutation
/// serialized once under the operations mutex: the live entry must still be
/// the exact origin (object identity + fence + wire attempt) or the event
/// is stale and dropped. A terminal capture exit (ended/unsupported device)
/// ends the whole announced share via the locked stop_share body; any other
/// fatal stream error tears down only the detached link. Holding operations
/// across the whole handling means a rewatch can land neither between the
/// check and the teardown nor inside it — and no recursive operations lock
/// is taken (the locked stop_share body is reused by proof of guard).
#[cfg(feature = "pyrowave-experimental")]
async fn on_pyro_share_error(
    state: &Arc<AppState>,
    watcher: &str,
    origin: &PyroPublisherOrigin,
    fence: Fence,
    wire: &WireIds,
    detail: &str,
) {
    let operation = state.operations.lock().await;
    // Validate + detach atomically: same operations hold, same inner
    // critical section family, no await between check and removal, so a
    // rewatch cannot slip a replacement under the detached key.
    enum Action {
        Stale,
        CloseLink(crate::PyroPublishSession),
        StopShare,
    }
    let action = match state.inner.lock() {
        Ok(mut inner) => match inner.pyrowave_publishers.get(watcher) {
            Some(session)
                if session.owner_fence == fence
                    && session.wire == *wire
                    && origin.ptr_eq(&Arc::downgrade(&session.publisher)) =>
            {
                if detail == crate::pyrowave::bridge::CAPTURE_ENDED
                    || detail == crate::pyrowave::bridge::CAPTURE_UNSUPPORTED
                {
                    Action::StopShare
                } else {
                    match inner.pyrowave_publishers.remove(watcher) {
                        Some(session) => {
                            if inner.pyrowave_publishers.is_empty() {
                                inner.media_counters.ice_complete = 0;
                            }
                            Action::CloseLink(session)
                        }
                        None => Action::Stale,
                    }
                }
            }
            _ => Action::Stale,
        },
        Err(_) => return,
    };
    match action {
        Action::Stale => {}
        Action::StopShare => {
            state.session_log("pyrowave capture ended; stopping share".to_string());
            let _ = state.stop_share_locked(operation).await;
        }
        Action::CloseLink(mut session) => {
            #[cfg(feature = "gamepad-transport")]
            if let Some(owner) = crate::gamepad_control::gamepad_host_owner(state) {
                let _ = owner.remove(session.owner_fence).await;
            }
            state.session_log("pyrowave link error; closing link".to_string());
            // The session was detached above while operations was held, so
            // these owned handles cannot belong to a replacement: no rewatch
            // could have landed between validation and removal. The owner
            // link removal below is safe for the same reason (mirrors the
            // H264 fail-path fence handling without re-locking operations).
            session.publisher.lock().await.stop().await;
            if let Some(bridge) = session.bridge.as_mut() {
                bridge.stop();
            }
            if let Ok(inner) = state.inner.lock() {
                if let Ok(link) = inner.owner.unwatch(watcher) {
                    let _ = inner.owner.complete_link_removed(&link);
                }
            }
        }
    }
}

/// Host path: drop the watcher's publisher and link.
/// Retires one capture bridge: hands it to another surviving publisher
/// when one exists (the single OS capture must never die while survivors
/// still stream it), stops it otherwise. Shared by unwatch and rewatch
/// teardown — never stop a shared capture with survivors.
fn retire_bridge(inner: &mut crate::Inner, mut bridge: Option<crate::screen::BridgeHandle>) {
    if bridge.is_some() {
        if let Some(next) = inner.publishers.values_mut().next() {
            next.bridge = bridge.take();
        }
    }
    if let Some(mut bridge) = bridge {
        bridge.stop();
    }
}

async fn on_unwatch(state: &Arc<AppState>, watcher: &str) {
    let _operation = state.operations.lock().await;
    let session = {
        let mut inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let mut removed = inner.publishers.remove(watcher);
        if let Some(session) = removed.as_mut() {
            retire_bridge(&mut inner, session.bridge.take());
        }
        removed
    };
    #[cfg(feature = "pyrowave-experimental")]
    let pyro_session = {
        match state.inner.lock() {
            Ok(mut inner) => {
                let removed = inner.pyrowave_publishers.remove(watcher);
                // Link-lifetime counter: with no pyro links left the next
                // watch starts a fresh gathering round from zero (mirrors
                // the viewer reset when its last session goes).
                if removed.is_some() && inner.pyrowave_publishers.is_empty() {
                    inner.media_counters.ice_complete = 0;
                }
                removed
            }
            Err(_) => None,
        }
    };
    #[cfg(feature = "gamepad-transport")]
    let mut gamepad_fence: Option<Fence> = None;
    #[cfg(all(feature = "gamepad-transport", feature = "pyrowave-experimental"))]
    if let Some(pyro) = &pyro_session {
        gamepad_fence = Some(pyro.owner_fence);
    }
    if let Some(mut session) = session {
        #[cfg(feature = "gamepad-transport")]
        {
            gamepad_fence = Some(session.owner_fence);
        }
        session.publisher.lock().await.stop().await;
        if let Some(bridge) = session.bridge.as_mut() {
            bridge.stop();
        }
    }
    // Diagnostic gamepad teardown: remove the exact watcher fence so its
    // lease can never outlive the link. Media teardown above is unaffected.
    #[cfg(feature = "gamepad-diagnostics")]
    if let Some(fence) = gamepad_fence {
        if let Some(owner) = state
            .inner
            .lock()
            .ok()
            .and_then(|inner| inner.gamepad_owner.clone())
        {
            let _ = owner.remove(fence).await;
        }
    }
    // Production gamepad teardown: same exact-fence removal from the
    // provisioned owner. Unknown fences are refused, never cross-wired.
    #[cfg(feature = "gamepad-transport")]
    if let Some(fence) = gamepad_fence {
        if let Some(owner) = state
            .inner
            .lock()
            .ok()
            .and_then(|inner| inner.provisioned_gamepad.clone())
        {
            let _ = owner.remove(fence).await;
        }
    }
    #[cfg(feature = "pyrowave-experimental")]
    if let Some(mut session) = pyro_session {
        session.publisher.lock().await.stop().await;
        if let Some(bridge) = session.bridge.as_mut() {
            bridge.stop();
        }
    }
    if let Ok(inner) = state.inner.lock() {
        if let Ok(fence) = inner.owner.unwatch(watcher) {
            let _ = inner.owner.complete_link_removed(&fence);
        }
    }
}

/// Present routing for one decoded frame: reuse the live window while its
/// spawn-contracted dims still fit the frame. `None` (no window yet) and
/// dim changes take the spawn path; identical dims reuse the feed, so
/// bitrate/fps-only applies never disturb presentation.
fn window_fits(contracted: Option<(u32, u32)>, w: u32, h: u32) -> bool {
    matches!(contracted, Some((cw, ch)) if cw == w && ch == h)
}

/// Respawn log line: per-link window sequence + dims direction only —
/// never member ids, names, titles, pixels, or tokens. Consecutive lines
/// with consecutive seqs and mirrored directions mean one flapping link;
/// non-consecutive seqs mean interleaved links spawned in between.
fn respawn_line(seq: u64, old: (u32, u32), new: (u32, u32)) -> String {
    format!(
        "present window respawn #{seq} {}x{} -> {}x{}",
        old.0, old.1, new.0, new.1
    )
}

/// Window-death log line: truncated member id only (same redaction rule as
/// the watch/unwatch milestones — never names, titles, or tokens).
fn window_closed_line(member: &str) -> String {
    format!(
        "watch window closed member={}",
        crate::session_log::short_id(member)
    )
}

/// Pushes one decoded frame to a watched member's present window. When the
/// frame dims no longer fit the live window's spawn contract (the encoder
/// rebuilt at new dims on quality-apply, which the helper rejects with
/// "frame size != contracted" and then exits), the dead window is closed
/// and a fresh one spawns through the same first-frame path — automatic
/// recovery with no user action and no re-signaling. When the window died
/// at the SAME dims its helper is gone for good (user closed the window or
/// it crashed): the watch ends right here — viewer, audio and signal —
/// instead of decoding into the void forever. A wedged-but-present helper
/// (timeouts, no peer-gone) takes the respawn path like a dims change.
/// Dims only in diagnostics; never pixels, titles, or tokens.
fn push_present_frame(
    state: &Arc<AppState>,
    watcher: &str,
    title: &str,
    presented: &Arc<std::sync::atomic::AtomicU64>,
    frame: golive_core::media::PresentedFrame,
    alive: &std::sync::atomic::AtomicBool,
) {
    if !alive.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    // Event-driven decode observation (feeds per-link stats; no polling
    // anywhere on this path).
    state.note_link_frame(watcher, title, frame.w as u32, frame.h as u32, alive);
    if state
        .inner
        .lock()
        .map(|inner| inner.desktop.is_some())
        .unwrap_or(true)
    {
        state.present_inline(watcher, frame, alive);
        return;
    }
    let (fw, fh) = (frame.w as u32, frame.h as u32);
    let mut dead: Option<crate::video::VideoWindow> = None;
    let mut push: Option<crate::video::FramePush> = None;
    // Set when the helper is gone at unchanged dims: end the watch instead
    // of feeding the void (or popping the window back open).
    let mut window_closed = false;
    // Sequence reserved for the replacement window (also consumed by the
    // first-frame spawn, which logs nothing). 0 means "reusing".
    let mut spawn_seq: u64 = 0;
    {
        let mut inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if !alive.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let contracted = inner.video_windows.get(watcher).map(|w| w.resolution());
        // A dead window at unchanged dims means its helper exited (user
        // closed it or it crashed) — anything else respawns around it.
        let peer_gone = inner
            .video_windows
            .get(watcher)
            .is_some_and(|w| !w.healthy() && w.peer_gone());
        if window_fits(contracted, fw, fh) {
            if peer_gone {
                window_closed = true;
            } else {
                push = inner.video_feeds.get(watcher).cloned();
            }
        }
        if window_closed {
            // Forget the window entries now (a respawn here would pop the
            // window back open against the user's close); flip liveness so
            // in-flight frames drop instead of reopening. The spawned
            // unwatch below finishes viewer/audio/signal teardown, unless a
            // re-watch already replaced this session (then it stands down).
            dead = inner.video_windows.remove(watcher);
            inner.video_feeds.remove(watcher);
            inner.video_seq.remove(watcher);
            alive.store(false, std::sync::atomic::Ordering::Release);
        }
        if push.is_none() && !window_closed {
            // First frame, wedged helper, or the contract no longer fits:
            // drop the stale entries here; the dead window stops outside
            // the lock below (never join a feeder thread while holding
            // state).
            dead = inner.video_windows.remove(watcher);
            inner.video_feeds.remove(watcher);
            inner.video_seq.remove(watcher);
            spawn_seq = inner.next_video_seq;
            inner.next_video_seq += 1;
        }
    }
    if window_closed {
        if let Some(mut dead) = dead {
            dead.stop();
        }
        state.session_log(window_closed_line(watcher));
        // The decode callback is sync: end the watch on a runtime task.
        // No runtime in unit tests — entries are already forgotten and
        // liveness flipped, which is all the routing asserts need.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(state);
            let watcher = watcher.to_owned();
            handle.spawn(async move {
                // Only the still-dying session belongs to us: absent
                // (manual unwatch already tore everything down) or fresh
                // (re-watch in between) must be left alone.
                let dying = state.inner.lock().ok().map(|inner| {
                    inner.viewers.get(&watcher).is_some_and(|session| {
                        session
                            .alive
                            .as_ref()
                            .is_some_and(|flag| !flag.load(std::sync::atomic::Ordering::Acquire))
                    })
                });
                if matches!(dying, Some(true)) {
                    let _ = state.unwatch(&watcher).await;
                }
            });
        }
        return;
    }
    if let Some(mut dead) = dead {
        let (dw, dh) = dead.resolution();
        dead.stop();
        state.session_log(respawn_line(spawn_seq, (dw, dh), (fw, fh)));
    }
    let push = match push {
        Some(push) => push,
        None => {
            let (window, push) = crate::video::VideoWindow::spawn(
                title.to_owned(),
                frame.w,
                frame.h,
                Arc::clone(presented),
            );
            if let Ok(mut inner) = state.inner.lock() {
                if !alive.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                inner.video_seq.insert(watcher.to_owned(), spawn_seq);
                inner.video_windows.insert(watcher.to_owned(), window);
                inner.video_feeds.insert(watcher.to_owned(), push.clone());
            }
            push
        }
    };
    push.push(frame);
}

/// Route one validated envelope: host link or viewer adoption.
async fn on_envelope(
    state: &Arc<AppState>,
    app: &Option<AppHandle>,
    from: &str,
    payload: &Envelope,
    peer_ip: Option<std::net::IpAddr>,
) {
    let _operation = state.operations.lock().await;
    // The same member can publish to us and watch us simultaneously.
    // Offers belong to our viewer, answers to our publisher. Trickle is
    // bidirectional, so its wire fence identifies the destination session.
    let to_publisher = match payload.kind {
        EnvelopeKind::Offer => false,
        EnvelopeKind::Answer => true,
        EnvelopeKind::Candidate | EnvelopeKind::IceComplete => {
            let inner = match state.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            inner
                .publishers
                .get(from)
                .is_some_and(|session| current(&session.wire, payload))
                || {
                    // Experimental PyroWave host links live in their own
                    // map; without this their trickle would fall through to
                    // the viewer path and be dropped.
                    #[cfg(feature = "pyrowave-experimental")]
                    {
                        inner
                            .pyrowave_publishers
                            .get(from)
                            .is_some_and(|session| current(&session.wire, payload))
                    }
                    #[cfg(not(feature = "pyrowave-experimental"))]
                    {
                        false
                    }
                }
        }
    };
    if to_publisher {
        on_host_envelope(state, from, payload, peer_ip).await;
    } else {
        on_viewer_envelope(state, app, from, payload, peer_ip).await;
    }
}

/// Exact-attempt drain: keep only queued entries bound to the CURRENT wire
/// attempt (after offer/answer), addressed to us, and — on direct links —
/// to the session's attributed peer. Everything else (stale attempts,
/// unattributed or mismatched IPs, wrong recipients) is dropped, never
/// attached to any guard. Central rooms are exempt (legacy drain-all):
/// their path never builds guards and must not change behavior.
fn drain_ready(
    pending: Vec<PendingCandidate>,
    wire: &crate::WireIds,
    peer: Option<IpAddr>,
    me: &str,
    direct: bool,
) -> Vec<String> {
    if !direct {
        return pending.into_iter().map(|entry| entry.candidate).collect();
    }
    pending
        .into_iter()
        .filter(|entry| {
            entry.wire == *wire
                && (entry.to.is_empty() || entry.to == me)
                && entry.ip.is_some()
                && entry.ip == peer
        })
        .map(|entry| entry.candidate)
        .collect()
}

/// Queue one early candidate with its full wire identity. Exact duplicates
/// are ignored (compatible idempotency); the queue is bounded per link
/// ([`crate::MAX_PENDING_CANDIDATES`], oldest evicted first) so a trickle
/// flood cannot grow it without bound. Queueing opens nothing — no socket,
/// no PC, no guard; attachment happens only in `drain_ready`.
fn queue_pending(queue: &mut Vec<PendingCandidate>, entry: PendingCandidate) {
    if queue.iter().any(|queued| queued == &entry) {
        return;
    }
    if queue.len() >= crate::MAX_PENDING_CANDIDATES {
        queue.remove(0);
    }
    queue.push(entry);
}

async fn on_host_envelope(
    state: &Arc<AppState>,
    watcher: &str,
    payload: &Envelope,
    peer_ip: Option<std::net::IpAddr>,
) {
    // Read outside the session lock below (`in_direct_room` locks too).
    let direct = state.in_direct_room();
    // Experimental PyroWave link: same fence + peer pinning as H264, core
    // bridge peer. Never shares the H264 session types.
    #[cfg(feature = "pyrowave-experimental")]
    if state
        .inner
        .lock()
        .is_ok_and(|inner| inner.pyrowave_publishers.contains_key(watcher))
    {
        on_host_pyrowave_envelope(state, watcher, payload, peer_ip, direct).await;
        return;
    }
    let ready = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let Some(session) = inner.publishers.get(watcher) else {
            return;
        };
        if !current(&session.wire, payload) {
            return;
        }
        // Direct links stay pinned to the attributed watcher IP: drop
        // unattributed frames and anything bound to a different IP, so a
        // stale or spoofed candidate queue can never be reused.
        if direct && (session.direct_peer.is_none() || session.direct_peer != peer_ip) {
            return;
        }
        session.remote_ready
    };
    match payload.kind {
        EnvelopeKind::Answer => {
            if let Some(sdp) = payload.sdp.clone() {
                let (publisher, ok) = {
                    let inner = match state.inner.lock() {
                        Ok(inner) => inner,
                        Err(_) => return,
                    };
                    match inner.publishers.get(watcher) {
                        Some(session) => (Arc::clone(&session.publisher), true),
                        None => return,
                    }
                };
                let _ = ok;
                if publisher.lock().await.set_remote_answer(&sdp).await.is_ok() {
                    publisher.lock().await.request_keyframe();
                    // Narrow scope: take the queue, drop the guard, then
                    // await. std guards never cross an await (also keeps the
                    // pump future Send). Only the exact current attempt (and,
                    // on direct links, the attributed peer) drains.
                    let direct = state.in_direct_room();
                    let me = own_member_id(state).unwrap_or_default();
                    let pending = {
                        let mut inner = match state.inner.lock() {
                            Ok(inner) => inner,
                            Err(_) => return,
                        };
                        match inner.publishers.get_mut(watcher) {
                            Some(session) => {
                                session.remote_ready = true;
                                let wire = session.wire.clone();
                                let peer = session.direct_peer;
                                let queue = std::mem::take(&mut session.pending_remote);
                                drain_ready(queue, &wire, peer, &me, direct)
                            }
                            None => return,
                        }
                    };
                    for candidate in pending {
                        let _ = publisher
                            .lock()
                            .await
                            .add_remote_candidate(&candidate)
                            .await;
                    }
                }
            }
        }
        EnvelopeKind::Candidate => {
            if let Some(candidate) = payload.candidate.clone() {
                if ready {
                    // Clone out, drop the guard, then await.
                    let publisher = {
                        let inner = match state.inner.lock() {
                            Ok(inner) => inner,
                            Err(_) => return,
                        };
                        match inner.publishers.get(watcher) {
                            Some(session) => Arc::clone(&session.publisher),
                            None => return,
                        }
                    };
                    let _ = publisher
                        .lock()
                        .await
                        .add_remote_candidate(&candidate)
                        .await;
                } else {
                    // Queue until the answer lands (ufrag needs it), tagged
                    // with the full wire identity; exact duplicates ignored.
                    let me = own_member_id(state).unwrap_or_default();
                    if let Ok(mut inner) = state.inner.lock() {
                        if let Some(session) = inner.publishers.get_mut(watcher) {
                            queue_pending(
                                &mut session.pending_remote,
                                PendingCandidate {
                                    candidate,
                                    wire: session.wire.clone(),
                                    ip: peer_ip,
                                    from: watcher.to_owned(),
                                    to: me,
                                },
                            );
                        }
                    }
                }
            }
        }
        EnvelopeKind::IceComplete => {}
        EnvelopeKind::Offer => {}
    }
}

/// Experimental host-side PyroWave envelope path (direct rooms only).
/// Mirrors `on_host_envelope`: exact current fence, attributed peer pin,
/// answer applies remote + starts the single feed + drains the queued
/// trickle through the core validated gate; early candidates queue bounded.
#[cfg(feature = "pyrowave-experimental")]
async fn on_host_pyrowave_envelope(
    state: &Arc<AppState>,
    watcher: &str,
    payload: &Envelope,
    peer_ip: Option<std::net::IpAddr>,
    direct: bool,
) {
    let me = own_member_id(state).unwrap_or_default();
    let publisher = {
        let mut inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let Some(session) = inner.pyrowave_publishers.get_mut(watcher) else {
            return;
        };
        if !current(&session.wire, payload) {
            return;
        }
        if direct && (session.direct_peer.is_none() || session.direct_peer != peer_ip) {
            return;
        }
        // Decide and enqueue under the same lock. An answer must not drain
        // between the readiness check and insertion, nor may a re-watch
        // inherit a candidate addressed to the previous attempt.
        if matches!(payload.kind, EnvelopeKind::Candidate) && !session.remote_ready {
            if let Some(candidate) = payload.candidate.clone() {
                queue_pending(
                    &mut session.pending_remote,
                    PendingCandidate {
                        candidate,
                        wire: session.wire.clone(),
                        ip: peer_ip,
                        from: watcher.to_owned(),
                        to: me,
                    },
                );
            }
            return;
        }
        Arc::clone(&session.publisher)
    };
    match payload.kind {
        EnvelopeKind::Answer => {
            if let Some(sdp) = payload.sdp.clone() {
                if publisher
                    .lock()
                    .await
                    .set_remote_answer(&sdp)
                    .await
                    .is_err()
                {
                    return;
                }
                let direct = state.in_direct_room();
                let (pending, feed) = {
                    let mut inner = match state.inner.lock() {
                        Ok(inner) => inner,
                        Err(_) => return,
                    };
                    match inner.pyrowave_publishers.get_mut(watcher) {
                        Some(session) => {
                            if !Arc::ptr_eq(&publisher, &session.publisher)
                                || !current(&session.wire, payload)
                            {
                                return;
                            }
                            session.remote_ready = true;
                            // Exactly one feed start per link: the first
                            // answer wins. Synthetic links run the generator;
                            // captured links consume the staged receiver once.
                            let feed = if session.feed_started {
                                None
                            } else {
                                session.feed_started = true;
                                Some(session.capture_rx.take())
                            };
                            let wire = session.wire.clone();
                            let peer = session.direct_peer;
                            let queue = std::mem::take(&mut session.pending_remote);
                            (drain_ready(queue, &wire, peer, &me, direct), feed)
                        }
                        None => return,
                    }
                };
                if let Some(feed) = feed {
                    match feed {
                        Some(rx) => {
                            let _ = publisher.lock().await.start_captured_feed(rx).await;
                        }
                        None => {
                            let _ = publisher.lock().await.start_feed().await;
                        }
                    }
                }
                for candidate in pending {
                    let _ = publisher
                        .lock()
                        .await
                        .add_remote_candidate(&candidate)
                        .await;
                }
            }
        }
        EnvelopeKind::Candidate => {
            if let Some(candidate) = payload.candidate.clone() {
                let _ = publisher
                    .lock()
                    .await
                    .add_remote_candidate(&candidate)
                    .await;
            }
        }
        EnvelopeKind::IceComplete => {
            // Trickle closure from the watcher: redacted count only.
            if let Ok(mut inner) = state.inner.lock() {
                inner.media_counters.ice_complete += 1;
            }
        }
        EnvelopeKind::Offer => {}
    }
}

/// Experimental viewer-side PyroWave offer path (direct rooms only).
/// Attribution and fence adoption already happened on the shared session
/// above; this builds the guarded bridge viewer, answers through the core
/// parsed exact-MIME gate (illegal codecs refused here, no fake fallback),
/// drains queued trickle, and starts the present + forward tasks.
#[cfg(feature = "pyrowave-experimental")]
#[allow(clippy::too_many_arguments)]
async fn on_viewer_pyrowave_offer(
    state: &Arc<AppState>,
    app: &Option<AppHandle>,
    from: &str,
    peer_ip: Option<std::net::IpAddr>,
    ids: WireIds,
    sdp: String,
    direct: bool,
    profile: Option<golive_core::pyrowave_profile::PyrowaveProfile>,
) {
    if !direct {
        return;
    }
    let host_ip = match peer_ip {
        Some(std::net::IpAddr::V4(ip)) => ip,
        _ => return,
    };
    let room_route = match state
        .inner
        .lock()
        .ok()
        .and_then(|inner| match &inner.room_mode {
            crate::RoomMode::Direct { route } => Some(route.clone()),
            _ => None,
        }) {
        Some(route) => route,
        None => return,
    };
    if crate::private_net::check_peer_on_link(room_route.local_ip(), host_ip).is_err() {
        return;
    }
    let guard = match crate::AppState::direct_media_guard(&room_route).and_then(|guard| {
        guard
            .bind_peer_ip(host_ip)
            .map(|_| guard)
            .map_err(|_| "mídia P2P: par inválido".to_string())
    }) {
        Ok(guard) => std::sync::Arc::new(guard),
        Err(_) => return,
    };
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let backend = Some(crate::pyrowave::bridge::native_backend());
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let backend: Option<crate::pyrowave::bridge::Backend> = None;
    let Some(backend) = backend else {
        return;
    };
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    // The bridge builds and validates the guarded route from the bound
    // guard itself; no second route is ever minted here.
    let mut viewer = match profile {
        Some(profile) => match crate::pyrowave::bridge::Viewer::prepare_profiled(
            guard, backend, profile, &sdp, event_tx,
        )
        .await
        {
            Ok(viewer) => viewer,
            Err(_) => return,
        },
        None => match crate::pyrowave::bridge::Viewer::start(guard, backend, event_tx).await {
            Ok(viewer) => viewer,
            Err(_) => return,
        },
    };
    let playback = if sdp.lines().any(|line| line.starts_with("m=audio ")) {
        crate::audio::ViewerPlayback::start()
    } else {
        None
    };
    if let Some(output) = &playback {
        viewer.set_audio_output(output.callback());
    }
    #[cfg(feature = "gamepad-transport")]
    {
        if crate::gamepad_control::gamepad_viewer_opted_in(state)
            && viewer.attach_gamepad().is_err()
        {
            state.session_log("pyrowave: viewer gamepad unavailable".into());
        }
    }
    let viewer = Arc::new(tokio::sync::Mutex::new(viewer));
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let title = watcher_nickname(state, from);
    // Present pump starts with the viewer: verified decode → existing
    // window presenter + counters. It ends when stop() drains the frame
    // queue, or early via the stored handle on teardown paths.
    let present = spawn_pyro_present(
        Arc::clone(state),
        from.to_owned(),
        title,
        Arc::clone(&viewer),
        Arc::clone(&alive),
        profile.unwrap_or_else(|| {
            golive_core::pyrowave_profile::PyrowaveProfile::new(
                crate::pyrowave::WIDTH,
                crate::pyrowave::HEIGHT,
                crate::pyrowave::FPS,
            )
            .expect("legacy profile")
        }),
    );
    {
        let mut inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => {
                present.abort();
                return;
            }
        };
        if let Some(output) = &playback {
            output.set_gain(viewer_gain(&inner, from));
        }
        let Some(session) = inner.viewers.get_mut(from) else {
            present.abort();
            return;
        };
        session.playback = playback;
        session.direct_peer = Some(std::net::IpAddr::V4(host_ip));
        session.pyro = Some(crate::PyroWatchSlot {
            viewer: Some(Arc::clone(&viewer)),
            task: Some(present),
            alive: Arc::clone(&alive),
            profile: profile.unwrap_or_else(|| {
                golive_core::pyrowave_profile::PyrowaveProfile::new(
                    crate::pyrowave::WIDTH,
                    crate::pyrowave::HEIGHT,
                    crate::pyrowave::FPS,
                )
                .expect("legacy profile")
            }),
        });
        let to = from.to_owned();
        inner.tasks.push(spawn_pyro_watch_forward(
            Arc::clone(state),
            app.clone(),
            event_rx,
            to,
        ));
    }
    let answer = {
        let answer = viewer.lock().await.answer(&sdp).await;
        match answer {
            Ok(answer) => answer,
            Err(_) => {
                // Illegal codec (or malformed offer): fail closed. Abort the
                // present pump, drop the slot, stop the viewer; the adopted
                // fence stays for a lawful retry.
                let taken = state.inner.lock().ok().and_then(|mut inner| {
                    inner.viewers.get_mut(from).and_then(|s| {
                        s.playback = None;
                        s.pyro.take()
                    })
                });
                if let Some(pyro) = taken {
                    pyro.alive.store(false, std::sync::atomic::Ordering::SeqCst);
                    if let Some(task) = pyro.task {
                        task.abort();
                    }
                    if let Some(viewer) = pyro.viewer {
                        viewer.lock().await.stop().await;
                    }
                }
                return;
            }
        }
    };
    let direct = state.in_direct_room();
    let me = own_member_id(state).unwrap_or_default();
    let pending = {
        let mut inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        match inner.viewers.get_mut(from) {
            Some(session) => {
                session.remote_ready = true;
                let wire = session.adopted.clone().unwrap_or_default();
                let peer = session.direct_peer;
                let queue = std::mem::take(&mut session.pending_remote);
                drain_ready(queue, &wire, peer, &me, direct)
            }
            None => return,
        }
    };
    for candidate in pending {
        let _ = viewer.lock().await.add_remote_candidate(&candidate).await;
    }
    let envelope = envelope(&ids, EnvelopeKind::Answer, Some(answer), None);
    if check_envelope(&envelope).is_ok() {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        if let Some(signal) = inner.signal.as_ref() {
            let _ = signal.send_signal(from, &envelope);
        }
    }
}

/// Experimental viewer-side PyroWave trickle path: same pending queue and
/// exact-fence drain as H264; attachment goes through the core validated
/// gate on the bridge viewer.
#[cfg(feature = "pyrowave-experimental")]
async fn on_viewer_pyrowave_candidate(
    state: &Arc<AppState>,
    from: &str,
    payload: &Envelope,
    candidate: String,
    peer_ip: Option<std::net::IpAddr>,
) {
    // Full wire identity straight from the candidate envelope (same as
    // H264): the post-answer drain requires the exact fence.
    let wire = WireIds {
        session: payload.session.clone(),
        share: payload.share.clone(),
        link: payload.link.clone(),
        attempt: payload.attempt.clone(),
    };
    let (adopted, ready, viewer) = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        match inner.viewers.get(from) {
            Some(session) => (
                session.adopted.clone(),
                session.remote_ready,
                session.pyro.as_ref().and_then(|pyro| pyro.viewer.clone()),
            ),
            None => return,
        }
    };
    match adopted {
        None => {
            let me = own_member_id(state).unwrap_or_default();
            if let Ok(mut inner) = state.inner.lock() {
                if let Some(session) = inner.viewers.get_mut(from) {
                    queue_pending(
                        &mut session.pending_remote,
                        PendingCandidate {
                            candidate,
                            wire,
                            ip: peer_ip,
                            from: from.to_owned(),
                            to: me,
                        },
                    );
                }
            }
        }
        Some(ids) => {
            if ready {
                if let Some(viewer) = viewer {
                    let _ = viewer.lock().await.add_remote_candidate(&candidate).await;
                }
            } else {
                let me = own_member_id(state).unwrap_or_default();
                if let Ok(mut inner) = state.inner.lock() {
                    if let Some(session) = inner.viewers.get_mut(from) {
                        queue_pending(
                            &mut session.pending_remote,
                            PendingCandidate {
                                candidate,
                                wire: ids,
                                ip: peer_ip,
                                from: from.to_owned(),
                                to: me,
                            },
                        );
                    }
                }
            }
        }
    }
}

/// Watch-side PyroWave forward: reuses the existing viewer trickle-out,
/// gathering-complete, and connection helpers (adopted fence + watch
/// target), driven by mapped core events. Stats stay local (no forced
/// H264 shape).
#[cfg(feature = "pyrowave-experimental")]
fn spawn_pyro_watch_forward(
    state: Arc<AppState>,
    app: Option<AppHandle>,
    mut events: mpsc::UnboundedReceiver<crate::pyrowave::bridge::StreamEvent>,
    host: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let Some(media) = crate::pyrowave::bridge::to_media_event(&event) else {
                continue;
            };
            match media {
                MediaEvent::IceCandidate { candidate } => {
                    forward_viewer_candidate(&state, candidate, Some(&host)).await;
                }
                MediaEvent::IceGatheringComplete => {
                    forward_viewer_gathering_complete(&state, Some(&host)).await;
                }
                MediaEvent::IceConnected => {
                    let _first =
                        apply_ice_connected(&state, ForwardTarget::Watch, None, Some(&host));
                    emit(
                        &app,
                        "media-event",
                        &serde_json::json!({"kind": "ice-connected"}),
                    );
                }
                MediaEvent::Error(_) => {
                    // Fatal viewer error: end the watch, mirroring the H264
                    // Watch fail path (viewer/media/signal teardown).
                    emit(&app, "media-event", &serde_json::json!({"kind": "error"}));
                    let _ = state.unwatch(&host).await;
                    return;
                }
                _ => {}
            }
        }
    })
}

/// Present pump for a PyroWave watch: verified decode → existing window
/// presenter + redacted counters. Ends when the viewer stops (close drains
/// the frame queue) or the link dies.
#[cfg(feature = "pyrowave-experimental")]
fn spawn_pyro_present(
    state: Arc<AppState>,
    host: String,
    title: String,
    viewer: Arc<tokio::sync::Mutex<crate::pyrowave::bridge::Viewer>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
    profile: golive_core::pyrowave_profile::PyrowaveProfile,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let presented = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let Some(mut frames) = viewer.lock().await.take_frames() else {
            return;
        };
        drop(viewer);
        while let Some(decoded) = frames.recv().await {
            if !alive.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            // Outbox capacity is two. Skip a stale picture after a slow blit.
            let decoded = frames.try_recv().unwrap_or(decoded);
            if let Ok(frame) = crate::pyrowave::bridge::to_presented_for(&decoded, profile) {
                let non_black = crate::pyrowave::bridge::is_non_black_for(&decoded, profile);
                push_present_frame(&state, &host, &title, &presented, frame, &alive);
                bump_frame(&state, non_black);
            }
        }
    })
}

fn viewer_gain(inner: &crate::Inner, member: &str) -> f32 {
    if inner.player_mute_all {
        return 0.0;
    }
    inner
        .players
        .get(member)
        .map(|p| if p.state.muted { 0.0 } else { p.state.volume })
        .unwrap_or(1.0)
}

/// Resolves a watched member id to a window title via the roster.
/// Falls back to a short id prefix (member ids are not secrets).
fn watcher_nickname(state: &Arc<AppState>, watcher: &str) -> String {
    let nickname = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return watcher.to_owned(),
        };
        inner
            .signal
            .as_ref()
            .map(|signal| signal.roster())
            .and_then(|roster| {
                roster
                    .entries
                    .iter()
                    .find(|entry| entry.id == watcher)
                    .map(|entry| entry.nickname.clone())
            })
            .unwrap_or_default()
    };
    if nickname.trim().is_empty() {
        format!("watch {}", &watcher[..watcher.len().min(8)])
    } else {
        nickname
    }
}

async fn on_viewer_envelope(
    state: &Arc<AppState>,
    app: &Option<AppHandle>,
    from: &str,
    payload: &Envelope,
    peer_ip: Option<std::net::IpAddr>,
) {
    if from.trim().is_empty() {
        return;
    }
    // Direct rooms pin the viewer to the host-attested sender IP. Only
    // attributed frames pass: matching bound peer, or (for offer/candidate
    // of a not-yet-adopted session) an attested peer to adopt/queue against.
    // Anything unattributed, mismatched, or addressed without identity is
    // dropped before touching session state; central ignores all of this.
    let direct = state.in_direct_room();
    if direct {
        let bound = state.inner.lock().ok().and_then(|inner| {
            inner
                .viewers
                .get(from)
                .and_then(|session| session.direct_peer)
        });
        let attributable = matches!(
            (&bound, peer_ip, &payload.kind),
            (Some(bound), Some(peer), _) if bound == &peer
        ) || matches!(
            (&bound, peer_ip, &payload.kind),
            (None, Some(_), EnvelopeKind::Offer | EnvelopeKind::Candidate)
        );
        if !attributable {
            return;
        }
    }
    if payload.kind == EnvelopeKind::Candidate {
        if let Some(candidate) = payload.candidate.clone() {
            #[cfg(feature = "pyrowave-experimental")]
            if state.inner.lock().is_ok_and(|inner| {
                inner
                    .viewers
                    .get(from)
                    .is_some_and(|session| session.pyro.is_some())
            }) {
                on_viewer_pyrowave_candidate(state, from, payload, candidate, peer_ip).await;
                return;
            }
            let (adopted, ready, viewer) = {
                let inner = match state.inner.lock() {
                    Ok(inner) => inner,
                    Err(_) => return,
                };
                match inner.viewers.get(from) {
                    Some(session) => (
                        session.adopted.clone(),
                        session.remote_ready,
                        session.viewer.clone(),
                    ),
                    None => return,
                }
            };
            match adopted {
                None => {
                    // Legitimate attested candidate-before-first-offer of an
                    // existing watch intent: queue WITHOUT opening anything
                    // (no socket, no PC, no guard) — full wire identity from
                    // the candidate envelope itself, so the post-answer drain
                    // can require the exact fence.
                    let me = own_member_id(state).unwrap_or_default();
                    if let Ok(mut inner) = state.inner.lock() {
                        if let Some(session) = inner.viewers.get_mut(from) {
                            queue_pending(
                                &mut session.pending_remote,
                                PendingCandidate {
                                    candidate,
                                    wire: WireIds {
                                        session: payload.session.clone(),
                                        share: payload.share.clone(),
                                        link: payload.link.clone(),
                                        attempt: payload.attempt.clone(),
                                    },
                                    ip: peer_ip,
                                    from: from.to_owned(),
                                    to: me,
                                },
                            );
                        }
                    }
                }
                Some(ids) => {
                    if !current(&ids, payload) {
                        return;
                    }
                    match (ready, viewer) {
                        (true, Some(viewer)) => {
                            let _ = viewer.lock().await.add_remote_candidate(&candidate).await;
                        }
                        _ => {
                            // Queue with the adopted wire identity; the
                            // post-answer drain requires the exact fence.
                            let me = own_member_id(state).unwrap_or_default();
                            if let Ok(mut inner) = state.inner.lock() {
                                if let Some(session) = inner.viewers.get_mut(from) {
                                    queue_pending(
                                        &mut session.pending_remote,
                                        PendingCandidate {
                                            candidate,
                                            wire: ids.clone(),
                                            ip: peer_ip,
                                            from: from.to_owned(),
                                            to: me,
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        return;
    }
    if payload.kind != EnvelopeKind::Offer {
        let adopted = {
            let inner = match state.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            inner
                .viewers
                .get(from)
                .and_then(|session| session.adopted.clone())
        };
        let Some(ids) = adopted else { return };
        if !current(&ids, payload) {
            return;
        }
        // Trickle closure from the host on a PyroWave watch: redacted
        // count only. H264 receipts deliberately stay uncounted (existing
        // behavior unchanged).
        #[cfg(feature = "pyrowave-experimental")]
        if payload.kind == EnvelopeKind::IceComplete {
            if let Ok(mut inner) = state.inner.lock() {
                if inner
                    .viewers
                    .get(from)
                    .is_some_and(|session| session.pyro.is_some())
                {
                    inner.media_counters.ice_complete += 1;
                }
            }
        }
        return;
    }
    let ids = WireIds {
        session: payload.session.clone(),
        share: payload.share.clone(),
        link: payload.link.clone(),
        attempt: payload.attempt.clone(),
    };
    // Adopt the attempt, remembering the previous full wire identity to
    // detect restarts. Direct-only semantics below, evaluated on the FULL
    // wire IDs (not only the numeric attempt):
    // - exact duplicate (identical session/share/link/attempt): harmless,
    //   ignored when already answered, reprocessed compatibly otherwise;
    // - conflicting same attempt (attempt equal but session/share/link
    //   differ): refused outright, no mutation of the adopted link;
    // - real new generation (anything else): stop the old guard and rebuild
    //   fresh — never attach the old guard to a new attempt.
    // Central keeps its legacy flow untouched.
    let previous = {
        let mut inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        let Some(session) = inner.viewers.get_mut(from) else {
            return;
        };
        let previous = session.adopted.clone();
        session.adopted = Some(ids.clone());
        previous.map(|adopted| (adopted, session.remote_ready))
    };
    if direct {
        if let Some((previous_ids, was_ready)) = previous {
            if previous_ids == ids {
                if was_ready {
                    // Duplicate exact: already answered, ignore.
                    return;
                }
                // Same full identity, no answer yet: compatible reprocess.
            } else if previous_ids.attempt == ids.attempt {
                // Conflicting same attempt across a different link/session/
                // share: refuse outright — adopt nothing, build nothing.
                if let Ok(mut inner) = state.inner.lock() {
                    if let Some(session) = inner.viewers.get_mut(from) {
                        session.adopted = Some(previous_ids);
                    }
                }
                return;
            } else {
                // Real new generation: stop the old guard now, clear the
                // link; the build below creates a fresh guard bound to this
                // frame's attested peer.
                let mut old_viewer = None;
                let mut old_alive = None;
                #[cfg(feature = "pyrowave-experimental")]
                let mut old_pyro = None;
                if let Ok(mut inner) = state.inner.lock() {
                    if let Some(session) = inner.viewers.get_mut(from) {
                        old_viewer = session.viewer.take();
                        old_alive = session.alive.take();
                        #[cfg(feature = "pyrowave-experimental")]
                        {
                            old_pyro = session.pyro.take();
                        }
                        session.adopted = Some(ids.clone());
                        session.direct_peer = None;
                        session.pending_remote.clear();
                        session.remote_ready = false;
                        session.playback = None;
                    }
                }
                if let Some(old) = old_viewer {
                    old.lock().await.stop().await;
                }
                #[cfg(feature = "pyrowave-experimental")]
                if let Some(pyro) = old_pyro {
                    pyro.alive.store(false, std::sync::atomic::Ordering::SeqCst);
                    if let Some(task) = pyro.task {
                        task.abort();
                    }
                    if let Some(viewer) = pyro.viewer {
                        viewer.lock().await.stop().await;
                    }
                }
                drop(old_alive);
            }
        }
    }
    let has_viewer = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        inner
            .viewers
            .get(from)
            .is_some_and(|session| session.viewer.is_some())
    };
    // Route v2 before either legacy PyroWave or H264. A recognized v2
    // subtype always remains in this branch, even when its fmtp is invalid.
    #[cfg(feature = "pyrowave-experimental")]
    if payload
        .sdp
        .as_deref()
        .is_some_and(crate::pyrowave::looks_like_pyrowave_v2_offer)
    {
        if has_viewer {
            state.session_log("pyrowave: mixed offer refused (h264 live)".to_string());
            return;
        }
        let Some(sdp) = payload.sdp.clone() else {
            return;
        };
        let profile = match crate::pyrowave::validate_pyrowave_v2_offer(&sdp) {
            Ok(profile) => profile,
            Err(_) => {
                state.session_log("pyrowave v2 malformed offer refused".to_string());
                return;
            }
        };
        on_viewer_pyrowave_offer(state, app, from, peer_ip, ids, sdp, direct, Some(profile)).await;
        return;
    }
    // Legacy exact-MIME validation remains in its v1 bridge entry point.
    #[cfg(feature = "pyrowave-experimental")]
    if payload
        .sdp
        .as_deref()
        .is_some_and(crate::pyrowave::looks_like_pyrowave_offer)
    {
        if has_viewer {
            state.session_log("pyrowave: mixed offer refused (h264 live)".to_string());
            return;
        }
        let Some(sdp) = payload.sdp.clone() else {
            return;
        };
        on_viewer_pyrowave_offer(state, app, from, peer_ip, ids, sdp, direct, None).await;
        return;
    }
    #[cfg(feature = "pyrowave-experimental")]
    if state.inner.lock().is_ok_and(|inner| {
        inner
            .viewers
            .get(from)
            .is_some_and(|session| session.pyro.is_some())
    }) {
        state.session_log("pyrowave: mixed offer refused (pyro live)".to_string());
        return;
    }
    let to = from.to_owned();
    if !has_viewer {
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let watcher = to.clone();
        let title = watcher_nickname(state, &watcher);
        let on_frame = {
            let state = Arc::clone(state);
            let alive = Arc::clone(&alive);
            let presented = Arc::new(std::sync::atomic::AtomicU64::new(0));
            Arc::new(move |frame: golive_core::media::PresentedFrame| {
                push_present_frame(&state, &watcher, &title, &presented, frame, &alive);
            })
        };
        let playback = crate::audio::ViewerPlayback::start();
        let on_audio = playback
            .as_ref()
            .map(crate::audio::ViewerPlayback::callback);
        let compact = state
            .inner
            .lock()
            .map(|inner| inner.desktop.is_some())
            .unwrap_or(false)
            && std::env::var_os("GOLIVE_VIEWER_RGBA").is_none();
        // Direct rooms build the viewer on a guarded route bound to the
        // host-attested sender IP (already validated above): no public ICE,
        // no unattributed PC. Guard construction failure refuses the watch.
        let direct_guard = if direct {
            let host_ip = match peer_ip {
                Some(std::net::IpAddr::V4(ip)) => ip,
                _ => return,
            };
            let route = match state
                .inner
                .lock()
                .ok()
                .and_then(|inner| match &inner.room_mode {
                    crate::RoomMode::Direct { route } => Some(route.clone()),
                    _ => None,
                }) {
                Some(route) => route,
                _ => return,
            };
            // Same-interface policy on our side too: the host must be
            // on-link for the retained route (loopback explicitly allowed).
            if crate::private_net::check_peer_on_link(route.local_ip(), host_ip).is_err() {
                return;
            }
            let guard = match crate::AppState::direct_media_guard(&route).and_then(|guard| {
                guard
                    .bind_peer_ip(host_ip)
                    .map(|_| guard)
                    .map_err(|_| "mídia P2P: par inválido".to_string())
            }) {
                Ok(guard) => guard,
                Err(_) => return,
            };
            let route = match golive_core::media::IceRoutePolicy::guarded_udp4(std::sync::Arc::new(
                guard,
            )) {
                Ok(route) => route,
                Err(_) => return,
            };
            Some((route, std::net::IpAddr::V4(host_ip)))
        } else {
            None
        };
        let viewer = match direct_guard {
            Some((route, host_ip)) => {
                match NativeViewer::start_with_audio_format_route(
                    route, event_tx, on_frame, on_audio, compact,
                )
                .await
                {
                    Ok(viewer) => {
                        if let Ok(mut inner) = state.inner.lock() {
                            if let Some(session) = inner.viewers.get_mut(from) {
                                session.direct_peer = Some(host_ip);
                            }
                        }
                        Arc::new(tokio::sync::Mutex::new(viewer))
                    }
                    Err(_) => return,
                }
            }
            None => {
                match NativeViewer::start_with_audio_format(
                    None, event_tx, on_frame, on_audio, compact,
                )
                .await
                {
                    Ok(viewer) => Arc::new(tokio::sync::Mutex::new(viewer)),
                    Err(_) => return,
                }
            }
        };
        {
            let mut inner = match state.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if let Some(output) = playback.as_ref() {
                output.set_gain(viewer_gain(&inner, from));
            }
            if let Some(session) = inner.viewers.get_mut(from) {
                session.playback = playback;
                session.viewer = Some(Arc::clone(&viewer));
                session.alive = Some(Arc::clone(&alive));
            }
            inner.tasks.push(spawn_forward(
                Arc::clone(state),
                app.clone(),
                event_rx,
                ForwardTarget::Watch,
                None,
                Some(alive),
                Some(to.clone()),
            ));
        }
    }
    // Gamepad attach (headless integration + explicit production opt-in):
    // same guarded PC, before the answer. Attaches only when the viewer
    // opted in via diagnostics or production; anything else (central,
    // unarmed, already attached) keeps the media-only path.
    #[cfg(feature = "gamepad-transport")]
    if direct && crate::gamepad_control::gamepad_viewer_opted_in(&state) {
        let attached = {
            let inner = match state.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            inner
                .viewers
                .get(from)
                .and_then(|session| session.viewer.clone())
        };
        if let Some(viewer) = attached {
            if let Err(e) = viewer.lock().await.attach_gamepad_channels() {
                state.session_log(format!("gamepad viewer attach refused: {e:?}"));
            }
        }
    }
    let viewer = {
        let inner = match state.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return,
        };
        inner
            .viewers
            .get(from)
            .and_then(|session| session.viewer.clone())
    };
    let Some(viewer) = viewer else {
        return;
    };
    let Some(sdp) = payload.sdp.clone() else {
        return;
    };
    let answer = viewer.lock().await.set_remote_offer(&sdp).await;
    match answer {
        Ok(answer) => {
            // Drain only the exact current attempt (and, on direct links,
            // the attributed peer): stale or mismatched entries are dropped,
            // never attached to this guard.
            let direct = state.in_direct_room();
            let me = own_member_id(state).unwrap_or_default();
            let pending = {
                let mut inner = match state.inner.lock() {
                    Ok(inner) => inner,
                    Err(_) => return,
                };
                match inner.viewers.get_mut(from) {
                    Some(session) => {
                        session.remote_ready = true;
                        let wire = session.adopted.clone().unwrap_or_default();
                        let peer = session.direct_peer;
                        let queue = std::mem::take(&mut session.pending_remote);
                        drain_ready(queue, &wire, peer, &me, direct)
                    }
                    None => return,
                }
            };
            for candidate in pending {
                let _ = viewer.lock().await.add_remote_candidate(&candidate).await;
            }
            let envelope = envelope(&ids, EnvelopeKind::Answer, Some(answer), None);
            if check_envelope(&envelope).is_ok() {
                let inner = match state.inner.lock() {
                    Ok(inner) => inner,
                    Err(_) => return,
                };
                if let Some(signal) = inner.signal.as_ref() {
                    let _ = signal.send_signal(&to, &envelope);
                }
            }
        }
        Err(_) => {
            state.session_log("answer failed".to_string());
        }
    }
}

#[cfg(test)]
mod present_respawn_tests {
    use super::*;

    fn frame(w: usize, h: usize) -> golive_core::media::PresentedFrame {
        golive_core::media::PresentedFrame {
            w,
            h,
            format: golive_core::media::PixelFormat::Rgba,
            data: vec![128u8; w * h * 4],
        }
    }

    #[test]
    fn retired_present_callback_does_not_reopen_a_window() {
        let state = Arc::new(AppState::new());
        let presented = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let alive = std::sync::atomic::AtomicBool::new(false);
        push_present_frame(
            &state,
            "watcher",
            "watcher",
            &presented,
            frame(2, 2),
            &alive,
        );
        let inner = state.inner.lock().unwrap();
        assert!(inner.video_windows.is_empty());
        assert!(inner.video_feeds.is_empty());
        assert!(inner.link_tracks.is_empty());
    }

    #[test]
    fn fit_decision_reuses_match_respawns_mismatch() {
        // Same dims (bitrate/fps-only applies): reuse, old path untouched.
        assert!(window_fits(Some((1280, 720)), 1280, 720));
        // Encoder rebuilt at new dims: respawn.
        assert!(!window_fits(Some((1280, 720)), 640, 360));
        // No window yet (first frame): spawn path.
        assert!(!window_fits(None, 1280, 720));
        assert!(!window_fits(None, 0, 0));
    }

    #[test]
    fn respawn_line_carries_seq_and_direction_only() {
        // Attribution without identity: seq + dims direction, never member
        // ids, names, titles, or tokens.
        let line = respawn_line(7, (1280, 720), (1920, 1080));
        assert_eq!(line, "present window respawn #7 1280x720 -> 1920x1080");
        let back = respawn_line(8, (1920, 1080), (1280, 720));
        assert_eq!(back, "present window respawn #8 1920x1080 -> 1280x720");
        for token in ["watcher", "nick", "token", "sdp", "title"] {
            assert!(!line.contains(token), "identity leak: {token}");
        }
    }

    #[test]
    fn dim_change_respawns_window_and_accepts_new_frame() {
        // Regression: on quality-apply with different dims the helper would
        // reject the first new-dims frame ("frame size != contracted") and
        // die, freezing presentation forever. Routing two frames at
        // different dims through the on_frame decision must respawn the
        // window and accept the new frame — no user action, no re-signaling.
        // Spawning parks the feeder before any helper launch (no frame has
        // flowed), so no window server is needed for the routing asserts.
        let state = Arc::new(AppState::new());
        let presented = Arc::new(std::sync::atomic::AtomicU64::new(0));
        {
            let mut inner = state.inner.lock().expect("state lock");
            let (window, push) = crate::video::VideoWindow::spawn(
                "watcher".to_owned(),
                64,
                36,
                Arc::clone(&presented),
            );
            inner.video_windows.insert("watcher".to_owned(), window);
            inner.video_feeds.insert("watcher".to_owned(), push);
        }
        // Same-dims frame: exact old path, same window, feed untouched.
        push_present_frame(
            &state,
            "watcher",
            "watcher",
            &presented,
            frame(64, 36),
            &std::sync::atomic::AtomicBool::new(true),
        );
        {
            let inner = state.inner.lock().expect("state lock");
            assert_eq!(
                inner
                    .video_windows
                    .get("watcher")
                    .expect("window")
                    .resolution(),
                (64, 36)
            );
            assert_eq!(
                inner.video_windows.get("watcher").expect("window").pushed(),
                1
            );
        }
        // New-dims frame (post quality-apply): the stale 64x36 window is
        // replaced, and the frame lands in the fresh feed. The replacement
        // reserves the next per-link sequence for the respawn line.
        push_present_frame(
            &state,
            "watcher",
            "watcher",
            &presented,
            frame(32, 18),
            &std::sync::atomic::AtomicBool::new(true),
        );
        {
            let inner = state.inner.lock().expect("state lock");
            let window = inner
                .video_windows
                .get("watcher")
                .expect("respawned window");
            assert_eq!(
                window.resolution(),
                (32, 18),
                "contract follows the new dims"
            );
            assert_eq!(window.pushed(), 1, "new frame accepted by the fresh feed");
            assert_eq!(
                inner.video_seq.get("watcher"),
                Some(&1),
                "respawn carries seq #1"
            );
            assert_eq!(
                inner.next_video_seq, 2,
                "counter advances past the reservation"
            );
        }
        // Steady state again: same-dims frames reuse without respawn.
        push_present_frame(
            &state,
            "watcher",
            "watcher",
            &presented,
            frame(32, 18),
            &std::sync::atomic::AtomicBool::new(true),
        );
        {
            let inner = state.inner.lock().expect("state lock");
            let window = inner.video_windows.get("watcher").expect("window");
            assert_eq!(window.resolution(), (32, 18));
            assert_eq!(window.pushed(), 2, "reuse feeds the live window");
            assert_eq!(
                inner.video_seq.get("watcher"),
                Some(&1),
                "reuse reserves nothing"
            );
        }
        // A second link gets its own sequence: interleaved links stay
        // distinguishable from one flapping link in the session log.
        push_present_frame(
            &state,
            "other",
            "other",
            &presented,
            frame(64, 36),
            &std::sync::atomic::AtomicBool::new(true),
        );
        {
            let inner = state.inner.lock().expect("state lock");
            assert_eq!(
                inner.video_seq.get("other"),
                Some(&2),
                "second link gets seq #2"
            );
        }
        state.close_video_window("watcher");
        state.close_video_window("other");
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(
                !inner.video_seq.contains_key("watcher"),
                "close forgets the seq"
            );
            assert!(
                !inner.video_seq.contains_key("other"),
                "close forgets the seq"
            );
        }
    }

    #[test]
    fn closed_window_at_same_dims_ends_watch_without_respawn() {
        // User closed the helper window (or it crashed) at unchanged dims:
        // no respawn against the close, entries forgotten, liveness flipped
        // so in-flight frames drop. Without a runtime the async unwatch
        // teardown is skipped (covered by the async test below).
        let state = Arc::new(AppState::new());
        let presented = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let alive = std::sync::atomic::AtomicBool::new(true);
        {
            let mut inner = state.inner.lock().expect("state lock");
            let (window, push) = crate::video::VideoWindow::spawn(
                "watcher".to_owned(),
                64,
                36,
                Arc::clone(&presented),
            );
            window.mark_unhealthy();
            window.mark_peer_gone();
            inner.video_windows.insert("watcher".to_owned(), window);
            inner.video_feeds.insert("watcher".to_owned(), push);
        }
        push_present_frame(
            &state,
            "watcher",
            "watcher",
            &presented,
            frame(64, 36),
            &alive,
        );
        assert!(
            !alive.load(std::sync::atomic::Ordering::Acquire),
            "liveness flips"
        );
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(
                !inner.video_windows.contains_key("watcher"),
                "window forgotten"
            );
            assert!(!inner.video_feeds.contains_key("watcher"), "feed forgotten");
            assert!(!inner.video_seq.contains_key("watcher"), "seq forgotten");
        }
        // A racing in-flight frame must not pop the window back open.
        push_present_frame(
            &state,
            "watcher",
            "watcher",
            &presented,
            frame(64, 36),
            &alive,
        );
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(!inner.video_windows.contains_key("watcher"), "stays closed");
        }
    }

    #[test]
    fn wedged_window_at_same_dims_respawns_and_keeps_watch() {
        // Helper wedged (timeouts, no peer-gone): same dims still respawn
        // around it and the watch survives — only a confirmed exit ends it.
        let state = Arc::new(AppState::new());
        let presented = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let alive = std::sync::atomic::AtomicBool::new(true);
        {
            let mut inner = state.inner.lock().expect("state lock");
            let (window, push) = crate::video::VideoWindow::spawn(
                "watcher".to_owned(),
                64,
                36,
                Arc::clone(&presented),
            );
            window.mark_unhealthy();
            inner.video_windows.insert("watcher".to_owned(), window);
            inner.video_feeds.insert("watcher".to_owned(), push);
        }
        push_present_frame(
            &state,
            "watcher",
            "watcher",
            &presented,
            frame(64, 36),
            &alive,
        );
        assert!(
            alive.load(std::sync::atomic::Ordering::Acquire),
            "watch survives"
        );
        {
            let inner = state.inner.lock().expect("state lock");
            let window = inner
                .video_windows
                .get("watcher")
                .expect("respawned window");
            assert_eq!(window.resolution(), (64, 36));
            assert_eq!(window.pushed(), 1, "frame accepted by the fresh feed");
        }
        state.close_video_window("watcher");
    }

    #[test]
    fn window_closed_line_carries_short_id_only() {
        let line = window_closed_line("74e0d76a9f3c2d1b");
        assert_eq!(line, "watch window closed member=74e0d76a");
        for token in ["9f3c2d1b", "nick", "token", "sdp", "title"] {
            assert!(!line.contains(token), "identity leak: {token}");
        }
    }

    #[tokio::test]
    async fn closed_window_unwatches_the_member_end_to_end() {
        // Full path on a runtime: dead window at same dims removes the
        // watch session (viewer/audio/signal teardown via unwatch).
        let state = Arc::new(AppState::new());
        let presented = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.viewers.insert(
                "peer".into(),
                crate::WatchSession {
                    playback: None,
                    fence: golive_core::owner::Fence::idle(),
                    viewer: None,
                    adopted: None,
                    alive: Some(Arc::clone(&alive)),
                    remote_ready: false,
                    pending_remote: Vec::new(),
                    direct_peer: None,
                    #[cfg(feature = "pyrowave-experimental")]
                    pyro: None,
                },
            );
            let (window, push) =
                crate::video::VideoWindow::spawn("peer".to_owned(), 64, 36, Arc::clone(&presented));
            window.mark_unhealthy();
            window.mark_peer_gone();
            inner.video_windows.insert("peer".to_owned(), window);
            inner.video_feeds.insert("peer".to_owned(), push);
        }
        push_present_frame(&state, "peer", "peer", &presented, frame(64, 36), &alive);
        // Let the spawned unwatch task run (operations mutex is free here).
        for _ in 0..50 {
            let gone = state.inner.lock().expect("state lock").viewers.is_empty();
            if gone {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(
                !inner.viewers.contains_key("peer"),
                "watch session torn down"
            );
            assert!(
                !inner.video_windows.contains_key("peer"),
                "window forgotten"
            );
        }
    }
}

#[cfg(test)]
mod host_trickle_tests {
    use super::*;

    fn wire(session: &str) -> WireIds {
        WireIds {
            session: session.to_owned(),
            share: "1".to_owned(),
            link: "2".to_owned(),
            attempt: "3".to_owned(),
        }
    }

    #[test]
    fn template_without_watcher_is_dropped() {
        // Idle template (key "", empty wire): no watcher adopted yet.
        let template = WireIds::default();
        let publisher = Arc::new(());
        let entries = [("", &template, &publisher)];
        assert!(
            select_host_trickle_target(entries.iter().copied(), &Arc::downgrade(&publisher))
                .is_none()
        );
    }

    #[test]
    fn adopted_link_is_addressed_to_its_watcher() {
        let template = WireIds::default();
        let live = wire("7");
        let publisher = Arc::new(());
        let entries = [
            ("", &template, &publisher),
            ("watcher-abc", &live, &publisher),
        ];
        let (to, ids) =
            select_host_trickle_target(entries.iter().copied(), &Arc::downgrade(&publisher))
                .expect("adopted link selected");
        assert_eq!(to, "watcher-abc");
        assert_eq!(ids.session, "7");
    }

    #[test]
    fn no_links_selects_nothing() {
        let publisher = Arc::new(());
        let entries: [(&str, &WireIds, &Arc<()>); 0] = [];
        assert!(
            select_host_trickle_target(entries.iter().copied(), &Arc::downgrade(&publisher))
                .is_none()
        );
    }

    #[test]
    fn callback_origin_survives_adoption_and_never_targets_another_publisher() {
        let first = Arc::new(());
        let second = Arc::new(());
        let origin = Arc::downgrade(&second);
        let a = wire("first");
        let b = wire("second");
        let entries = [("a", &a, &first), ("b", &b, &second)];
        let (to, ids) = select_host_trickle_target(entries.into_iter(), &origin).unwrap();
        assert_eq!((to.as_str(), ids.session.as_str()), ("b", "second"));
        assert!(select_host_trickle_target([("a", &a, &first)].into_iter(), &origin).is_none());
        assert!(select_host_trickle_target([("", &b, &second)].into_iter(), &origin).is_none());
        assert!(select_host_trickle_target([("b", &b, &second)].into_iter(), &origin).is_some());
    }

    #[test]
    fn host_candidate_and_ice_complete_envelopes_validate() {
        // Same envelope shapes the viewer path already understands
        // (PROTOCOL.md): candidate + ice-complete, no SDP anywhere.
        let ids = wire("7");
        let candidate = envelope(
            &ids,
            EnvelopeKind::Candidate,
            None,
            Some("candidate:1 1 udp 1 203.0.113.5 9 typ host".to_owned()),
        );
        assert!(check_envelope(&candidate).is_ok());
        assert!(current(&ids, &candidate));
        let complete = envelope(&ids, EnvelopeKind::IceComplete, None, None);
        assert!(check_envelope(&complete).is_ok());
        assert!(current(&ids, &complete));
    }

    #[test]
    fn relay_candidates_stay_rejected_on_host_path() {
        // No TURN in this product: relay candidates never reach the wire.
        let ids = wire("7");
        let relay = envelope(
            &ids,
            EnvelopeKind::Candidate,
            None,
            Some("candidate:9 1 udp 1 203.0.113.7 9 typ relay".to_owned()),
        );
        assert!(check_envelope(&relay).is_err());
    }

    #[test]
    fn stale_host_candidates_miss_the_current_fence() {
        let ids = wire("7");
        let mut stale = envelope(
            &ids,
            EnvelopeKind::Candidate,
            None,
            Some("candidate:1 1 udp 1 203.0.113.5 9 typ host".to_owned()),
        );
        stale.attempt = "2".to_owned();
        assert!(!current(&ids, &stale));
    }
}

#[cfg(test)]
mod rewatch_tests {
    use super::*;
    use crate::{EffectiveQuality, ShareSource};
    use golive_core::media::Quality;
    use golive_core::state::{LinkState, ShareState};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    /// Opens session + live share on the owner only (no room/signal), so
    /// on_watch/on_unwatch run their real paths inside a `--lib` test.
    fn open_live_share(state: &AppState) {
        let inner = state.inner.lock().expect("state lock");
        let join = inner.owner.begin_join().expect("begin_join");
        inner.owner.complete_opened(&join).expect("opened");
        let start = inner.owner.begin_share_start().expect("begin_share_start");
        inner.owner.complete_share_live(&start).expect("live");
    }

    /// Seeds exactly what start_share leaves behind for a synthetic share:
    /// stored source + default effective + idle template publisher with its
    /// Share forward task. Real encode, no signal, no helper process — needs
    /// no honest-skip (synthetic never touches a window server).
    async fn seed_synthetic_template(state: &Arc<AppState>) {
        let live = Arc::new(std::sync::Mutex::new(Quality::P720.profile()));
        let (publisher, bridge, event_rx) = AppState::build_source_session(
            &ShareSource::Synthetic,
            Quality::P720.profile(),
            &live,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("template builds");
        assert!(bridge.is_none(), "synthetic owns no bridge");
        let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.share_source = Some(ShareSource::Synthetic);
            inner.share_profile = Some(EffectiveQuality {
                profile: Quality::P720.profile(),
                generation: 0,
            });
            inner.publishers.insert(
                String::new(),
                crate::PublishSession {
                    publisher: Arc::clone(&publisher),
                    owner_fence: golive_core::owner::Fence::idle(),
                    wire: WireIds::default(),
                    remote_ready: false,
                    pending_remote: Vec::new(),
                    direct_peer: None,
                    bridge: None,
                },
            );
            inner.tasks.push(spawn_forward(
                Arc::clone(state),
                None,
                event_rx,
                ForwardTarget::Share,
                Some(Arc::downgrade(&publisher)),
                None,
                None,
            ));
        }
    }

    /// The adopted wire fence must carry real ids (the pre-fix silent-refuse
    /// left no session at all; a half-adopted one would carry empties).
    fn assert_wire_live(state: &AppState, watcher: &str) {
        let inner = state.inner.lock().expect("state lock");
        let session = inner.publishers.get(watcher).expect("session live");
        assert!(
            !session.wire.session.is_empty(),
            "adopted wire carries session"
        );
        assert!(!session.wire.share.is_empty(), "adopted wire carries share");
        assert!(!session.wire.link.is_empty(), "adopted wire carries link");
        assert!(
            !session.wire.attempt.is_empty(),
            "adopted wire carries attempt"
        );
    }

    /// Reports the stored owner fence as transport-connected (stands in for
    /// the ICE Connected report the forward task delivers in production).
    fn mark_connected(state: &AppState, watcher: &str) {
        let fence = {
            state
                .inner
                .lock()
                .expect("state lock")
                .publishers
                .get(watcher)
                .expect("watcher session")
                .owner_fence
        };
        state
            .inner
            .lock()
            .expect("state lock")
            .owner
            .link_connected(&fence)
            .expect("link connected");
        let link = state
            .get_snapshot()
            .expect("snapshot")
            .links
            .into_iter()
            .find(|l| l.watcher == watcher)
            .expect("link snapshot");
        assert_eq!(link.state, LinkState::Connected, "fence lands on the link");
    }

    /// Waits until the Share forward task observes more host-side keyframes
    /// than `past` (the encode loop reports its own IDRs; publishers never
    /// decode, so `frames` stays 0 here — keyframes are the host liveness
    /// signal). Event-driven counters, never polled media.
    async fn wait_for_keyframes(state: &Arc<AppState>, past: u64, secs: u64) -> u64 {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let keyframes = state.get_media_counters().expect("counters").keyframes;
            if keyframes > past {
                return keyframes;
            }
            if std::time::Instant::now() > deadline {
                panic!("no keyframes flowed within {secs}s (past={past} now={keyframes})");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn publishing_and_stopping_preserve_the_reverse_watch() {
        let state = Arc::new(AppState::new());
        open_live_share(&state);
        seed_synthetic_template(&state).await;
        let receive_fence = {
            let mut inner = state.inner.lock().unwrap();
            let fence = inner.owner.watch_remote("peer").unwrap();
            inner.viewers.insert(
                "peer".into(),
                crate::WatchSession {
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
            fence
        };
        on_watch(&state, &None, "peer", None).await;
        let connected = state
            .inner
            .lock()
            .unwrap()
            .owner
            .link_connected(&receive_fence);
        on_unwatch(&state, "peer").await;
        let after_unwatch = state
            .inner
            .lock()
            .unwrap()
            .owner
            .link_is_current(&receive_fence);
        state.stop_share().await.unwrap();
        let after_stop = state
            .inner
            .lock()
            .unwrap()
            .owner
            .link_is_current(&receive_fence);
        state.leave().await.unwrap();
        assert!(
            connected.is_ok(),
            "incoming watch must not invalidate our receiving fence"
        );
        assert!(
            after_unwatch,
            "remote unwatch must preserve our receiving link"
        );
        assert!(
            after_stop,
            "stopping our share must preserve our receiving link"
        );
    }

    #[test]
    fn stored_source_survives_watch_cycles() {
        // No media: the stored descriptor (+ shared live profile) must
        // outlive every watch/unwatch, and the share must stay Live.
        let state = AppState::new();
        open_live_share(&state);
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.share_source = Some(ShareSource::Display("d1".into()));
            inner.share_capture = Some(Arc::new(std::sync::Mutex::new(Quality::P720.profile())));
            inner.share_profile = Some(EffectiveQuality {
                profile: Quality::P720.profile(),
                generation: 0,
            });
        }
        for watcher in ["a", "b", "a"] {
            let fence = {
                let inner = state.inner.lock().expect("state lock");
                inner.owner.watch(watcher).expect("watch")
            };
            {
                let inner = state.inner.lock().expect("state lock");
                inner.owner.link_connected(&fence).expect("connected");
            }
            {
                let inner = state.inner.lock().expect("state lock");
                let fence = inner.owner.unwatch(watcher).expect("unwatch");
                inner.owner.complete_link_removed(&fence).expect("removed");
            }
            let inner = state.inner.lock().expect("state lock");
            assert!(
                matches!(inner.share_source, Some(ShareSource::Display(_))),
                "source kept after {watcher}"
            );
            assert!(
                inner.share_capture.is_some(),
                "live profile kept after {watcher}"
            );
            assert_eq!(
                inner.owner.snapshot().share.state,
                ShareState::Live,
                "share live after {watcher}"
            );
        }
    }

    #[tokio::test]
    async fn rewatch_after_unwatch_gets_fresh_offer_and_frames() {
        // Exact user path: share → watch → connected → unwatch → re-watch →
        // new offer + connected + frames. Pre-fix the re-watch hit the
        // silent-refuse (template consumed, never restored): no publisher, no
        // offer, both sides stuck Negotiating forever.
        let state = Arc::new(AppState::new());
        open_live_share(&state);
        seed_synthetic_template(&state).await;

        // share → watch → connected → frames (template adoption path).
        on_watch(&state, &None, "w1", None).await;
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(inner.publishers.contains_key("w1"), "first watch adopts");
            assert!(!inner.publishers.contains_key(""), "template consumed");
        }
        assert_wire_live(&state, "w1");
        mark_connected(&state, "w1");
        let frames1 = wait_for_keyframes(&state, 0, 20).await;

        // A second concurrent peer builds FRESH (previously silent-refuse).
        on_watch(&state, &None, "w2", None).await;
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(
                inner.publishers.contains_key("w1"),
                "first link undisturbed"
            );
            assert!(
                inner.publishers.contains_key("w2"),
                "second peer builds fresh"
            );
        }

        // unwatch → template gone for good, share still live, source kept.
        on_unwatch(&state, "w1").await;
        on_unwatch(&state, "w2").await;
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(inner.publishers.is_empty(), "both sessions dropped");
            assert_eq!(
                inner.owner.snapshot().share.state,
                ShareState::Live,
                "share survives unwatches"
            );
            assert!(
                matches!(inner.share_source, Some(ShareSource::Synthetic)),
                "stored source survives unwatches"
            );
        }

        // re-watch → NEW offer-capable publisher → connected → frames again.
        on_watch(&state, &None, "w1", None).await;
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(
                inner.publishers.contains_key("w1"),
                "re-watch rebuilds (was silent-refuse)"
            );
        }
        assert_wire_live(&state, "w1");
        let publisher = {
            state
                .inner
                .lock()
                .expect("state lock")
                .publishers
                .get("w1")
                .expect("rebuilt session")
                .publisher
                .clone()
        };
        let sdp = publisher
            .lock()
            .await
            .create_offer()
            .await
            .expect("fresh offers");
        assert!(!sdp.is_empty(), "new offer produced on the rebuilt link");
        mark_connected(&state, "w1");
        let frames2 = wait_for_keyframes(&state, frames1, 20).await;
        assert!(frames2 > frames1, "keyframes flow on the rebuilt link");

        // Teardown through the real stop (also proves stop_share handles
        // rebuilt sessions + their forward tasks).
        state.stop_share().await.expect("stop_share");
        {
            let inner = state.inner.lock().expect("state lock");
            assert!(inner.publishers.is_empty());
            assert_eq!(inner.owner.snapshot().share.state, ShareState::Stopped);
            assert!(
                inner.share_source.is_none(),
                "stop clears the stored source"
            );
        }
        state.leave().await.expect("leave");
    }
}

#[cfg(test)]
mod retired_events_tests {
    use super::*;

    #[tokio::test]
    async fn retired_viewer_events_cannot_mark_new_watch_connected() {
        let state = Arc::new(AppState::new());
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(MediaEvent::IceConnected).unwrap();
        drop(tx);
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        spawn_forward(
            Arc::clone(&state),
            None,
            rx,
            ForwardTarget::Watch,
            None,
            Some(alive),
            None,
        )
        .await
        .unwrap();
        assert!(!state.inner.lock().unwrap().media_counters.connected);
    }

    #[tokio::test]
    async fn retired_publisher_stats_cannot_consume_new_share_generation() {
        let state = Arc::new(AppState::new());
        let expected = super::super::EffectiveQuality {
            profile: golive_core::media::Quality::P720.profile(),
            generation: 0,
        };
        state.inner.lock().unwrap().share_profile = Some(expected);
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(MediaEvent::Stats(golive_core::media::MediaStats {
            generation: 99,
            ..Default::default()
        }))
        .unwrap();
        drop(tx);
        spawn_forward(
            Arc::clone(&state),
            None,
            rx,
            ForwardTarget::Share,
            Some(Weak::new()),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            state
                .inner
                .lock()
                .unwrap()
                .share_profile
                .unwrap()
                .generation,
            0
        );
    }

    #[tokio::test]
    async fn stats_ice_flag_does_not_mark_connected() {
        let state = Arc::new(AppState::new());
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(MediaEvent::Stats(golive_core::media::MediaStats {
            ice_connected: true,
            frames_decoded: 30,
            ..Default::default()
        }))
        .unwrap();
        drop(tx);
        spawn_forward(
            Arc::clone(&state),
            None,
            rx,
            ForwardTarget::Watch,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(!state.inner.lock().unwrap().media_counters.connected);
    }

    #[test]
    fn viewer_trickle_addresses_its_own_host_not_the_first_watcher() {
        let watchers = vec!["host-a".into(), "host-b".into()];
        assert_eq!(
            viewer_trickle_to(&watchers, "host-b").as_deref(),
            Some("host-b")
        );
        assert_eq!(
            viewer_trickle_to(&watchers, "host-a").as_deref(),
            Some("host-a")
        );
        assert_eq!(viewer_trickle_to(&watchers, "host-c"), None);
        assert_ne!(
            viewer_trickle_to(&watchers, "host-b").as_deref(),
            watchers.first().map(String::as_str)
        );
    }

    #[test]
    fn negotiate_stale_trips_at_limit() {
        assert!(!negotiate_stale(Duration::from_secs(11)));
        assert!(negotiate_stale(NEGOTIATE_TIMEOUT));
        assert!(negotiate_stale(Duration::from_secs(13)));
    }

    #[test]
    fn media_watchdog_needs_zero_frames_and_elapsed() {
        assert!(!media_watchdog_trip(1, MEDIA_WATCHDOG));
        assert!(!media_watchdog_trip(0, Duration::from_secs(7)));
        assert!(media_watchdog_trip(0, MEDIA_WATCHDOG));
    }

    #[test]
    fn watchdog_never_arms_on_host_share_path() {
        assert!(watchdog_applies_to(ForwardTarget::Watch));
        assert!(!watchdog_applies_to(ForwardTarget::Share));
    }
}

#[cfg(test)]
mod direct_attribution_tests {
    use super::*;
    use crate::private_net::PrivateRoute;
    use std::net::{IpAddr, Ipv4Addr};

    const PEER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);

    fn wire(attempt: &str) -> WireIds {
        WireIds {
            session: "1".into(),
            share: "2".into(),
            link: "w".into(),
            attempt: attempt.into(),
        }
    }

    fn pending(candidate: &str, wire: WireIds, ip: Option<IpAddr>) -> PendingCandidate {
        PendingCandidate {
            candidate: candidate.into(),
            wire,
            ip,
            from: "peer".into(),
            to: "self".into(),
        }
    }

    fn offer(attempt: &str) -> Envelope {
        Envelope {
            kind: EnvelopeKind::Offer,
            session: "1".into(),
            share: "2".into(),
            link: "w".into(),
            attempt: attempt.into(),
            sdp: Some("v=0".into()),
            candidate: None,
        }
    }

    fn candidate_envelope(attempt: &str) -> Envelope {
        Envelope {
            kind: EnvelopeKind::Candidate,
            session: "1".into(),
            share: "2".into(),
            link: "w".into(),
            attempt: attempt.into(),
            sdp: None,
            candidate: Some("candidate:1 1 udp 1 127.0.0.1 5000 typ host".into()),
        }
    }

    #[test]
    fn drain_keeps_only_exact_attempt_and_peer() {
        let me = "self";
        let peer = Some(IpAddr::V4(PEER));
        let mut other_link = wire("2");
        other_link.link = "other-link".into();
        let queue = vec![
            pending("fresh", wire("2"), peer),
            pending("stale", wire("1"), peer),
            pending("naked", WireIds::default(), None),
            pending(
                "foreign",
                wire("2"),
                Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9))),
            ),
            pending("wrong-to", wire("2"), peer),
            pending("wrong-link", other_link, peer),
        ];
        // Rewrite the wrong-recipient entry's `to` to prove the filter.
        let mut queue = queue;
        queue[4].to = "other".into();
        let kept = drain_ready(queue, &wire("2"), peer, me, true);
        assert_eq!(kept, vec!["fresh".to_string()]);
    }

    #[test]
    fn central_drain_keeps_legacy_behavior() {
        let queue = vec![
            pending("a", wire("9"), None),
            pending("b", WireIds::default(), None),
        ];
        let kept = drain_ready(queue, &wire("9"), None, "self", false);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn queue_ignores_exact_duplicates() {
        let mut queue = Vec::new();
        let entry = pending("c", wire("1"), Some(IpAddr::V4(PEER)));
        queue_pending(&mut queue, entry.clone());
        queue_pending(&mut queue, entry);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn queue_is_bounded_per_link() {
        use crate::MAX_PENDING_CANDIDATES;
        let mut queue = Vec::new();
        for n in 0..(MAX_PENDING_CANDIDATES + 10) {
            queue_pending(
                &mut queue,
                PendingCandidate {
                    candidate: format!("candidate:{n} 1 udp 1 127.0.0.1 5000 typ host"),
                    wire: wire("7"),
                    ip: Some(IpAddr::V4(PEER)),
                    from: "peer".into(),
                    to: "self".into(),
                },
            );
        }
        assert_eq!(queue.len(), MAX_PENDING_CANDIDATES);
        // Oldest evicted, newest kept.
        assert!(!queue
            .iter()
            .any(|entry| entry.candidate == "candidate:0 1 udp 1 127.0.0.1 5000 typ host"));
        assert!(queue.iter().any(|entry| entry.candidate
            == format!(
                "candidate:{} 1 udp 1 127.0.0.1 5000 typ host",
                MAX_PENDING_CANDIDATES + 9
            )));
    }

    #[tokio::test]
    async fn wrong_recipient_watch_is_dropped() {
        // No session at all: any `to` mismatches, so the watch intent dies
        // before touching the owner (no fence, no publisher, no offer).
        let state = Arc::new(AppState::new());
        on_direct_watch(&state, &None, "watcher", "someone-else", PEER).await;
        assert!(state.inner.lock().unwrap().publishers.is_empty());
    }

    #[tokio::test]
    async fn wrong_recipient_envelope_is_dropped() {
        // Same recipient gate on the envelope path: a frame addressed to
        // someone else never reaches a viewer, even a live one.
        let state = direct_state();
        {
            let mut inner = state.inner.lock().unwrap();
            inner.viewers.insert(
                "host".into(),
                watch_session(Some(wire("1")), Some(IpAddr::V4(PEER))),
            );
        }
        on_direct_envelope(&state, &None, "host", "someone-else", PEER, &offer("1")).await;
        let inner = state.inner.lock().unwrap();
        let session = inner.viewers.get("host").unwrap();
        // Dropped before any link state could change: no viewer built, no
        // re-adoption, no queued candidates.
        assert!(session.viewer.is_none(), "no viewer built for wrong to");
        assert_eq!(
            session.adopted.as_ref().map(|ids| ids.attempt.as_str()),
            Some("1"),
            "no re-adoption for wrong to"
        );
        assert!(session.pending_remote.is_empty());
    }

    fn direct_state() -> Arc<AppState> {
        let state = Arc::new(AppState::new());
        let route = PrivateRoute::for_local(Ipv4Addr::LOCALHOST).expect("loopback route");
        state.inner.lock().unwrap().room_mode = crate::RoomMode::Direct { route };
        state
    }

    fn watch_session(adopted: Option<WireIds>, peer: Option<IpAddr>) -> crate::WatchSession {
        crate::WatchSession {
            playback: None,
            fence: golive_core::owner::Fence::idle(),
            viewer: None,
            adopted,
            alive: None,
            remote_ready: false,
            pending_remote: Vec::new(),
            direct_peer: peer,
            #[cfg(feature = "pyrowave-experimental")]
            pyro: None,
        }
    }

    #[tokio::test]
    async fn pre_offer_candidates_queue_without_opening_guards() {
        // Attested pre-offer trickle of an existing watch intent queues with
        // full identity — no socket, PC, or guard is opened by queueing.
        // The post-answer drain admits only the exact fence.
        let direct = direct_state();
        {
            let mut inner = direct.inner.lock().unwrap();
            inner
                .viewers
                .insert("host".into(), watch_session(None, None));
        }
        on_viewer_envelope(
            &direct,
            &None,
            "host",
            &candidate_envelope("1"),
            Some(IpAddr::V4(PEER)),
        )
        .await;
        {
            let inner = direct.inner.lock().unwrap();
            let session = inner.viewers.get("host").unwrap();
            assert_eq!(session.pending_remote.len(), 1, "queued, not dropped");
            assert!(session.viewer.is_none(), "no PC opened by queueing");
            assert!(session.direct_peer.is_none(), "no guard bound by queueing");
        }

        // Central: identical setup queues (legacy behavior preserved).
        let central = Arc::new(AppState::new());
        {
            let mut inner = central.inner.lock().unwrap();
            inner
                .viewers
                .insert("host".into(), watch_session(None, None));
        }
        on_viewer_envelope(&central, &None, "host", &candidate_envelope("1"), None).await;
        assert_eq!(
            central
                .inner
                .lock()
                .unwrap()
                .viewers
                .get("host")
                .unwrap()
                .pending_remote
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn viewer_offer_new_attempt_rebuilds_duplicate_ignored() {
        // New attempt on a live viewer: guard stops, link resets, rebuild
        // proceeds (fresh guard bound to the new attested peer).
        let state = direct_state();
        {
            let mut inner = state.inner.lock().unwrap();
            let mut session = watch_session(Some(wire("1")), Some(IpAddr::V4(PEER)));
            session.remote_ready = true;
            session.pending_remote.push(pending(
                "stale",
                wire("1"),
                Some(IpAddr::V4(Ipv4Addr::new(10, 9, 9, 9))),
            ));
            inner.viewers.insert("host".into(), session);
        }
        // Duplicate exact (same attempt, already answered): ignored, queue kept.
        on_viewer_envelope(&state, &None, "host", &offer("1"), Some(IpAddr::V4(PEER))).await;
        {
            let inner = state.inner.lock().unwrap();
            let session = inner.viewers.get("host").unwrap();
            assert_eq!(session.adopted.as_ref().unwrap().attempt, "1");
            assert_eq!(session.pending_remote.len(), 1);
        }
        // Real new attempt: adopted advances, stale queue drops. (The
        // rebuild itself is covered by the rewatch flow in the fixture;
        // here we assert the fail-closed link reset, which needs no PC.)
        // Note: the offer arm proceeds to build a viewer after the reset;
        // a build failure there is orthogonal and returns quietly.
        on_viewer_envelope(&state, &None, "host", &offer("2"), Some(IpAddr::V4(PEER))).await;
        {
            let inner = state.inner.lock().unwrap();
            let session = inner.viewers.get("host").unwrap();
            assert_eq!(session.adopted.as_ref().unwrap().attempt, "2");
            // No stale entry survives the attempt change, whether or not a
            // fresh viewer finished building below.
            assert!(session
                .pending_remote
                .iter()
                .all(|entry| entry.wire.attempt == "2"));
        }
    }
}

#[cfg(all(test, feature = "gamepad-diagnostics"))]
mod gamepad_diag_tests {
    use super::*;
    use crate::private_net::PrivateRoute;
    use golive_core::state::ShareState;
    use std::net::{IpAddr, Ipv4Addr};

    fn live_direct_state() -> Arc<AppState> {
        let state = Arc::new(AppState::new());
        {
            let inner = state.inner.lock().expect("state lock");
            let join = inner.owner.begin_join().expect("begin_join");
            inner.owner.complete_opened(&join).expect("opened");
            let start = inner.owner.begin_share_start().expect("begin_share_start");
            inner
                .owner
                .complete_share_live(&start)
                .expect("complete live");
        }
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.room_mode = crate::RoomMode::Direct {
                route: PrivateRoute::for_local(Ipv4Addr::LOCALHOST).expect("loopback route"),
            };
            inner.share_source = Some(crate::ShareSource::Synthetic);
            inner.share_profile = Some(crate::EffectiveQuality {
                profile: golive_core::media::Quality::P720.profile(),
                generation: 0,
            });
        }
        state
    }

    /// The fifth concurrent watcher keeps its full media session while the
    /// gamepad owner refuses it: attach/registration failure must never
    /// break the offer path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn direct_watch_builds_guarded_publisher_without_gamepad() {
        // Baseline: the direct on_watch path alone (no gamepad arming) must
        // complete. If this hangs, the stall is in adoption, not gamepad.
        let state = live_direct_state();
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.share_source = Some(crate::ShareSource::Synthetic);
            inner.share_profile = Some(crate::EffectiveQuality {
                profile: golive_core::media::Quality::P720.profile(),
                generation: 0,
            });
        }
        eprintln!("[gpdiag] baseline on_watch");
        on_watch(
            &state,
            &None,
            "w0",
            Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        )
        .await;
        eprintln!("[gpdiag] baseline watched");
        assert!(state
            .inner
            .lock()
            .expect("state lock")
            .publishers
            .contains_key("w0"));
        on_unwatch(&state, "w0").await;
        state.stop_share().await.expect("stop");
        state.leave().await.expect("leave");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fifth_watcher_keeps_media_when_gamepad_full() {
        eprintln!("[gpdiag] start");
        let state = live_direct_state();
        eprintln!("[gpdiag] arming");
        state.gamepad_diag_arm().await.expect("arm broadcaster");
        for n in 1..=5u8 {
            eprintln!("[gpdiag] on_watch w{n}");
            on_watch(
                &state,
                &None,
                &format!("w{n}"),
                Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            )
            .await;
            eprintln!("[gpdiag] watched w{n}");
        }
        {
            let inner = state.inner.lock().expect("state lock");
            assert_eq!(
                inner.publishers.len(),
                5,
                "every watcher keeps its media session"
            );
        }
        // Grants need open input data channels (connected peers): this
        // headless harness has none, so the session refuses them fail-closed
        // here by design (`NotOpen`). Live grant/apply is proven by the
        // headless room integration test; owner capacity by its own unit
        // tests. What this level proves: the refused fifth watcher was never
        // registered, so its grant fails closed too — while its media lives.
        eprintln!("[gpdiag] grant w5 (expect refuse)");
        assert!(
            state.gamepad_grant("w5").await.is_err(),
            "fifth grant refused (never registered; owner full)"
        );
        // The refused watcher still has a live, offer-capable publisher.
        let fifth = {
            let inner = state.inner.lock().expect("state lock");
            Arc::clone(
                &inner
                    .publishers
                    .get("w5")
                    .expect("fifth watcher session kept")
                    .publisher,
            )
        };
        eprintln!("[gpdiag] fifth offer");
        fifth
            .lock()
            .await
            .create_offer()
            .await
            .expect("fifth PC still offers");
        eprintln!("[gpdiag] unwatch all");
        for n in 1..=5u8 {
            on_unwatch(&state, &format!("w{n}")).await;
        }
        eprintln!("[gpdiag] stop_share");
        state.stop_share().await.expect("stop");
        eprintln!("[gpdiag] leave");
        state.leave().await.expect("leave");
        eprintln!("[gpdiag] done");
    }
}

/// Stale-share-forward regression: a queued event from a replaced link must
/// never act on the replacement, while a current terminal event still stops
/// the share. Deterministic: publishers are real (loopback guards, native
/// backend) but no capture, no signal, and no OS contact is involved — the
/// test drives each forward task's own event channel directly.
#[cfg(all(test, feature = "pyrowave-experimental", target_os = "macos"))]
mod pyro_origin_tests {
    use super::*;
    use crate::pyrowave::bridge::{self, StreamEvent};
    use golive_core::ids::{AttemptId, LinkId, SessionId, ShareId};
    use golive_core::media::GuardedUdp;
    use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
    use std::time::Duration;

    fn fence(attempt: u128) -> Fence {
        Fence {
            session: SessionId(11),
            share: Some(ShareId(17)),
            link: Some(LinkId(31)),
            attempt: AttemptId(attempt),
        }
    }

    fn wire(attempt: &str) -> WireIds {
        WireIds {
            session: "11".to_owned(),
            share: "17".to_owned(),
            link: "w".to_owned(),
            attempt: attempt.to_owned(),
        }
    }

    fn bound_guard() -> Arc<GuardedUdp> {
        let sock =
            std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let guard = Arc::new(GuardedUdp::from_std(sock).expect("guard"));
        guard.bind_peer_ip(Ipv4Addr::LOCALHOST).expect("bind peer");
        guard
    }

    fn live_pyro_state() -> Arc<AppState> {
        let state = Arc::new(AppState::new());
        {
            let inner = state.inner.lock().expect("state lock");
            let join = inner.owner.begin_join().expect("begin_join");
            inner.owner.complete_opened(&join).expect("opened");
            let start = inner.owner.begin_share_start().expect("begin_share_start");
            inner.owner.complete_share_live(&start).expect("live");
        }
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.pyrowave_share = Some(crate::PyroShareMode {
                source: crate::PyroVideoSource::Synthetic,
                profile: golive_core::pyrowave_profile::PyrowaveProfile::new(640, 360, 30).unwrap(),
                profiled: false,
            });
        }
        state
    }

    /// Inserts a pyro link session and spawns its share-forward task,
    /// returning the test-side event sender, the task handle, and the
    /// publisher Arc for identity assertions.
    async fn insert_link(
        state: &Arc<AppState>,
        fence_value: Fence,
        wire_value: WireIds,
    ) -> (
        mpsc::UnboundedSender<StreamEvent>,
        tokio::task::JoinHandle<()>,
        Arc<tokio::sync::Mutex<bridge::Publisher>>,
    ) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let test_tx = event_tx.clone();
        let publisher = bridge::Publisher::start(bound_guard(), bridge::native_backend(), event_tx)
            .await
            .expect("publisher starts on loopback guard");
        let publisher = Arc::new(tokio::sync::Mutex::new(publisher));
        let origin: PyroPublisherOrigin = Arc::downgrade(&publisher);
        {
            let mut inner = state.inner.lock().expect("state lock");
            inner.pyrowave_publishers.insert(
                "w".to_owned(),
                crate::PyroPublishSession {
                    publisher: Arc::clone(&publisher),
                    owner_fence: fence_value,
                    wire: wire_value.clone(),
                    remote_ready: true,
                    pending_remote: Vec::new(),
                    direct_peer: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    feed_started: true,
                    capture_rx: None,
                    bridge: None,
                },
            );
        }
        let task = spawn_pyro_share_forward(
            Arc::clone(state),
            None,
            event_rx,
            "w".to_owned(),
            origin,
            fence_value,
            wire_value,
        );
        (test_tx, task, publisher)
    }

    fn live_map_publisher(state: &Arc<AppState>) -> Arc<tokio::sync::Mutex<bridge::Publisher>> {
        state
            .inner
            .lock()
            .expect("state lock")
            .pyrowave_publishers
            .get("w")
            .expect("link present")
            .publisher
            .clone()
    }

    async fn until_state(msg: &str, mut cond: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if cond() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect(msg);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stale_terminal_and_link_errors_cannot_hit_replacement() {
        let state = live_pyro_state();

        // Link 1 live with its forward task running.
        let (old_tx, old_task, _old_publisher) = insert_link(&state, fence(1), wire("1")).await;

        // Rewatch replaces the link (new fence + attempt + publisher) while
        // the old forward task is still alive with queued events.
        let (_new_tx, _new_task, new_publisher) = insert_link(&state, fence(2), wire("2")).await;

        // Stale terminal event from the replaced link: must be ignored —
        // the replacement and the live share are untouched, and the stale
        // task ends instead of hanging around. Joining the stale task first
        // proves it consumed the queued event before we assert.
        old_tx
            .send(StreamEvent::Error(bridge::CAPTURE_ENDED.into()))
            .expect("queue stale terminal");
        tokio::time::timeout(Duration::from_secs(5), old_task)
            .await
            .expect("stale forward task ends")
            .expect("task join");
        assert!(
            state.inner.lock().is_ok_and(|inner| {
                inner.pyrowave_share.is_some()
                    && inner
                        .pyrowave_publishers
                        .get("w")
                        .is_some_and(|session| Arc::ptr_eq(&session.publisher, &new_publisher))
            }),
            "replacement survives stale terminal"
        );
        assert!(
            state.get_snapshot().expect("snapshot").share.id.is_some(),
            "share stays live after stale terminal"
        );

        // Stale ordinary link error from a superseded task is equally inert:
        // supersede the live link once more, then feed the now-stale
        // channel. Joining first proves consumption before asserting.
        let (live_tx, live_task, live_publisher) = {
            let (decoy_tx, decoy_task, _) = insert_link(&state, fence(9), wire("9")).await;
            let live = insert_link(&state, fence(3), wire("3")).await;
            // The decoy task is now stale (map holds the live link).
            decoy_tx
                .send(StreamEvent::Error("ice failed".into()))
                .expect("queue stale link error");
            tokio::time::timeout(Duration::from_secs(5), decoy_task)
                .await
                .expect("superseded forward task ends")
                .expect("task join");
            live
        };
        assert!(
            state.inner.lock().is_ok_and(|inner| {
                inner.pyrowave_share.is_some()
                    && inner
                        .pyrowave_publishers
                        .get("w")
                        .is_some_and(|session| Arc::ptr_eq(&session.publisher, &live_publisher))
            }),
            "replacement survives stale link error"
        );

        // Current ordinary error still tears down exactly its own link
        // (share stays live for an explicit rewatch).
        live_tx
            .send(StreamEvent::Error("ice failed".into()))
            .expect("current link error");
        tokio::time::timeout(Duration::from_secs(5), live_task)
            .await
            .expect("current forward task ends")
            .expect("task join");
        until_state("current link torn down", || {
            state
                .inner
                .lock()
                .map(|inner| inner.pyrowave_publishers.is_empty())
                .unwrap_or(false)
        })
        .await;
        assert!(
            state
                .inner
                .lock()
                .expect("state lock")
                .pyrowave_share
                .is_some(),
            "link-only error keeps the share live"
        );
        assert!(
            state.get_snapshot().expect("snapshot").share.id.is_some(),
            "share stays live after link-only teardown"
        );

        // Current terminal error still ends + announces the share.
        let (term_tx, term_task, _) = insert_link(&state, fence(4), wire("4")).await;
        term_tx
            .send(StreamEvent::Error(bridge::CAPTURE_ENDED.into()))
            .expect("current terminal");
        until_state("terminal error stops the share", || {
            state
                .inner
                .lock()
                .map(|inner| inner.pyrowave_share.is_none() && inner.pyrowave_publishers.is_empty())
                .unwrap_or(false)
        })
        .await;
        assert!(
            state.get_snapshot().expect("snapshot").share.id.is_none(),
            "terminal error clears the share"
        );
        tokio::time::timeout(Duration::from_secs(5), term_task)
            .await
            .expect("terminal forward task ends")
            .expect("task join");
    }
}
