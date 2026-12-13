//! Consent and bounded state for a future remote-controller feature.
//!
//! This module is deliberately not connected to signaling, a data channel,
//! HID APIs, or input injection. A host-owned connection must supply the
//! verified current watcher fence to `grant`; remote peers cannot grant
//! themselves. The host of each video grants individually (up to four
//! simultaneous controllers), never all room members automatically.
//! Snapshots are raw numeric state only. Callers own transport, and must
//! translate returned abstract actions to their own platform/input layer.
//! They must enact actions synchronously while holding their lock/lease
//! ownership: delayed actions could otherwise affect a newly reused slot.

use crate::owner::Fence;
use std::time::{Duration, Instant};

pub mod rtc;
pub mod session;
pub mod wire;

pub const MAX_CONTROLLERS: usize = 4;
/// Standard Gamepad button indexes 0 through 16, inclusive.
pub const BUTTON_COUNT: u32 = 17;
const BUTTON_MASK: u32 = (1 << BUTTON_COUNT) - 1;
const AXIS_LIMIT: i16 = 32_767;
const TRIGGER_LIMIT: u16 = 32_767;

/// Fixed, host-safe numeric snapshot; button bits above `BUTTON_COUNT` and
/// values outside the standard signed-axis/unsigned-trigger ranges are invalid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControllerState {
    pub buttons: u32,
    /// Left/right sticks, each with a horizontal and vertical axis.
    pub axes: [i16; 4],
    pub triggers: [u16; 2],
}

impl ControllerState {
    /// Deterministic all-released/all-centered controller state.
    pub const fn neutral() -> Self {
        Self {
            buttons: 0,
            axes: [0; 4],
            triggers: [0; 2],
        }
    }

