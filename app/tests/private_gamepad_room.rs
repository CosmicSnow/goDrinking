//! Headless diagnostic gamepad loopback over real WSS signaling (direct
//! rooms only, loopback). Uses a recording sink except for the explicitly
//! ignored macOS hardware check, which submits only neutral reports.
//!
//! ```sh
//! CMAKE_POLICY_VERSION_MINIMUM=3.5 \
//!   cargo test --locked --test private_gamepad_room --features gamepad-diagnostics
//! ```
//!
//! Flow under test (all H.264 guarded, all explicit): sharer starts a
//! synthetic share, opts the broadcaster in, watcher opts the viewer in and
//! watches video; with no grant the viewer snapshots are refused and the
//! host records nothing; an explicit grant lets snapshots through as
//! `Apply` actions in the recording sink; revoke stops them; re-watch
//! retires the old fence (stale input stays dead) and a fresh grant
//! resumes; teardown leaves nothing behind.
#![cfg(feature = "gamepad-diagnostics")]

use golive_app::AppState;
use golive_core::gamepad::{Action, ControllerState};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PASSWORD: &str = "gamepad-room-test-1";
const BIND_IP: &str = "127.0.0.1";
const FRAME_GOAL: u64 = 3;

#[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires OpenJoystickDriver 0.8 running and macOS permissions"]
async fn macos_remote_neutral_pad_appears_and_disappears() {
    verify_neutral_pad(false).await;
    #[cfg(feature = "pyrowave-experimental")]
    verify_neutral_pad(true).await;
}

