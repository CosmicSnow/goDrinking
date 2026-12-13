use crate::gamepad::{
    session::{ActionSink, GamepadSession},
    Action, ControllerState, Lease,
};
use crate::ids::{AttemptId, LinkId, SessionId, ShareId};
use crate::owner::Fence;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct TestSink;

impl ActionSink for TestSink {
    type Error = ();

    fn enact(&mut self, _action: Action) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn fence(share: Option<ShareId>, link: Option<LinkId>) -> Fence {
    Fence {
        session: SessionId(1),
        share,
        link,
        attempt: AttemptId(1),
    }
}

fn guarded_route() -> IceRoutePolicy {
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let guard = Arc::new(GuardedUdp::from_std(socket).unwrap());
    IceRoutePolicy::guarded_udp4(guard).unwrap()
}

fn adopted_guards() -> (Arc<GuardedUdp>, Arc<GuardedUdp>) {
    let host = Arc::new(
        GuardedUdp::from_std(UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap())
            .unwrap(),
    );
    let viewer = Arc::new(
        GuardedUdp::from_std(UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap())
            .unwrap(),
    );
    let host_addr = host.local_ipv4().unwrap();
    let viewer_addr = viewer.local_ipv4().unwrap();
    host.bind_peer_ip(*viewer_addr.ip()).unwrap();
    viewer.bind_peer_ip(*host_addr.ip()).unwrap();
    (host, viewer)
}

#[tokio::test]
async fn attach_gate_requires_guarded_route_and_total_host_fence() {
    let valid = fence(Some(ShareId(2)), Some(LinkId(3)));
    assert!(ensure_gamepad_attachable(
        &IceRoutePolicy::central(None),
        false,
        false,
        false,
        Some(valid)
    )
    .is_err());
    assert!(ensure_gamepad_attachable(
        &guarded_route(),
        false,
        false,
        false,
        Some(fence(None, Some(LinkId(3))))
    )
    .is_err());
    assert!(ensure_gamepad_attachable(&guarded_route(), false, false, false, Some(valid)).is_ok());
    // Viewer has no host fence; its channels are still route- and lifecycle-gated.
    assert!(ensure_gamepad_attachable(&guarded_route(), false, false, false, None).is_ok());
}

#[tokio::test]
async fn attach_gate_refuses_duplicate_late_or_stopped_sessions() {
    let route = guarded_route();
    let valid = fence(Some(ShareId(2)), Some(LinkId(3)));
    assert!(ensure_gamepad_attachable(&route, false, false, true, Some(valid)).is_err());
    assert!(ensure_gamepad_attachable(&route, false, true, false, Some(valid)).is_err());
    assert!(matches!(
        ensure_gamepad_attachable(&route, true, false, false, Some(valid)),
        Err(MediaError::Closed)
    ));
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if predicate() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bounded gamepad/H264 loopback timed out");
}

async fn gather_candidates(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<MediaEvent>,
) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut candidates = Vec::new();
        loop {
            match rx.recv().await.expect("media event sender remains alive") {
                MediaEvent::IceCandidate { candidate } => candidates.push(candidate),
                MediaEvent::IceGatheringComplete => return candidates,
                MediaEvent::Error(error) => panic!("redacted WebRTC error: {error}"),
                _ => {}
            }
        }
    })
    .await
    .expect("ICE gathering did not complete")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guarded_h264_peer_channels_trickle_and_gamepad_consent_share_one_pc() {
    let (host_guard, view_guard) = adopted_guards();
    let host_route = IceRoutePolicy::guarded_udp4(host_guard.clone()).unwrap();
    let view_route = IceRoutePolicy::guarded_udp4(view_guard.clone()).unwrap();
    assert!(rtc_config(&host_route).ice_servers.is_empty());
    assert!(rtc_config(&view_route).ice_servers.is_empty());

    let fence = Fence {
        session: SessionId(71),
        share: Some(ShareId(72)),
        link: Some(LinkId(73)),
        attempt: AttemptId(74),
    };
    let (host_events, mut host_rx) = tokio::sync::mpsc::unbounded_channel();
    let (view_events, mut view_rx) = tokio::sync::mpsc::unbounded_channel();
    let profile = QualityProfile {
        w: 320,
        h: 180,
        fps: 30,
        bitrate_kbps: 600,
    };
    let mut host = Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        profile,
        EngineKind::Software,
        host_route,
        host_events,
        None,
    )
    .await
    .expect("guarded publisher");
    let presented = Arc::new(AtomicUsize::new(0));
    let presented_cb = Arc::clone(&presented);
    let mut viewer = NativeViewer::start_with_audio_format_route(
        view_route.clone(),
        view_events,
        Arc::new(move |_| {
            presented_cb.fetch_add(1, Ordering::Relaxed);
        }),
        None,
        false,
    )
    .await
    .expect("guarded viewer");

    host.attach_gamepad_channels(fence).await.unwrap();
    viewer.attach_gamepad_channels().unwrap();
    assert!(host.gamepad_channels().is_some());
    assert!(viewer.gamepad_channels().is_some());
    let host_channels = host
        .take_gamepad_channels()
        .expect("one-time owned host-channel handoff");
    assert!(host.take_gamepad_channels().is_none(), "handoff only once");
    assert!(
        host.attach_gamepad_channels(fence).await.is_err(),
        "take does not reset the at-most-once attachment gate"
    );
    let mut owner = GamepadSession::new(TestSink);
    owner
        .register(host_channels)
        .expect("eventual app owner accepts the owned channels");
    let host_latest = owner.latest(fence).expect("registered latest snapshot");

    let offer = host.create_offer().await.expect("H264 offer");
    check_private_description(&host.route, &offer).expect("candidate-free guarded offer");
    assert!(
        offer.contains("42e01f"),
        "guarded H264 path still negotiates baseline"
    );
    let answer = viewer
        .set_remote_offer(&offer)
        .await
        .expect("viewer answer");
    check_private_description(&view_route, &answer).expect("candidate-free guarded answer");

    let host_candidates = gather_candidates(&mut host_rx).await;
    let view_candidates = gather_candidates(&mut view_rx).await;
    assert!(
        !host_candidates.is_empty(),
        "host trickle has loopback candidate"
    );
    assert!(
        !view_candidates.is_empty(),
        "viewer trickle has loopback candidate"
    );
    for candidate in &host_candidates {
        assert_guarded_candidate(candidate);
        viewer
            .add_remote_candidate(candidate)
            .await
            .expect("bilateral host trickle");
    }
    host.set_remote_answer(&answer)
        .await
        .expect("apply viewer answer before viewer trickle");
    for candidate in &view_candidates {
        assert_guarded_candidate(candidate);
        host.add_remote_candidate(candidate)
            .await
            .expect("bilateral viewer trickle");
    }

    let channels = viewer.gamepad_channels().unwrap();
    let control = channels.control_channel();
    let input = channels.input_channel();
    wait_until(|| {
        let open = |rx: &tokio::sync::watch::Receiver<
            Option<Arc<webrtc::data_channel::RTCDataChannel>>,
        >| {
            rx.borrow().as_ref().is_some_and(|channel| {
                channel.ready_state()
                    == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
            })
        };
        open(&control) && open(&input)
    })
    .await;
    wait_until(|| presented.load(Ordering::Relaxed) > 0).await;

    let lease = Lease {
        slot: 0,
        generation: 1,
    };
    let input_state = ControllerState {
        buttons: 1,
        ..ControllerState::neutral()
    };
    assert_eq!(
        channels.send_snapshot(lease, 1, input_state).await,
        Err(crate::gamepad::rtc::ChannelError::NoGrant),
        "viewer is gated before explicit host grant"
    );
    let authorized = owner.grant(fence, Instant::now()).await.unwrap();
    wait_until(|| channels.active_lease() == Some(authorized)).await;
    channels
        .send_snapshot(authorized, 1, input_state)
        .await
        .unwrap();

    wait_until(|| host_latest.borrow().is_some()).await;
    let received = host_latest
        .borrow()
        .expect("host observes channel snapshot");
    assert_eq!(
        received.fence, fence,
        "callback binds locally verified full fence"
    );
    assert_eq!(received.snapshot.lease, authorized);
    assert!(
        owner
            .snapshot(received, Instant::now())
            .expect("local owner processes verified input"),
        "only exact local fence + active lease reaches observer"
    );

    owner.revoke(fence).await.unwrap();
    wait_until(|| channels.active_lease().is_none()).await;
    assert_eq!(
        channels.send_snapshot(authorized, 2, input_state).await,
        Err(crate::gamepad::rtc::ChannelError::NoGrant),
        "viewer gate remains closed after revoke"
    );

    owner.disconnect(fence).await.unwrap();
    host.stop().await;
    viewer.stop().await;
    assert!(host_guard.is_closed());
    assert!(view_guard.is_closed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_channel_handoff_refuses_late_and_stopped_attach() {
    let (host_guard, _) = adopted_guards();
    let route = IceRoutePolicy::guarded_udp4(host_guard.clone()).unwrap();
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    let profile = QualityProfile {
        w: 160,
        h: 120,
        fps: 15,
        bitrate_kbps: 300,
    };
    let mut publisher = Publisher::start_with_profile_and_audio_route(
        VideoSource::SyntheticBall,
        profile,
        EngineKind::Software,
        route,
        events,
        None,
    )
    .await
    .expect("guarded publisher");
    publisher
        .create_offer()
        .await
        .expect("offer starts negotiation");
    assert!(
        publisher
            .attach_gamepad_channels(fence(Some(ShareId(2)), Some(LinkId(3))))
            .await
            .is_err(),
        "late attachment remains refused"
    );
    publisher.stop().await;
    assert!(
        matches!(
            publisher
                .attach_gamepad_channels(fence(Some(ShareId(2)), Some(LinkId(3))))
                .await,
            Err(MediaError::Closed)
        ),
        "stopped attachment remains refused"
    );
    assert!(host_guard.is_closed());
}

fn assert_guarded_candidate(candidate: &str) {
    assert!(candidate.contains("typ host"));
    assert!(candidate.contains("127.0.0.1"));
    assert!(
        !candidate.contains("srflx")
            && !candidate.contains("relay")
            && !candidate.contains("prflx")
    );
    validate_private_candidate(candidate, Some(Ipv4Addr::LOCALHOST)).unwrap();
}
