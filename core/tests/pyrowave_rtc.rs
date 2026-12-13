use golive_core::pyrowave_rtc::{
    codec_capability, register_codec, PyrowaveReceiver, PyrowaveTrack, PAYLOAD_TYPE_PYROWAVE,
};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::ice::network_type::NetworkType;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

fn api() -> webrtc::api::API {
    let mut media = MediaEngine::default();
    register_codec(&mut media).expect("explicit private MIME registration");
    let mut settings = SettingEngine::default();
    settings.set_network_types(vec![NetworkType::Udp4]);
    settings.set_ip_filter(Box::new(|ip| ip == IpAddr::V4(Ipv4Addr::LOCALHOST)));
    settings.set_include_loopback_candidate(true);
    APIBuilder::default()
        .with_media_engine(media)
        .with_setting_engine(settings)
        .build()
}

async fn exchange_sdp(offerer: &Arc<RTCPeerConnection>, answerer: &Arc<RTCPeerConnection>) {
    let mut offer_gather = offerer.gathering_complete_promise().await;
    let offer = offerer.create_offer(None).await.unwrap();
    offerer.set_local_description(offer).await.unwrap();
    let _ = offer_gather.recv().await;
    let offer = offerer.local_description().await.unwrap();
    assert!(offer
        .sdp
        .contains("a=rtpmap:124 x-godrinking-pyrowave/90000"));
    answerer.set_remote_description(offer).await.unwrap();

    let mut answer_gather = answerer.gathering_complete_promise().await;
    let answer = answerer.create_answer(None).await.unwrap();
    answerer.set_local_description(answer).await.unwrap();
    let _ = answer_gather.recv().await;
    let answer = answerer.local_description().await.unwrap();
    assert!(answer.sdp.contains("x-godrinking-pyrowave/90000"));
    offerer.set_remote_description(answer).await.unwrap();
}

async fn until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if predicate() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition timed out");
}

#[tokio::test]
async fn loopback_private_mime_transports_reassembled_native_packet_fixture() {
    let host_pc = Arc::new(
        api()
            .new_peer_connection(RTCConfiguration {
                ice_servers: vec![],
                ..Default::default()
            })
            .await
            .unwrap(),
    );
    let viewer_pc = Arc::new(
        api()
            .new_peer_connection(RTCConfiguration {
                ice_servers: vec![],
                ..Default::default()
            })
            .await
            .unwrap(),
    );
    let track_codec: RTCRtpCodecCapability = codec_capability();
    let local_track = Arc::new(TrackLocalStaticRTP::new(
        track_codec,
        "pyrowave-native".into(),
        "pyrowave-stream".into(),
    ));
    host_pc.add_track(local_track.clone()).await.unwrap();

    let (frame_tx, frame_rx) = watch::channel(None);
    let receiver = Arc::new(Mutex::new(
        PyrowaveReceiver::new(PAYLOAD_TYPE_PYROWAVE).unwrap(),
    ));
    let callback_receiver = receiver.clone();
    viewer_pc.on_track(Box::new(move |track, _, _| {
        let receiver = callback_receiver.clone();
        let tx = frame_tx.clone();
        Box::pin(async move {
            tokio::spawn(async move {
                while let Ok((packet, _)) = track.read_rtp().await {
                    let mut receiver = receiver.lock().await;
                    if let Ok(Some(frame)) = receiver.push_rtp(&packet, Instant::now()) {
                        tx.send_replace(Some(frame));
                    }
                }
            });
        })
    }));

    exchange_sdp(&host_pc, &viewer_pc).await;
    let sender = PyrowaveTrack::new(local_track);
    let fixture = vec![0x5a; 2_500];
    let packets: [&[u8]; 1] = [&fixture];
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match sender.write_frame(90_000, 3_000, &packets).await {
                Ok(count) => {
                    assert!(count > 1);
                    break;
                }
                Err(golive_core::pyrowave_rtc::Error::RtpWrite) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("RTP send failed: {error:?}"),
            }
        }
    })
    .await
    .expect("frame sent");
    until(|| frame_rx.borrow().is_some()).await;
    let received = frame_rx.borrow().as_ref().unwrap().clone();
    assert_eq!(received.timestamp, 90_000);
    assert_eq!(received.packets, vec![fixture]);
    assert!(receiver.lock().await.latest().is_some());

    viewer_pc.close().await.unwrap();
    host_pc.close().await.unwrap();
}
