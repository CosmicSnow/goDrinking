//! Reusable WebRTC DataChannel transport primitives for gamepad messages.
//!
//! This module does not create PeerConnections, perform signaling, or inject
//! input. Host channels must be attached before offer creation. The exact
//! verified `Fence` is supplied by the locally owned connection and never
//! comes from the wire.

use super::wire::{self, CodecError, Control, Snapshot};
use super::{ControllerState, Lease};
use crate::owner::Fence;
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{watch, Mutex as AsyncMutex};
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;

pub const CONTROL_LABEL: &str = "golive.gamepad.control.v1";
pub const INPUT_LABEL: &str = "golive.gamepad.input.v1";
pub const MAX_BUFFERED_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelError {
    Closed,
    NotOpen,
    Duplicate,
    UnknownLabel,
    NoGrant,
    LeaseMismatch,
    Backpressure,
    Codec(CodecError),
    WebRtc,
}

impl From<CodecError> for ChannelError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostSnapshot {
    /// Identity comes from the host callback closure, not the packet.
    pub fence: Fence,
    pub snapshot: Snapshot,
}

#[derive(Default)]
struct HostAuthorization {
    lease: Option<Lease>,
    last_sequence: Option<u64>,
}

/// Host-side pair. Call before creating the offer. The single latest-state
/// receiver is bounded by construction; replacements drop stale queued input.
pub struct HostChannels {
    fence: Fence,
    control: Arc<RTCDataChannel>,
    input: Arc<RTCDataChannel>,
    active: Arc<Mutex<HostAuthorization>>,
    control_ops: AsyncMutex<()>,
    closed: Arc<AtomicBool>,
    latest_tx: watch::Sender<Option<HostSnapshot>>,
    latest: watch::Receiver<Option<HostSnapshot>>,
}

