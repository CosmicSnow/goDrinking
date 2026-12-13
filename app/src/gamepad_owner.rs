//! App-side, single-share owner for core's guarded gamepad session.
//!
//! This file is deliberately not exported or wired into the app. Future
//! wiring must create the owner for an H.264 private share before offer
//! creation, register each locally attested `HostChannels` with its exact
//! `Fence`, and stop it as part of that share's teardown. Registration transfers
//! the owned channel; the caller must attest the exact fence is still current
//! immediately before calling `register`.
//!
//! The session, current-thread Tokio runtime, synchronous sink calls, reset,
//! and sink destruction all live on one dedicated thread. Callers communicate
//! through a bounded command channel and await async acknowledgements; neither
//! the media pump nor a shared Tokio executor waits for a sink acknowledgement.
//! A native sink/FFI call that hangs cannot be cancelled: timeout poisons the
//! owner and prevents further accepted work, but cleanup happens only after
//! that call returns.

use golive_core::gamepad::rtc::HostChannels;
use golive_core::gamepad::session::{ActionSink, GamepadSession, SessionError, WatcherChannel};
use golive_core::gamepad::Lease;
use golive_core::owner::Fence;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

const COMMAND_CAPACITY: usize = 8;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const OWNER_TICK: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerError {
    Stopped,
    QueueFull,
    Timeout,
    RuntimeUnavailable,
    InvalidFence,
    DuplicateFence,
    Full,
    SessionFailure,
}

enum Command {
    Register {
        channels: Arc<dyn WatcherChannel + Sync>,
        ack: oneshot::Sender<Result<(), OwnerError>>,
    },
    Grant {
        fence: Fence,
        ack: oneshot::Sender<Result<Lease, OwnerError>>,
    },
    Revoke {
        fence: Fence,
        ack: oneshot::Sender<Result<(), OwnerError>>,
    },
    Remove {
        fence: Fence,
        ack: oneshot::Sender<Result<(), OwnerError>>,
    },
    /// Authoritative read-only lease check for UI snapshots. Never mutates.
    HasLease {
        fence: Fence,
        ack: oneshot::Sender<bool>,
    },
    Stop {
        ack: Option<oneshot::Sender<()>>,
    },
}

