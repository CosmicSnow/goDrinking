//! Host-owned coordinator for authorized controllers on one share.
//!
//! The caller registers only locally verified, active watcher channels. This
//! module does not discover peers, grant consent, or perform platform input.

use super::rtc::{ChannelError, HostChannels, HostSnapshot};
use super::{Action, Error as ControllerError, GamepadControllers, Lease};
use crate::owner::Fence;
use std::time::Instant;

/// Adapter boundary for RTC channels; the production implementation delegates
/// to the already-tested HostChannels authorization gate.
#[async_trait::async_trait]
pub trait WatcherChannel: Send {
    fn fence(&self) -> Fence;
    fn input_is_open(&self) -> bool;
    fn latest(&self) -> tokio::sync::watch::Receiver<Option<HostSnapshot>>;
    async fn grant(&self, lease: Lease) -> Result<(), ChannelError>;
    async fn revoke(&self, lease: Lease) -> Result<(), ChannelError>;
}

#[async_trait::async_trait]
impl WatcherChannel for HostChannels {
    fn fence(&self) -> Fence {
        HostChannels::fence(self)
    }
    fn input_is_open(&self) -> bool {
        HostChannels::input_is_open(self)
    }
    fn latest(&self) -> tokio::sync::watch::Receiver<Option<HostSnapshot>> {
        HostChannels::latest(self)
    }
    async fn grant(&self, lease: Lease) -> Result<(), ChannelError> {
        HostChannels::grant(self, lease).await
    }
    async fn revoke(&self, lease: Lease) -> Result<(), ChannelError> {
        HostChannels::revoke(self, lease).await
    }
}

/// Synchronous sink boundary: implementations must enact each action now,
/// not queue it past a later revoke or slot reuse.
pub trait ActionSink {
    type Error;

    fn enact(&mut self, action: Action) -> Result<(), Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionError<E> {
    InvalidFence,
    ScopeMismatch,
    DuplicateWatcher,
    Full,
    UnknownWatcher,
    NotOpen,
    Controller(ControllerError),
    Channel(ChannelError),
    Sink(E),
}

/// A bounded coordinator for a single local share. HostChannels are registered
/// per verified active watcher; snapshots are consumed by the caller from each
/// channel's single-latest receiver and passed to `snapshot`.
pub struct GamepadSession<S> {
    controllers: GamepadControllers,
    watchers: [Option<Box<dyn WatcherChannel>>; super::MAX_CONTROLLERS],
    active_leases: [Option<Lease>; super::MAX_CONTROLLERS],
    scope: Option<(crate::ids::SessionId, crate::ids::ShareId)>,
    sink: S,
}

struct GrantReservation<'a, S: ActionSink> {
    controllers: &'a mut GamepadControllers,
    sink: &'a mut S,
    fence: Fence,
    lease: Lease,
    armed: bool,
}

impl<S: ActionSink> GrantReservation<'_, S> {
    fn rollback(&mut self) {
        if self.controllers.revoke(self.fence).is_ok() {
            let _ = self.sink.enact(Action::Neutralize { lease: self.lease });
            let _ = self.sink.enact(Action::Release { lease: self.lease });
        }
        self.armed = false;
    }
}

impl<S: ActionSink> Drop for GrantReservation<'_, S> {
    fn drop(&mut self) {
        if self.armed {
            self.rollback();
        }
    }
}

impl<S: ActionSink> GamepadSession<S> {
    pub fn new(sink: S) -> Self {
        Self {
            controllers: GamepadControllers::default(),
            watchers: std::array::from_fn(|_| None),
            active_leases: [None; super::MAX_CONTROLLERS],
            scope: None,
            sink,
        }
    }

