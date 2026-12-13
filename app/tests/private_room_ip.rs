//! Native IP + short-code admission over the existing route-pinned WSS path.
use golive_app::{p2p_host::parse_ip_endpoint, AppState};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSWORD: &str = "private-ip-test-1";

#[test]
fn endpoint_parser_accepts_only_ipv4_literals_and_valid_ports() {
    assert_eq!(
        parse_ip_endpoint("127.0.0.1").unwrap(),
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, golive_app::p2p_host::DEFAULT_P2P_PORT)
    );
    assert_eq!(
        parse_ip_endpoint("127.0.0.1:42").unwrap(),
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 42)
    );
    for bad in [
        "room.local",
        "127.0.0.1/24",
        "127.0.0.1%en0",
        "[::1]:18790",
        "::1",
        "127.0.0.1:0",
        "127.0.0.1:65536",
        " 127.0.0.1",
        "0.0.0.0",
    ] {
        assert!(parse_ip_endpoint(bad).is_err(), "accepted {bad}");
    }
}

async fn wait_members(state: &AppState, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while state.get_roster().len() < expected {
        assert!(Instant::now() < deadline, "roster did not reach {expected}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_frames(state: &AppState, expected: u64) {
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        let counters = state.get_media_counters().expect("counters");
        if counters.frames >= expected {
            assert!(counters.keyframes_seen && counters.keyframes > 0);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "IP guest decoded no frames: {counters:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ip_short_code_admission_uses_same_wss_password_and_media_path() {
    let host = Arc::new(AppState::new());
    let info = host
        .p2p_start_host("127.0.0.1", "ip-host", None, PASSWORD)
        .await
        .expect("host");
    assert_eq!(info.endpoint, format!("{}:{}", info.bind_ip, info.port));
    assert!(!info.short_code.is_empty());

    let rejected_code = Arc::new(AppState::new());
    assert!(rejected_code
        .p2p_join_guest_ip(&info.endpoint, "bad-code", PASSWORD, "0000-0000-0000")
        .await
        .is_err());
    assert!(rejected_code.get_roster().is_empty());

    let rejected_password = Arc::new(AppState::new());
    assert!(rejected_password
        .p2p_join_guest_ip(
            &info.endpoint,
            "bad-password",
            "wrong-password",
            &info.short_code,
        )
        .await
        .is_err());
    assert!(rejected_password.get_roster().is_empty());
    rejected_code.leave().await.ok();
    rejected_password.leave().await.ok();

    let guest = Arc::new(AppState::new());
    guest
        .p2p_join_guest_ip(&info.endpoint, "ip-guest", PASSWORD, &info.short_code)
        .await
        .expect("short-code guest joins");
    wait_members(&host, 2).await;
    wait_members(&guest, 2).await;

    // Preserve the exact legacy invite admission route alongside IP join.
    let legacy = Arc::new(AppState::new());
    legacy
        .p2p_join_guest(&info.invite, "legacy-guest", PASSWORD)
        .await
        .expect("legacy invite guest joins");
    wait_members(&host, 3).await;
    wait_members(&legacy, 3).await;

    // Exercise the established guarded WebRTC path with the IP-admitted peer.
    host.start_share(None, "synthetic", None)
        .await
        .expect("start synthetic share");
    let peer = guest
        .get_roster()
        .into_iter()
        .find(|member| member.nickname == "ip-host")
        .expect("host in guest roster")
        .id;
    guest.watch(&peer).await.expect("watch host");
    wait_frames(&guest, 1).await;
    assert_eq!(guest.get_media_counters().unwrap().guarded, 1);

    host.p2p_stop_host().await.expect("stop host");
    guest.leave().await.ok();
    legacy.leave().await.ok();
    host.leave().await.ok();
}