    pub fn is_valid(&self) -> bool {
        self.buttons & !BUTTON_MASK == 0
            && self
                .axes
                .iter()
                .all(|v| (-AXIS_LIMIT..=AXIS_LIMIT).contains(v))
            && self.triggers.iter().all(|v| *v <= TRIGGER_LIMIT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub slot: u8,
    /// Monotonic within this manager; never reused. Exhaustion fails closed.
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Apply {
        lease: Lease,
        state: ControllerState,
    },
    Neutralize {
        lease: Lease,
    },
    Release {
        lease: Lease,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidFence,
    AlreadyGranted,
    Full,
    Unknown,
    GenerationExhausted,
}

struct Member {
    fence: Fence,
    lease: Lease,
    last_sequence: Option<u64>,
    last_seen: Instant,
    initial_deadline: Instant,
}

fn expired(member: &Member, now: Instant) -> bool {
    match member.last_sequence {
        None => now >= member.initial_deadline,
        Some(_) => {
            now.saturating_duration_since(member.last_seen) >= GamepadControllers::SNAPSHOT_TIMEOUT
        }
    }
}

/// Pure state machine. `INITIAL_GRACE` permits a newly granted controller to
/// send its first accepted snapshot; thereafter `SNAPSHOT_TIMEOUT` is the
/// watchdog interval. The embedding host must call `tick` and enact actions.
/// Apply/neutralize/release must be enacted synchronously under the caller's
/// lock/lease ownership; do not queue them past a grant/revoke or slot reuse.
pub struct GamepadControllers {
    members: [Option<Member>; MAX_CONTROLLERS],
    next_generation: u64,
}

impl Default for GamepadControllers {
    fn default() -> Self {
        Self {
            members: std::array::from_fn(|_| None),
            next_generation: 1,
        }
    }
}

impl GamepadControllers {
    pub const INITIAL_GRACE: Duration = Duration::from_secs(5);
    pub const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(2);

    /// Explicit host consent for one verified active watcher link.
    pub fn grant(&mut self, fence: Fence, now: Instant) -> Result<Lease, Error> {
        if fence.share.is_none() || fence.link.is_none() {
            return Err(Error::InvalidFence);
        }
        if self
            .members
            .iter()
            .flatten()
            .any(|m| m.fence.link == fence.link)
        {
            return Err(Error::AlreadyGranted);
        }
        let slot = self
            .members
            .iter()
            .position(Option::is_none)
            .ok_or(Error::Full)?;
        let generation = self.next_generation;
        if generation == 0 {
            return Err(Error::GenerationExhausted);
        }
        self.next_generation = generation
            .checked_add(1)
            .ok_or(Error::GenerationExhausted)?;
        let lease = Lease {
            slot: slot as u8,
            generation,
        };
        self.members[slot] = Some(Member {
            fence,
            lease,
            last_sequence: None,
            last_seen: now,
            initial_deadline: now + Self::INITIAL_GRACE,
        });
        Ok(lease)
    }

    /// Explicit host revocation. Always neutralizes before releasing the slot.
    pub fn revoke(&mut self, fence: Fence) -> Result<[Option<Action>; 2], Error> {
        let slot = self.find_fence(fence).ok_or(Error::Unknown)?;
        let member = self.members[slot].take().expect("located member");
        Ok([
            Some(Action::Neutralize {
                lease: member.lease,
            }),
            Some(Action::Release {
                lease: member.lease,
            }),
        ])
    }

    /// Connection teardown/reset; stale or absent fences are harmless.
    pub fn disconnect(&mut self, fence: Fence) -> [Option<Action>; 2] {
        self.revoke(fence).unwrap_or([None, None])
    }

    /// Clear all current members in slot order. Lease generation is preserved.
    pub fn reset_all(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        for member in &mut self.members {
            if let Some(m) = member.take() {
                actions.push(Action::Neutralize { lease: m.lease });
                actions.push(Action::Release { lease: m.lease });
            }
        }
        actions
    }

    /// Accept only strictly increasing sequences under the current lease.
    /// Stale/wrong leases, duplicates and out-of-order snapshots yield no action
    /// and cannot refresh the watchdog.
    pub fn snapshot(
        &mut self,
        fence: Fence,
        lease: Lease,
        sequence: u64,
        state: ControllerState,
        now: Instant,
    ) -> Option<Action> {
        if !state.is_valid() {
            return None;
        }
        let member = self
            .members
            .iter_mut()
            .flatten()
            .find(|m| m.fence == fence && m.lease == lease)?;
        if expired(member, now) {
            return None;
        }
        if member.last_sequence.is_some_and(|last| sequence <= last) {
            return None;
        }
        member.last_sequence = Some(sequence);
        member.last_seen = now;
        Some(Action::Apply { lease, state })
    }

    /// Expire uninitialized or silent members, neutralizing before slot release.
    pub fn tick(&mut self, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        for member in &mut self.members {
            if member.as_ref().is_some_and(|m| expired(m, now)) {
                let m = member.take().expect("expired member");
                actions.push(Action::Neutralize { lease: m.lease });
                actions.push(Action::Release { lease: m.lease });
            }
        }
        actions
    }

    fn find_fence(&self, fence: Fence) -> Option<usize> {
        self.members
            .iter()
            .position(|m| m.as_ref().is_some_and(|m| m.fence == fence))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{AttemptId, LinkId, SessionId, ShareId};

    fn fence(link: u128, attempt: u128) -> Fence {
        Fence {
            session: SessionId(1),
            share: Some(ShareId(2)),
            link: Some(LinkId(link)),
            attempt: AttemptId(attempt),
        }
    }
    fn state(buttons: u32) -> ControllerState {
        ControllerState {
            buttons,
            ..Default::default()
        }
    }

    #[test]
    fn invalid_fence_and_axis_trigger_bounds_fail_closed() {
        let mut c = GamepadControllers::default();
        let now = Instant::now();
        let invalid = Fence {
            session: SessionId(1),
            share: None,
            link: Some(LinkId(90)),
            attempt: AttemptId(1),
        };
        assert_eq!(c.grant(invalid, now), Err(Error::InvalidFence));

        let valid = fence(91, 1);
        let lease = c.grant(valid, now).unwrap();
        let mut bad_axis = ControllerState::neutral();
        bad_axis.axes[0] = i16::MIN;
        assert!(!bad_axis.is_valid());
        assert_eq!(c.snapshot(valid, lease, 1, bad_axis, now), None);

        let mut bad_trigger = ControllerState::neutral();
        bad_trigger.triggers[1] = TRIGGER_LIMIT + 1;
        assert!(!bad_trigger.is_valid());
        assert_eq!(c.snapshot(valid, lease, 1, bad_trigger, now), None);
        assert_eq!(ControllerState::neutral(), ControllerState::default());
    }

    #[test]
    fn grants_are_individual_bounded_and_slots_are_distinct() {
        let now = Instant::now();
        let mut c = GamepadControllers::default();
        let a = c.grant(fence(1, 1), now).unwrap();
        let b = c.grant(fence(2, 1), now).unwrap();
        assert_eq!((a.slot, b.slot), (0, 1));
        assert_eq!(c.grant(fence(3, 1), now).unwrap().slot, 2);
        assert_eq!(c.grant(fence(4, 1), now).unwrap().slot, 3);
        assert_eq!(c.grant(fence(5, 1), now), Err(Error::Full));
    }

    #[test]
    fn ungranted_old_fence_wrong_lease_and_competing_attempt_do_nothing() {
        let now = Instant::now();
        let mut c = GamepadControllers::default();
        let f = fence(7, 2);
        let l = c.grant(f, now).unwrap();
        assert_eq!(
            c.snapshot(f, l, 1, state(1), now),
            Some(Action::Apply {
                lease: l,
                state: state(1)
            })
        );
        assert_eq!(
            c.snapshot(
                f,
                Lease {
                    generation: l.generation + 1,
                    ..l
                },
                2,
                state(2),
                now
            ),
            None
        );
        assert_eq!(
            c.snapshot(f, l, 2, state(3), now),
            Some(Action::Apply {
                lease: l,
                state: state(3)
            })
        );
        assert_eq!(c.snapshot(f, l, 1, state(0), now), None);
        assert_eq!(c.grant(fence(7, 1), now), Err(Error::AlreadyGranted));
        assert_eq!(c.snapshot(fence(7, 1), l, 3, state(4), now), None);
    }

    #[test]
    fn revoke_timeout_and_reconnect_never_reuse_lease() {
        let now = Instant::now();
        let mut c = GamepadControllers::default();
        let f = fence(8, 1);
        let old = c.grant(f, now).unwrap();
        assert!(c.revoke(f).unwrap().iter().any(Option::is_some));
        let new = c.grant(fence(8, 2), now).unwrap();
        assert_eq!(new.slot, old.slot);
        assert!(new.generation > old.generation);
        assert_eq!(c.snapshot(f, old, 1, state(1), now), None);
        assert_eq!(
            c.tick(now + GamepadControllers::INITIAL_GRACE),
            vec![
                Action::Neutralize { lease: new },
                Action::Release { lease: new }
            ]
        );
        assert!(c.tick(now + Duration::from_secs(20)).is_empty());
    }

    #[test]
    fn accepted_state_refreshes_timeout_but_rejected_state_does_not() {
        let now = Instant::now();
        let mut c = GamepadControllers::default();
        let f = fence(9, 1);
        let l = c.grant(f, now).unwrap();
        assert!(c.snapshot(f, l, 4, state(1), now).is_some());
        assert!(c
            .snapshot(f, l, 4, state(0), now + Duration::from_secs(1))
            .is_none());
        assert!(c.tick(now + Duration::from_millis(1_999)).is_empty());
        assert_eq!(c.tick(now + Duration::from_secs(2)).len(), 2);
    }

    #[test]
    fn disconnect_is_idempotent() {
        let now = Instant::now();
        let mut c = GamepadControllers::default();
        let f = fence(10, 1);
        c.grant(f, now).unwrap();
        assert!(c.disconnect(f).iter().all(Option::is_some));
        assert_eq!(c.disconnect(f), [None, None]);
    }

    #[test]
    fn reset_all_neutralizes_releases_and_keeps_generation_monotonic() {
        let now = Instant::now();
        let mut c = GamepadControllers::default();
        let a = c.grant(fence(11, 1), now).unwrap();
        let b = c.grant(fence(12, 1), now).unwrap();
        assert_eq!(
            c.reset_all(),
            vec![
                Action::Neutralize { lease: a },
                Action::Release { lease: a },
                Action::Neutralize { lease: b },
                Action::Release { lease: b },
            ]
        );
        let next = c.grant(fence(11, 2), now).unwrap();
        assert!(next.generation > b.generation);
    }

    #[test]
    fn invalid_button_bits_and_late_snapshots_are_rejected() {
        let now = Instant::now();
        let mut c = GamepadControllers::default();
        let f = fence(13, 1);
        let l = c.grant(f, now).unwrap();
        assert_eq!(c.snapshot(f, l, 1, state(1 << BUTTON_COUNT), now), None);
        assert_eq!(
            c.snapshot(f, l, 1, state(1), now + GamepadControllers::INITIAL_GRACE),
            None
        );
        assert_eq!(c.tick(now + GamepadControllers::INITIAL_GRACE).len(), 2);

        let f2 = fence(14, 1);
        let l2 = c.grant(f2, now).unwrap();
        assert!(c.snapshot(f2, l2, 1, state(1), now).is_some());
        assert_eq!(
            c.snapshot(
                f2,
                l2,
                2,
                state(2),
                now + GamepadControllers::SNAPSHOT_TIMEOUT
            ),
            None
        );
    }
}
