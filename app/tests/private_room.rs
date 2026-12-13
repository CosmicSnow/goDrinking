//! P2P private-room regression fixture (WSS + invite, loopback, three peers).
//!
//! VPN integration (manual trusted-overlay local test, invite + password):
//! - creator binds EXACTLY `127.0.0.1` through the selected local route
//!   (ephemeral port fallback) — no wildcard bind anywhere — mints the
//!   ephemeral per-room TLS identity, serves WSS signaling only (never
//!   shares/watches), and hands out the `gdvpn1.` invite. No beacon, no
//!   discovery side-effects in this mode.
//! - sharer B / watcher C join over route-pinned TCP (`for_remote` +
//!   `connect_direct_invite_with_stream` — no ordinary default-route dial).
//! - Media flows on guarded routes only: each publisher guard is bound to
//!   the host-observed watcher IP (`from_ip`), each viewer guard to the
//!   host-attested sender IP; candidate ports are authorized solely by the
//!   core trickle/SDP gate. Decode is observed through
//!   `get_media_counters().frames` (decoded non-black frames) and
//!   `keyframes_seen` — never "ready"/"connected" alone.
//!
//! Honest scope limits (do NOT read as VPN/packet-routing proof):
//! - Guests dial ONLY the invite endpoint on loopback; no other interface is
//!   exercised and no selected-interface assertion is made.
//! - No external Node rendezvous and no real credentials are used.

use golive_app::AppState;
use golive_core::room_invite::HostVpnCredentials;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSWORD: &str = "private-room-test-1";
const BIND_IP: &str = "127.0.0.1";
const FRAME_GOAL: u64 = 5;
const ROSTER_BUDGET: Duration = Duration::from_secs(15);
const MEDIA_BUDGET: Duration = Duration::from_secs(30);

