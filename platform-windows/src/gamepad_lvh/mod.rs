//! Default-off, experimental Windows virtual-gamepad adapter.
//!
//! This module is inert until a caller explicitly invokes `Runtime::create`
//! and then `Runtime::create_xbox_series`. It does not activate a driver or
//! install/bundle anything. A licensed, already-installed backend and native
//! Windows validation are external prerequisites; see README.md.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Unsupported,
    Unavailable,
    NotLicensed,
    Denied,
    Closed,
    InvalidInput,
    BackendFailure,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub buttons: u32,
    pub axes: [i16; 4],
    pub triggers: [u16; 2],
}

impl GamepadState {
    pub const fn neutral() -> Self {
        Self {
            buttons: 0,
            axes: [0; 4],
            triggers: [0; 2],
        }
    }

    fn valid(self) -> bool {
        self.buttons & !((1 << 17) - 1) == 0
            && self.axes.iter().all(|axis| (-32767..=32767).contains(axis))
            && self.triggers.iter().all(|trigger| *trigger <= 32767)
    }
}

/// Convert the C ABI's fixed-width integer status without ever interpreting
/// foreign bits as a Rust enum (invalid C enum discriminants are UB).
fn status_from_abi(code: i32) -> Result<(), Status> {
    match code {
        0 => Ok(()),
        1 => Err(Status::InvalidInput),
        2 => Err(Status::Unavailable),
        3 => Err(Status::NotLicensed),
        4 => Err(Status::Denied),
        5 => Err(Status::Closed),
        6 => Err(Status::BackendFailure),
        7 => Err(Status::Unsupported),
        _ => Err(Status::BackendFailure),
    }
}

fn null_create_result(code: i32) -> Result<(), Status> {
    status_from_abi(code)?;
    Err(Status::BackendFailure)
}

#[cfg(windows)]
mod native {
    use super::{GamepadState, Status};
    use std::marker::PhantomData;
    use std::os::raw::c_int;
    use std::rc::Rc;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct AbiInput {
        buttons: u32,
        axes: [i16; 4],
        triggers: [u16; 2],
    }

    enum AbiRuntime {}
    enum AbiSlot {}

    #[link(name = "golive_lvh_gamepad_shim", kind = "static")]
    extern "C" {
        fn lvh_gp_probe_available(out_available: *mut c_int) -> c_int;
        fn lvh_gp_runtime_create() -> *mut AbiRuntime;
        fn lvh_gp_runtime_destroy(runtime: *mut AbiRuntime);
        fn lvh_gp_slot_create_xbox_series(
            runtime: *mut AbiRuntime,
            out_status: *mut c_int,
        ) -> *mut AbiSlot;
        fn lvh_gp_slot_submit(slot: *mut AbiSlot, input: *const AbiInput) -> c_int;
        fn lvh_gp_slot_submit_neutral(slot: *mut AbiSlot) -> c_int;
        fn lvh_gp_slot_close(slot: *mut AbiSlot) -> c_int;
        fn lvh_gp_slot_destroy(slot: *mut AbiSlot);
    }

    pub(super) fn probe() -> Result<bool, Status> {
        let mut available = 0;
        // SAFETY: pointer targets a live c_int for the duration of this call.
        super::status_from_abi(unsafe { lvh_gp_probe_available(&mut available) })?;
        Ok(available != 0)
    }

    pub struct Runtime {
        raw: *mut AbiRuntime,
        // Native API is synchronous and unsynchronized: keep it thread-local.
        _not_send_sync: PhantomData<Rc<()>>,
    }

    impl Runtime {
        pub fn create() -> Result<Self, Status> {
            // SAFETY: constructor returns an owning opaque pointer or null.
            let raw = unsafe { lvh_gp_runtime_create() };
            if raw.is_null() {
                Err(Status::Unavailable)
            } else {
                Ok(Self {
                    raw,
                    _not_send_sync: PhantomData,
                })
            }
        }