/// Async facade. Dropping it closes the owner to new work and requests cleanup.
pub struct GamepadOwner {
    sender: mpsc::Sender<Command>,
    stopped: Arc<AtomicBool>,
    worker: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl GamepadOwner {
    /// Construct the sink on the owner thread, then move the core session and
    /// its runtime there. `make_sink` must be quick and must not touch UI or
    /// Tokio state from the caller's thread.
    pub async fn start_with<S, F>(make_sink: F) -> Result<Self, OwnerError>
    where
        S: ActionSink + Send + 'static,
        F: FnOnce() -> S + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = Arc::clone(&stopped);
        let (ready_tx, ready_rx) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("golive-gamepad-owner".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        let _ = ready_tx.send(Err(OwnerError::RuntimeUnavailable));
                        return;
                    }
                };
                let sink = make_sink();
                let _ = ready_tx.send(Ok(()));
                runtime.block_on(owner_loop(
                    GamepadSession::new(sink),
                    receiver,
                    worker_stopped,
                ));
                // Session reset and all sink actions have completed before
                // dropping sink/runtime, on this same dedicated thread.
            })
            .map_err(|_| OwnerError::Stopped)?;

        match tokio::time::timeout(COMMAND_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(Self {
                sender,
                stopped,
                worker: std::sync::Mutex::new(Some(worker)),
            }),
            Ok(Ok(Err(error))) => {
                let _ = worker.join();
                Err(error)
            }
            Ok(Err(_)) => {
                let _ = worker.join();
                Err(OwnerError::Stopped)
            }
            Err(_) => {
                stopped.store(true, Ordering::Release);
                drop(worker);
                Err(OwnerError::Timeout)
            }
        }
    }

    /// Register a channel already bound by the caller to a locally verified,
    /// active watcher. This performs no implicit grant.
    pub async fn register(&self, channels: HostChannels) -> Result<(), OwnerError> {
        self.register_channel(channels).await
    }

    /// Generic boundary used by tests; production app wiring should prefer
    /// `register(HostChannels)` to preserve the locally attested source.
    async fn register_channel<C: WatcherChannel + Sync + 'static>(
        &self,
        channels: C,
    ) -> Result<(), OwnerError> {
        let fence = channels.fence();
        if fence.share.is_none() || fence.link.is_none() {
            return Err(OwnerError::InvalidFence);
        }
        let (ack, response) = oneshot::channel();
        self.enqueue(Command::Register {
            channels: Arc::new(channels),
            ack,
        })?;
        self.await_response(response).await?
    }

    /// Explicit host action. No grant is issued by registration or snapshots.
    pub async fn grant(&self, fence: Fence) -> Result<Lease, OwnerError> {
        let (ack, response) = oneshot::channel();
        self.enqueue(Command::Grant { fence, ack })?;
        self.await_response(response).await?
    }

    pub async fn revoke(&self, fence: Fence) -> Result<(), OwnerError> {
        let (ack, response) = oneshot::channel();
        self.enqueue(Command::Revoke { fence, ack })?;
        self.await_response(response).await?
    }

    /// Remove an exact registration (and revoke it if it currently has a
    /// lease). A stale fence cannot remove a replacement watcher.
    pub async fn remove(&self, fence: Fence) -> Result<(), OwnerError> {
        let (ack, response) = oneshot::channel();
        self.enqueue(Command::Remove { fence, ack })?;
        self.await_response(response).await?
    }

    /// Authoritative read-only check: true only while the exact fence holds
    /// an active lease. Never grants, revokes, or creates registrations; a
    /// stopped owner reports `Stopped` so snapshots fail closed.
    pub async fn has_lease(&self, fence: Fence) -> Result<bool, OwnerError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(OwnerError::Stopped);
        }
        let (ack, response) = oneshot::channel();
        self.enqueue(Command::HasLease { fence, ack })?;
        match tokio::time::timeout(COMMAND_TIMEOUT, response).await {
            Ok(Ok(granted)) => Ok(granted),
            Ok(Err(_)) => Err(OwnerError::Stopped),
            Err(_) => {
                self.stopped.store(true, Ordering::Release);
                let _ = self.sender.try_send(Command::Stop { ack: None });
                Err(OwnerError::Timeout)
            }
        }
    }

    /// Request reset and wait a bounded interval. If the interval expires, the
    /// owner is poisoned; no further command or snapshot is accepted. Takes
    /// `&self` so shared owners (e.g. behind `Arc`) can stop without an
    /// exclusive borrow; the worker handle itself is taken under a short
    /// std lock.
    pub async fn stop(&self) -> Result<(), OwnerError> {
        if self
            .worker
            .lock()
            .map(|worker| worker.is_none())
            .unwrap_or(true)
        {
            return Ok(());
        }
        self.stopped.store(true, Ordering::Release);
        let (ack, response) = oneshot::channel();
        match self.sender.try_send(Command::Stop { ack: Some(ack) }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => return Err(OwnerError::QueueFull),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(OwnerError::Stopped),
        }
        match tokio::time::timeout(COMMAND_TIMEOUT, response).await {
            Ok(Ok(())) => {
                if let Some(worker) = self.worker.lock().ok().and_then(|mut w| w.take()) {
                    let _ = worker.join();
                }
                Ok(())
            }
            Ok(Err(_)) => {
                if let Some(worker) = self.worker.lock().ok().and_then(|mut w| w.take()) {
                    let _ = worker.join();
                }
                Ok(())
            }
            Err(_) => Err(OwnerError::Timeout),
        }
    }

    fn enqueue(&self, command: Command) -> Result<(), OwnerError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(OwnerError::Stopped);
        }
        self.sender.try_send(command).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => OwnerError::QueueFull,
            mpsc::error::TrySendError::Closed(_) => OwnerError::Stopped,
        })
    }

    async fn await_response<T>(
        &self,
        response: oneshot::Receiver<Result<T, OwnerError>>,
    ) -> Result<Result<T, OwnerError>, OwnerError> {
        match tokio::time::timeout(COMMAND_TIMEOUT, response).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err(OwnerError::Stopped),
            Err(_) => {
                // A timed-out command may be in progress. Poisoning prevents
                // queued later actions and makes the owner reset once current
                // control/backend work returns.
                self.stopped.store(true, Ordering::Release);
                let _ = self.sender.try_send(Command::Stop { ack: None });
                Err(OwnerError::Timeout)
            }
        }
    }
}

