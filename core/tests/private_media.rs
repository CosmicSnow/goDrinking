//! Guarded private media: full Publisher/NativeViewer flow over per-PC
//! [`GuardedUdp`](golive_core::media::GuardedUdp) transports on loopback.
//!
//! Hermetic by design: explicit `127.0.0.1` peer IPs and ports, no STUN
//! server, no signaling server, no external egress. Each side mints its own
//! already-bound std UDP socket, wraps it, and authorizes the peer via the
//! trusted local setter *before* any peer connection exists — the template
//! is never allowed outbound/ingress without an authenticated expected peer.
//! What flows is ordinary OS UDP on loopback; nothing here claims a physical
//! VPN.

use golive_core::media::{
    validate_private_candidate, EngineKind, GuardedUdp, IceRoutePolicy, MediaEvent,
    NativeViewer, Publisher, QualityProfile, VideoSource,
};
use webrtc::util::Conn as _;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const ICE_TIMEOUT: Duration = Duration::from_secs(30);
const FLOW_TIMEOUT: Duration = Duration::from_secs(30);
const NON_BLACK_NEEDED: u32 = 3;

fn supported_host_candidate(candidate: &str) {
    assert!(
        candidate.contains("typ host"),
        "private path is host-only, got redacted mismatch"
    );
    assert!(
        candidate.contains("127.0.0.1"),
        "loopback fixture must stay on 127.0.0.1"
    );
    assert!(
        !candidate.contains("srflx")
            && !candidate.contains("relay")
            && !candidate.contains("prflx"),
        "no STUN-derived candidates on the guarded path"
    );
    validate_private_candidate(candidate, Some(LOOPBACK))
        .expect("exchanged candidate must pass the private grammar");
}

struct GuardedPair {
    host_guard: Arc<GuardedUdp>,
    view_guard: Arc<GuardedUdp>,
}

/// Two loopback sockets wrapped + peer IPs bound via the trusted local
/// setter *before* any peer connection exists — zero ports preauthorized.
/// The template is inert until validated trickle authorizes exact ports.
fn adopted_pair() -> GuardedPair {
    let host_sock = std::net::UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0))
        .expect("host bind");
    let view_sock = std::net::UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0))
        .expect("viewer bind");
    let host_guard = Arc::new(GuardedUdp::from_std(host_sock).expect("host guard"));
    let view_guard = Arc::new(GuardedUdp::from_std(view_sock).expect("view guard"));
    let host_addr = host_guard.local_ipv4().expect("host addr");
    let view_addr = view_guard.local_ipv4().expect("view addr");
    // Trusted local setter binds the authenticated peer IP only — no ports.
    // No first-unverified-candidate assumption: nothing may flow yet.
    host_guard.bind_peer_ip(*view_addr.ip()).expect("bind viewer ip");
    view_guard.bind_peer_ip(*host_addr.ip()).expect("bind host ip");
    assert_eq!(host_guard.expected_ip(), Some(LOOPBACK));
    assert_eq!(view_guard.expected_ip(), Some(LOOPBACK));
    assert_eq!(host_guard.authorized_port_count(), 0);
    assert_eq!(view_guard.authorized_port_count(), 0);
    GuardedPair {
        host_guard,
        view_guard,
    }
}

struct Flow {
    publisher: Publisher,
    viewer: NativeViewer,
    pub_rx: mpsc::UnboundedReceiver<MediaEvent>,
    view_rx: mpsc::UnboundedReceiver<MediaEvent>,
    host_connected: bool,
    view_connected: bool,
    non_black: u32,
}

