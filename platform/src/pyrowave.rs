//! Portable contract for the opt-in PyroWave codec backend.
//! This module contains no platform or native-code dependencies.

use std::fmt;

const MIN_DIMENSION: u32 = 32;
const MAX_WIDTH: u32 = 1920;
const MAX_HEIGHT: u32 = 1080;
const MAX_FRAME_BUDGET_BYTES: usize = 8 * 1024 * 1024;
const MAX_PACKETS: usize = 8192;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodecConfig {
    pub width: u32,
    pub height: u32,
    pub frame_budget_bytes: usize,
}

impl CodecConfig {
    pub fn validate(self) -> Result<Self, CodecError> {
        if self.width < MIN_DIMENSION
            || self.height < MIN_DIMENSION
            || self.width > MAX_WIDTH
            || self.height > MAX_HEIGHT
            || self.width % 2 != 0
            || self.height % 2 != 0
        {
            return Err(CodecError::InvalidDimensions);
        }
        if self.frame_budget_bytes == 0 || self.frame_budget_bytes > MAX_FRAME_BUDGET_BYTES {
            return Err(CodecError::InvalidBudget);
        }
        Ok(self)
    }

    /// Maximum packet count accepted from a codec batch (wire cap).
    pub const fn max_packets(self) -> usize {
        MAX_PACKETS
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecError {
    InvalidDimensions,
    InvalidBuffer,
    InvalidBudget,
    LimitExceeded,
    CodecFailure,
    IncompleteFrame,
    GpuFailure,
    OutOfMemory,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidDimensions => "invalid codec dimensions",
            Self::InvalidBuffer => "invalid codec buffer",
            Self::InvalidBudget => "invalid codec frame budget",
            Self::LimitExceeded => "codec limit exceeded",
            Self::CodecFailure => "codec operation failed",
            Self::IncompleteFrame => "incomplete codec frame",
            Self::GpuFailure => "codec GPU operation failed",
            Self::OutOfMemory => "codec allocation failed",
        })
    }
}

impl std::error::Error for CodecError {}

pub trait Encoder {
    /// Input is tight packed I420: Y plane followed by U then V.
    fn encode(&mut self, i420: &[u8]) -> Result<Vec<Vec<u8>>, CodecError>;
}

pub trait Decoder {
    /// Decode one complete frame from its packet slices into tight packed I420.
    fn decode(&mut self, packets: &[&[u8]]) -> Result<Vec<u8>, CodecError>;
}

#[derive(Clone, Copy)]
pub struct Backend {
    pub encoder: fn(CodecConfig) -> Result<Box<dyn Encoder>, CodecError>,
    pub decoder: fn(CodecConfig) -> Result<Box<dyn Decoder>, CodecError>,
}