impl Drop for GamepadOwner {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.sender.try_send(Command::Stop { ack: None });
        // Never block an arbitrary caller/destructor on a possibly hung native
        // backend. The worker owns cleanup and exits when that call returns.
        let _ = self.worker.lock().map(|mut worker| worker.take());
    }
}

struct Watcher {
    fence: Fence,
    channel: Arc<dyn WatcherChannel + Sync>,
    latest: watch::Receiver<Option<golive_core::gamepad::rtc::HostSnapshot>>,
    /// True once the input channel was observed open. The scan backstop only
    /// retires a watcher after it was up: a registration whose input never
    /// opened is still negotiating (offer pre-answer) and is owned by the
    /// explicit teardown paths (remove/stop/reset), never by the scan.
    ever_open: bool,
}

struct ErasedChannel(Arc<dyn WatcherChannel + Sync>);

#[async_trait::async_trait]
impl WatcherChannel for ErasedChannel {
    fn fence(&self) -> Fence {
        self.0.fence()
    }
    fn input_is_open(&self) -> bool {
        self.0.input_is_open()
    }
    fn latest(&self) -> watch::Receiver<Option<golive_core::gamepad::rtc::HostSnapshot>> {
        self.0.latest()
    }
    async fn grant(&self, lease: Lease) -> Result<(), golive_core::gamepad::rtc::ChannelError> {
        self.0.grant(lease).await
    }
    async fn revoke(&self, lease: Lease) -> Result<(), golive_core::gamepad::rtc::ChannelError> {
        self.0.revoke(lease).await
    }
}

