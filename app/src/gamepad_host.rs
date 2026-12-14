//! Bounded, thread-confined host sink prototype for the approved gamepad
//! session coordinator.
//!
//! The generic worker
//! owns its runtime and slot table on one dedicated thread; no `Runtime` or
//! borrowed native `Slot` crosses a thread boundary. A concrete
//! `golive-platform-windows` adapter is compiled only for Windows/MSVC with
//! the separately registered `gamepad-lvh-experimental` app feature. The
//! current `ActionSink` reports Apply only after explicit host consent and an
//! accepted snapshot, so a virtual slot is created on that first Apply and
//! input is submitted only after successful slot creation.
//!
//! macOS uses the separately installed OpenJoystickDriver. Default callers use
//! `UnavailableSink`; nothing activates a driver, installs a device, or falls
//! back to a kernel/OS injection path. `ActionSink::enact` synchronously waits
//! for a bounded worker acknowledgement: do not call it on a shared Tokio
//! executor thread or during session timeout scans; dispatch it to a dedicated
//! blocking integration path. Timeout poisons the worker, but native FFI
//! cancellation is not a hard cutoff—cleanup runs only after an in-flight
//! native call returns.

use golive_core::gamepad::session::ActionSink;
use golive_core::gamepad::{Action, ControllerState, Lease, MAX_CONTROLLERS};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const ACTION_ACK_TIMEOUT: Duration = Duration::from_millis(100);
const START_TIMEOUT: Duration = Duration::from_secs(2);
const QUEUE_CAPACITY: usize = MAX_CONTROLLERS * 2;