#[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
async fn verify_neutral_pad(pyro: bool) {
    fn count() -> usize {
        let output = std::process::Command::new("/usr/bin/hidutil")
            .args([
                "list",
                "--ndjson",
                "--matching",
                r#"{"VendorID":0x045e,"ProductID":0x0b13}"#,
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        output
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .count()
    }
    let room = setup_room().await;
    let host = &room.sharer_id_on_watcher;
    let member = &room.watcher_id_on_sharer;
    if pyro {
        #[cfg(feature = "pyrowave-experimental")]
        room.sharer
            .start_pyrowave_share_profile(
                "synthetic",
                golive_core::pyrowave_profile::PyrowaveProfile::new(960, 540, 30).unwrap(),
            )
            .await
            .unwrap();
    } else {
        room.sharer
            .start_share(None, "synthetic", None)
            .await
            .unwrap();
    }
    wait_share_live(&room.sharer).await;
    let initial = count();
    let initial_status = room.sharer.gamepad_status().await;
    assert!(initial_status.supported);
    assert!(initial_status.ojd_running.is_some());
    room.sharer
        .gamepad_provision()
        .await
        .expect("OJD must be installed");
    room.watcher.gamepad_viewer_arm().await.unwrap();
    room.watcher.watch(host).await.unwrap();
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    assert_eq!(count(), initial, "no device before consent");
    assert_eq!(
        room.sharer.gamepad_status().await.ojd_running,
        initial_status.ojd_running,
        "opening Play Together must not launch the driver"
    );
    let rows = room.sharer.gamepad_snapshot().await.unwrap();
    assert_eq!(rows[0].member, *member);
    let result = room
        .sharer
        .gamepad_grant_all(vec![rows[0].snapshot_id.clone()])
        .await
        .unwrap();
    assert_eq!(result[0].error, None);
    assert_eq!(room.sharer.gamepad_status().await.ojd_running, Some(true));
    let key = room.watcher.gamepad_wait_grant(host).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        room.watcher
            .gamepad_input_bound(host, ControllerState::neutral(), Some(&key))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        if count() > initial {
            break;
        }
        assert!(Instant::now() < deadline, "no new HID gamepad detected");
    }
    room.sharer
        .gamepad_revoke_bound(&rows[0].snapshot_id)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while count() != initial {
        assert!(
            Instant::now() < deadline,
            "HID device remained after revoke"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    room.watcher.leave().await.unwrap();
    room.sharer.leave().await.unwrap();
    room.creator.leave().await.unwrap();
}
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
            "roster never showed {nickname:?}"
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
            "no decoded video: frames={} < {minimum}",
            counters.frames,
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn applied_buttons(log: &[Action], buttons: u32) -> usize {
    log.iter()
        .filter(|action| matches!(action, Action::Apply { state, .. } if state.buttons == buttons))
        .count()
}

async fn wait_applies(sharer: &Arc<AppState>, buttons: u32, minimum: usize, what: &str) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let log = sharer.gamepad_recorded_actions().await;
        if applied_buttons(&log, buttons) >= minimum {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: no Apply({buttons}) yet (log={log:?})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_log_len(sharer: &Arc<AppState>, expect: usize, what: &str) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let len = sharer.gamepad_recorded_actions().await.len();
        if len >= expect {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: log stuck at len={len} < {expect}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_ice_connected_watcher(viewer: &Arc<AppState>) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let connected = viewer.get_media_counters().expect("counters").connected;
        if connected {
            return;
        }
        assert!(Instant::now() < deadline, "watcher never ICE-connected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Bounded send-accepted wait for one synthetic snapshot: the Grant frame
/// travels the async control channel (same reason the core loopback test
/// waits for `active_lease`), so the first post-grant sends may still be
/// refused locally with `NoGrant`. Retries consume no wire sequence (a
/// refused send never transmits). Pre-grant refusal sites keep their
/// strict single-attempt assertions.
async fn wait_snapshot_accepted(viewer: &Arc<AppState>, host: &str, buttons: u32, what: &str) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        if viewer.gamepad_viewer_snapshot(host, buttons).await.is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: snapshot never accepted");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct Room {
    creator: Arc<AppState>,
    sharer: Arc<AppState>,
    watcher: Arc<AppState>,
    sharer_id_on_watcher: String,
    watcher_id_on_sharer: String,
}

struct RoomPair {
    creator: Arc<AppState>,
    sharer: Arc<AppState>,
    watcher_a: Arc<AppState>,
    watcher_b: Arc<AppState>,
    sharer_id_on_a: String,
    sharer_id_on_b: String,
    member_a_on_sharer: String,
    member_b_on_sharer: String,
}

async fn setup_room_pair() -> RoomPair {
    let creator = Arc::new(AppState::new());
    let info = creator
        .p2p_start_host(BIND_IP, "creator", None, PASSWORD)
        .await
        .expect("p2p_start_host");
    assert!(info.invite.starts_with("gdvpn1."));

    let sharer = Arc::new(AppState::new());
    sharer
        .p2p_join_guest(&info.invite, "sharerG", PASSWORD)
        .await
        .expect("sharer join");
    let watcher_a = Arc::new(AppState::new());
    watcher_a
        .p2p_join_guest(&info.invite, "watcherG", PASSWORD)
        .await
        .expect("watcher A join");
    let watcher_b = Arc::new(AppState::new());
    watcher_b
        .p2p_join_guest(&info.invite, "watcherH", PASSWORD)
        .await
        .expect("watcher B join");
    for (state, what) in [
        (&creator, "creator"),
        (&sharer, "sharer"),
        (&watcher_a, "watcher A"),
        (&watcher_b, "watcher B"),
    ] {
        wait_roster_n(state, 4, what).await;
    }
    RoomPair {
        sharer_id_on_a: wait_member_id(&watcher_a, "sharerG").await,
        sharer_id_on_b: wait_member_id(&watcher_b, "sharerG").await,
        member_a_on_sharer: wait_member_id(&sharer, "watcherG").await,
        member_b_on_sharer: wait_member_id(&sharer, "watcherH").await,
        creator,
        sharer,
        watcher_a,
        watcher_b,
    }
}

async fn setup_room() -> Room {
    let creator = Arc::new(AppState::new());
    let info = creator
        .p2p_start_host(BIND_IP, "creator", None, PASSWORD)
        .await
        .expect("p2p_start_host");
    assert!(info.invite.starts_with("gdvpn1."));

    let sharer = Arc::new(AppState::new());
    sharer
        .p2p_join_guest(&info.invite, "sharerG", PASSWORD)
        .await
        .expect("sharer join");
    let watcher = Arc::new(AppState::new());
    watcher
        .p2p_join_guest(&info.invite, "watcherG", PASSWORD)
        .await
        .expect("watcher join");
    for (state, what) in [
        (&creator, "creator"),
        (&sharer, "sharer"),
        (&watcher, "watcher"),
    ] {
        wait_roster_n(state, 3, what).await;
    }
    let sharer_id_on_watcher = wait_member_id(&watcher, "sharerG").await;
    let watcher_id_on_sharer = wait_member_id(&sharer, "watcherG").await;
    Room {
        creator,
        sharer,
        watcher,
        sharer_id_on_watcher,
        watcher_id_on_sharer,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_gamepad_grant_revoke_rewatch_teardown() {
    let room = setup_room().await;

    // No grant before opt-in, no input before grant, nothing recorded.
    assert!(room
        .sharer
        .gamepad_grant(&room.watcher_id_on_sharer)
        .await
        .is_err());
    assert!(room
        .watcher
        .gamepad_viewer_snapshot(&room.sharer_id_on_watcher, 1)
        .await
        .is_err());
    assert!(room.sharer.gamepad_recorded_actions().await.is_empty());

    // Broadcaster starts a synthetic H.264 share, then opts in; the
    // diagnostic path refuses non-host use ordering explicitly.
    room.sharer
        .start_share(None, "synthetic", None)
        .await
        .expect("synthetic share");
    wait_share_live(&room.sharer).await;
    room.sharer
        .gamepad_diag_arm()
        .await
        .expect("broadcaster opts in");
    assert!(room.sharer.gamepad_diag_arm().await.is_err());
    room.watcher
        .gamepad_diag_arm()
        .await
        .expect("viewer opts in");

    // Watch: H.264 video still flows on the same guarded PC.
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("watch sharer");
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    wait_ice_connected_watcher(&room.watcher).await;

    // Still no grant: snapshots are refused and nothing is recorded.
    assert!(room
        .watcher
        .gamepad_viewer_snapshot(&room.sharer_id_on_watcher, 1)
        .await
        .is_err());
    assert!(room.sharer.gamepad_recorded_actions().await.is_empty());

    // Explicit grant: snapshots flow as Apply actions in the sink.
    room.sharer
        .gamepad_grant(&room.watcher_id_on_sharer)
        .await
        .expect("grant watcher");
    wait_snapshot_accepted(
        &room.watcher,
        &room.sharer_id_on_watcher,
        1,
        "grant lets input through",
    )
    .await;
    wait_applies(&room.sharer, 1, 1, "grant lets input through").await;
    room.watcher
        .gamepad_viewer_snapshot(&room.sharer_id_on_watcher, 2)
        .await
        .expect("second snapshot");
    wait_applies(&room.sharer, 2, 1, "second snapshot applies").await;

    // Revoke: further snapshots are refused and nothing new is recorded.
    room.sharer
        .gamepad_revoke(&room.watcher_id_on_sharer)
        .await
        .expect("revoke watcher");
    let frozen = room.sharer.gamepad_recorded_actions().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(room
        .watcher
        .gamepad_viewer_snapshot(&room.sharer_id_on_watcher, 1)
        .await
        .is_err());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        room.sharer.gamepad_recorded_actions().await,
        frozen,
        "no input applies after revoke"
    );

    // Rewatch retires the old fence: pre-grant input stays dead, a fresh
    // grant resumes on the new generation.
    room.watcher
        .unwatch(&room.sharer_id_on_watcher)
        .await
        .expect("unwatch");
    room.watcher
        .watch(&room.sharer_id_on_watcher)
        .await
        .expect("re-watch sharer");
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    assert!(room
        .watcher
        .gamepad_viewer_snapshot(&room.sharer_id_on_watcher, 4)
        .await
        .is_err());
    room.sharer
        .gamepad_grant(&room.watcher_id_on_sharer)
        .await
        .expect("grant after re-watch");
    wait_snapshot_accepted(
        &room.watcher,
        &room.sharer_id_on_watcher,
        4,
        "re-grant resumes input",
    )
    .await;
    wait_applies(&room.sharer, 4, 1, "re-grant resumes input").await;

    // Teardown: unwatch, stop, leave. Recorded history is immutable;
    // nothing new can apply afterwards. The link teardown itself revokes
    // the live lease (exactly one Neutralize+Release pair, by whichever of
    // the signal path or the silence watchdog wins it): settle that pair
    // first, then the log must freeze.
    let live = room.sharer.gamepad_recorded_actions().await.len();
    room.watcher
        .unwatch(&room.sharer_id_on_watcher)
        .await
        .expect("final unwatch");
    wait_log_len(&room.sharer, live + 2, "teardown revokes the live lease").await;
    let before = room.sharer.gamepad_recorded_actions().await;
    assert!(!before.is_empty());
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
    assert_eq!(
        room.sharer.gamepad_recorded_actions().await,
        before,
        "no input applies after teardown"
    );
    // Granting with no live watcher fails closed.
    assert!(room
        .sharer
        .gamepad_grant(&room.watcher_id_on_sharer)
        .await
        .is_err());
}

/// Command-level gate: the same `require_gamepad_supported` every Tauri
/// host path calls first. No product path is validated (Oracle: mock only),
/// so it rejects even on a fresh state — the Tauri wrappers cannot be used
/// to reach the mock entry, which stays Rust-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gamepad_command_gate_reports_unsupported() {
    let state = Arc::new(AppState::new());
    let dto = state.gamepad_capability_dto();
    assert!(!dto.supported, "no validated product path");
    assert_eq!(dto.reason.as_deref(), Some("gamepad unavailable"));
    assert_eq!(
        state.require_gamepad_supported().unwrap_err(),
        "gamepad unavailable",
        "Tauri mutations stay dormant"
    );
}

/// Capability probe on a host with no provisioned native backend
/// (diagnostics-only CI/macOS): controls must never show, provisioning
/// refuses with the probe's static reason, and every seam fails closed
/// with typed errors and no side effects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gamepad_capability_refuses_without_native_backend() {
    let state = Arc::new(AppState::new());
    let cap = state.gamepad_capability();
    if cap.available {
        assert!(!state.gamepad_capability_dto().supported);
        assert!(
            state.gamepad_provision().await.is_err(),
            "still requires a live share"
        );
        return;
    }
    assert!(!cap.reason.is_empty(), "reason is user-safe and static");
    let err = state
        .gamepad_provision()
        .await
        .expect_err("provision must refuse without a backend");
    assert_eq!(
        err, cap.reason,
        "provision refusal carries the probe reason"
    );
    assert!(state.gamepad_grant_player("nobody").await.is_err());
    assert!(state.gamepad_revoke_player("nobody").await.is_err());
    let invalid = ControllerState {
        buttons: u32::MAX,
        ..ControllerState::neutral()
    };
    assert_eq!(
        state
            .gamepad_player_input("nobody", invalid)
            .await
            .unwrap_err(),
        "invalid controller state",
        "state validation runs before any session lookup"
    );
}

fn mock_applied(log: &[Action], buttons: u32) -> usize {
    applied_buttons(log, buttons)
}

#[cfg(feature = "pyrowave-experimental")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pyrowave_gamepad_requires_grant_and_rejects_revoked_input() {
    let room = setup_room().await;
    let host = &room.sharer_id_on_watcher;
    room.sharer.start_pyrowave_share("synthetic").await.unwrap();
    let log = room.sharer.gamepad_provision_mock_sink().await.unwrap();
    room.watcher.gamepad_viewer_arm().await.unwrap();
    room.watcher.watch(host).await.unwrap();
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    let input = ControllerState {
        buttons: 1,
        ..ControllerState::neutral()
    };
    assert!(room
        .watcher
        .gamepad_player_input(host, input)
        .await
        .is_err());
    let row = room.sharer.gamepad_snapshot().await.unwrap().remove(0);
    room.sharer.gamepad_grant_player(&row.member).await.unwrap();
    let key = room.watcher.gamepad_wait_grant(host).await.unwrap();
    room.watcher
        .gamepad_input_bound(host, input, Some(&key))
        .await
        .unwrap();
    wait_mock_applies(&log, 1, 1, "PyroWave gamepad").await;
    room.sharer
        .gamepad_revoke_bound(&row.snapshot_id)
        .await
        .unwrap();
    wait_player_input_refused(&room.watcher, host, input, "PyroWave revoke").await;
    assert!(room
        .watcher
        .gamepad_input_bound(host, input, Some(&key))
        .await
        .is_err());
    room.watcher.leave().await.unwrap();
    room.sharer.leave().await.unwrap();
    room.creator.leave().await.unwrap();
}

async fn wait_mock_applies(
    log: &Arc<Mutex<Vec<Action>>>,
    buttons: u32,
    minimum: usize,
    what: &str,
) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let count = log
            .lock()
            .map(|log| mock_applied(&log, buttons))
            .unwrap_or(0);
        if count >= minimum {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: no Apply({buttons}) in the provisioned sink yet"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_mock_len(log: &Arc<Mutex<Vec<Action>>>, expect: usize, what: &str) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let len = log.lock().map(|log| log.len()).unwrap_or(0);
        if len >= expect {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: provisioned log stuck at len={len} < {expect}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn mock_snapshot(log: &Arc<Mutex<Vec<Action>>>) -> Vec<Action> {
    log.lock().map(|log| log.clone()).unwrap_or_default()
}

/// Bounded send-accepted wait for one production-seam snapshot: same Grant
/// propagation race as the diagnostic path (first post-grant sends may be
/// refused locally with `NoGrant`), so retry until the channel accepts.
async fn wait_player_input_accepted(
    viewer: &Arc<AppState>,
    host: &str,
    state: ControllerState,
    what: &str,
) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        if viewer.gamepad_player_input(host, state).await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: production input never accepted"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Bounded refusal wait mirroring the async control-channel race above in
/// reverse: the first post-revoke sends may still be accepted locally (the
/// host drops them — nothing applies), so poll until the revoke frame lands
/// and sends fail.
async fn wait_player_input_refused(
    viewer: &Arc<AppState>,
    host: &str,
    state: ControllerState,
    what: &str,
) {
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        if viewer.gamepad_player_input(host, state).await.is_err() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: revoked input never refused"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Production seam over the provisioned slot with a mock sink standing in
/// for hardware: explicit provision, exact-fence grant/revoke, typed input,
/// stale-fence retirement on re-watch, and full teardown. Mirrors the
/// diagnostic flow's typed full-state assertions; the diagnostic slot is
/// never armed on either side here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_gamepad_provisioned_grant_revoke_rewatch_teardown() {
    let room = setup_room().await;
    let host = room.sharer_id_on_watcher.clone();
    let member = room.watcher_id_on_sharer.clone();

    // Unprovisioned seams fail closed before any share exists.
    assert!(room.sharer.gamepad_grant_player(&member).await.is_err());
    assert!(room
        .watcher
        .gamepad_player_input(&host, ControllerState::neutral())
        .await
        .is_err());

    // Broadcaster starts a synthetic H.264 share, then provisions the
    // production slot with a mock sink. Double provision refuses, and the
    // diagnostic arm is mutually exclusive with a provisioned owner.
    room.sharer
        .start_share(None, "synthetic", None)
        .await
        .expect("synthetic share");
    wait_share_live(&room.sharer).await;
    let log = room
        .sharer
        .gamepad_provision_mock_sink()
        .await
        .expect("mock provision");
    assert!(room.sharer.gamepad_provision_mock_sink().await.is_err());
    assert!(room.sharer.gamepad_diag_arm().await.is_err());
    room.watcher
        .gamepad_viewer_arm()
        .await
        .expect("viewer production opt-in");

    // Watch: H.264 video still flows on the same guarded PC.
    room.watcher.watch(&host).await.expect("watch sharer");
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    wait_ice_connected_watcher(&room.watcher).await;

    // Still no grant: snapshots are refused and the sink records nothing.
    let one = ControllerState {
        buttons: 1,
        ..ControllerState::neutral()
    };
    assert!(room.watcher.gamepad_player_input(&host, one).await.is_err());
    assert!(mock_snapshot(&log).is_empty());

    // Explicit grant: snapshots flow as Apply actions into the mock sink.
    let slot = room
        .sharer
        .gamepad_grant_player(&member)
        .await
        .expect("grant watcher");
    assert!(
        slot < golive_core::gamepad::MAX_CONTROLLERS as u8,
        "grant carries a bounded slot"
    );
    wait_player_input_accepted(&room.watcher, &host, one, "grant lets input through").await;
    let binding = room
        .watcher
        .gamepad_wait_grant(&host)
        .await
        .expect("viewer grant");
    wait_mock_applies(&log, 1, 1, "grant lets input through").await;
    let two = ControllerState {
        buttons: 2,
        ..ControllerState::neutral()
    };
    room.watcher
        .gamepad_input_bound(&host, two, Some(&binding))
        .await
        .expect("second snapshot");
    wait_mock_applies(&log, 2, 1, "second snapshot applies").await;

    // Invalid states never reach the wire, even with an active grant;
    // unknown members and hosts fail closed with no packets.
    let invalid = ControllerState {
        buttons: u32::MAX,
        ..ControllerState::neutral()
    };
    assert_eq!(
        room.watcher
            .gamepad_player_input(&host, invalid)
            .await
            .unwrap_err(),
        "invalid controller state"
    );
    assert!(room
        .sharer
        .gamepad_grant_player("unknown-member")
        .await
        .is_err());
    assert!(room
        .watcher
        .gamepad_player_input("unknown-host", one)
        .await
        .is_err());

    // Revoke: further snapshots are refused and the log freezes.
    room.sharer
        .gamepad_revoke_player(&member)
        .await
        .expect("revoke watcher");
    let frozen = mock_snapshot(&log);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(room.watcher.gamepad_player_input(&host, one).await.is_err());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(mock_snapshot(&log), frozen, "no input applies after revoke");

    // Rewatch retires the old fence: pre-grant input stays dead, a fresh
    // grant resumes on the new generation.
    room.watcher.unwatch(&host).await.expect("unwatch");
    room.watcher.watch(&host).await.expect("re-watch sharer");
    wait_decoded_frames(&room.watcher, FRAME_GOAL).await;
    let four = ControllerState {
        buttons: 4,
        ..ControllerState::neutral()
    };
    assert!(room
        .watcher
        .gamepad_player_input(&host, four)
        .await
        .is_err());
    room.sharer
        .gamepad_grant_player(&member)
        .await
        .expect("grant after re-watch");
    wait_player_input_accepted(&room.watcher, &host, four, "re-grant resumes input").await;
    assert!(room
        .watcher
        .gamepad_input_bound(&host, two, Some(&binding))
        .await
        .is_err());
    assert_ne!(
        binding,
        room.watcher.gamepad_wait_grant(&host).await.unwrap()
    );
    wait_mock_applies(&log, 4, 1, "re-grant resumes input").await;

    // Teardown: unwatch, stop, leave. The link teardown revokes the live
    // lease (exactly one Neutralize+Release pair); settle that pair first,
    // then the log must freeze and the share state must clear.
    let live = mock_snapshot(&log).len();
    room.watcher.unwatch(&host).await.expect("final unwatch");
    wait_mock_len(&log, live + 2, "teardown revokes the live lease").await;
    let before = mock_snapshot(&log);
    assert!(!before.is_empty());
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
    assert_eq!(
        mock_snapshot(&log),
        before,
        "no input applies after teardown"
    );
    // Granting with no live watcher fails closed.
    assert!(room.sharer.gamepad_grant_player(&member).await.is_err());
}

/// `grant_all` over the provisioned slot: snapshot shape, two simultaneous
/// grants, per-target partial failures, request-size bounds, stale snapshot
/// retirement on re-watch, and revoke cleanup. Later tests never auto-add.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_gamepad_grant_all_two_players_partial_stale_cleanup() {
    let room = setup_room_pair().await;
    let host_a = room.sharer_id_on_a.clone();
    let host_b = room.sharer_id_on_b.clone();
    let member_a = room.member_a_on_sharer.clone();
    let member_b = room.member_b_on_sharer.clone();

    // No control for a host that merely hosts: the creator never provisions,
    // so its snapshot and batch grant both fail closed.
    assert!(room.creator.gamepad_snapshot().await.is_err());
    assert!(room
        .creator
        .gamepad_grant_all(vec!["gp1.bogus".to_string()])
        .await
        .is_err());
    assert!(room.sharer.gamepad_snapshot().await.is_err());
    assert!(room
        .sharer
        .gamepad_grant_all(vec!["gp1.bogus".to_string()])
        .await
        .is_err());

    room.sharer
        .start_share(None, "synthetic", None)
        .await
        .expect("synthetic share");
    wait_share_live(&room.sharer).await;
    let log = room
        .sharer
        .gamepad_provision_mock_sink()
        .await
        .expect("mock provision");
    assert!(room.sharer.gamepad_grant_all(Vec::new()).await.unwrap_err() == "no targets");
    assert!(
        room.sharer
            .gamepad_grant_all(vec!["gp1.x".to_string(); 9])
            .await
            .unwrap_err()
            == "too many targets"
    );
    room.watcher_a
        .gamepad_viewer_arm()
        .await
        .expect("viewer A opt-in");
    room.watcher_b
        .gamepad_viewer_arm()
        .await
        .expect("viewer B opt-in");

    room.watcher_a.watch(&host_a).await.expect("A watches");
    room.watcher_b.watch(&host_b).await.expect("B watches");
    wait_decoded_frames(&room.watcher_a, FRAME_GOAL).await;
    wait_decoded_frames(&room.watcher_b, FRAME_GOAL).await;
    wait_ice_connected_watcher(&room.watcher_a).await;
    wait_ice_connected_watcher(&room.watcher_b).await;

    // Snapshot: one row per live watcher, deterministic member order,
    // opaque ids. (Member ids are random hex: never assume A sorts first.)
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    assert_eq!(rows.len(), 2, "one row per live watcher");
    let row_a = rows
        .iter()
        .find(|row| row.member == member_a)
        .expect("A row");
    let row_b = rows
        .iter()
        .find(|row| row.member == member_b)
        .expect("B row");
    assert_eq!(row_a.nickname, "watcherG");
    assert_eq!(row_b.nickname, "watcherH");
    assert!(rows.iter().all(|row| !row.granted));
    assert!(rows.iter().all(|row| row.live));
    assert!(row_a.snapshot_id.starts_with("gp1."));
    assert_ne!(row_a.snapshot_id, row_b.snapshot_id);
    let id_a = row_a.snapshot_id.clone();
    let id_b = row_b.snapshot_id.clone();

    // Batch grant: both succeed with distinct bounded slots, both flow.
    let outcomes = room
        .sharer
        .gamepad_grant_all(vec![id_a.clone(), id_b.clone()])
        .await
        .expect("grant_all both");
    assert_eq!(outcomes.len(), 2);
    for outcome in &outcomes {
        assert!(outcome.error.is_none(), "grant failed: {outcome:?}");
    }
    let slots: Vec<u8> = outcomes.iter().map(|o| o.slot.unwrap()).collect();
    assert!(slots.iter().all(|s| *s < 4));
    assert_ne!(
        slots[0], slots[1],
        "simultaneous players hold distinct slots"
    );
    assert_eq!(outcomes[0].snapshot_id, id_a);
    assert_eq!(outcomes[0].member, member_a);
    let state_a = ControllerState {
        buttons: 11,
        ..ControllerState::neutral()
    };
    let state_b = ControllerState {
        buttons: 12,
        ..ControllerState::neutral()
    };
    wait_player_input_accepted(&room.watcher_a, &host_a, state_a, "A flows").await;
    wait_player_input_accepted(&room.watcher_b, &host_b, state_b, "B flows").await;
    wait_mock_applies(&log, 11, 1, "A flows").await;
    wait_mock_applies(&log, 12, 1, "B flows").await;
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    assert!(rows.iter().all(|row| row.granted));

    // Partial failures: already-granted, malformed, and already-granted
    // again — per-target errors, request order preserved, no new applies.
    let applies_11 = mock_applied(&mock_snapshot(&log), 11);
    let outcomes = room
        .sharer
        .gamepad_grant_all(vec![id_a.clone(), "bogus!!".to_string(), id_b.clone()])
        .await
        .expect("partial grant_all");
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].error.as_deref(), Some("gamepad grant refused"));
    assert_eq!(outcomes[0].slot, None);
    assert_eq!(outcomes[1].member, "");
    assert_eq!(outcomes[1].error.as_deref(), Some("unknown player target"));
    assert_eq!(outcomes[2].error.as_deref(), Some("gamepad grant refused"));
    assert_eq!(mock_applied(&mock_snapshot(&log), 11), applies_11);

    // Revoke cleanup while both leases are still fresh (the silence
    // watchdog retires quiet leases, so revokes stay adjacent to inputs).
    room.sharer
        .gamepad_revoke_player(&member_a)
        .await
        .expect("revoke A");
    room.sharer
        .gamepad_revoke_player(&member_b)
        .await
        .expect("revoke B");
    let frozen = mock_snapshot(&log);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(room
        .watcher_a
        .gamepad_player_input(&host_a, state_a)
        .await
        .is_err());
    assert!(room
        .watcher_b
        .gamepad_player_input(&host_b, state_b)
        .await
        .is_err());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(mock_snapshot(&log), frozen, "no input applies after revoke");
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    assert!(rows.iter().all(|row| !row.granted));

    // Re-watch retires A's snapshot fence: the old id fails stale and the
    // replacement link is never silently granted.
    room.watcher_a.unwatch(&host_a).await.expect("A unwatch");
    room.watcher_a.watch(&host_a).await.expect("A re-watch");
    wait_decoded_frames(&room.watcher_a, FRAME_GOAL).await;
    let outcomes = room
        .sharer
        .gamepad_grant_all(vec![id_a.clone()])
        .await
        .expect("stale grant_all");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        outcomes[0].error.as_deref(),
        Some("stale fence; re-watch required")
    );
    let state_new = ControllerState {
        buttons: 21,
        ..ControllerState::neutral()
    };
    assert!(
        room.watcher_a
            .gamepad_player_input(&host_a, state_new)
            .await
            .is_err(),
        "replacement link stays ungranted"
    );
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    let fresh_a = rows
        .iter()
        .find(|row| row.member == member_a)
        .expect("fresh A row");
    assert_ne!(fresh_a.snapshot_id, id_a);
    assert!(!fresh_a.granted);
    let outcomes = room
        .sharer
        .gamepad_grant_all(vec![fresh_a.snapshot_id.clone()])
        .await
        .expect("fresh grant_all");
    assert!(outcomes[0].error.is_none());
    wait_player_input_accepted(&room.watcher_a, &host_a, state_new, "A resumes").await;
    wait_mock_applies(&log, 21, 1, "A resumes").await;
    room.sharer
        .gamepad_revoke_player(&member_a)
        .await
        .expect("revoke resumed A");

    // Teardown: everything unwinds, batch grants fail closed afterwards.
    room.watcher_a
        .unwatch(&host_a)
        .await
        .expect("A final unwatch");
    room.watcher_b
        .unwatch(&host_b)
        .await
        .expect("B final unwatch");
    room.sharer.stop_share().await.expect("stop_share");
    room.watcher_a.leave().await.expect("A leave");
    room.watcher_b.leave().await.expect("B leave");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
    assert!(room.sharer.gamepad_snapshot().await.is_err());
    assert!(room
        .sharer
        .gamepad_grant_all(vec![id_b.clone()])
        .await
        .is_err());
}

/// A spectator that starts watching after the batch grant is never added
/// automatically: only the snapshotted fence is granted, and the late
/// watcher stays silent until its own explicit grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_gamepad_grant_all_never_adds_late_watchers() {
    let room = setup_room_pair().await;
    let host_a = room.sharer_id_on_a.clone();
    let host_b = room.sharer_id_on_b.clone();
    let member_a = room.member_a_on_sharer.clone();
    let member_b = room.member_b_on_sharer.clone();

    room.sharer
        .start_share(None, "synthetic", None)
        .await
        .expect("synthetic share");
    wait_share_live(&room.sharer).await;
    let log = room
        .sharer
        .gamepad_provision_mock_sink()
        .await
        .expect("mock provision");
    room.watcher_a
        .gamepad_viewer_arm()
        .await
        .expect("viewer A opt-in");
    room.watcher_b
        .gamepad_viewer_arm()
        .await
        .expect("viewer B opt-in");

    // Only A watches before the snapshot: exactly one row.
    room.watcher_a.watch(&host_a).await.expect("A watches");
    wait_decoded_frames(&room.watcher_a, FRAME_GOAL).await;
    wait_ice_connected_watcher(&room.watcher_a).await;
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].member, member_a);
    let outcomes = room
        .sharer
        .gamepad_grant_all(vec![rows[0].snapshot_id.clone()])
        .await
        .expect("grant A");
    assert!(outcomes[0].error.is_none());
    let state_a = ControllerState {
        buttons: 31,
        ..ControllerState::neutral()
    };
    wait_player_input_accepted(&room.watcher_a, &host_a, state_a, "A flows").await;
    wait_mock_applies(&log, 31, 1, "A flows").await;

    // B starts watching after the grant: attached but never auto-granted.
    // A keeps sending across B's slower handshake so the silence watchdog
    // (which retires quiet leases) cannot fire mid-test.
    room.watcher_b.watch(&host_b).await.expect("B watches late");
    let deadline = Instant::now() + MEDIA_BUDGET;
    loop {
        let _ = room.watcher_a.gamepad_player_input(&host_a, state_a).await;
        let counters = room.watcher_b.get_media_counters().expect("counters");
        if counters.frames >= FRAME_GOAL && counters.connected {
            break;
        }
        assert!(Instant::now() < deadline, "late watcher B never connected");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let state_b = ControllerState {
        buttons: 32,
        ..ControllerState::neutral()
    };
    assert!(
        room.watcher_b
            .gamepad_player_input(&host_b, state_b)
            .await
            .is_err(),
        "late watcher is never auto-granted"
    );
    assert_eq!(mock_applied(&mock_snapshot(&log), 32), 0);
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    assert_eq!(rows.len(), 2);
    let late_b = rows
        .iter()
        .find(|row| row.member == member_b)
        .expect("late B row");
    assert!(!late_b.granted);
    assert!(
        rows.iter()
            .find(|row| row.member == member_a)
            .expect("A row")
            .granted,
        "keep-alive holds A's lease across B's handshake"
    );
    // A keeps flowing while B stays silent.
    let state_a2 = ControllerState {
        buttons: 33,
        ..ControllerState::neutral()
    };
    room.watcher_a
        .gamepad_player_input(&host_a, state_a2)
        .await
        .expect("A still flows");
    wait_mock_applies(&log, 33, 1, "A still flows").await;
    assert_eq!(mock_applied(&mock_snapshot(&log), 32), 0);

    room.watcher_a.unwatch(&host_a).await.expect("A unwatch");
    room.watcher_b.unwatch(&host_b).await.expect("B unwatch");
    room.sharer.stop_share().await.expect("stop_share");
    room.watcher_a.leave().await.expect("A leave");
    room.watcher_b.leave().await.expect("B leave");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
}