impl HostChannels {
    pub async fn attach(pc: &Arc<RTCPeerConnection>, fence: Fence) -> Result<Self, ChannelError> {
        let control = pc
            .create_data_channel(
                CONTROL_LABEL,
                Some(RTCDataChannelInit {
                    ordered: Some(true),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|_| ChannelError::WebRtc)?;
        let input = pc
            .create_data_channel(
                INPUT_LABEL,
                Some(RTCDataChannelInit {
                    ordered: Some(false),
                    max_retransmits: Some(0),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|_| ChannelError::WebRtc)?;

        let active = Arc::new(Mutex::new(HostAuthorization::default()));
        let closed = Arc::new(AtomicBool::new(false));
        let (latest_tx, latest) = watch::channel(None);
        let callback_active = active.clone();
        let callback_closed = closed.clone();
        let callback_fence = fence;
        let callback_latest = latest_tx.clone();
        input.on_message(Box::new(move |message| {
            let active = callback_active.clone();
            let closed = callback_closed.clone();
            let tx = callback_latest.clone();
            Box::pin(async move {
                if closed.load(Ordering::Acquire) || message.is_string {
                    return;
                }
                let Ok(snapshot) = wire::decode_snapshot(&message.data) else {
                    return;
                };
                let Ok(mut active) = active.lock() else {
                    return;
                };
                if closed.load(Ordering::Acquire)
                    || active.lease != Some(snapshot.lease)
                    || active
                        .last_sequence
                        .is_some_and(|last| snapshot.sequence <= last)
                {
                    return;
                }
                active.last_sequence = Some(snapshot.sequence);
                tx.send_replace(Some(HostSnapshot {
                    fence: callback_fence,
                    snapshot,
                }));
            })
        }));

        let close_state = closed.clone();
        let close_active = active.clone();
        let close_latest = latest_tx.clone();
        control.on_close(Box::new(move || {
            let close_state = close_state.clone();
            let close_active = close_active.clone();
            let close_latest = close_latest.clone();
            Box::pin(async move {
                close_state.store(true, Ordering::Release);
                if let Ok(mut active) = close_active.lock() {
                    active.lease = None;
                    active.last_sequence = None;
                }
                close_latest.send_replace(None);
            })
        }));
        let close_state = closed.clone();
        let close_active = active.clone();
        let close_latest = latest_tx.clone();
        input.on_close(Box::new(move || {
            let close_state = close_state.clone();
            let close_active = close_active.clone();
            let close_latest = close_latest.clone();
            Box::pin(async move {
                close_state.store(true, Ordering::Release);
                if let Ok(mut active) = close_active.lock() {
                    active.lease = None;
                    active.last_sequence = None;
                }
                close_latest.send_replace(None);
            })
        }));

        Ok(Self {
            fence,
            control,
            input,
            active,
            control_ops: AsyncMutex::new(()),
            closed,
            latest_tx,
            latest,
        })
    }

    pub fn fence(&self) -> Fence {
        self.fence
    }

    pub fn latest(&self) -> watch::Receiver<Option<HostSnapshot>> {
        self.latest.clone()
    }

    /// Set active lease before sending; on send failure roll it back. This
    /// locally gates racing/queued input independent of control-channel order.
    pub async fn grant(&self, lease: Lease) -> Result<(), ChannelError> {
        let frame = wire::encode_grant(lease)?;
        let _op = self.control_ops.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(ChannelError::Closed);
        }
        if let Err(error) = self.ensure_open(&self.control) {
            self.clear_authorization();
            return Err(error);
        }
        {
            let mut active = self.active.lock().map_err(|_| ChannelError::Closed)?;
            if active.lease.is_some() {
                return Err(ChannelError::LeaseMismatch);
            }
            active.lease = Some(lease);
            active.last_sequence = None;
            self.latest_tx.send_replace(None);
        }
        if self.control.buffered_amount().await > MAX_BUFFERED_BYTES
            || self
                .control
                .send(&Bytes::copy_from_slice(&frame))
                .await
                .is_err()
        {
            self.clear_authorization_if(lease);
            return Err(ChannelError::Backpressure);
        }
        Ok(())
    }

    /// Revoke locally first so packets already queued in SCTP cannot be applied.
    pub async fn revoke(&self, lease: Lease) -> Result<(), ChannelError> {
        let _op = self.control_ops.lock().await;
        {
            let mut active = self.active.lock().map_err(|_| ChannelError::Closed)?;
            if active.lease != Some(lease) {
                return Err(ChannelError::LeaseMismatch);
            }
            active.lease = None;
            active.last_sequence = None;
            self.latest_tx.send_replace(None);
        }
        self.ensure_open(&self.control)?;
        let frame = wire::encode_revoke(lease)?;
        if self.control.buffered_amount().await > MAX_BUFFERED_BYTES
            || self
                .control
                .send(&Bytes::copy_from_slice(&frame))
                .await
                .is_err()
        {
            return Err(ChannelError::Backpressure);
        }
        Ok(())
    }

    fn ensure_open(&self, channel: &RTCDataChannel) -> Result<(), ChannelError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ChannelError::Closed);
        }
        if channel.ready_state()
            != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
        {
            return Err(ChannelError::NotOpen);
        }
        Ok(())
    }

    fn clear_authorization(&self) {
        if let Ok(mut active) = self.active.lock() {
            active.lease = None;
            active.last_sequence = None;
        }
        self.latest_tx.send_replace(None);
    }

    fn clear_authorization_if(&self, lease: Lease) {
        if let Ok(mut active) = self.active.lock() {
            if active.lease == Some(lease) {
                active.lease = None;
                active.last_sequence = None;
                self.latest_tx.send_replace(None);
            }
        }
    }

    /// Close locally first, then close both RTC channels. Callbacks already
    /// holding authorization serialize through the same short state lock.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.clear_authorization();
        let _op = self.control_ops.lock().await;
        let _ = self.control.close().await;
        let _ = self.input.close().await;
    }

    pub fn input_is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self.input.ready_state()
                == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
    }
}

impl Drop for HostChannels {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.clear_authorization();
    }
}

/// Viewer-side channels are accepted only once and only under the exact labels.
pub struct ViewerChannels {
    control: watch::Receiver<Option<Arc<RTCDataChannel>>>,
    input: watch::Receiver<Option<Arc<RTCDataChannel>>>,
    // Short synchronous critical sections make Drop able to clear the grant
    // atomically without spawning cleanup work.
    active: Arc<Mutex<Option<Lease>>>,
    grants: watch::Receiver<Option<Lease>>,
    closed: Arc<AtomicBool>,
}