impl Flow {
    async fn start(pair: &GuardedPair) -> Self {
        let (pub_tx, pub_rx) = mpsc::unbounded_channel();
        let (view_tx, view_rx) = mpsc::unbounded_channel();
        let pub_route = IceRoutePolicy::guarded_udp4(pair.host_guard.clone())
            .expect("host route");
        let view_route = IceRoutePolicy::guarded_udp4(pair.view_guard.clone())
            .expect("viewer route");
        let publisher = Publisher::start_with_profile_and_audio_route(
            VideoSource::SyntheticBall,
            QualityProfile::low(),
            EngineKind::Software,
            pub_route,
            pub_tx,
            None,
        )
        .await
        .expect("publisher start");
        let frames = Arc::new(AtomicU32::new(0));
        let _frames = frames.clone();
        let on_frame: Arc<dyn Fn(golive_core::media::PresentedFrame) + Send + Sync> =
            Arc::new(move |_| {
                _frames.fetch_add(1, Ordering::Relaxed);
            });
        let viewer = NativeViewer::start_with_audio_format_route(
            view_route,
            view_tx,
            on_frame,
            None,
            false,
        )
        .await
        .expect("viewer start");
        Self {
            publisher,
            viewer,
            pub_rx,
            view_rx,
            host_connected: false,
            view_connected: false,
            non_black: 0,
        }
    }

    async fn handshake(&mut self) {
        let offer = self.publisher.create_offer().await.expect("offer");
        let answer = self.viewer.set_remote_offer(&offer).await.expect("answer");
        self.publisher
            .set_remote_answer(&answer)
            .await
            .expect("answer applied");
    }

    /// One pump step: forward trickle both ways (each side validates the
    /// other's candidate before adding) and observe state. Returns false on
    /// any validation failure (test failure, redacted).
    async fn pump(&mut self) -> bool {
        while let Ok(event) = self.pub_rx.try_recv() {
            match event {
                MediaEvent::IceCandidate { candidate } => {
                    supported_host_candidate(&candidate);
                    if let Err(e) = self.viewer.add_remote_candidate(&candidate).await {
                        eprintln!("viewer add_remote_candidate: {e}");
                        return false;
                    }
                }
                MediaEvent::IceConnected => self.host_connected = true,
                MediaEvent::Error(detail) => eprintln!("host media error: {detail}"),
                _ => {}
            }
        }
        while let Ok(event) = self.view_rx.try_recv() {
            match event {
                MediaEvent::IceCandidate { candidate } => {
                    supported_host_candidate(&candidate);
                    if let Err(e) = self.publisher.add_remote_candidate(&candidate).await {
                        eprintln!("host add_remote_candidate: {e}");
                        return false;
                    }
                }
                MediaEvent::IceConnected => self.view_connected = true,
                MediaEvent::VideoFrame { non_black, .. } => {
                    if non_black {
                        self.non_black += 1;
                    }
                }
                MediaEvent::Error(detail) => eprintln!("viewer media error: {detail}"),
                _ => {}
            }
        }
        true
    }