async fn owner_loop<S: ActionSink>(
    mut session: GamepadSession<S>,
    mut receiver: mpsc::Receiver<Command>,
    stopped: Arc<AtomicBool>,
) {
    let mut watchers: Vec<Watcher> = Vec::with_capacity(golive_core::gamepad::MAX_CONTROLLERS);
    // Exact replay protection is a bounded recent window. Fences are opaque;
    // no ordering is inferred and old retired IDs are eventually forgotten.
    let mut retired_fences = VecDeque::with_capacity(golive_core::gamepad::MAX_CONTROLLERS);
    // Exact-fence active leases, tracked alongside the session mutations in
    // this same loop so read-only snapshots stay authoritative without
    // touching core. Every arm that can end a lease removes the fence; only
    // a successful grant inserts it. Bounded: at most MAX_CONTROLLERS.
    let mut granted: Vec<Fence> = Vec::new();
    let mut interval = tokio::time::interval(OWNER_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if stopped.load(Ordering::Acquire) {
            break;
        }
        tokio::select! {
            _ = interval.tick() => {
                if stopped.load(Ordering::Acquire) { break; }
                scan_latest(
                    &mut session,
                    &mut watchers,
                    &mut retired_fences,
                    &mut granted,
                    &stopped,
                )
                .await;
                if !stopped.load(Ordering::Acquire) {
                    let _ = session.tick(Instant::now());
                    retire_missing(&session, &mut watchers, &mut retired_fences, &mut granted);
                }
            }
            command = receiver.recv() => {
                let Some(command) = command else { break };
                if stopped.load(Ordering::Acquire) {
                    respond_stopped(command);
                    break;
                }
                match command {
                    Command::Register { channels, ack } => {
                        let fence = channels.fence();
                        let result = if retired_fences.contains(&fence)
                            || watchers.iter().any(|watcher| watcher.fence == fence)
                        {
                            Err(OwnerError::DuplicateFence)
                        } else if watchers.len() == golive_core::gamepad::MAX_CONTROLLERS {
                            Err(OwnerError::Full)
                        } else {
                            let retained_channel = Arc::clone(&channels);
                            match session.register(ErasedChannel(channels)) {
                                Ok(()) => match session.latest(fence) {
                                    Ok(latest) => {
                                        watchers.push(Watcher {
                                            fence,
                                            channel: retained_channel,
                                            latest,
                                            ever_open: false,
                                        });
                                        Ok(())
                                    }
                                    Err(_) => Err(OwnerError::SessionFailure),
                                },
                                Err(_) => Err(OwnerError::SessionFailure),
                            }
                        };
                        let _ = ack.send(result);
                    }
                    Command::Grant { fence, ack } => {
                        let result = tokio::time::timeout(
                            COMMAND_TIMEOUT,
                            session.grant(fence, Instant::now()),
                        )
                        .await
                        .map_err(|_| OwnerError::Timeout)
                        .and_then(|result| result.map_err(map_session_error));
                        if matches!(result, Err(OwnerError::Timeout)) {
                            stopped.store(true, Ordering::Release);
                        }
                        if result.is_ok() {
                            if !granted.contains(&fence) {
                                granted.push(fence);
                            }
                        } else {
                            granted.retain(|active| *active != fence);
                        }
                        let _ = ack.send(result);
                    }
                    Command::Revoke { fence, ack } => {
                        let result = tokio::time::timeout(COMMAND_TIMEOUT, session.revoke(fence))
                            .await
                            .map_err(|_| OwnerError::Timeout)
                            .and_then(|result| result.map_err(map_session_error));
                        if result.is_err() {
                            // A partial revoke failure never leaves a
                            // registration available for another consent
                            // attempt; disconnect performs local cleanup.
                            let _ = session.disconnect(fence).await;
                            watchers.retain(|watcher| watcher.fence != fence);
                            retire_fence(&mut retired_fences, fence);
                        }
                        // Session revoke can drop its channel on control-send
                        // failure. Reconcile registration rather than keeping
                        // a phantom live watcher.
                        if session.latest(fence).is_err() {
                            watchers.retain(|watcher| watcher.fence != fence);
                            retire_fence(&mut retired_fences, fence);
                        }
                        granted.retain(|active| *active != fence);
                        let _ = ack.send(result);
                    }
                    Command::Remove { fence, ack } => {
                        let result = tokio::time::timeout(COMMAND_TIMEOUT, session.disconnect(fence))
                            .await
                            .map_err(|_| OwnerError::Timeout)
                            .and_then(|result| result.map_err(map_session_error));
                        watchers.retain(|watcher| watcher.fence != fence);
                        if result.is_ok() || session.latest(fence).is_err() {
                            retire_fence(&mut retired_fences, fence);
                        }
                        granted.retain(|active| *active != fence);
                        let _ = ack.send(result);
                    }
                    Command::HasLease { fence, ack } => {
                        let _ = ack.send(granted.contains(&fence));
                    }
                    Command::Stop { ack } => {
                        stopped.store(true, Ordering::Release);
                        let _ = session.reset();
                        watchers.clear();
                        granted.clear();
                        if let Some(ack) = ack { let _ = ack.send(()); }
                        return;
                    }
                }
            }
        }
    }
    let _ = session.reset();
    watchers.clear();
    granted.clear();
}

async fn scan_latest<S: ActionSink>(
    session: &mut GamepadSession<S>,
    watchers: &mut Vec<Watcher>,
    retired_fences: &mut VecDeque<Fence>,
    granted: &mut Vec<Fence>,
    stopped: &AtomicBool,
) {
    let mut disconnected = Vec::new();
    for watcher in watchers.iter_mut() {
        if stopped.load(Ordering::Acquire) {
            return;
        }
        if !watcher.channel.input_is_open() {
            // Input never observed open: still negotiating (offer pre-answer).
            // Explicit teardown (remove/stop/reset) owns this lifecycle; the
            // scan only retires a watcher after it was up, so a slow handshake
            // can never look like a dead link.
            if !watcher.ever_open {
                continue;
            }
            disconnected.push(watcher.fence);
            continue;
        }
        watcher.ever_open = true;
        match watcher.latest.has_changed() {
            Ok(true) => {
                let latest = *watcher.latest.borrow_and_update();
                if let Some(snapshot) = latest {
                    if snapshot.fence == watcher.fence {
                        let _ = session.snapshot(snapshot, Instant::now());
                    }
                }
            }
            Ok(false) => {}
            Err(_) => disconnected.push(watcher.fence),
        }
    }
    for fence in disconnected {
        if stopped.load(Ordering::Acquire) {
            return;
        }
        // Awaited: dropping this future would skip the slot/channel teardown
        // while still retiring the vec entry, stranding a zombie registration
        // that accepts a later grant but never forwards snapshots.
        let _ = session.disconnect(fence).await;
        watchers.retain(|watcher| watcher.fence != fence);
        granted.retain(|active| *active != fence);
        retire_fence(retired_fences, fence);
    }
}