/// Device operations executed exclusively by the sink worker thread.
///
/// Implementations construct their runtime inside `create_runtime` and keep
/// it alive for the entire worker loop. GAT slot lifetimes allow the worker's
/// local slot table to borrow that runtime without a self-reference.
pub trait DeviceBackend: Send + 'static {
    type Runtime;
    type Slot<'runtime>
    where
        Self: 'runtime;
    type Error: BackendError;

    fn create_runtime() -> Result<Self::Runtime, Self::Error>;
    fn create_slot<'runtime>(
        runtime: &'runtime Self::Runtime,
    ) -> Result<Self::Slot<'runtime>, Self::Error>;
    fn submit(slot: &mut Self::Slot<'_>, state: ControllerState) -> Result<(), Self::Error>;
    fn neutralize(slot: &mut Self::Slot<'_>) -> Result<(), Self::Error>;
    fn close(slot: &mut Self::Slot<'_>) -> Result<(), Self::Error>;
}

/// Sanitized backend failure vocabulary; do not expose backend messages.
pub trait BackendError: Send + 'static {
    fn safe_status(&self) -> &'static str;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkError {
    Unsupported,
    QueueFull,
    WorkerStopped,
    Timeout,
    InvalidLease,
    StaleLease,
    InvalidState,
    Backend(&'static str),
}

enum Request {
    Enact {
        action: Action,
        ack: SyncSender<Result<(), SinkError>>,
    },
    Shutdown {
        ack: SyncSender<Result<(), SinkError>>,
    },
}

struct SlotEntry<S> {
    lease: Lease,
    neutralized: bool,
    slot: S,
}

/// Synchronous `ActionSink` facade over one bounded, dedicated worker.
///
/// Calls use `try_send` (never wait for queue capacity) and a bounded ack.
/// If an ack times out, the worker is poisoned and will neutralize/close all
/// devices after any in-progress backend call returns; queued Apply messages
/// check the shared lease gate before touching the backend.
pub struct WorkerSink<B: DeviceBackend> {
    sender: SyncSender<Request>,
    leases: Arc<[AtomicU64; MAX_CONTROLLERS]>,
    generations: [AtomicU64; MAX_CONTROLLERS],
    poisoned: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _backend: PhantomData<fn() -> B>,
}

impl<B: DeviceBackend> WorkerSink<B> {
    /// Start the worker. Runtime creation does not create a virtual device.
    pub fn start() -> Result<Self, SinkError> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let leases = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let generations = std::array::from_fn(|_| AtomicU64::new(0));
        let poisoned = Arc::new(AtomicBool::new(false));
        let worker_leases = Arc::clone(&leases);
        let worker_poisoned = Arc::clone(&poisoned);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("golive-gamepad-sink".into())
            .spawn(move || {
                let runtime = match B::create_runtime() {
                    Ok(runtime) => {
                        let _ = ready_tx.send(Ok::<(), SinkError>(()));
                        runtime
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(SinkError::Backend(error.safe_status())));
                        return;
                    }
                };
                let mut slots: [Option<SlotEntry<B::Slot<'_>>>; MAX_CONTROLLERS] =
                    std::array::from_fn(|_| None);
                worker_loop::<B>(
                    &runtime,
                    &mut slots,
                    receiver,
                    &worker_leases,
                    &worker_poisoned,
                );
                // `slots` drop before runtime: each Slot's borrow ends first.
                drop(slots);
                drop(runtime);
            })
            .map_err(|_| SinkError::WorkerStopped)?;
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                sender,
                leases,
                generations,
                poisoned,
                worker: Some(worker),
                _backend: PhantomData,
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => {
                // Runtime factory may still be blocked. Detach it and prevent
                // acceptance of actions; no slot has been requested.
                drop(worker);
                Err(SinkError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                Err(SinkError::WorkerStopped)
            }
        }
    }

    /// Neutralize and release every worker-owned slot, then join the worker.
    /// Intended after the host session has reset; bounded like `enact`.
    pub fn shutdown(&mut self) -> Result<(), SinkError> {
        if self.worker.is_none() {
            return Ok(());
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        match self.sender.try_send(Request::Shutdown { ack: ack_tx }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(SinkError::QueueFull);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(SinkError::WorkerStopped);
            }
        }
        match ack_rx.recv_timeout(ACTION_ACK_TIMEOUT) {
            Ok(Ok(())) => {
                self.poisoned.store(true, Ordering::Release);
                self.leases
                    .iter()
                    .for_each(|lease| lease.store(0, Ordering::Release));
                if let Some(worker) = self.worker.take() {
                    let _ = worker.join();
                }
                Ok(())
            }
            Ok(Err(error)) => {
                self.poisoned.store(true, Ordering::Release);
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.poisoned.store(true, Ordering::Release);
                Err(SinkError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.poisoned.store(true, Ordering::Release);
                Err(SinkError::WorkerStopped)
            }
        }
    }

    fn generation(lease: Lease) -> Result<usize, SinkError> {
        let slot = usize::from(lease.slot);
        if slot >= MAX_CONTROLLERS || lease.generation == 0 {
            Err(SinkError::InvalidLease)
        } else {
            Ok(slot)
        }
    }

    fn submit_action(&mut self, action: Action, lease: Lease) -> Result<(), SinkError> {
        if self.worker.is_none() {
            return Err(SinkError::WorkerStopped);
        }
        if self.poisoned.load(Ordering::Acquire) {
            return Err(SinkError::WorkerStopped);
        }
        let slot_index = Self::generation(lease)?;
        match action {
            Action::Apply { .. } => {
                let current = self.leases[slot_index].load(Ordering::Acquire);
                if current != lease.generation {
                    if current != 0 {
                        return Err(SinkError::StaleLease);
                    }
                    let last = self.generations[slot_index].load(Ordering::Acquire);
                    if lease.generation <= last {
                        return Err(SinkError::StaleLease);
                    }
                    self.generations[slot_index].store(lease.generation, Ordering::Release);
                    self.leases[slot_index]
                        .compare_exchange(0, lease.generation, Ordering::AcqRel, Ordering::Acquire)
                        .map_err(|_| SinkError::StaleLease)?;
                }
            }
            Action::Neutralize { .. } | Action::Release { .. } => {
                let _ = self.leases[slot_index].compare_exchange(
                    lease.generation,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let request = Request::Enact {
            action,
            ack: ack_tx,
        };
        if let Err(error) = self.sender.try_send(request) {
            if matches!(action, Action::Apply { .. }) {
                let _ = self.leases[slot_index].compare_exchange(
                    lease.generation,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            self.poisoned.store(true, Ordering::Release);
            return Err(match error {
                TrySendError::Full(_) => SinkError::QueueFull,
                TrySendError::Disconnected(_) => SinkError::WorkerStopped,
            });
        }
        match ack_rx.recv_timeout(ACTION_ACK_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => {
                self.leases[slot_index].store(0, Ordering::Release);
                self.poisoned.store(true, Ordering::Release);
                Err(SinkError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.leases[slot_index].store(0, Ordering::Release);
                self.poisoned.store(true, Ordering::Release);
                Err(SinkError::WorkerStopped)
            }
        }
    }
}

impl<B: DeviceBackend> ActionSink for WorkerSink<B> {
    type Error = SinkError;

    fn enact(&mut self, action: Action) -> Result<(), Self::Error> {
        let lease = match action {
            Action::Apply { lease, state } => {
                if !state.is_valid() {
                    return Err(SinkError::InvalidState);
                }
                lease
            }
            Action::Neutralize { lease } | Action::Release { lease } => lease,
        };
        self.submit_action(action, lease)
    }
}

impl<B: DeviceBackend> Drop for WorkerSink<B> {
    fn drop(&mut self) {
        let _ = self.shutdown();
        self.poisoned.store(true, Ordering::Release);
        self.leases
            .iter()
            .for_each(|lease| lease.store(0, Ordering::Release));
        // If shutdown timed out, detach rather than wedging the caller. The
        // poisoned worker cleans up when the current backend call returns.
        self.worker.take();
    }
}

fn worker_loop<'runtime, B: DeviceBackend>(
    runtime: &'runtime B::Runtime,
    slots: &mut [Option<SlotEntry<B::Slot<'runtime>>>; MAX_CONTROLLERS],
    receiver: Receiver<Request>,
    leases: &Arc<[AtomicU64; MAX_CONTROLLERS]>,
    poisoned: &Arc<AtomicBool>,
) {
    loop {
        if poisoned.load(Ordering::Acquire) {
            let _ = cleanup_all::<B>(slots);
            return;
        }
        match receiver.recv_timeout(Duration::from_millis(20)) {
            Ok(Request::Enact { action, ack }) => {
                let result = enact_on_worker::<B>(runtime, slots, action, leases, poisoned);
                if let Err(error) = &result {
                    poisoned.store(true, Ordering::Release);
                    let _ = cleanup_all::<B>(slots);
                    let _ = ack.send(Err(error.clone()));
                    return;
                }
                let _ = ack.send(Ok(()));
            }
            Ok(Request::Shutdown { ack }) => {
                let _ = ack.send(cleanup_all::<B>(slots));
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                let _ = cleanup_all::<B>(slots);
                return;
            }
        }
    }
}

fn enact_on_worker<'runtime, B: DeviceBackend>(
    runtime: &'runtime B::Runtime,
    slots: &mut [Option<SlotEntry<B::Slot<'runtime>>>; MAX_CONTROLLERS],
    action: Action,
    leases: &Arc<[AtomicU64; MAX_CONTROLLERS]>,
    poisoned: &Arc<AtomicBool>,
) -> Result<(), SinkError> {
    let lease = match action {
        Action::Apply { lease, .. } | Action::Neutralize { lease } | Action::Release { lease } => {
            lease
        }
    };
    let index = usize::from(lease.slot);
    if index >= MAX_CONTROLLERS || lease.generation == 0 {
        return Err(SinkError::InvalidLease);
    }
    match action {
        Action::Apply { state, .. } => {
            if poisoned.load(Ordering::Acquire)
                || leases[index].load(Ordering::Acquire) != lease.generation
            {
                return Err(SinkError::StaleLease);
            }
            if !state.is_valid() {
                return Err(SinkError::InvalidState);
            }
            if slots[index]
                .as_ref()
                .is_some_and(|entry| entry.lease != lease || entry.neutralized)
            {
                return Err(SinkError::StaleLease);
            }
            if slots[index].is_none() {
                let slot =
                    B::create_slot(runtime).map_err(|e| SinkError::Backend(e.safe_status()))?;
                slots[index] = Some(SlotEntry {
                    lease,
                    neutralized: false,
                    slot,
                });
            }
            // Recheck immediately before the backend call; an asynchronous
            // revoke invalidates the atomic gate even while a request waits.
            if leases[index].load(Ordering::Acquire) != lease.generation {
                return Err(SinkError::StaleLease);
            }
            B::submit(
                &mut slots[index].as_mut().expect("created slot").slot,
                state,
            )
            .map_err(|e| SinkError::Backend(e.safe_status()))
        }
        Action::Neutralize { .. } => {
            if let Some(entry) = slots[index].as_mut().filter(|entry| entry.lease == lease) {
                entry.neutralized = true;
                B::neutralize(&mut entry.slot).map_err(|e| SinkError::Backend(e.safe_status()))?;
            }
            Ok(())
        }
        Action::Release { .. } => {
            if let Some(mut entry) = slots[index].take().filter(|entry| entry.lease == lease) {
                let neutral =
                    B::neutralize(&mut entry.slot).map_err(|e| SinkError::Backend(e.safe_status()));
                let close =
                    B::close(&mut entry.slot).map_err(|e| SinkError::Backend(e.safe_status()));
                neutral.and(close)
            } else {
                Ok(())
            }
        }
    }
}

fn cleanup_all<'runtime, B: DeviceBackend>(
    slots: &mut [Option<SlotEntry<B::Slot<'runtime>>>; MAX_CONTROLLERS],
) -> Result<(), SinkError> {
    let mut first_error = None;
    for entry in slots.iter_mut() {
        if let Some(mut entry) = entry.take() {
            if let Err(error) = B::neutralize(&mut entry.slot) {
                first_error.get_or_insert(SinkError::Backend(error.safe_status()));
            }
            if let Err(error) = B::close(&mut entry.slot) {
                first_error.get_or_insert(SinkError::Backend(error.safe_status()));
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Safe no-backend implementation for unsupported/default builds.
pub struct UnavailableSink;

impl Default for UnavailableSink {
    fn default() -> Self {
        Self
    }
}

impl ActionSink for UnavailableSink {
    type Error = SinkError;

    fn enact(&mut self, _: Action) -> Result<(), Self::Error> {
        Err(SinkError::Unsupported)
    }
}

#[cfg(all(
    target_os = "windows",
    target_env = "msvc",
    feature = "gamepad-lvh-experimental"
))]
mod windows_backend {
    use super::{BackendError, DeviceBackend};
    use golive_core::gamepad::ControllerState;
    use golive_platform_windows::gamepad_lvh::{GamepadState, Runtime, Slot, Status};

    pub(crate) struct WindowsBackend;

    impl BackendError for Status {
        fn safe_status(&self) -> &'static str {
            match self {
                Status::Unsupported => "unsupported",
                Status::Unavailable => "unavailable",
                Status::NotLicensed => "not-licensed",
                Status::Denied => "denied",
                Status::Closed => "closed",
                Status::InvalidInput => "invalid-input",
                Status::BackendFailure => "backend-failure",
            }
        }
    }

    impl DeviceBackend for WindowsBackend {
        type Runtime = Runtime;
        type Slot<'runtime> = Slot<'runtime>;
        type Error = Status;

        fn create_runtime() -> Result<Self::Runtime, Self::Error> {
            // Runtime creation is worker-thread-confined and does not create a
            // slot, install a driver, or activate a device.
            Runtime::create()
        }

        fn create_slot<'runtime>(
            runtime: &'runtime Self::Runtime,
        ) -> Result<Self::Slot<'runtime>, Self::Error> {
            runtime.create_xbox_series()
        }

        fn submit(slot: &mut Self::Slot<'_>, state: ControllerState) -> Result<(), Self::Error> {
            slot.submit(GamepadState {
                buttons: state.buttons,
                axes: state.axes,
                triggers: state.triggers,
            })
        }

        fn neutralize(slot: &mut Self::Slot<'_>) -> Result<(), Self::Error> {
            slot.neutralize()
        }

        fn close(slot: &mut Self::Slot<'_>) -> Result<(), Self::Error> {
            slot.close()
        }
    }
}

/// Windows/MSVC worker sink, available only when the app explicitly registers
/// its future experimental feature. No default or macOS equivalent exists.
#[cfg(all(
    target_os = "windows",
    target_env = "msvc",
    feature = "gamepad-lvh-experimental"
))]
pub(crate) type NativeSink = WorkerSink<windows_backend::WindowsBackend>;

#[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
pub(crate) type NativeSink = WorkerSink<MacBackend>;

#[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
pub(crate) struct MacBackend;

#[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
impl BackendError for std::io::Error {
    fn safe_status(&self) -> &'static str {
        "ojd-unavailable"
    }
}

#[cfg(all(target_os = "macos", feature = "gamepad-ojd"))]
impl DeviceBackend for MacBackend {
    type Runtime = ();
    type Slot<'a> = golive_platform_macos::gamepad::Slot;
    type Error = std::io::Error;
    fn create_runtime() -> Result<(), Self::Error> {
        // Provisioning negotiates the channels only. The grant starts OJD.
        Ok(())
    }
    fn create_slot(_: &()) -> Result<Self::Slot<'_>, Self::Error> {
        golive_platform_macos::gamepad::Slot::open()
    }
    fn submit(slot: &mut Self::Slot<'_>, state: ControllerState) -> Result<(), Self::Error> {
        slot.submit(state.buttons, state.axes, state.triggers)
    }
    fn neutralize(slot: &mut Self::Slot<'_>) -> Result<(), Self::Error> {
        slot.submit(0, [0; 4], [0; 2])
    }
    fn close(_: &mut Self::Slot<'_>) -> Result<(), Self::Error> {
        // Worker drops the slot immediately after close.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;
    use std::sync::{Condvar, Mutex};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Open(usize),
        Apply(usize, u32),
        Neutral(usize),
        Close(usize),
    }

    #[derive(Default)]
    struct FakeRuntime {
        events: Mutex<Vec<Event>>,
        next: AtomicU64,
        fail_submit: AtomicBool,
        fail_neutralize: AtomicBool,
        block_submit: AtomicBool,
        entered: Mutex<bool>,
        wake: Condvar,
    }

    struct FakeSlot<'a> {
        runtime: &'a FakeRuntime,
        id: usize,
    }

    struct FakeBackend;
    #[derive(Debug)]
    enum FakeError {
        Failed,
        RuntimeUnavailable,
    }

    impl BackendError for FakeError {
        fn safe_status(&self) -> &'static str {
            match self {
                FakeError::Failed => "fake-backend-failure",
                FakeError::RuntimeUnavailable => "unavailable",
            }
        }
    }

    static LAST_RUNTIME: OnceLock<Mutex<Option<Arc<FakeRuntime>>>> = OnceLock::new();
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    static FAIL_RUNTIME: AtomicBool = AtomicBool::new(false);

    fn latest_runtime() -> Arc<FakeRuntime> {
        LAST_RUNTIME
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone()
    }

    impl DeviceBackend for FakeBackend {
        type Runtime = Arc<FakeRuntime>;
        type Slot<'a> = FakeSlot<'a>;
        type Error = FakeError;

        fn create_runtime() -> Result<Self::Runtime, Self::Error> {
            if FAIL_RUNTIME.load(Ordering::Acquire) {
                return Err(FakeError::RuntimeUnavailable);
            }
            let runtime = Arc::new(FakeRuntime::default());
            *LAST_RUNTIME
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap() = Some(runtime.clone());
            Ok(runtime)
        }

        fn create_slot<'a>(runtime: &'a Self::Runtime) -> Result<Self::Slot<'a>, Self::Error> {
            let id = runtime.next.fetch_add(1, Ordering::Relaxed) as usize;
            runtime.events.lock().unwrap().push(Event::Open(id));
            Ok(FakeSlot { runtime, id })
        }

        fn submit(slot: &mut Self::Slot<'_>, state: ControllerState) -> Result<(), Self::Error> {
            if slot.runtime.block_submit.load(Ordering::Acquire) {
                *slot.runtime.entered.lock().unwrap() = true;
                slot.runtime.wake.notify_all();
                let mut entered = slot.runtime.entered.lock().unwrap();
                while slot.runtime.block_submit.load(Ordering::Acquire) {
                    entered = slot.runtime.wake.wait(entered).unwrap();
                }
            }
            if slot.runtime.fail_submit.load(Ordering::Acquire) {
                return Err(FakeError::Failed);
            }
            slot.runtime
                .events
                .lock()
                .unwrap()
                .push(Event::Apply(slot.id, state.buttons));
            Ok(())
        }

        fn neutralize(slot: &mut Self::Slot<'_>) -> Result<(), Self::Error> {
            slot.runtime
                .events
                .lock()
                .unwrap()
                .push(Event::Neutral(slot.id));
            if slot.runtime.fail_neutralize.load(Ordering::Acquire) {
                Err(FakeError::Failed)
            } else {
                Ok(())
            }
        }

        fn close(slot: &mut Self::Slot<'_>) -> Result<(), Self::Error> {
            slot.runtime
                .events
                .lock()
                .unwrap()
                .push(Event::Close(slot.id));
            Ok(())
        }
    }

    fn lease(slot: u8, generation: u64) -> Lease {
        Lease { slot, generation }
    }

    fn apply(lease: Lease, buttons: u32) -> Action {
        Action::Apply {
            lease,
            state: ControllerState {
                buttons,
                ..ControllerState::neutral()
            },
        }
    }

    #[test]
    fn two_slots_are_isolated_and_release_neutralizes_before_close() {
        let _lock = TEST_LOCK.lock().unwrap();
        let mut sink = WorkerSink::<FakeBackend>::start().unwrap();
        let runtime = latest_runtime();
        let a = lease(0, 11);
        let b = lease(1, 29);
        sink.enact(apply(a, 1)).unwrap();
        sink.enact(apply(b, 2)).unwrap();
        sink.enact(Action::Neutralize { lease: a }).unwrap();
        sink.enact(Action::Release { lease: a }).unwrap();
        sink.enact(apply(b, 4)).unwrap();
        sink.enact(Action::Release { lease: b }).unwrap();
        sink.shutdown().unwrap();

        let events = runtime.events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                Event::Open(0),
                Event::Apply(0, 1),
                Event::Open(1),
                Event::Apply(1, 2),
                Event::Neutral(0),
                Event::Neutral(0),
                Event::Close(0),
                Event::Apply(1, 4),
                Event::Neutral(1),
                Event::Close(1),
            ]
        );
    }

    #[test]
    fn old_generation_cannot_reopen_a_released_slot() {
        let _lock = TEST_LOCK.lock().unwrap();
        let mut sink = WorkerSink::<FakeBackend>::start().unwrap();
        let old = lease(0, 7);
        sink.enact(apply(old, 1)).unwrap();
        sink.enact(Action::Release { lease: old }).unwrap();
        assert_eq!(sink.enact(apply(old, 2)), Err(SinkError::StaleLease));
        sink.enact(apply(lease(0, 8), 4)).unwrap();
    }

    #[test]
    fn backend_failure_poison_cleans_every_open_slot() {
        let _lock = TEST_LOCK.lock().unwrap();
        let mut sink = WorkerSink::<FakeBackend>::start().unwrap();
        let runtime = latest_runtime();
        let a = lease(0, 1);
        let b = lease(1, 1);
        sink.enact(apply(a, 1)).unwrap();
        sink.enact(apply(b, 2)).unwrap();
        runtime.fail_submit.store(true, Ordering::Release);
        assert!(matches!(
            sink.enact(apply(a, 3)),
            Err(SinkError::Backend(_))
        ));
        let events = runtime.events.lock().unwrap().clone();
        assert!(events.ends_with(&[
            Event::Neutral(0),
            Event::Close(0),
            Event::Neutral(1),
            Event::Close(1),
        ]));
    }

    #[test]
    fn runtime_failure_returns_static_status_without_creating_slots() {
        let _lock = TEST_LOCK.lock().unwrap();
        FAIL_RUNTIME.store(true, Ordering::Release);
        let result = WorkerSink::<FakeBackend>::start();
        FAIL_RUNTIME.store(false, Ordering::Release);
        assert_eq!(result.err(), Some(SinkError::Backend("unavailable")));
    }

    #[test]
    fn neutralize_failure_still_closes_every_open_slot() {
        let _lock = TEST_LOCK.lock().unwrap();
        let mut sink = WorkerSink::<FakeBackend>::start().unwrap();
        let runtime = latest_runtime();
        sink.enact(apply(lease(0, 1), 1)).unwrap();
        sink.enact(apply(lease(1, 1), 2)).unwrap();
        runtime.fail_neutralize.store(true, Ordering::Release);
        assert_eq!(
            sink.shutdown(),
            Err(SinkError::Backend("fake-backend-failure"))
        );
        let events = runtime.events.lock().unwrap().clone();
        assert!(events.ends_with(&[
            Event::Neutral(0),
            Event::Close(0),
            Event::Neutral(1),
            Event::Close(1),
        ]));
    }

    #[test]
    fn unsupported_default_never_accepts_state() {
        let mut sink = UnavailableSink;
        assert_eq!(
            sink.enact(apply(lease(0, 1), 1)),
            Err(SinkError::Unsupported)
        );
    }

    #[test]
    fn timeout_poison_prevents_reuse_and_worker_cleans_after_call_returns() {
        let _lock = TEST_LOCK.lock().unwrap();
        let sink = WorkerSink::<FakeBackend>::start().unwrap();
        let runtime = latest_runtime();
        runtime.block_submit.store(true, Ordering::Release);
        let (result_tx, result_rx) = mpsc::channel();
        let action_thread = thread::spawn(move || {
            let mut sink = sink;
            result_tx.send(sink.enact(apply(lease(0, 1), 9))).unwrap();
        });
        let mut entered = runtime.entered.lock().unwrap();
        while !*entered {
            entered = runtime.wake.wait(entered).unwrap();
        }
        drop(entered);
        assert_eq!(
            result_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(SinkError::Timeout)
        );
        runtime.block_submit.store(false, Ordering::Release);
        runtime.wake.notify_all();
        action_thread.join().unwrap();

        let until = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let events = runtime.events.lock().unwrap().clone();
            if events.ends_with(&[Event::Neutral(0), Event::Close(0)]) {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "worker cleanup timed out"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}