impl ViewerChannels {
    pub fn attach(pc: &Arc<RTCPeerConnection>) -> Self {
        let (control_tx, control) = watch::channel(None);
        let (input_tx, input) = watch::channel(None);
        let (grant_tx, grants) = watch::channel(None);
        let seen = Arc::new(AtomicU8::new(0));
        let active = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let callback_seen = seen.clone();
        let callback_active = active.clone();
        let callback_closed = closed.clone();
        pc.on_data_channel(Box::new(move |channel| {
            let seen = callback_seen.clone();
            let active = callback_active.clone();
            let closed = callback_closed.clone();
            let control_tx = control_tx.clone();
            let input_tx = input_tx.clone();
            let grant_tx = grant_tx.clone();
            Box::pin(async move {
                let (bit, tx) = match channel.label() {
                    CONTROL_LABEL => (1, control_tx),
                    INPUT_LABEL => (2, input_tx),
                    _ => {
                        let _ = channel.close().await;
                        return;
                    }
                };
                if seen.fetch_or(bit, Ordering::AcqRel) & bit != 0 {
                    let _ = channel.close().await;
                    return;
                }
                if channel.label() == CONTROL_LABEL {
                    let updates = grant_tx.clone();
                    let callback_active = active.clone();
                    let callback_closed = closed.clone();
                    channel.on_message(Box::new(move |message| {
                        let updates = updates.clone();
                        let active = callback_active.clone();
                        let closed = callback_closed.clone();
                        Box::pin(async move {
                            if closed.load(Ordering::Acquire) || message.is_string {
                                return;
                            }
                            let Ok(control) = wire::decode_control(&message.data) else {
                                return;
                            };
                            if closed.load(Ordering::Acquire) {
                                return;
                            }
                            if let Ok(mut active) = active.lock() {
                                match control {
                                    Control::Grant(lease) if active.is_none() => {
                                        *active = Some(lease)
                                    }
                                    Control::Grant(lease) if *active == Some(lease) => {}
                                    Control::Grant(_) => {
                                        *active = None;
                                        closed.store(true, Ordering::Release);
                                    }
                                    Control::Revoke(lease) if *active == Some(lease) => {
                                        *active = None
                                    }
                                    Control::Revoke(_) => {}
                                }
                                updates.send_replace(*active);
                            }
                        })
                    }));
                }
                let close_active = active.clone();
                let close_state = closed.clone();
                channel.on_close(Box::new(move || {
                    close_state.store(true, Ordering::Release);
                    if let Ok(mut active) = close_active.lock() {
                        *active = None;
                        grant_tx.send_replace(None);
                    }
                    Box::pin(async {})
                }));
                tx.send_replace(Some(channel));
            })
        }));
        Self {
            control,
            input,
            active,
            grants,
            closed,
        }
    }

    pub fn grants(&self) -> watch::Receiver<Option<Lease>> {
        self.grants.clone()
    }

    pub async fn send_snapshot(
        &self,
        lease: Lease,
        sequence: u64,
        state: ControllerState,
    ) -> Result<(), ChannelError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ChannelError::Closed);
        }
        if self
            .active
            .lock()
            .map_err(|_| ChannelError::Closed)?
            .as_ref()
            != Some(&lease)
        {
            return Err(ChannelError::NoGrant);
        }
        let channel = self.input.borrow().clone().ok_or(ChannelError::NotOpen)?;
        if channel.ready_state()
            != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
        {
            return Err(ChannelError::NotOpen);
        }
        if channel.buffered_amount().await > MAX_BUFFERED_BYTES {
            return Err(ChannelError::Backpressure);
        }
        if self.closed.load(Ordering::Acquire) || self.active_lease() != Some(lease) {
            return Err(ChannelError::Closed);
        }
        let frame = wire::encode_snapshot(lease, sequence, state)?;
        channel
            .send(&Bytes::copy_from_slice(&frame))
            .await
            .map_err(|_| ChannelError::Closed)?;
        Ok(())
    }

    pub fn control_channel(&self) -> watch::Receiver<Option<Arc<RTCDataChannel>>> {
        self.control.clone()
    }

    pub fn input_channel(&self) -> watch::Receiver<Option<Arc<RTCDataChannel>>> {
        self.input.clone()
    }

    pub fn active_lease(&self) -> Option<Lease> {
        self.active.lock().ok().and_then(|active| *active)
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut active) = self.active.lock() {
            *active = None;
        }
        let control = self.control.borrow().clone();
        let input = self.input.borrow().clone();
        if let Some(channel) = control {
            let _ = channel.close().await;
        }
        if let Some(channel) = input {
            let _ = channel.close().await;
        }
    }
}