/// Snapshot-bound revoke over the provisioned slot: revokes exactly the
/// fenced link, refuses stale/forged ids without touching the replacement,
/// and leaves the Tauri gate dormant throughout (same `require_...` every
/// wrapper calls first).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_gamepad_revoke_bound_exact_stale() {
    let room = setup_room_pair().await;
    let host_a = room.sharer_id_on_a.clone();
    let host_b = room.sharer_id_on_b.clone();
    let member_a = room.member_a_on_sharer.clone();
    let member_b = room.member_b_on_sharer.clone();

    room.sharer
        .start_share(None, "synthetic", None)
        .await
        .expect("synthetic share");
    wait_share_live(&room.sharer).await;
    let log = room
        .sharer
        .gamepad_provision_mock_sink()
        .await
        .expect("mock provision");
    // Dormant Tauri mutations even while provisioned: the gate never flips
    // on mock state.
    assert!(!room.sharer.gamepad_capability_dto().supported);
    assert!(room.sharer.require_gamepad_supported().is_err());
    room.watcher_a
        .gamepad_viewer_arm()
        .await
        .expect("viewer A opt-in");
    room.watcher_b
        .gamepad_viewer_arm()
        .await
        .expect("viewer B opt-in");
    room.watcher_a.watch(&host_a).await.expect("A watches");
    room.watcher_b.watch(&host_b).await.expect("B watches");
    wait_decoded_frames(&room.watcher_a, FRAME_GOAL).await;
    wait_decoded_frames(&room.watcher_b, FRAME_GOAL).await;
    wait_ice_connected_watcher(&room.watcher_a).await;
    wait_ice_connected_watcher(&room.watcher_b).await;

    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    assert_eq!(rows.len(), 2);
    let id_a = rows
        .iter()
        .find(|row| row.member == member_a)
        .expect("A row")
        .snapshot_id
        .clone();
    let id_b = rows
        .iter()
        .find(|row| row.member == member_b)
        .expect("B row")
        .snapshot_id
        .clone();
    for id in [&id_a, &id_b] {
        let outcomes = room
            .sharer
            .gamepad_grant_all(vec![id.clone()])
            .await
            .expect("grant");
        assert!(outcomes[0].error.is_none());
    }
    let state_a = ControllerState {
        buttons: 51,
        ..ControllerState::neutral()
    };
    let state_b = ControllerState {
        buttons: 52,
        ..ControllerState::neutral()
    };
    wait_player_input_accepted(&room.watcher_a, &host_a, state_a, "A flows").await;
    wait_player_input_accepted(&room.watcher_b, &host_b, state_b, "B flows").await;
    wait_mock_applies(&log, 51, 1, "A flows").await;
    wait_mock_applies(&log, 52, 1, "B flows").await;

    // Bound revoke hits exactly A: A refused (once the revoke frame lands;
    // in-flight sends are dropped host-side with nothing applied), B
    // unaffected, snapshot agrees.
    room.sharer
        .gamepad_revoke_bound(&id_a)
        .await
        .expect("revoke A");
    let applies_51 = mock_applied(&mock_snapshot(&log), 51);
    wait_player_input_refused(&room.watcher_a, &host_a, state_a, "A revoked").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        mock_applied(&mock_snapshot(&log), 51),
        applies_51,
        "revoked input never applies"
    );
    room.watcher_b
        .gamepad_player_input(&host_b, state_b)
        .await
        .expect("B still granted");
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    assert!(
        !rows
            .iter()
            .find(|row| row.member == member_a)
            .expect("A row")
            .granted
    );
    assert!(
        rows.iter()
            .find(|row| row.member == member_b)
            .expect("B row")
            .granted
    );

    // Malformed and forged ids fail closed with typed errors.
    assert_eq!(
        room.sharer
            .gamepad_revoke_bound("not-a-snapshot-id!!")
            .await
            .unwrap_err(),
        "unknown player target"
    );
    let forged = format!("{}.ghost", id_a.rsplit_once('.').expect("dotted id").0);
    assert_eq!(
        room.sharer.gamepad_revoke_bound(&forged).await.unwrap_err(),
        "unknown watcher"
    );

    // Re-watch retires A's fence: the old bound id now fails stale, the
    // replacement link is untouched and re-grantable through a fresh id.
    room.watcher_a.unwatch(&host_a).await.expect("A unwatch");
    room.watcher_a.watch(&host_a).await.expect("A re-watch");
    wait_decoded_frames(&room.watcher_a, FRAME_GOAL).await;
    assert_eq!(
        room.sharer.gamepad_revoke_bound(&id_a).await.unwrap_err(),
        "stale fence; re-watch required",
        "stale revoke never touches the replacement"
    );
    let rows = room.sharer.gamepad_snapshot().await.expect("snapshot");
    let fresh_a = rows
        .iter()
        .find(|row| row.member == member_a)
        .expect("fresh A row");
    assert_ne!(fresh_a.snapshot_id, id_a);
    assert!(!fresh_a.granted);
    let outcomes = room
        .sharer
        .gamepad_grant_all(vec![fresh_a.snapshot_id.clone()])
        .await
        .expect("fresh grant");
    assert!(outcomes[0].error.is_none());
    wait_player_input_accepted(&room.watcher_a, &host_a, state_a, "A resumes").await;
    wait_mock_applies(&log, 51, 2, "A resumes after bound revoke cycle");

    room.watcher_a.unwatch(&host_a).await.expect("A unwatch");
    room.watcher_b.unwatch(&host_b).await.expect("B unwatch");
    room.sharer.stop_share().await.expect("stop_share");
    room.watcher_a.leave().await.expect("A leave");
    room.watcher_b.leave().await.expect("B leave");
    room.sharer.leave().await.expect("sharer leave");
    room.creator.leave().await.expect("creator leave");
}
