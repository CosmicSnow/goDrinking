//! Bounded, canonical SDP fmtp profile for the private PyroWave codec.
//!
//! The MIME type identifies the codec. Version 2 negotiates only a locally
//! allowlisted geometry/rate tuple; frame budgets are derived locally and are
//! never accepted from remote fmtp input.

use crate::pyrowave_wire;
use golive_platform::pyrowave::CodecConfig;
use std::fmt;

const MAX_FMTP_BYTES: usize = 64;
const BUDGET_640: usize = 96 * 1024;
const BUDGET_960: usize = 144 * 1024;
const RTP_CLOCK_RATE: u32 = 90_000;

/// Exact locally supported wire profile. Construct or parse it before use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PyrowaveProfile {
    width: u32,
    height: u32,
    fps: u32,
}

/// Typed rejection reasons for untrusted format parameters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfileError {
    InputTooLong,
    Malformed,
    UnknownKey,
    DuplicateKey,
    MissingField,
    UnsupportedVersion,
    UnsupportedProfile,
    NonCanonical,
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InputTooLong => "PyroWave fmtp exceeds size limit",
            Self::Malformed => "malformed PyroWave fmtp",
            Self::UnknownKey => "unknown PyroWave fmtp key",
            Self::DuplicateKey => "duplicate PyroWave fmtp key",
            Self::MissingField => "missing PyroWave fmtp field",
            Self::UnsupportedVersion => "unsupported PyroWave fmtp version",
            Self::UnsupportedProfile => "unsupported PyroWave profile",
            Self::NonCanonical => "non-canonical PyroWave fmtp",
        })
    }
}

impl std::error::Error for ProfileError {}

impl PyrowaveProfile {
    /// Validate and construct one of the four supported dimension/FPS pairs.
    pub const fn new(width: u32, height: u32, fps: u32) -> Result<Self, ProfileError> {
        if !allowed(width, height, fps) {
            return Err(ProfileError::UnsupportedProfile);
        }
        Ok(Self { width, height, fps })
    }