    /// Register a locally verified active channel. No controller is granted.
    pub fn register<C: WatcherChannel + 'static>(
        &mut self,
        channels: C,
    ) -> Result<(), SessionError<S::Error>> {
        let fence = channels.fence();
        if fence.share.is_none() || fence.link.is_none() {
            return Err(SessionError::InvalidFence);
        }
        let scope = (fence.session, fence.share.expect("validated share"));
        if self.scope.is_some_and(|existing| existing != scope) {
            return Err(SessionError::ScopeMismatch);
        }
        if self
            .watchers
            .iter()
            .flatten()
            .any(|c| c.fence().link == fence.link)
        {
            return Err(SessionError::DuplicateWatcher);
        }
        let slot = self
            .watchers
            .iter()
            .position(Option::is_none)
            .ok_or(SessionError::Full)?;
        self.watchers[slot] = Some(Box::new(channels));
        self.scope = Some(scope);
        Ok(())
    }

    /// Host-only explicit consent. Failed channel activation rolls back core
    /// authorization and synchronously neutralizes/releases its lease.
    pub async fn grant(
        &mut self,
        fence: Fence,
        now: Instant,
    ) -> Result<Lease, SessionError<S::Error>> {
        let slot = self
            .watcher_slot(fence)
            .ok_or(SessionError::UnknownWatcher)?;
        if !self.watchers[slot]
            .as_ref()
            .expect("located watcher")
            .input_is_open()
        {
            return Err(SessionError::NotOpen);
        }
        let lease = self
            .controllers
            .grant(fence, now)
            .map_err(SessionError::Controller)?;
        // Keep the channel owned by this future over activation. Cancellation
        // drops it (HostChannels Drop clears its local authorization gate).
        let channel = self.watchers[slot].take().expect("located watcher");
        let mut reservation = GrantReservation {
            controllers: &mut self.controllers,
            sink: &mut self.sink,
            fence,
            lease,
            armed: true,
        };
        if let Err(error) = channel.grant(lease).await {
            drop(channel);
            reservation.rollback();
            return Err(SessionError::Channel(error));
        }
        reservation.armed = false;
        drop(reservation);
        self.active_leases[slot] = Some(lease);
        self.watchers[slot] = Some(channel);
        Ok(lease)
    }

    /// Apply only a snapshot delivered by the registered channel bearing the
    /// exact local fence. Stale channel values cannot affect another watcher.
    pub fn snapshot(
        &mut self,
        event: HostSnapshot,
        now: Instant,
    ) -> Result<bool, SessionError<S::Error>> {
        if self.find(event.fence).is_none() {
            return Ok(false);
        }
        let snapshot = event.snapshot;
        let Some(action) = self.controllers.snapshot(
            event.fence,
            snapshot.lease,
            snapshot.sequence,
            snapshot.state,
            now,
        ) else {
            return Ok(false);
        };
        if let Err(error) = self.sink.enact(action) {
            self.controllers.revoke(event.fence).ok();
            if let Some(slot) = self
                .active_leases
                .iter()
                .position(|active| *active == Some(snapshot.lease))
            {
                self.active_leases[slot] = None;
                self.watchers[slot].take();
            }
            let _ = self.sink.enact(Action::Neutralize {
                lease: snapshot.lease,
            });
            let _ = self.sink.enact(Action::Release {
                lease: snapshot.lease,
            });
            return Err(SessionError::Sink(error));
        }
        Ok(true)
    }

    /// A connected video link alone does not imply a usable input channel.
    pub fn player_status(&self, fence: Fence) -> (bool, bool) {
        let Some(index) = self.watcher_slot(fence) else {
            return (false, false);
        };
        let ready = self.watchers[index]
            .as_ref()
            .is_some_and(|c| c.input_is_open());
        (ready, self.active_leases[index].is_some())
    }

    /// Clone the registered channel's bounded latest-value receiver for the
    /// caller's event loop. No polling loop is created by this coordinator.
    pub fn latest(
        &self,
        fence: Fence,
    ) -> Result<tokio::sync::watch::Receiver<Option<HostSnapshot>>, SessionError<S::Error>> {
        self.find(fence)
            .map(WatcherChannel::latest)
            .ok_or(SessionError::UnknownWatcher)
    }

    /// Revoke local authorization before attempting transport notification.
    pub async fn revoke(&mut self, fence: Fence) -> Result<(), SessionError<S::Error>> {
        let slot = self
            .watcher_slot(fence)
            .ok_or(SessionError::UnknownWatcher)?;
        let channel = self.watchers[slot].as_ref().expect("located watcher");
        let actions = self
            .controllers
            .revoke(fence)
            .map_err(SessionError::Controller)?;
        let mut first_error = None;
        for action in actions.iter().copied().flatten() {
            if let Err(error) = self.sink.enact(action) {
                first_error.get_or_insert(error);
            }
        }
        self.active_leases[slot] = None;
        // Core/sink are already fail-closed if transport notification fails.
        if let Some(Action::Release { lease }) = actions[1] {
            if let Err(error) = channel.revoke(lease).await {
                self.watchers[slot].take();
                return Err(SessionError::Channel(error));
            }
        }
        first_error.map_or(Ok(()), |error| Err(SessionError::Sink(error)))
    }

    /// Drop a watcher registration and safely revoke any active lease.
    pub async fn disconnect(&mut self, fence: Fence) -> Result<(), SessionError<S::Error>> {
        let slot = self
            .watchers
            .iter()
            .position(|c| c.as_ref().is_some_and(|c| c.fence() == fence))
            .ok_or(SessionError::UnknownWatcher)?;
        let actions = self.controllers.revoke(fence).unwrap_or([None, None]);
        let result = self.enact_all(actions.into_iter().flatten());
        self.active_leases[slot] = None;
        self.watchers[slot].take();
        result
    }

    /// Bounded watchdog pass. Expired controller states are neutralized before
    /// release by the underlying state machine.
    pub fn tick(&mut self, now: Instant) -> Result<(), SessionError<S::Error>> {
        let actions = self.controllers.tick(now);
        let expired: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Release { lease } => Some(*lease),
                _ => None,
            })
            .collect();
        let result = self.enact_all(actions);
        for lease in expired {
            if let Some(slot) = self
                .active_leases
                .iter()
                .position(|active| *active == Some(lease))
            {
                self.active_leases[slot] = None;
                self.watchers[slot].take();
            }
        }
        result
    }

    /// Share teardown: clear every authorization and registration.
    pub fn reset(&mut self) -> Result<(), SessionError<S::Error>> {
        let actions = self.controllers.reset_all();
        let result = self.enact_all(actions);
        self.watchers = std::array::from_fn(|_| None);
        self.active_leases = [None; super::MAX_CONTROLLERS];
        self.scope = None;
        result
    }

    fn find(&self, fence: Fence) -> Option<&dyn WatcherChannel> {
        self.watchers
            .iter()
            .flatten()
            .find(|c| c.fence() == fence)
            .map(|v| &**v)
    }

    fn watcher_slot(&self, fence: Fence) -> Option<usize> {
        self.watchers
            .iter()
            .position(|c| c.as_ref().is_some_and(|c| c.fence() == fence))
    }

    fn enact_all(
        &mut self,
        actions: impl IntoIterator<Item = Action>,
    ) -> Result<(), SessionError<S::Error>> {
        let mut first_error = None;
        for action in actions {
            if let Err(error) = self.sink.enact(action) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), |error| Err(SessionError::Sink(error)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::{wire::Snapshot, ControllerState};
    use crate::ids::{AttemptId, LinkId, SessionId, ShareId};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct MockSink(Arc<Mutex<Vec<Action>>>);

    impl ActionSink for MockSink {
        type Error = ();
        fn enact(&mut self, action: Action) -> Result<(), Self::Error> {
            self.0.lock().unwrap().push(action);
            Ok(())
        }
    }

    struct MockChannel {
        fence: Fence,
        lease: Mutex<Option<Lease>>,
        pending: bool,
    }
    #[async_trait::async_trait]
    impl WatcherChannel for MockChannel {
        fn fence(&self) -> Fence {
            self.fence
        }
        fn input_is_open(&self) -> bool {
            true
        }
        fn latest(&self) -> tokio::sync::watch::Receiver<Option<HostSnapshot>> {
            let (_tx, rx) = tokio::sync::watch::channel(None);
            rx
        }
        async fn grant(&self, lease: Lease) -> Result<(), ChannelError> {
            *self.lease.lock().unwrap() = Some(lease);
            if self.pending {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
        async fn revoke(&self, lease: Lease) -> Result<(), ChannelError> {
            if *self.lease.lock().unwrap() == Some(lease) {
                *self.lease.lock().unwrap() = None;
            }
            Ok(())
        }
    }

    fn fence(link: u128, attempt: u128) -> Fence {
        Fence {
            session: SessionId(1),
            share: Some(ShareId(2)),
            link: Some(LinkId(link)),
            attempt: AttemptId(attempt),
        }
    }
    fn channel(fence: Fence) -> MockChannel {
        MockChannel {
            fence,
            lease: Mutex::new(None),
            pending: false,
        }
    }

    #[tokio::test]
    async fn explicit_grants_isolate_watchers_and_stale_fences() {
        let sink = MockSink::default();
        let actions = sink.0.clone();
        let mut session = GamepadSession::new(sink);
        let a = fence(1, 1);
        let b = fence(2, 1);
        session.register(channel(a)).unwrap();
        session.register(channel(b)).unwrap();
        let now = Instant::now();
        let la = session.grant(a, now).await.unwrap();
        let lb = session.grant(b, now).await.unwrap();
        assert_ne!(la.slot, lb.slot);
        assert!(actions.lock().unwrap().is_empty());

        let state = ControllerState {
            buttons: 1,
            ..Default::default()
        };
        assert!(session
            .snapshot(
                HostSnapshot {
                    fence: a,
                    snapshot: Snapshot {
                        lease: la,
                        sequence: 1,
                        state
                    },
                },
                now
            )
            .unwrap());
        assert!(!session
            .snapshot(
                HostSnapshot {
                    fence: fence(1, 0),
                    snapshot: Snapshot {
                        lease: la,
                        sequence: 2,
                        state
                    },
                },
                now
            )
            .unwrap());
        session.revoke(a).await.unwrap();
        assert_eq!(
            session.snapshot(
                HostSnapshot {
                    fence: a,
                    snapshot: Snapshot {
                        lease: la,
                        sequence: 2,
                        state
                    },
                },
                now
            ),
            Ok(false)
        );
        assert!(session
            .snapshot(
                HostSnapshot {
                    fence: b,
                    snapshot: Snapshot {
                        lease: lb,
                        sequence: 1,
                        state
                    },
                },
                now
            )
            .unwrap());
        let recorded = actions.lock().unwrap().clone();
        assert_eq!(recorded[0], Action::Apply { lease: la, state });
        assert_eq!(recorded[1], Action::Neutralize { lease: la });
        assert_eq!(recorded[2], Action::Release { lease: la });
        assert_eq!(recorded[3], Action::Apply { lease: lb, state });
    }

    #[tokio::test]
    async fn watchdog_and_reset_neutralize_before_release() {
        let sink = MockSink::default();
        let actions = sink.0.clone();
        let mut session = GamepadSession::new(sink);
        let f = fence(3, 1);
        session.register(channel(f)).unwrap();
        let now = Instant::now();
        let lease = session.grant(f, now).await.unwrap();
        session
            .snapshot(
                HostSnapshot {
                    fence: f,
                    snapshot: Snapshot {
                        lease,
                        sequence: 1,
                        state: ControllerState::default(),
                    },
                },
                now,
            )
            .unwrap();
        session.tick(now + Duration::from_secs(2)).unwrap();
        assert_eq!(
            &actions.lock().unwrap()[1..],
            &[Action::Neutralize { lease }, Action::Release { lease }]
        );
        let g = fence(4, 1);
        session.register(channel(g)).unwrap();
        let next = session.grant(g, now).await.unwrap();
        session.reset().unwrap();
        let tail = actions.lock().unwrap();
        assert_eq!(tail[tail.len() - 2], Action::Neutralize { lease: next });
        assert_eq!(tail[tail.len() - 1], Action::Release { lease: next });
    }

    struct FailNeutralize(Arc<Mutex<Vec<Action>>>);
    impl ActionSink for FailNeutralize {
        type Error = &'static str;
        fn enact(&mut self, action: Action) -> Result<(), Self::Error> {
            self.0.lock().unwrap().push(action);
            if matches!(action, Action::Neutralize { .. }) {
                Err("neutralize failed")
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn sink_error_does_not_skip_releases_or_other_slots() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut session = GamepadSession::new(FailNeutralize(log.clone()));
        let a = fence(5, 1);
        let b = fence(6, 1);
        session.register(channel(a)).unwrap();
        session.register(channel(b)).unwrap();
        let now = Instant::now();
        let la = session.grant(a, now).await.unwrap();
        let lb = session.grant(b, now).await.unwrap();
        assert_eq!(
            session.reset(),
            Err(SessionError::Sink("neutralize failed"))
        );
        let actions = log.lock().unwrap();
        assert_eq!(
            actions.as_slice(),
            &[
                Action::Neutralize { lease: la },
                Action::Release { lease: la },
                Action::Neutralize { lease: lb },
                Action::Release { lease: lb },
            ]
        );
        assert!(matches!(
            session.latest(a),
            Err(SessionError::UnknownWatcher)
        ));
        assert!(matches!(
            session.latest(b),
            Err(SessionError::UnknownWatcher)
        ));
    }

    #[tokio::test]
    async fn cancelling_activation_rolls_back_and_drops_the_local_channel() {
        let sink = MockSink::default();
        let actions = sink.0.clone();
        let mut session = GamepadSession::new(sink);
        let f = fence(7, 1);
        session
            .register(MockChannel {
                fence: f,
                lease: Mutex::new(None),
                pending: true,
            })
            .unwrap();
        let mut activation = Box::pin(session.grant(f, Instant::now()));
        tokio::select! {
            result = &mut activation => panic!("grant unexpectedly completed: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        drop(activation);
        let effects = actions.lock().unwrap().clone();
        assert_eq!(effects.len(), 2);
        assert!(matches!(effects[0], Action::Neutralize { .. }));
        assert!(matches!(effects[1], Action::Release { .. }));
        assert!(matches!(
            session.latest(f),
            Err(SessionError::UnknownWatcher)
        ));

        // The abandoned transport cannot be reopened; a fresh verified channel
        // can register and receive a new, monotonically generated lease.
        session.register(channel(f)).unwrap();
        let lease = session.grant(f, Instant::now()).await.unwrap();
        assert!(
            lease.generation
                > match effects[1] {
                    Action::Release { lease } => lease.generation,
                    _ => unreachable!(),
                }
        );
    }
}
