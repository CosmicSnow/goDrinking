#![cfg(all(
    feature = "pyrowave-experimental",
    any(target_os = "macos", target_os = "windows")
))]
//! Experimental PyroWave app loopback over real WSS signaling (direct
//! rooms, loopback only). Requires the `pyrowave-experimental` feature and
//! the native codec (Windows Vulkan DLL or macOS Metal dylib). On macOS put the dylib
//! on `DYLD_LIBRARY_PATH` at runtime:
//!
//! ```sh
//! export PYROWAVE_METAL_INCLUDE=<pinned-src>/metal
//! export PYROWAVE_METAL_LIB_DIR=<persistent-build>/metal
//! export DYLD_LIBRARY_PATH=<persistent-build>/metal
//! CMAKE_POLICY_VERSION_MINIMUM=3.5 \
//!   cargo test --locked --test pyrowave_room --features pyrowave-experimental
//! ```
//!
//! What runs: creator hosts signaling only; sharer starts the fixed
//! synthetic PyroWave share (no H264, no socket at the gesture); watcher
//! watches; the host builds one guarded bridge publisher on the first
//! attributed watch, the viewer answers through the parsed exact-MIME gate,
//! and decoded frames land in the existing media counters. No TURN, no
//! public ICE, no app bundle, no performance claims.

use golive_app::AppState;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSWORD: &str = "pyrowave-room-test-1";
const BIND_IP: &str = "127.0.0.1";
const FRAME_GOAL: u64 = 3;
const ROSTER_BUDGET: Duration = Duration::from_secs(15);
const MEDIA_BUDGET: Duration = Duration::from_secs(40);