    /// Parse the exact canonical `version=2;width=…;height=…;fps=…` form.
    /// Input length is checked before scanning; parsing performs no heap
    /// allocation and does not silently map missing/legacy parameters.
    pub fn parse_fmtp(input: &str) -> Result<Self, ProfileError> {
        if input.len() > MAX_FMTP_BYTES {
            return Err(ProfileError::InputTooLong);
        }
        let mut version = None;
        let mut width = None;
        let mut height = None;
        let mut fps = None;
        let mut field_count = 0;
        let mut canonical_order = true;

        for field in input.split(';') {
            field_count += 1;
            if field.is_empty() {
                return Err(ProfileError::MissingField);
            }
            let (key, value) = field.split_once('=').ok_or(ProfileError::Malformed)?;
            if value.is_empty() || value.contains('=') {
                return Err(ProfileError::Malformed);
            }
            let (slot, key_index) = match key {
                "version" => (&mut version, 0),
                "width" => (&mut width, 1),
                "height" => (&mut height, 2),
                "fps" => (&mut fps, 3),
                _ => return Err(ProfileError::UnknownKey),
            };
            if slot.is_some() {
                return Err(ProfileError::DuplicateKey);
            }
            let number = parse_decimal(value)?;
            *slot = Some(number);
            if key_index != field_count - 1 {
                canonical_order = false;
            }
        }

        let version = version.ok_or(ProfileError::MissingField)?;
        if version != 2 {
            return Err(ProfileError::UnsupportedVersion);
        }
        if field_count != 4 || width.is_none() || height.is_none() || fps.is_none() {
            return Err(ProfileError::MissingField);
        }
        if !canonical_order {
            return Err(ProfileError::NonCanonical);
        }
        Self::new(width.unwrap(), height.unwrap(), fps.unwrap())
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn fps(self) -> u32 {
        self.fps
    }

    /// Canonical representation suitable for the private codec fmtp line.
    pub fn fmtp(self) -> String {
        format!(
            "version=2;width={};height={};fps={}",
            self.width, self.height, self.fps
        )
    }

    /// Codec allocation config with a locally derived bounded frame budget.
    pub const fn codec_config(self) -> CodecConfig {
        CodecConfig {
            width: self.width,
            height: self.height,
            frame_budget_bytes: if self.width == 640 {
                BUDGET_640
            } else {
                BUDGET_960
            },
        }
    }

    /// Per-frame RTP timestamp increment at the private codec's 90 kHz clock.
    pub const fn timestamp_step(self) -> u32 {
        RTP_CLOCK_RATE / self.fps
    }
}

/// Conservative upper bound for the wire frame representation, including
/// per-packet record headers at the wire protocol's packet-count maximum.
pub const fn max_wire_frame_bytes(profile: PyrowaveProfile) -> usize {
    profile.codec_config().frame_budget_bytes + 2 + 4 * pyrowave_wire::MAX_PACKETS
}

const fn allowed(width: u32, height: u32, fps: u32) -> bool {
    ((width == 640 && height == 360) || (width == 960 && height == 540)) && (fps == 15 || fps == 30)
}

fn parse_decimal(value: &str) -> Result<u32, ProfileError> {
    if value.is_empty() {
        return Err(ProfileError::Malformed);
    }
    let mut number = 0u32;
    for byte in value.bytes() {
        if !byte.is_ascii_digit() {
            return Err(ProfileError::Malformed);
        }
        number = number
            .checked_mul(10)
            .and_then(|n| n.checked_add(u32::from(byte - b'0')))
            .ok_or(ProfileError::Malformed)?;
    }
    if value.len() > 1 && value.starts_with('0') {
        return Err(ProfileError::NonCanonical);
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_allowlist_roundtrips_and_derives_budgets_and_clock_steps() {
        for (width, height, fps, budget, step) in [
            (640, 360, 15, BUDGET_640, 6_000),
            (640, 360, 30, BUDGET_640, 3_000),
            (960, 540, 15, BUDGET_960, 6_000),
            (960, 540, 30, BUDGET_960, 3_000),
        ] {
            let profile = PyrowaveProfile::new(width, height, fps).unwrap();
            let fmtp = profile.fmtp();
            assert_eq!(PyrowaveProfile::parse_fmtp(&fmtp), Ok(profile));
            assert_eq!(profile.codec_config().frame_budget_bytes, budget);
            assert_eq!(profile.timestamp_step(), step);
            assert_eq!(
                profile.codec_config().validate(),
                Ok(profile.codec_config())
            );
            assert!(max_wire_frame_bytes(profile) <= pyrowave_wire::MAX_FRAME_BYTES);
        }
    }

    #[test]
    fn rejects_unsupported_dimensions_rates_and_extremes() {
        for tuple in [
            (0, 360, 30),
            (640, 0, 30),
            (641, 360, 30),
            (640, 361, 30),
            (1280, 720, 30),
            (640, 360, 0),
            (640, 360, 60),
            (u32::MAX, 360, 30),
            (640, u32::MAX, 30),
            (640, 360, u32::MAX),
        ] {
            assert_eq!(
                PyrowaveProfile::new(tuple.0, tuple.1, tuple.2),
                Err(ProfileError::UnsupportedProfile)
            );
        }
    }

    #[test]
    fn rejects_missing_legacy_unknown_duplicate_and_wrong_version() {
        for (text, error) in [
            ("", ProfileError::MissingField),
            ("version=1", ProfileError::UnsupportedVersion),
            ("width=640;height=360;fps=30", ProfileError::MissingField),
            ("version=2;width=640;height=360", ProfileError::MissingField),
            (
                "version=2;width=640;width=640;height=360;fps=30",
                ProfileError::DuplicateKey,
            ),
            (
                "version=2;width=640;height=360;fps=30;codec=x",
                ProfileError::UnknownKey,
            ),
        ] {
            assert_eq!(PyrowaveProfile::parse_fmtp(text), Err(error), "{text}");
        }
    }

    #[test]
    fn rejects_malformed_noncanonical_and_overlong_input() {
        for text in [
            "version=2;width=640;height=360;fps=",
            "version=2;width=+640;height=360;fps=30",
            "version=2;width=4294967296;height=360;fps=30",
            "version=2;width=0640;height=360;fps=30",
            "width=640;version=2;height=360;fps=30",
            "version=2;width=640;height=360;fps=30;",
        ] {
            assert!(PyrowaveProfile::parse_fmtp(text).is_err(), "{text}");
        }
        assert_eq!(
            PyrowaveProfile::parse_fmtp(&"x".repeat(MAX_FMTP_BYTES + 1)),
            Err(ProfileError::InputTooLong)
        );
        assert_eq!(
            PyrowaveProfile::parse_fmtp("version==2"),
            Err(ProfileError::Malformed)
        );
    }
}
