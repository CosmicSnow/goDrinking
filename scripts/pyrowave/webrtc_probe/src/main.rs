//! Metal smoke: real native PyroWave codec through the PRODUCTION guarded
//! [`golive_core::media::pyrowave_stream`] Sender/Receiver (no second or
//! default raw ICE PC, no network side effects — same exact-host loopback
//! guard pair, SDP offer/answer plus validated trickle only).
//!
//! Sends real packed I420 frames from the native Metal encoder and checks
//! decoded planes: fixed 128x128 dims, non-constant luma/chroma per frame,
//! and a changing frame signature across frames (Metal output, not a
//! passthrough). No FPS or performance claim is made.

use golive_core::media::pyrowave_stream::{
    Backend, CodecConfig, Receiver, Sender, StreamEvent,
};
use golive_core::media::{validate_private_candidate, GuardedUdp, IceRoutePolicy};
use golive_platform_macos::pyrowave::backend;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const WIDTH: u32 = 128;
const HEIGHT: u32 = 128;
const FRAME_BUDGET: usize = 1024 * 1024;
const TIMESTAMP_STEP: u32 = 3_000;
const FRAME_COUNT: u32 = 4;

fn codec_config() -> CodecConfig {
    CodecConfig {
        width: WIDTH,
        height: HEIGHT,
        frame_budget_bytes: FRAME_BUDGET,
    }
}

fn adopted_guards() -> (Arc<GuardedUdp>, Arc<GuardedUdp>) {
    let host_sock =
        std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("host bind");
    let view_sock =
        std::net::UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("viewer bind");
    let host_guard = Arc::new(GuardedUdp::from_std(host_sock).expect("host guard"));
    let view_guard = Arc::new(GuardedUdp::from_std(view_sock).expect("viewer guard"));
    let host_addr = host_guard.local_ipv4().expect("host addr");
    let view_addr = view_guard.local_ipv4().expect("view addr");
    host_guard.bind_peer_ip(*view_addr.ip()).expect("bind viewer ip");
    view_guard.bind_peer_ip(*host_addr.ip()).expect("bind host ip");
    (host_guard, view_guard)
}

fn assert_guarded_host_candidate(candidate: &str) {
    if !candidate.contains("typ host") {
        panic!("private path is host-only (redacted mismatch)");
    }
    if !candidate.contains("127.0.0.1") {
        panic!("loopback fixture must stay on 127.0.0.1");
    }
    if candidate.contains("srflx") || candidate.contains("relay") || candidate.contains("prflx") {
        panic!("no STUN-derived candidates on the guarded path");
    }
    validate_private_candidate(candidate, Some(Ipv4Addr::LOCALHOST))
        .expect("exchanged candidate must pass the private grammar");
}

fn fill_packed(frame: &mut [u8], seed: u8) {
    let y_size = WIDTH as usize * HEIGHT as usize;
    let c_size = y_size / 4;
    assert_eq!(frame.len(), y_size + 2 * c_size);
    let (y, rest) = frame.split_at_mut(y_size);
    let (u, v) = rest.split_at_mut(c_size);
    for (index, pixel) in y.iter_mut().enumerate() {
        let x = index % WIDTH as usize;
        let row = index / WIDTH as usize;
        *pixel = 28u8.wrapping_add(((x * 3 + row * 5 + usize::from(seed) * 17) % 190) as u8);
    }
    for (index, pixel) in u.iter_mut().enumerate() {
        *pixel = 50u8.wrapping_add(((index * 3 + usize::from(seed) * 23) % 150) as u8);
    }
    for (index, pixel) in v.iter_mut().enumerate() {
        *pixel = 205u8.wrapping_sub(((index * 5 + usize::from(seed) * 19) % 150) as u8);
    }
}

/// Fixed dims, non-constant planes. Returns the luma sum as the frame signature.
fn check_visible(packed: &[u8]) -> Result<u64, String> {
    let y_size = WIDTH as usize * HEIGHT as usize;
    let c_size = y_size / 4;
    if packed.len() != y_size + 2 * c_size {
        return Err("decoded packed I420 size does not match 128x128".into());
    }
    let (y, rest) = packed.split_at(y_size);
    let (u, v) = rest.split_at(c_size);
    if ![y, u, v]
        .iter()
        .all(|plane| plane.iter().any(|pixel| *pixel != plane[0]))
    {
        return Err("decoded frame has a constant I420 plane".into());
    }
    Ok(y.iter().map(|pixel| u64::from(*pixel)).sum())
}