    async fn stop(mut self) {
        self.publisher.stop().await;
        self.viewer.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guarded_private_flow_synthetic() {
    let pair = adopted_pair();
    let mut flow = Flow::start(&pair).await;
    flow.handshake().await;

    let ice_deadline = Instant::now() + ICE_TIMEOUT;
    while Instant::now() < ice_deadline {
        assert!(flow.pump().await, "candidate validation failed");
        if flow.host_connected && flow.view_connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        flow.host_connected && flow.view_connected,
        "ICE never connected over guarded loopback"
    );

    let flow_deadline = Instant::now() + FLOW_TIMEOUT;
    while Instant::now() < flow_deadline {
        assert!(flow.pump().await, "candidate validation failed");
        if flow.non_black >= NON_BLACK_NEEDED {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        flow.non_black >= NON_BLACK_NEEDED,
        "no decoded non-blank frame, got {}",
        flow.non_black
    );

    // Nominated routes exist on both ends (host-only, loopback).
    let host_route = flow
        .publisher
        .selected_ice_route()
        .await
        .expect("host nominated route");
    let view_route = flow
        .viewer
        .selected_ice_route()
        .await
        .expect("viewer nominated route");
    assert!(matches!(
        host_route.local.kind,
        golive_core::media::IceCandidateKind::Host
    ));
    assert!(matches!(
        view_route.local.kind,
        golive_core::media::IceCandidateKind::Host
    ));

    // Dynamic authorization: exactly one validated trickle port per side —
    // nothing was preauthorized, nothing extra opened.
    assert_eq!(pair.host_guard.authorized_port_count(), 1);
    assert_eq!(pair.view_guard.authorized_port_count(), 1);

    flow.stop().await;
    // Teardown closes the guards: no socket path outlives the session.
    assert!(pair.host_guard.is_closed());
    assert!(pair.view_guard.is_closed());
}

#[tokio::test]
async fn guarded_route_unset_peer_fails_closed() {
    // Template without an authenticated peer: building the route value is
    // fine (inert), but starting a PC on it must fail fast — no PC, no
    // outbound/ingress, before any port opens for the remote.
    let guard = Arc::new(GuardedUdp::bind_v4(LOOPBACK, 0).expect("bind"));
    assert_eq!(guard.expected_ip(), None);
    let route = IceRoutePolicy::guarded_udp4(guard).expect("route value");
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = match Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        QualityProfile::low(),
        EngineKind::Software,
        route,
        tx,
        None,
    )
    .await
    {
        Ok(_) => panic!("unadopted guard must fail closed"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("not adopted"),
        "fail-closed signal, got {err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_fork_requires_fresh_guard() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut publisher = Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        QualityProfile::low(),
        EngineKind::Software,
        IceRoutePolicy::central(None),
        tx,
        None,
    )
    .await
    .expect("central publisher");
    // Sharing one guard across two PCs is refused: mint per-fork guards.
    let fork_guard = Arc::new(GuardedUdp::bind_v4(LOOPBACK, 0).expect("bind"));
    fork_guard.bind_peer_ip(LOOPBACK).expect("adopt ip only");
    let route = IceRoutePolicy::guarded_udp4(fork_guard).expect("route");
    let (ftx, _frx) = mpsc::unbounded_channel();
    let err = match publisher.fork_with_route(route, ftx, None).await {
        Ok(_) => panic!("shared-guard fork must fail closed"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("fork_with_guard"),
        "direct to fresh-guard API, got {err}"
    );
    // And the fresh-guard path accepts a distinct guard.
    let fresh = Arc::new(GuardedUdp::bind_v4(LOOPBACK, 0).expect("bind"));
    fresh.bind_peer_ip(LOOPBACK).expect("adopt ip only");
    let (ftx, _frx) = mpsc::unbounded_channel();
    let mut forked = publisher
        .fork_with_guard(fresh, ftx, None)
        .await
        .expect("fresh-guard fork");
    forked.stop().await;
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guarded_unvalidated_trickle_never_flows() {
    // Proper dynamic authorization stays enabled, but the host's legitimate
    // candidate is withheld from the viewer (lost/blocked trickle): the
    // viewer never validates anything, authorizes zero ports, and its guard
    // drops every datagram — no flow, no connection, on either side.
    let pair = adopted_pair();
    let mut flow = Flow::start(&pair).await;
    flow.handshake().await;

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        // Forward viewer→host candidates only; host→viewer never arrives.
        let mut ok = true;
        while let Ok(event) = flow.pub_rx.try_recv() {
            match event {
                MediaEvent::IceCandidate { candidate } => {
                    supported_host_candidate(&candidate);
                    // Deliberately NOT delivered to the viewer.
                }
                MediaEvent::IceConnected => flow.host_connected = true,
                MediaEvent::Error(detail) => eprintln!("host media error: {detail}"),
                _ => {}
            }
        }
        while let Ok(event) = flow.view_rx.try_recv() {
            match event {
                MediaEvent::IceCandidate { candidate } => {
                    supported_host_candidate(&candidate);
                    if let Err(e) = flow.publisher.add_remote_candidate(&candidate).await {
                        eprintln!("host add_remote_candidate: {e}");
                        ok = false;
                    }
                }
                MediaEvent::IceConnected => flow.view_connected = true,
                MediaEvent::VideoFrame { non_black, .. } => {
                    if non_black {
                        flow.non_black += 1;
                    }
                }
                MediaEvent::Error(detail) => eprintln!("viewer media error: {detail}"),
                _ => {}
            }
        }
        assert!(ok, "candidate validation failed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Dynamic authorization did run where trickle arrived: the host adopted
    // the viewer's exact port, while the viewer — given nothing valid —
    // authorized nothing and stayed dark.
    assert_eq!(pair.host_guard.authorized_port_count(), 1);
    assert_eq!(pair.view_guard.authorized_port_count(), 0);
    assert_eq!(
        flow.non_black, 0,
        "unvalidated peer must receive no media, got {} non-blank frames",
        flow.non_black
    );
    assert!(
        !flow.host_connected && !flow.view_connected,
        "without validated trickle neither side may connect"
    );
    flow.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_parent_cannot_fork_unguarded() {
    let pair = adopted_pair();
    let (tx, _rx) = mpsc::unbounded_channel();
    let route = IceRoutePolicy::guarded_udp4(pair.host_guard.clone()).expect("route");
    let mut publisher = Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        QualityProfile::low(),
        EngineKind::Software,
        route,
        tx,
        None,
    )
    .await
    .expect("guarded publisher");
    // Central/default forks would escape the guard: refused even via the
    // legacy entry points. (The unguarded legacy PrivateIpv4 variant is
    // compiled out of production builds, so it cannot even be named here.)
    let (ftx, _frx) = mpsc::unbounded_channel();
    let err = match publisher.fork(None, ftx, None).await {
        Ok(_) => panic!("guarded parent fork(None) must fail"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("fork_with_guard"), "got {err}");
    let (ftx, _frx) = mpsc::unbounded_channel();
    let err = match publisher
        .fork_with_route(IceRoutePolicy::central(None), ftx, None)
        .await
    {
        Ok(_) => panic!("guarded parent central fork must fail"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("fork_with_guard"), "got {err}");
    // Two fresh-guard forks are independent: distinct sockets/ports, each
    // claimed exactly once by its own PC.
    let mint = || {
        let g = Arc::new(GuardedUdp::bind_v4(LOOPBACK, 0).expect("bind"));
        g.bind_peer_ip(LOOPBACK).expect("adopt");
        g
    };
    let guard_a = mint();
    let guard_b = mint();
    assert_ne!(
        guard_a.local_ipv4().expect("addr").port(),
        guard_b.local_ipv4().expect("addr").port(),
        "forks need distinct sockets"
    );
    let (ftx, _frx) = mpsc::unbounded_channel();
    let mut fork_a = publisher
        .fork_with_guard(guard_a, ftx, None)
        .await
        .expect("fork a");
    let (ftx, _frx) = mpsc::unbounded_channel();
    let mut fork_b = publisher
        .fork_with_guard(guard_b, ftx, None)
        .await
        .expect("fork b");
    fork_a.stop().await;
    fork_b.stop().await;
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_wrong_bound_ip_rejects_candidate() {
    // Viewer bound the wrong peer IP up front: the host's real candidate is
    // rejected at the core gate (it cannot choose the peer) and authorizes
    // nothing.
    let host_sock = std::net::UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0)).expect("bind");
    let view_sock = std::net::UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0)).expect("bind");
    let host_guard = Arc::new(GuardedUdp::from_std(host_sock).expect("guard"));
    let view_guard = Arc::new(GuardedUdp::from_std(view_sock).expect("guard"));
    let host_addr = host_guard.local_ipv4().expect("host addr");
    host_guard.bind_peer_ip(LOOPBACK).expect("host binds viewer ip");
    view_guard
        .bind_peer_ip(Ipv4Addr::new(10, 0, 0, 2))
        .expect("viewer binds wrong ip");
    let pair = GuardedPair {
        host_guard,
        view_guard,
    };
    let flow = Flow::start(&pair).await;
    let real_candidate = format!(
        "candidate:1 1 udp 2122260223 127.0.0.1 {} typ host",
        host_addr.port()
    );
    let err = flow
        .viewer
        .add_remote_candidate(&real_candidate)
        .await
        .expect_err("wrong-IP candidate must be rejected");
    assert!(
        err.to_string().contains("does not match"),
        "peer-IP mismatch signal, got {err}"
    );
    assert_eq!(pair.view_guard.authorized_port_count(), 0);
    flow.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_clone_claim_rejected() {
    // One guard attaches to one PC: a second start with the same guard —
    // a clone aimed at another PC — fails at attach time, before any mux
    // worker or port opens for it.
    let pair = adopted_pair();
    let (tx, _rx) = mpsc::unbounded_channel();
    let route = IceRoutePolicy::guarded_udp4(pair.host_guard.clone()).expect("route");
    let mut first = Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        QualityProfile::low(),
        EngineKind::Software,
        route,
        tx,
        None,
    )
    .await
    .expect("first attach");
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let route2 = IceRoutePolicy::guarded_udp4(pair.host_guard.clone()).expect("route");
    let err = match Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        QualityProfile::low(),
        EngineKind::Software,
        route2,
        tx2,
        None,
    )
    .await
    {
        Ok(_) => panic!("second attach of one guard must fail"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("already attached"),
        "clone-attach signal, got {err}"
    );
    first.stop().await;
    // Teardown of the single owner still closes the shared guard.
    assert!(pair.host_guard.is_closed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_unverified_tuple_emits_no_traffic() {
    // An old/unverified (ip,port) tuple moves nothing in either direction:
    // outbound is refused before any syscall, inbound is dropped before any
    // read returns.
    let guard = Arc::new(GuardedUdp::bind_v4(LOOPBACK, 0).expect("bind"));
    guard.bind_peer_ip(LOOPBACK).expect("bind ip, zero ports");
    let guard_addr = guard.local_ipv4().expect("addr");
    let intruder = std::net::UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0)).expect("bind");
    intruder
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("timeout");
    let intruder_addr = intruder.local_addr().expect("addr");
    // Outbound to the unverified tuple: refused, zero datagrams emitted.
    let udp = tokio::net::UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0))
        .await
        .expect("bind");
    let probe = GuardedUdp::new(udp).expect("guard");
    probe.bind_peer_ip(LOOPBACK).expect("bind");
    assert!(
        probe
            .send_to(b"old-tuple", intruder_addr)
            .await
            .is_err(),
        "unverified tuple must not send"
    );
    let mut buf = [0u8; 64];
    assert!(
        intruder.recv_from(&mut buf).is_err(),
        "refused send emitted a datagram"
    );
    // Inbound from the unverified tuple: dropped, never returned.
    let raw = tokio::net::UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0))
        .await
        .expect("bind");
    raw.send_to(b"stale", guard_addr).await.expect("raw send");
    raw.send_to(b"stale", guard_addr).await.expect("raw send");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), guard.recv_from(&mut buf))
            .await
            .is_err(),
        "unverified ingress must be dropped"
    );
    guard.close().await.expect("close");
}