        /// Explicitly creates the only supported virtual profile. This call
        /// may create a device; callers must gate it on local user consent.
        pub fn create_xbox_series(&self) -> Result<Slot<'_>, Status> {
            let mut result: c_int = 6;
            // SAFETY: runtime is live and borrowed; C ABI returns an owned slot.
            let raw = unsafe { lvh_gp_slot_create_xbox_series(self.raw, &mut result) };
            if raw.is_null() {
                return super::null_create_result(result);
            }
            if let Err(error) = super::status_from_abi(result) {
                // A malformed shim response must not leak an allocated slot.
                // SAFETY: non-null is an owned slot handle from this ABI.
                unsafe { lvh_gp_slot_destroy(raw) };
                return Err(error);
            }
            Ok(Slot {
                raw,
                closed: false,
                _runtime: PhantomData,
                _not_send_sync: PhantomData,
            })
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            // All Slot values borrow Runtime, so Rust prevents this while
            // wrappers exist. C runtime destruction owns any residual slots.
            // SAFETY: pointer came from runtime_create and is consumed once.
            unsafe { lvh_gp_runtime_destroy(self.raw) };
        }
    }

    pub struct Slot<'runtime> {
        raw: *mut AbiSlot,
        closed: bool,
        _runtime: PhantomData<&'runtime Runtime>,
        _not_send_sync: PhantomData<Rc<()>>,
    }

    impl Slot<'_> {
        pub fn submit(&mut self, state: GamepadState) -> Result<(), Status> {
            if !state.valid() {
                return Err(Status::InvalidInput);
            }
            let input = AbiInput {
                buttons: state.buttons,
                axes: state.axes,
                triggers: state.triggers,
            };
            // SAFETY: slot remains owned and live for self's lifetime.
            super::status_from_abi(unsafe { lvh_gp_slot_submit(self.raw, &input) })
        }

        pub fn neutralize(&mut self) -> Result<(), Status> {
            // SAFETY: slot remains owned and live for self's lifetime.
            super::status_from_abi(unsafe { lvh_gp_slot_submit_neutral(self.raw) })
        }

        pub fn close(&mut self) -> Result<(), Status> {
            if self.closed {
                return Ok(());
            }
            // C close performs neutral-submit then close and is idempotent.
            // SAFETY: slot remains owned and live for self's lifetime.
            let result = super::status_from_abi(unsafe { lvh_gp_slot_close(self.raw) });
            self.closed = true;
            result
        }
    }

    impl Drop for Slot<'_> {
        fn drop(&mut self) {
            // C destroy closes only if open, removes itself from its owning
            // runtime, then frees. Never separately destroy from Runtime too.
            // SAFETY: this wrapper is the unique owner of this returned slot.
            unsafe { lvh_gp_slot_destroy(self.raw) };
        }
    }

    pub(super) use Runtime as NativeRuntime;
    pub(super) use Slot as NativeSlot;
}

/// Portable status probe. On non-Windows targets this always reports
/// `Unsupported` without referencing the native shim.
pub fn probe_available() -> Result<bool, Status> {
    #[cfg(windows)]
    {
        native::probe()
    }
    #[cfg(not(windows))]
    {
        Err(Status::Unsupported)
    }
}

#[cfg(windows)]
pub use native::{NativeRuntime as Runtime, NativeSlot as Slot};

#[cfg(not(windows))]
pub struct Runtime;

#[cfg(not(windows))]
impl Runtime {
    pub fn create() -> Result<Self, Status> {
        Err(Status::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_abi_status_mapping_is_total_and_unknown_fails_closed() {
        assert_eq!(status_from_abi(0), Ok(()));
        assert_eq!(status_from_abi(1), Err(Status::InvalidInput));
        assert_eq!(status_from_abi(2), Err(Status::Unavailable));
        assert_eq!(status_from_abi(3), Err(Status::NotLicensed));
        assert_eq!(status_from_abi(4), Err(Status::Denied));
        assert_eq!(status_from_abi(5), Err(Status::Closed));
        assert_eq!(status_from_abi(6), Err(Status::BackendFailure));
        assert_eq!(status_from_abi(7), Err(Status::Unsupported));
        assert_eq!(status_from_abi(-1), Err(Status::BackendFailure));
        assert_eq!(status_from_abi(8), Err(Status::BackendFailure));
    }

    #[test]
    fn null_create_with_success_code_is_still_failure() {
        assert_eq!(null_create_result(0), Err(Status::BackendFailure));
        assert_eq!(null_create_result(-99), Err(Status::BackendFailure));
        assert_eq!(null_create_result(3), Err(Status::NotLicensed));
    }

    #[test]
    fn state_contract_matches_core_bounds() {
        assert!(GamepadState::neutral().valid());
        assert!(GamepadState {
            buttons: (1 << 17) - 1,
            axes: [-32767, 32767, 0, 0],
            triggers: [0, 32767]
        }
        .valid());
        assert!(!GamepadState {
            buttons: 1 << 17,
            ..Default::default()
        }
        .valid());
        assert!(!GamepadState {
            axes: [i16::MIN, 0, 0, 0],
            ..Default::default()
        }
        .valid());
        assert!(!GamepadState {
            triggers: [32768, 0],
            ..Default::default()
        }
        .valid());
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_is_explicitly_unsupported() {
        assert_eq!(probe_available(), Err(Status::Unsupported));
        assert!(matches!(Runtime::create(), Err(Status::Unsupported)));
    }
}