/// `tick` may expire a lease and remove its channel registration. Mirror that
/// by retiring the monitor, freeing its live-watcher capacity and remembering
/// only this bounded exact-fence replay window.
fn retire_missing<S: ActionSink>(
    session: &GamepadSession<S>,
    watchers: &mut Vec<Watcher>,
    retired_fences: &mut VecDeque<Fence>,
    granted: &mut Vec<Fence>,
) {
    let missing: Vec<_> = watchers
        .iter()
        .filter(|watcher| session.latest(watcher.fence).is_err())
        .map(|watcher| watcher.fence)
        .collect();
    for fence in missing {
        watchers.retain(|watcher| watcher.fence != fence);
        granted.retain(|active| *active != fence);
        retire_fence(retired_fences, fence);
    }
}

fn retire_fence(retired_fences: &mut VecDeque<Fence>, fence: Fence) {
    if retired_fences.contains(&fence) {
        return;
    }
    if retired_fences.len() == golive_core::gamepad::MAX_CONTROLLERS {
        retired_fences.pop_front();
    }
    retired_fences.push_back(fence);
}

fn map_session_error<E>(error: SessionError<E>) -> OwnerError {
    match error {
        SessionError::InvalidFence => OwnerError::InvalidFence,
        _ => OwnerError::SessionFailure,
    }
}

fn respond_stopped(command: Command) {
    match command {
        Command::Register { ack, .. }
        | Command::Revoke { ack, .. }
        | Command::Remove { ack, .. } => {
            let _ = ack.send(Err(OwnerError::Stopped));
        }
        Command::Grant { ack, .. } => {
            let _ = ack.send(Err(OwnerError::Stopped));
        }
        Command::HasLease { fence: _, ack } => {
            let _ = ack.send(false);
        }
        Command::Stop { ack } => {
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
    }
}

/// Diagnostic recording sink: enacts by appending to a shared log, never
/// touching OS state. Lives behind the `gamepad-diagnostics` feature so
/// default builds carry no test hook. Injected into [`GamepadOwner`] by the
/// app's diagnostic path; observed through a cloned log handle.
#[cfg(feature = "gamepad-diagnostics")]
#[derive(Debug, Default)]
pub struct RecordingSink {
    log: Arc<std::sync::Mutex<Vec<golive_core::gamepad::Action>>>,
}

#[cfg(feature = "gamepad-diagnostics")]
impl RecordingSink {
    /// Creates the sink plus its observable log. The log only grows; the
    /// caller snapshots it for assertions.
    pub fn new() -> (
        Self,
        Arc<std::sync::Mutex<Vec<golive_core::gamepad::Action>>>,
    ) {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                log: Arc::clone(&log),
            },
            log,
        )
    }
}