impl Drop for ViewerChannels {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut active) = self.active.lock() {
            *active = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::{Action, GamepadControllers};
    use crate::ids::{AttemptId, LinkId, SessionId, ShareId};
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};
    use webrtc::api::setting_engine::SettingEngine;
    use webrtc::api::APIBuilder;
    use webrtc::ice::network_type::NetworkType;
    use webrtc::peer_connection::configuration::RTCConfiguration;

    async fn peer() -> Arc<RTCPeerConnection> {
        let mut settings = SettingEngine::default();
        settings.set_network_types(vec![NetworkType::Udp4]);
        settings.set_ip_filter(Box::new(|ip| ip == IpAddr::V4(Ipv4Addr::LOCALHOST)));
        settings.set_include_loopback_candidate(true);
        let api = APIBuilder::default().with_setting_engine(settings).build();
        Arc::new(
            api.new_peer_connection(RTCConfiguration {
                ice_servers: vec![],
                ..Default::default()
            })
            .await
            .expect("local peer"),
        )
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
    async fn loopback_channels_grant_snapshot_revoke_and_drop_stale_packets() {
        let host_pc = peer().await;
        let viewer_pc = peer().await;
        let fence = Fence {
            session: SessionId(1),
            share: Some(ShareId(2)),
            link: Some(LinkId(3)),
            attempt: AttemptId(1),
        };
        let host = HostChannels::attach(&host_pc, fence).await.unwrap();
        assert_eq!(host.input.max_retransmits(), Some(0));
        let viewer = ViewerChannels::attach(&viewer_pc);
        exchange_local_sdp(&host_pc, &viewer_pc).await.unwrap();

        until(|| host.input_is_open()).await;
        until(|| {
            viewer.control.borrow().as_ref().is_some_and(|channel| {
                channel.ready_state()
                    == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
            }) && viewer.input.borrow().as_ref().is_some_and(|channel| {
                channel.ready_state()
                    == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
            })
        })
        .await;

        let mut manager = GamepadControllers::default();
        let lease = manager.grant(fence, Instant::now()).unwrap();
        assert_eq!(
            host.grant(Lease {
                slot: 4,
                generation: lease.generation
            })
            .await,
            Err(ChannelError::Codec(CodecError::InvalidLease))
        );
        host.grant(lease).await.unwrap();
        until(|| viewer.active_lease() == Some(lease)).await;
        let latest = host.latest();

        viewer
            .send_snapshot(
                lease,
                1,
                ControllerState {
                    buttons: 1,
                    ..ControllerState::neutral()
                },
            )
            .await
            .unwrap();
        until(|| latest.borrow().is_some()).await;
        let accepted = latest.borrow().expect("host callback receives snapshot");
        assert_eq!(accepted.fence, fence);
        assert_eq!(accepted.snapshot.lease, lease);
        assert_eq!(
            manager.snapshot(
                accepted.fence,
                accepted.snapshot.lease,
                accepted.snapshot.sequence,
                accepted.snapshot.state,
                Instant::now()
            ),
            Some(Action::Apply {
                lease,
                state: accepted.snapshot.state
            })
        );

        viewer
            .send_snapshot(
                lease,
                3,
                ControllerState {
                    buttons: 3,
                    ..ControllerState::neutral()
                },
            )
            .await
            .unwrap();
        until(|| {
            latest
                .borrow()
                .is_some_and(|event| event.snapshot.sequence == 3)
        })
        .await;
        viewer
            .send_snapshot(
                lease,
                2,
                ControllerState {
                    buttons: 2,
                    ..ControllerState::neutral()
                },
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(latest.borrow().unwrap().snapshot.sequence, 3);

        manager.revoke(fence).unwrap();
        host.revoke(lease).await.unwrap();
        until(|| viewer.active_lease().is_none()).await;
        let stale = wire::encode_snapshot(lease, 2, ControllerState::neutral()).unwrap();
        viewer
            .input
            .borrow()
            .as_ref()
            .unwrap()
            .send(&Bytes::copy_from_slice(&stale))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(latest.borrow().is_none());
        assert_eq!(
            manager.snapshot(fence, lease, 2, ControllerState::neutral(), Instant::now()),
            None
        );

        let next_lease = Lease {
            slot: lease.slot,
            generation: lease.generation + 1,
        };
        host.control
            .send(&Bytes::copy_from_slice(
                &wire::encode_grant(next_lease).unwrap(),
            ))
            .await
            .unwrap();
        until(|| viewer.active_lease() == Some(next_lease)).await;
        let conflicting = Lease {
            slot: lease.slot + 1,
            generation: next_lease.generation + 1,
        };
        host.control
            .send(&Bytes::copy_from_slice(
                &wire::encode_grant(conflicting).unwrap(),
            ))
            .await
            .unwrap();
        until(|| viewer.closed.load(Ordering::Acquire)).await;
        assert_eq!(viewer.active_lease(), None);
        assert_eq!(
            viewer
                .send_snapshot(next_lease, 1, ControllerState::neutral())
                .await,
            Err(ChannelError::Closed)
        );

        host.close().await;
        assert!(latest.borrow().is_none());
        assert_eq!(host.grant(lease).await, Err(ChannelError::Closed));
        assert!(matches!(
            viewer
                .send_snapshot(lease, 3, ControllerState::neutral())
                .await,
            Err(ChannelError::Closed | ChannelError::NoGrant)
        ));
        assert!(
            host_pc.connection_state()
                != webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::Closed
        );

        viewer_pc.close().await.unwrap();
        host_pc.close().await.unwrap();
        until(|| !host.input_is_open()).await;
    }

    #[tokio::test]
    async fn dropping_host_handle_clears_retained_latest_receiver() {
        let pc = peer().await;
        let fence = Fence {
            session: SessionId(9),
            share: Some(ShareId(8)),
            link: Some(LinkId(7)),
            attempt: AttemptId(6),
        };
        let host = HostChannels::attach(&pc, fence).await.unwrap();
        let latest = host.latest();
        drop(host);
        assert!(latest.borrow().is_none());
        assert!(
            pc.connection_state()
                != webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::Closed
        );
        pc.close().await.unwrap();
    }
}

/// Complete the data-channel-only local SDP exchange after both peers have
/// gathered candidates. Exposed for deterministic loopback integration tests.
#[cfg(test)]
pub(crate) async fn exchange_local_sdp(
    offerer: &Arc<RTCPeerConnection>,
    answerer: &Arc<RTCPeerConnection>,
) -> Result<(), ChannelError> {
    let mut offer_gather = offerer.gathering_complete_promise().await;
    let offer = offerer
        .create_offer(None)
        .await
        .map_err(|_| ChannelError::WebRtc)?;
    offerer
        .set_local_description(offer)
        .await
        .map_err(|_| ChannelError::WebRtc)?;
    let _ = offer_gather.recv().await;
    let local_offer = offerer
        .local_description()
        .await
        .ok_or(ChannelError::WebRtc)?;
    answerer
        .set_remote_description(local_offer)
        .await
        .map_err(|_| ChannelError::WebRtc)?;

    let mut answer_gather = answerer.gathering_complete_promise().await;
    let answer = answerer
        .create_answer(None)
        .await
        .map_err(|_| ChannelError::WebRtc)?;
    answerer
        .set_local_description(answer)
        .await
        .map_err(|_| ChannelError::WebRtc)?;
    let _ = answer_gather.recv().await;
    let local_answer = answerer
        .local_description()
        .await
        .ok_or(ChannelError::WebRtc)?;
    offerer
        .set_remote_description(local_answer)
        .await
        .map_err(|_| ChannelError::WebRtc)?;
    Ok(())
}