#[tokio::test]
async fn guarded_route_derives_local_ip() {
    let guard = Arc::new(GuardedUdp::bind_v4(LOOPBACK, 0).expect("bind"));
    let bound = guard.local_ipv4().expect("local addr");
    assert_eq!(*bound.ip(), LOOPBACK);
    assert_ne!(bound.port(), 0);
    let route = IceRoutePolicy::guarded_udp4(guard).expect("route");
    assert!(matches!(
        route,
        IceRoutePolicy::GuardedUdp4 { local_ip, .. } if local_ip == LOOPBACK
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_candidate_before_remote_description_refuses_without_authorizing() {
    // Gate order: the peer connection must accept a candidate before its
    // exact port is authorized. A syntactically valid, matching-IP host
    // candidate offered before any remote description exists is refused by
    // ICE itself (`ErrNoRemoteDescription`) and authorizes nothing — the
    // dynamic port set stays empty, so nothing is pre-opened for the peer.
    let pair = adopted_pair();
    let (tx, _rx) = mpsc::unbounded_channel();
    let route = IceRoutePolicy::guarded_udp4(pair.host_guard.clone()).expect("route");
    let mut publisher = Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        QualityProfile::low(),
        EngineKind::Software,
        route,
        tx,
        None,
    )
    .await
    .expect("publisher");
    let view_addr = pair.view_guard.local_ipv4().expect("viewer addr");
    let candidate = format!(
        "candidate:1 1 udp 2122260223 {} {} typ host",
        view_addr.ip(),
        view_addr.port()
    );
    let err = publisher
        .add_remote_candidate(&candidate)
        .await
        .expect_err("pre-description candidate must be refused");
    let detail = err.to_string();
    assert!(
        !detail.contains("unauthorized") && !detail.contains("does not match"),
        "refusal must come from ICE (no remote description), not the port gate, got {detail}"
    );
    assert_eq!(
        pair.host_guard.authorized_port_count(),
        0,
        "refused candidate must authorize zero ports"
    );
    publisher.stop().await;
}