#[cfg(feature = "gamepad-diagnostics")]
impl ActionSink for RecordingSink {
    type Error = ();
    fn enact(&mut self, action: golive_core::gamepad::Action) -> Result<(), Self::Error> {
        self.log.lock().map_err(|_| ())?.push(action);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use golive_core::gamepad::rtc::{ChannelError, HostSnapshot};
    use golive_core::gamepad::wire::Snapshot;
    use golive_core::gamepad::{Action, ControllerState};
    use golive_core::ids::{AttemptId, LinkId, SessionId, ShareId};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct TestSink(Arc<Mutex<Vec<Action>>>);

    impl ActionSink for TestSink {
        type Error = ();
        fn enact(&mut self, action: Action) -> Result<(), Self::Error> {
            self.0.lock().unwrap().push(action);
            Ok(())
        }
    }

    struct TestChannel {
        fence: Fence,
        latest_tx: watch::Sender<Option<HostSnapshot>>,
        grant: Arc<Mutex<Option<Lease>>>,
        open: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl WatcherChannel for TestChannel {
        fn fence(&self) -> Fence {
            self.fence
        }
        fn input_is_open(&self) -> bool {
            self.open.load(Ordering::Acquire)
        }
        fn latest(&self) -> watch::Receiver<Option<HostSnapshot>> {
            self.latest_tx.subscribe()
        }
        async fn grant(&self, lease: Lease) -> Result<(), ChannelError> {
            *self.grant.lock().unwrap() = Some(lease);
            Ok(())
        }
        async fn revoke(&self, lease: Lease) -> Result<(), ChannelError> {
            let mut current = self.grant.lock().unwrap();
            if *current != Some(lease) {
                return Err(ChannelError::LeaseMismatch);
            }
            *current = None;
            Ok(())
        }
    }

    fn fence(link: u128, attempt: u128) -> Fence {
        Fence {
            session: SessionId(11),
            share: Some(ShareId(17)),
            link: Some(LinkId(link)),
            attempt: AttemptId(attempt),
        }
    }

    fn make_channel(
        fence: Fence,
    ) -> (
        TestChannel,
        watch::Sender<Option<HostSnapshot>>,
        Arc<AtomicBool>,
    ) {
        let (latest_tx, _) = watch::channel(None);
        let open = Arc::new(AtomicBool::new(true));
        (
            TestChannel {
                fence,
                latest_tx: latest_tx.clone(),
                grant: Arc::new(Mutex::new(None)),
                open: Arc::clone(&open),
            },
            latest_tx,
            open,
        )
    }

    async fn wait_for_applies(log: &Mutex<Vec<Action>>, wanted: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|action| matches!(action, Action::Apply { .. }))
                    .count()
                    >= wanted
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("bounded owner processing");
    }

    #[tokio::test]
    async fn two_live_grants_regrant_with_new_lease_and_stop_rejects_old_input() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink_log = Arc::clone(&log);
        let mut owner = GamepadOwner::start_with(move || TestSink(sink_log))
            .await
            .unwrap();
        let a = fence(31, 1);
        let b = fence(32, 1);
        let (channel_a, latest_a, _) = make_channel(a);
        let (channel_b, latest_b, _) = make_channel(b);
        owner.register_channel(channel_a).await.unwrap();
        owner.register_channel(channel_b).await.unwrap();
        assert!(
            log.lock().unwrap().is_empty(),
            "registration is not consent"
        );

        let lease_a = owner.grant(a).await.unwrap();
        let lease_b = owner.grant(b).await.unwrap();
        latest_a.send_replace(Some(HostSnapshot {
            fence: a,
            snapshot: Snapshot {
                lease: lease_a,
                sequence: 1,
                state: ControllerState {
                    buttons: 1,
                    ..ControllerState::neutral()
                },
            },
        }));
        latest_b.send_replace(Some(HostSnapshot {
            fence: b,
            snapshot: Snapshot {
                lease: lease_b,
                sequence: 1,
                state: ControllerState {
                    buttons: 2,
                    ..ControllerState::neutral()
                },
            },
        }));
        wait_for_applies(&log, 2).await;

        owner.revoke(a).await.unwrap();
        let regrant_a = owner.grant(a).await.unwrap();
        assert!(regrant_a.generation > lease_a.generation);
        latest_a.send_replace(Some(HostSnapshot {
            fence: a,
            snapshot: Snapshot {
                lease: lease_a,
                sequence: 2,
                state: ControllerState {
                    buttons: 9,
                    ..ControllerState::neutral()
                },
            },
        }));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|action| matches!(action, Action::Apply { .. }))
                .count(),
            2,
            "old lease cannot apply after regrant"
        );
        latest_a.send_replace(Some(HostSnapshot {
            fence: a,
            snapshot: Snapshot {
                lease: regrant_a,
                sequence: 1,
                state: ControllerState {
                    buttons: 3,
                    ..ControllerState::neutral()
                },
            },
        }));
        wait_for_applies(&log, 3).await;

        let stale_a = fence(31, 0);
        assert_eq!(owner.remove(stale_a).await, Err(OwnerError::SessionFailure));
        latest_b.send_replace(Some(HostSnapshot {
            fence: b,
            snapshot: Snapshot {
                lease: lease_b,
                sequence: 2,
                state: ControllerState {
                    buttons: 4,
                    ..ControllerState::neutral()
                },
            },
        }));
        wait_for_applies(&log, 4).await;

        owner.remove(a).await.unwrap();
        assert!(log
            .lock()
            .unwrap()
            .contains(&Action::Release { lease: regrant_a }));
        let before_late_input = log.lock().unwrap().clone();
        latest_a.send_replace(Some(HostSnapshot {
            fence: a,
            snapshot: Snapshot {
                lease: regrant_a,
                sequence: 2,
                state: ControllerState {
                    buttons: 15,
                    ..ControllerState::neutral()
                },
            },
        }));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(*log.lock().unwrap(), before_late_input);

        // Exact stale fence operations do not affect a live replacement.
        assert_eq!(owner.grant(b).await, Err(OwnerError::SessionFailure));
        owner.stop().await.unwrap();

        let after_stop = log.lock().unwrap().clone();
        latest_a.send_replace(Some(HostSnapshot {
            fence: a,
            snapshot: Snapshot {
                lease: lease_a,
                sequence: 2,
                state: ControllerState {
                    buttons: 7,
                    ..ControllerState::neutral()
                },
            },
        }));
        tokio::time::sleep(Duration::from_millis(75)).await;
        assert_eq!(*log.lock().unwrap(), after_stop, "no action after teardown");
    }

    #[tokio::test]
    async fn retired_replay_window_and_live_capacity_allow_spectator_rotation() {
        let mut owner = GamepadOwner::start_with(TestSink::default).await.unwrap();
        let mut retired = Vec::new();
        for index in 0..4 {
            let exact = fence(50 + index, 7);
            let (channel, _, _) = make_channel(exact);
            owner.register_channel(channel).await.unwrap();
            owner.grant(exact).await.unwrap();
            owner.revoke(exact).await.unwrap();
            owner.remove(exact).await.unwrap();
            retired.push(exact);
        }
        let (same_retired, _, _) = make_channel(retired[3]);
        assert_eq!(
            owner.register_channel(same_retired).await,
            Err(OwnerError::DuplicateFence)
        );

        let mut live = Vec::new();
        for index in 0..4 {
            let exact = fence(70 + index, 8);
            let (channel, _, _) = make_channel(exact);
            owner.register_channel(channel).await.unwrap();
            live.push(exact);
        }
        let fifth = fence(99, 8);
        let (channel, _, _) = make_channel(fifth);
        assert_eq!(owner.register_channel(channel).await, Err(OwnerError::Full));
        // A live owner slot frees immediately on exact remove.
        owner.remove(live[0]).await.unwrap();
        let (replacement, _, _) = make_channel(fifth);
        owner.register_channel(replacement).await.unwrap();
        owner.stop().await.unwrap();
    }

    #[tokio::test]
    async fn has_lease_tracks_exact_fence_grants_releases_and_removals() {
        let mut owner = GamepadOwner::start_with(TestSink::default).await.unwrap();
        let a = fence(41, 1);
        let b = fence(42, 1);
        let unknown = fence(43, 1);
        let (channel_a, _, _) = make_channel(a);
        let (channel_b, _, _) = make_channel(b);
        owner.register_channel(channel_a).await.unwrap();
        owner.register_channel(channel_b).await.unwrap();
        assert!(!owner.has_lease(a).await.unwrap());
        assert!(!owner.has_lease(unknown).await.unwrap());

        owner.grant(a).await.unwrap();
        assert!(owner.has_lease(a).await.unwrap());
        assert!(!owner.has_lease(b).await.unwrap());

        owner.revoke(a).await.unwrap();
        assert!(!owner.has_lease(a).await.unwrap());

        owner.grant(b).await.unwrap();
        assert!(owner.has_lease(b).await.unwrap());
        owner.remove(b).await.unwrap();
        assert!(!owner.has_lease(b).await.unwrap());

        owner.stop().await.unwrap();
        assert_eq!(owner.has_lease(a).await, Err(OwnerError::Stopped));
    }
}