async fn wait_roster_n(state: &Arc<AppState>, expect: usize, what: &str) {
    let deadline = Instant::now() + ROSTER_BUDGET;
    loop {
        if state.get_roster().len() >= expect {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: roster stalled below {expect}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_member_id(state: &Arc<AppState>, nickname: &str) -> String {
    let deadline = Instant::now() + ROSTER_BUDGET;
    loop {
        if let Some(m) = state
            .get_roster()
            .into_iter()
            .find(|m| m.nickname == nickname)
        {
            return m.id;
        }
        assert!(
            Instant::now() < deadline,
            "roster never showed nickname {nickname:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_share_live(state: &Arc<AppState>) {
    let deadline = Instant::now() + ROSTER_BUDGET;
    loop {
        let snap = state.get_snapshot().expect("snapshot");
        if format!("{:?}", snap.share.state) == "Live" && snap.share.id.is_some() {
            return;
        }
        assert!(Instant::now() < deadline, "share never went Live");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_decoded_frames(state: &Arc<AppState>, minimum: u64) -> u64 {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let counters = state.get_media_counters().expect("counters");
        if counters.frames >= minimum {
            return counters.frames;
        }
        assert!(
            Instant::now() < deadline,
            "no decoded pyro frames: frames={} < {minimum}",
            counters.frames,
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_guarded(state: &Arc<AppState>, expect: u64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let got = state.get_media_counters().expect("counters").guarded;
        if got == expect {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: guarded links stuck at {got} != {expect}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Bounded wait for received gathering-complete envelopes (trickle closure
/// per link, both roles). Proves the bilateral ice-complete loop, not just
/// one direction.
async fn wait_ice_complete(state: &Arc<AppState>, expect: u64, what: &str) -> u64 {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let got = state.get_media_counters().expect("counters").ice_complete;
        if got == expect {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: ice-complete stuck at {got} != {expect}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct Room {
    creator: Arc<AppState>,
    sharer: Arc<AppState>,
    watcher: Arc<AppState>,
    _invite: String,
    sharer_id_on_watcher: String,
}

/// Creator hosts WSS signaling only; sharer + watcher join over the invite
/// and converge on a 3-member roster. No media flows here.
async fn setup_room() -> Room {
    let creator = Arc::new(AppState::new());
    let info = creator
        .p2p_start_host(BIND_IP, "creator", None, PASSWORD)
        .await
        .expect("p2p_start_host");
    assert!(info.invite.starts_with("gdvpn1."));

    let sharer = Arc::new(AppState::new());
    sharer
        .p2p_join_guest(&info.invite, "sharerP", PASSWORD)
        .await
        .expect("sharer join");
    let watcher = Arc::new(AppState::new());
    watcher
        .p2p_join_guest(&info.invite, "watcherP", PASSWORD)
        .await
        .expect("watcher join");
    for (state, what) in [
        (&creator, "creator"),
        (&sharer, "sharer"),
        (&watcher, "watcher"),
    ] {
        wait_roster_n(state, 3, what).await;
    }
    let sharer_id_on_watcher = wait_member_id(&watcher, "sharerP").await;
    wait_member_id(&sharer, "watcherP").await;
    Room {
        creator,
        sharer,
        watcher,
        _invite: info.invite,
        sharer_id_on_watcher,
    }
}

/// Bounded wait for decoded frames on a fixed-shape PyroWave link.
async fn wait_pyro_frame_shape(state: &Arc<AppState>, host: &str, what: &str) -> (u32, u32) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let counters = state.get_media_counters().expect("counters");
        if counters.frames >= FRAME_GOAL {
            let shape = counters
                .links
                .iter()
                .find(|link| link.member == host)
                .map(|link| (link.width, link.height));
            if let Some((w, h)) = shape {
                return (w, h);
            }
        }
        assert!(
            Instant::now() < deadline,
            "{what}: no fixed-shape pyro frames yet"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Bounded wait for the share to clear (terminal capture exit ends and
/// announces the share so the local user can restart explicitly).
async fn wait_share_cleared(state: &Arc<AppState>, what: &str) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let snap = state.get_snapshot().expect("snapshot");
        if snap.share.id.is_none() {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: share never cleared");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pyrowave_captured_fixture_streams_guarded_loopback() {
    let room = setup_room().await;
    // Fixture spelling is test/private: malformed dims, non-video sources
    // and the lonely state are refused typed, with no socket opened.
    let lonely = Arc::new(AppState::new());
    assert!(lonely
        .start_pyrowave_share("capture-test:320x180")
        .await
        .is_err());
    for bad in [
        "capture-test:321x180",
        "capture-test:0x0",
        "capture-test:99999x9",
        "capture-test:640",
        "capture-end:321x180",
        "movie:/tmp/x.mp4",
        "camera:0",
        "combo:display:1+camera:2",
    ] {
        assert!(
            room.sharer.start_pyrowave_share(bad).await.is_err(),
            "{bad} must be refused typed"
        );
    }
    // No reconfig on a pyro share, even before it goes live.
    assert!(room
        .sharer
        .set_quality(
            None,
            golive_app::SetQualityArgs {
                w: 640,
                h: 360,
                bitrate_kbps: 2000,
                fps: 30,
                preset: None,
            },
        )
        .await
        .is_err());
    // Captured-style source at non-fixed dims through the production
    // gesture/watch/feed branch: no OS permission, no socket at the gesture.
    room.sharer
        .start_pyrowave_share("capture-test:320x180")
        .await
        .expect("pyrowave capture share start");
    wait_share_live(&room.sharer).await;
    // A second share is refused while pyro is live.
    assert!(room.sharer.start_pyrowave_share("synthetic").await.is_err());

    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("watch sharer");
    // Exact fixed output shape from captured-style input (letterbox fit),
    // decoded through the real Metal backend over the guarded route.
    let (w, h) = wait_pyro_frame_shape(&room.watcher, &room.sharer_id_on_watcher, "watcher").await;
    assert_eq!(
        (w, h),
        (640, 360),
        "captured input letterboxes to the exact fixed shape"
    );
    // No H264 fallback: the sharer built no H264 encoder for this share.
    assert!(
        room.sharer
            .get_media_counters()
            .expect("counters")
            .backend
            .is_none(),
        "pyro share must not start an H264 encoder"
    );
    assert_eq!(
        wait_ice_complete(&room.sharer, 1, "sharer ice-complete").await,
        1,
        "sharer must see the watcher's gathering-complete"
    );
    assert_eq!(
        wait_ice_complete(&room.watcher, 1, "watcher ice-complete").await,
        1,
        "watcher must see the host's gathering-complete"
    );
    assert_eq!(
        room.sharer.get_media_counters().expect("counters").guarded,
        1,
        "sharer holds one guarded pyro link"
    );
    assert_eq!(
        room.watcher.get_media_counters().expect("counters").guarded,
        1,
        "watcher holds one guarded pyro link"
    );
    assert_eq!(
        room.creator.get_media_counters().expect("counters").guarded,
        0,
        "creator stays guard-free"
    );

    // Unwatch drops the guard (count falls); re-watch rebuilds a fresh one
    // and captured-style frames flow again at the exact fixed shape.
    room.watcher
        .unwatch(&room.sharer_id_on_watcher)
        .await
        .expect("unwatch");
    assert_eq!(
        room.watcher.get_media_counters().expect("counters").frames,
        0,
        "unwatch resets watcher counters"
    );
    wait_guarded(&room.sharer, 0, "unwatch must close the pyro guard").await;
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("re-watch sharer");
    let (w, h) = wait_pyro_frame_shape(
        &room.watcher,
        &room.sharer_id_on_watcher,
        "watcher after re-watch",
    )
    .await;
    assert_eq!(
        (w, h),
        (640, 360),
        "rebuilt capture still letterboxes to the exact fixed shape"
    );
    wait_guarded(&room.sharer, 1, "re-watch mints a fresh guard").await;
    assert_eq!(
        wait_ice_complete(&room.sharer, 1, "sharer ice-complete after re-watch").await,
        1
    );
    assert_eq!(
        wait_ice_complete(&room.watcher, 1, "watcher ice-complete after re-watch").await,
        1
    );

    // Teardown: stop clears the share, leave clears every link.
    room.sharer.stop_share().await.expect("stop_share");
    room.watcher.leave().await.expect("watcher leave");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
    for (state, what) in [
        (&room.sharer, "sharer"),
        (&room.watcher, "watcher"),
        (&room.creator, "creator"),
    ] {
        let snap = state.get_snapshot().expect("snapshot");
        assert!(snap.share.id.is_none(), "{what}: share cleared");
        assert!(snap.links.is_empty(), "{what}: no media links left");
        assert_eq!(
            state.get_media_counters().expect("counters").guarded,
            0,
            "{what}: no guarded links left"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pyrowave_fixed_share_streams_guarded_loopback() {
    let room = setup_room().await;
    // Fixed synthetic mode only: non-synthetic sources and central rooms
    // are refused typed at the gesture, with no socket opened. The display
    // probe uses an id no OS can list (enumerate-only, never a capture).
    let lonely = Arc::new(AppState::new());
    assert!(lonely.start_pyrowave_share("synthetic").await.is_err());
    assert!(room
        .sharer
        .start_pyrowave_share("display:999999")
        .await
        .is_err());
    room.sharer
        .start_pyrowave_share("synthetic")
        .await
        .expect("pyrowave share start");
    wait_share_live(&room.sharer).await;

    // Watch: guarded offer/answer + trickle through WSS, decode through the
    // existing viewer pipeline on the fixed 640x360 synthetic stream.
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("watch sharer");
    let decoded = wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    assert!(decoded >= FRAME_GOAL, "watcher must decode pyro frames");
    // Bilateral trickle closure: each side received exactly one
    // ice-complete for this link (core emits once per endpoint).
    assert_eq!(
        wait_ice_complete(&room.sharer, 1, "sharer ice-complete").await,
        1,
        "sharer must see the watcher's gathering-complete"
    );
    assert_eq!(
        wait_ice_complete(&room.watcher, 1, "watcher ice-complete").await,
        1,
        "watcher must see the host's gathering-complete"
    );
    assert_eq!(
        room.sharer.get_media_counters().expect("counters").guarded,
        1,
        "sharer holds one guarded pyro link"
    );
    assert_eq!(
        room.watcher.get_media_counters().expect("counters").guarded,
        1,
        "watcher holds one guarded pyro link"
    );
    assert_eq!(
        room.creator.get_media_counters().expect("counters").guarded,
        0,
        "creator stays guard-free"
    );

    // Unwatch drops the guard (count falls); re-watch builds a fresh one.
    room.watcher
        .unwatch(&room.sharer_id_on_watcher)
        .await
        .expect("unwatch");
    assert_eq!(
        room.watcher.get_media_counters().expect("counters").frames,
        0,
        "unwatch resets watcher counters"
    );
    wait_guarded(&room.sharer, 0, "unwatch must close the pyro guard").await;
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("re-watch sharer");
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    wait_guarded(&room.sharer, 1, "re-watch mints a fresh guard").await;
    // Fresh link, fresh gathering: exactly one ice-complete per side again.
    assert_eq!(
        wait_ice_complete(&room.sharer, 1, "sharer ice-complete after re-watch").await,
        1
    );
    assert_eq!(
        wait_ice_complete(&room.watcher, 1, "watcher ice-complete after re-watch").await,
        1
    );

    // Teardown: stop clears the share, leave clears every link.
    room.sharer.stop_share().await.expect("stop_share");
    room.watcher.leave().await.expect("watcher leave");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
    for (state, what) in [
        (&room.sharer, "sharer"),
        (&room.watcher, "watcher"),
        (&room.creator, "creator"),
    ] {
        let snap = state.get_snapshot().expect("snapshot");
        assert!(snap.share.id.is_none(), "{what}: share cleared");
        assert!(snap.links.is_empty(), "{what}: no media links left");
        assert_eq!(
            state.get_media_counters().expect("counters").guarded,
            0,
            "{what}: no guarded links left"
        );
    }
    let _ = room.creator;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pyrowave_v2_960x540_15_streams_guarded_loopback() {
    let room = setup_room().await;
    let profile = golive_core::pyrowave_profile::PyrowaveProfile::new(960, 540, 15)
        .expect("allowlisted v2 profile");
    room.sharer
        .start_pyrowave_share_profile("capture-test:640x360", profile)
        .await
        .expect("profiled captured-fixture share start");
    wait_share_live(&room.sharer).await;
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("watch profiled sharer");
    let (w, h) = wait_pyro_frame_shape(
        &room.watcher,
        &room.sharer_id_on_watcher,
        "profiled watcher",
    )
    .await;
    assert_eq!((w, h), (960, 540), "v2 shape must reach decoded counters");
    assert_eq!(
        wait_ice_complete(&room.sharer, 1, "v2 host ice-complete").await,
        1
    );
    assert_eq!(
        wait_ice_complete(&room.watcher, 1, "v2 viewer ice-complete").await,
        1
    );
    assert_eq!(room.sharer.get_media_counters().unwrap().guarded, 1);
    assert_eq!(room.watcher.get_media_counters().unwrap().guarded, 1);
    assert!(
        room.sharer.get_media_counters().unwrap().backend.is_none(),
        "PyroWave must not start H264"
    );
    room.sharer.stop_share().await.expect("stop profiled share");
    room.watcher.leave().await.expect("watcher leave");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pyrowave_second_watcher_is_refused_typed() {
    let room = setup_room().await;
    room.sharer
        .start_pyrowave_share("synthetic")
        .await
        .expect("pyrowave share start");
    wait_share_live(&room.sharer).await;
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("first watch");
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;

    // Second concurrent watcher: refused at the host (one-watcher v1) —
    // no offer, no second guard, first link untouched and still flowing.
    let watcher_d = Arc::new(AppState::new());
    watcher_d
        .p2p_join_guest(&room._invite, "watcherD", PASSWORD)
        .await
        .expect("watcherD join");
    wait_roster_n(&watcher_d, 4, "watcherD").await;
    let sharer_id_on_d = wait_member_id(&watcher_d, "sharerP").await;
    watcher_d
        .watch(&sharer_id_on_d)
        .await
        .expect("second watch intent accepted locally");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        watcher_d.get_media_counters().expect("counters").frames,
        0,
        "refused watcher must decode nothing"
    );
    assert_eq!(
        watcher_d
            .get_media_counters()
            .expect("counters")
            .ice_complete,
        0,
        "refused watcher exchanges no trickle at all"
    );
    assert_eq!(
        room.sharer.get_media_counters().expect("counters").guarded,
        1,
        "host keeps exactly its first guarded link"
    );
    // First link still flows after the refusal.
    wait_decoded_frames(&room.watcher, FRAME_GOAL + 2).await;

    watcher_d.unwatch(&sharer_id_on_d).await.ok();
    watcher_d.leave().await.expect("watcherD leave");
    room.watcher.leave().await.expect("watcher leave");
    room.sharer.stop_share().await.expect("stop_share");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pyrowave_ending_source_stops_share_through_real_loopback() {
    let room = setup_room().await;
    // Finite fixture: a bounded frame budget, then the source ends exactly
    // like a dead OS device — no permission, no socket at the gesture.
    room.sharer
        .start_pyrowave_share("capture-end:320x180")
        .await
        .expect("pyrowave capture share start");
    wait_share_live(&room.sharer).await;

    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("watch sharer");
    // Real frames flow first (proves the feed was live, not stillborn).
    let (w, h) = wait_pyro_frame_shape(&room.watcher, &room.sharer_id_on_watcher, "watcher").await;
    assert_eq!(
        (w, h),
        (640, 360),
        "captured input letterboxes to the exact fixed shape"
    );
    // The terminal capture exit ends and announces the share (no stranded
    // ICE-connected link with no frames), so the local user can restart.
    wait_share_cleared(&room.sharer, "capture end must stop the share").await;
    wait_guarded(&room.sharer, 0, "terminal capture drops the pyro guard").await;

    // Restart is explicit and clean: a fresh synthetic share flows again.
    room.watcher
        .unwatch(&room.sharer_id_on_watcher)
        .await
        .expect("unwatch after terminal stop");
    room.sharer
        .start_pyrowave_share("synthetic")
        .await
        .expect("re-share after terminal stop");
    wait_share_live(&room.sharer).await;
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("watch re-shared");
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;

    room.watcher
        .unwatch(&room.sharer_id_on_watcher)
        .await
        .expect("final unwatch");
    room.sharer.stop_share().await.expect("stop_share");
    room.watcher.leave().await.expect("watcher leave");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
    for (state, what) in [
        (&room.sharer, "sharer"),
        (&room.watcher, "watcher"),
        (&room.creator, "creator"),
    ] {
        let snap = state.get_snapshot().expect("snapshot");
        assert!(snap.share.id.is_none(), "{what}: share cleared");
        assert!(snap.links.is_empty(), "{what}: no media links left");
        assert_eq!(
            state.get_media_counters().expect("counters").guarded,
            0,
            "{what}: no guarded links left"
        );
    }
}