async fn run() -> Result<(), String> {
    let factories: Backend = backend();
    let (host_guard, view_guard) = adopted_guards();
    let host_route =
        IceRoutePolicy::guarded_udp4(host_guard.clone()).map_err(|_| "host route failed")?;
    let view_route =
        IceRoutePolicy::guarded_udp4(view_guard.clone()).map_err(|_| "viewer route failed")?;
    let (sender_events, mut sender_rx) = mpsc::unbounded_channel::<StreamEvent>();
    let (receiver_events, mut receiver_rx) = mpsc::unbounded_channel::<StreamEvent>();
    let mut sender = Sender::start(
        host_route,
        factories,
        codec_config(),
        TIMESTAMP_STEP,
        sender_events,
    )
    .await
    .map_err(|error| format!("sender start failed: {error}"))?;
    let mut receiver = Receiver::start(view_route, factories, codec_config(), receiver_events)
        .await
        .map_err(|error| format!("receiver start failed: {error}"))?;

    let offer = sender
        .offer()
        .await
        .map_err(|error| format!("offer failed: {error}"))?;
    if !offer.contains("x-godrinking-pyrowave/90000") {
        return Err("offer did not advertise the explicit private MIME/payload 124".into());
    }
    if offer.contains("42e01f") {
        return Err("proto offer must carry no H264 line".into());
    }
    let answer = receiver
        .answer(&offer)
        .await
        .map_err(|error| format!("answer failed: {error}"))?;
    if !answer.contains("x-godrinking-pyrowave/90000") {
        return Err("answer did not activate the private MIME".into());
    }
    sender
        .set_remote_answer(&answer)
        .await
        .map_err(|error| format!("answer apply failed: {error}"))?;

    // Validated trickle only, until ICE connects (bounded).
    let mut pending_to_receiver: Vec<String> = Vec::new();
    let mut pending_to_sender: Vec<String> = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !(sender.is_connected() && receiver.is_connected()) {
            while let Ok(event) = sender_rx.try_recv() {
                if let StreamEvent::LocalCandidate(candidate) = event {
                    assert_guarded_host_candidate(&candidate);
                    pending_to_receiver.push(candidate);
                }
            }
            while let Ok(event) = receiver_rx.try_recv() {
                if let StreamEvent::LocalCandidate(candidate) = event {
                    assert_guarded_host_candidate(&candidate);
                    pending_to_sender.push(candidate);
                }
            }
            let mut still_pending = Vec::new();
            for candidate in pending_to_receiver.drain(..) {
                if receiver.add_remote_candidate(&candidate).await.is_err() {
                    still_pending.push(candidate);
                }
            }
            pending_to_receiver = still_pending;
            let mut still_pending = Vec::new();
            for candidate in pending_to_sender.drain(..) {
                if sender.add_remote_candidate(&candidate).await.is_err() {
                    still_pending.push(candidate);
                }
            }
            pending_to_sender = still_pending;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "ICE never connected over guarded loopback")?;
    if host_guard.authorized_port_count() != 1 || view_guard.authorized_port_count() != 1 {
        return Err("exactly one validated trickle port per guard required".into());
    }

    // Real Metal frames: changing non-constant packed I420, checked on decode.
    let plane_len = WIDTH as usize * HEIGHT as usize * 3 / 2;
    let mut previous_signature = None;
    tokio::time::timeout(Duration::from_secs(30), async {
        for frame_number in 0..FRAME_COUNT {
            let mut source = vec![0u8; plane_len];
            fill_packed(&mut source, frame_number as u8);
            let mut sent = false;
            for _ in 0..200 {
                match sender.send_frame(&source) {
                    Ok(()) => {
                        sent = true;
                        break;
                    }
                    Err(golive_core::media::pyrowave_stream::StreamError::Backpressure) => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(error) => return Err(format!("send frame failed: {error}")),
                }
            }
            if !sent {
                return Err("frame inbox never drained".into());
            }
            let decoded = tokio::time::timeout(Duration::from_secs(5), receiver.recv_frame())
                .await
                 .map_err(|_| "decoded frame timed out".to_owned())?
                .ok_or_else(|| "receiver stream closed".to_string())?;
            if decoded.width != WIDTH || decoded.height != HEIGHT {
                return Err("decoded dims drifted from the fixed config".into());
            }
            let signature = check_visible(&decoded.data)?;
            if previous_signature == Some(signature) {
                return Err(format!(
                    "decoded output did not change at frame {frame_number}"
                ));
            }
            previous_signature = Some(signature);
            println!(
                "frame={} decoded_bytes={} y_sum={}",
                frame_number,
                decoded.data.len(),
                signature
            );
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "probe exceeded 30-second frame bound".to_owned())??;

    sender.stop().await;
    receiver.stop().await;
    if !host_guard.is_closed() || !view_guard.is_closed() {
        return Err("guards must close with the session".into());
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    match run().await {
        Ok(()) => println!(
            "PASS: {FRAME_COUNT} real Metal I420 frames traversed guarded private RTP and decoded; no FPS/performance claim"
        ),
        Err(error) => {
            eprintln!("FAIL: {error}");
            std::process::exit(1);
        }
    }
}