async fn wait_roster_n(state: &Arc<AppState>, expect: usize, what: &str) {
    let deadline = Instant::now() + ROSTER_BUDGET;
    loop {
        let n = state.get_roster().len();
        if n >= expect {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: roster stalled at {n} < {expect}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_roster_empty(state: &Arc<AppState>, what: &str) {
    let deadline = Instant::now() + ROSTER_BUDGET;
    loop {
        let roster = state.get_roster();
        if roster.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: roster never emptied ({:?})",
            roster.iter().map(|m| &m.nickname).collect::<Vec<_>>(),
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
            "no decoded video: frames={} < {minimum} (keyframes={} seen={})",
            counters.frames,
            counters.keyframes,
            counters.keyframes_seen,
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Bounded wait for an exact guarded-link count. Delivery is async end to
/// end (queued WSS write → host route → watcher pump → guard teardown), so
/// a fixed sleep either flakes or hides a stuck teardown: poll for the
/// delivered state with a hard bound instead.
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

/// Mint an invite for the live endpoint under a DIFFERENT room CA: same
/// address + port, foreign trust root. TLS must reject it.
fn wrong_ca_invite_for(port: u16) -> String {
    HostVpnCredentials::generate(Ipv4Addr::LOCALHOST)
        .expect("room creds")
        .invite_for(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        .expect("invite")
}

/// Mint an invite for an UNROUTABLE endpoint under a valid CA: the invite
/// parses and the CA verifies, but no local route can carry it. The guest
/// must refuse typed before any socket (same-interface policy).
fn wrong_route_invite_for(port: u16) -> String {
    HostVpnCredentials::generate(Ipv4Addr::new(192, 0, 2, 1))
        .expect("room creds")
        .invite_for(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), port))
        .expect("invite")
}

/// Plain-TCP probe: speak unencrypted HTTP/WS at the WSS port. The server
/// must answer with a TLS alert (or close) — never `101 Switching` and
/// never an admission. Bounded: connect + read timeouts, off the async
/// worker. Returns the raw first-chunk description for the assertion.
fn plaintext_probe(port: u16) -> String {
    use std::io::{Read, Write};
    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .expect("tcp connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("write timeout");
    let request = format!(
        "GET /ws HTTP/1.1\r\nHost: {BIND_IP}:{port}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .expect("write http");
    let mut buf = [0u8; 512];
    match stream.read(&mut buf) {
        Ok(0) => "closed".to_owned(),
        Ok(n) => {
            if buf[..n].starts_with(b"HTTP/") {
                format!("HTTP:{}", String::from_utf8_lossy(&buf[..n.min(64)]))
            } else {
                // TLS alert records start 0x15; anything non-HTTP is a reject.
                format!("non-http first_byte=0x{:02x} len={n}", buf[0])
            }
        }
        Err(e) => format!("read-err:{:?}", e.kind()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_room_creator_signals_sharer_streams_watcher_decodes() {
    // Exact bind is mandatory: wildcard/hostname binds never reach the net.
    let bad_bind = Arc::new(AppState::new());
    assert!(bad_bind
        .p2p_start_host("0.0.0.0", "creator", None, PASSWORD)
        .await
        .is_err());
    assert!(bad_bind
        .p2p_start_host("overlay.local", "creator", None, PASSWORD)
        .await
        .is_err());
    // A valid-but-unassigned literal passes validation yet has no local
    // route: typed refusal, no fallback, no side effects.
    assert!(bad_bind
        .p2p_start_host("192.0.2.1", "creator", None, PASSWORD)
        .await
        .is_err());
    assert!(bad_bind.get_roster().is_empty());

    // Earliest honest observation point: if this fails, the P2P signaling
    // draft itself is broken (bind/TLS/admit/join), before any media.
    let creator = Arc::new(AppState::new());
    let info = creator
        .p2p_start_host(BIND_IP, "creator", None, PASSWORD)
        .await
        .expect("p2p_start_host");
    assert_eq!(info.bind_ip, BIND_IP, "exact bind is advertised");
    assert_ne!(info.port, 0, "host must report the actual bound port");
    assert!(!info.invite.is_empty(), "invite is the only guest path");
    assert!(info.invite.starts_with("gdvpn1."));

    // Garbage invites never reach a socket (parser rejects hostnames, raw
    // addresses, truncated envelopes).
    let lost = Arc::new(AppState::new());
    assert!(lost
        .p2p_join_guest("overlay.local:18790", "lost", PASSWORD)
        .await
        .is_err());
    assert!(lost
        .p2p_join_guest("ws://127.0.0.1:18790/ws", "lost", PASSWORD)
        .await
        .is_err());
    // Malformed then correct on the SAME state: the failed attempt must not
    // wedge the session — the correct invite joins cleanly.
    let truncated = info.invite[..info.invite.len() / 2].to_owned();
    assert!(lost
        .p2p_join_guest(&truncated, "lost", PASSWORD)
        .await
        .is_err());
    lost
        .p2p_join_guest(&info.invite, "lost", PASSWORD)
        .await
        .expect("correct invite joins after malformed attempts");
    wait_member_id(&creator, "lost").await;
    // Joined but never watching: no media flows without a watch intent.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        lost.get_media_counters().expect("counters").frames,
        0,
        "no watch intent, no decode"
    );
    lost.leave().await.expect("lost leaves");

    // Plain WS cannot receive or be admitted: TLS alert / close, never 101.
    let probe = tokio::task::spawn_blocking(move || plaintext_probe(info.port))
        .await
        .expect("probe task");
    assert!(
        !probe.starts_with("HTTP:"),
        "plaintext must never upgrade: {probe}"
    );

    // Wrong route: valid CA + unroutable endpoint. The guest must refuse
    // typed before any socket (same-interface policy, no fallback).
    let rerouted = Arc::new(AppState::new());
    assert!(
        rerouted
            .p2p_join_guest(&wrong_route_invite_for(info.port), "rerouted", PASSWORD)
            .await
            .is_err(),
        "unroutable endpoint must fail without a socket"
    );
    rerouted.leave().await.ok();

    // Wrong CA for the live endpoint fails the TLS handshake (exclusive
    // trust: a different room's invite never opens this room).
    let stranger = Arc::new(AppState::new());
    assert!(
        stranger
            .p2p_join_guest(&wrong_ca_invite_for(info.port), "stranger", PASSWORD)
            .await
            .is_err(),
        "wrong CA must fail TLS"
    );
    stranger.leave().await.ok();

    // Wrong password must be rejected (indistinguishable `denied`, uniform
    // delay) and must not wedge the intruder's session.
    let intruder = Arc::new(AppState::new());
    assert!(
        intruder
            .p2p_join_guest(&info.invite, "intruder", "wrong-password-1")
            .await
            .is_err(),
        "wrong password must be rejected"
    );
    intruder.leave().await.expect("intruder leave idempotent");

    let sharer = Arc::new(AppState::new());
    sharer
        .p2p_join_guest(&info.invite, "sharerB", PASSWORD)
        .await
        .expect("sharer join");
    let watcher = Arc::new(AppState::new());
    watcher
        .p2p_join_guest(&info.invite, "watcherC", PASSWORD)
        .await
        .expect("watcher join");

    // All three converge on the same 3-member roster.
    for (state, what) in [
        (&creator, "creator"),
        (&sharer, "sharer"),
        (&watcher, "watcher"),
    ] {
        wait_roster_n(state, 3, what).await;
    }
    // Route evidence, both sides + host-only: every direct WSS leg reports
    // the selected loopback address as its local endpoint (never a peer
    // address, never a default-route source).
    assert_eq!(creator.p2p_direct_local().as_deref(), Some(BIND_IP));
    assert_eq!(sharer.p2p_direct_local().as_deref(), Some(BIND_IP));
    assert_eq!(watcher.p2p_direct_local().as_deref(), Some(BIND_IP));
    let sharer_id_on_watcher = wait_member_id(&watcher, "sharerB").await;
    let watcher_id_on_sharer = wait_member_id(&sharer, "watcherC").await;
    assert!(!sharer_id_on_watcher.is_empty());
    assert!(!watcher_id_on_sharer.is_empty());

    // Creator serves signaling only: no share, no watch, no media links.
    let snap = creator.get_snapshot().expect("creator snapshot");
    assert!(snap.share.id.is_none(), "creator must not share");
    assert!(
        snap.links.is_empty(),
        "creator must hold no media links"
    );
    assert_eq!(
        creator
            .get_media_counters()
            .expect("creator counters")
            .frames,
        0,
        "creator must decode nothing"
    );

    // B shares synthetic video (no camera/display needed, headless-safe).
    sharer
        .start_share(None, "synthetic", None)
        .await
        .expect("start_share synthetic");
    wait_share_live(&sharer).await;

    // C watches B: real WebRTC offer/answer + trickle through the WSS
    // signaling server, decoded by the existing viewer pipeline — on
    // guarded routes bound to the host-attested peer IP.
    watcher
        .watch(&sharer_id_on_watcher)
        .await
        .expect("watch sharer");
    let decoded = wait_decoded_frames(&watcher, FRAME_GOAL).await;
    assert!(
        decoded >= FRAME_GOAL,
        "watcher must decode synthetic video: {decoded}"
    );
    let counters = watcher.get_media_counters().expect("counters");
    assert!(
        counters.keyframes_seen && counters.keyframes >= 1,
        "decode evidence must include a keyframe (frames={} keyframes={} seen={})",
        counters.frames,
        counters.keyframes,
        counters.keyframes_seen,
    );
    // Guarded-link evidence (redacted counts only): exactly one guarded
    // publisher on the sharer and one guarded viewer on the watcher —
    // central rooms would report 0 here.
    assert_eq!(
        sharer.get_media_counters().expect("counters").guarded,
        1,
        "sharer holds one guarded link"
    );
    assert_eq!(
        watcher.get_media_counters().expect("counters").guarded,
        1,
        "watcher holds one guarded link"
    );
    assert_eq!(
        creator.get_media_counters().expect("counters").guarded,
        0,
        "creator stays guard-free"
    );

    // Second watcher D: fresh guard each — B holds two guarded publisher
    // links and both watchers decode independently.
    let watcher_d = Arc::new(AppState::new());
    watcher_d
        .p2p_join_guest(&info.invite, "watcherD", PASSWORD)
        .await
        .expect("watcherD join");
    wait_roster_n(&watcher_d, 4, "watcherD").await;
    let sharer_id_on_d = wait_member_id(&watcher_d, "sharerB").await;
    watcher_d
        .watch(&sharer_id_on_d)
        .await
        .expect("watcherD watches sharer");
    wait_decoded_frames(&watcher_d, FRAME_GOAL).await;
    assert_eq!(
        sharer.get_media_counters().expect("counters").guarded,
        2,
        "second watcher gets its own fresh guard"
    );
    assert_eq!(
        watcher_d.get_media_counters().expect("counters").guarded,
        1,
        "watcherD holds one guarded link"
    );

    // Unwatch drops the guard (count falls); re-watch builds a FRESH one
    // (count rises again) instead of resurrecting the old guard. The drop
    // is awaited with a bound (queued WSS write + host route + watcher
    // pump + guard teardown are all async), never a fixed sleep.
    watcher
        .unwatch(&sharer_id_on_watcher)
        .await
        .expect("unwatch");
    assert_eq!(
        watcher.get_media_counters().expect("counters").frames,
        0,
        "unwatch resets watcher counters"
    );
    wait_guarded(&sharer, 1, "unwatch must close exactly one guard").await;
    watcher
        .watch(&sharer_id_on_watcher)
        .await
        .expect("re-watch sharer");
    wait_decoded_frames(&watcher, FRAME_GOAL).await;
    assert_eq!(
        sharer.get_media_counters().expect("counters").guarded,
        2,
        "re-watch mints a fresh guard"
    );

    // Creator still has no media links while B -> C (+D) flows.
    let snap = creator.get_snapshot().expect("creator snapshot during media");
    assert!(
        snap.links.is_empty(),
        "creator must stay media-free during B -> C"
    );
    assert_eq!(
        creator
            .get_media_counters()
            .expect("creator counters during media")
            .frames,
        0,
        "creator must still decode nothing during B -> C"
    );

    // Host stops mid-decode: the room dies, so DirectTerminated must drive
    // every guest out on its own — no traffic, no room, no PCs left.
    // Creator stops first; B/C/D must auto-leave without further calls.
    let frames_before = watcher.get_media_counters().expect("counters").frames;
    assert!(frames_before >= FRAME_GOAL);
    creator.p2p_stop_host().await.expect("creator stops mid-flow");
    for (state, what) in [(&sharer, "sharer"), (&watcher, "watcher"), (&watcher_d, "watcherD")] {
        wait_roster_empty(state, what).await;
    }
    // No traffic after the room died: settle, then counters must freeze.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let settled_c = watcher.get_media_counters().expect("counters").frames;
    let settled_d = watcher_d.get_media_counters().expect("counters").frames;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        watcher.get_media_counters().expect("counters").frames,
        settled_c,
        "watcher: no traffic after host stop"
    );
    assert_eq!(
        watcher_d.get_media_counters().expect("counters").frames,
        settled_d,
        "watcherD: no traffic after host stop"
    );
    // No room, no PCs, no guards left behind on any guest.
    for (state, what) in [(&sharer, "sharer"), (&watcher, "watcher"), (&watcher_d, "watcherD")] {
        let snap = state.get_snapshot().expect("snapshot");
        assert!(snap.share.id.is_none(), "{what}: share cleared");
        assert!(snap.links.is_empty(), "{what}: no media links left");
        assert_eq!(
            state.get_media_counters().expect("counters").guarded,
            0,
            "{what}: no guarded links left"
        );
        assert!(state.p2p_direct_local().is_none(), "{what}: no direct leg left");
    }
    // Explicit leaves stay idempotent after the automatic ones.
    watcher.leave().await.expect("watcher leave idempotent");
    watcher_d.leave().await.expect("watcherD leave idempotent");
    sharer.stop_share().await.expect("stop_share idempotent");
    sharer.leave().await.expect("sharer leave idempotent");
    creator.leave().await.expect("creator leave idempotent");
}

/// Bounded loopback lifecycle: host stop drops the server (the invite goes
/// dead), guest-side `p2p_stop_host` never tears a live session down, and
/// the same state rebinds the exact loopback address with a FRESH invite
/// (new room CA — the old invite stays dead).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_room_host_stop_and_rebind_loopback() {
    let host = Arc::new(AppState::new());
    let info = host
        .p2p_start_host(BIND_IP, "creator", None, PASSWORD)
        .await
        .expect("host starts");
    let invite = info.invite.clone();

    let guest = Arc::new(AppState::new());
    guest
        .p2p_join_guest(&invite, "guest", PASSWORD)
        .await
        .expect("guest joins");
    wait_roster_n(&guest, 2, "guest").await;
    wait_roster_n(&host, 2, "host").await;

    // Guest-side stop is a no-op: the session survives.
    guest.p2p_stop_host().await.expect("guest stop-host noop");
    assert_eq!(guest.get_roster().len(), 2, "guest session survives");

    // Host stop drops the server: the invite goes dead (TLS connect fails),
    // then rebind mints a FRESH invite the old one cannot equal.
    guest.leave().await.expect("guest leaves");
    host.p2p_stop_host().await.expect("host stops");
    host.p2p_stop_host().await.expect("host stop idempotent");
    let dead = Arc::new(AppState::new());
    assert!(dead
        .p2p_join_guest(&invite, "dead", PASSWORD)
        .await
        .is_err());
    dead.leave().await.ok();

    let rebound = host
        .p2p_start_host(BIND_IP, "creator", None, PASSWORD)
        .await
        .expect("host rebinds exact loopback");
    assert_eq!(rebound.bind_ip, BIND_IP);
    assert_ne!(rebound.invite, invite, "rebind rotates the room CA");
    let fresh = Arc::new(AppState::new());
    fresh
        .p2p_join_guest(&rebound.invite, "fresh", PASSWORD)
        .await
        .expect("guest joins rebound host");
    wait_roster_n(&fresh, 2, "fresh").await;
    fresh.leave().await.expect("fresh leaves");
    host.p2p_stop_host().await.expect("host stops again");
    host.leave().await.expect("host leaves");
}
