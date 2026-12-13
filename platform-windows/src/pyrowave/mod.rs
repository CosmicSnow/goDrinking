//! Windows/MSVC PyroWave buffer adapter.
//!
//! Experimental adapter. Enabling it requires explicitly provisioned pinned
//! source, Vulkan headers, and matching PyroWave import library/DLL. The bridge
//! never probes DLL names or paths.
#![cfg(all(target_os = "windows", feature = "pyrowave-experimental"))]

use golive_platform::pyrowave::{Backend, CodecConfig, CodecError, Decoder, Encoder};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;

const MAX_WIDTH: u32 = 1920;
const MAX_HEIGHT: u32 = 1080;
const MAX_FRAME_BUDGET: usize = 8 * 1024 * 1024;
const MAX_PACKETS: usize = 8192;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PacketExtent {
    offset: usize,
    size: usize,
}

unsafe extern "C" {
    fn glv_pyro_create(
        width: u32,
        height: u32,
        byte_budget: usize,
        out_context: *mut *mut c_void,
    ) -> i32;
    fn glv_pyro_destroy(context: *mut c_void);
    fn glv_pyro_encode(
        context: *mut c_void,
        y: *const u8,
        y_size: usize,
        u: *const u8,
        u_size: usize,
        v: *const u8,
        v_size: usize,
        packet_bytes: *mut u8,
        packet_capacity: usize,
        packets: *mut PacketExtent,
        packet_capacity_count: usize,
        out_byte_count: *mut usize,
        out_packet_count: *mut usize,
    ) -> i32;
    fn glv_pyro_decode(
        context: *mut c_void,
        packet_bytes: *const u8,
        byte_count: usize,
        packets: *const PacketExtent,
        packet_count: usize,
        y: *mut u8,
        y_capacity: usize,
        u: *mut u8,
        u_capacity: usize,
        v: *mut u8,
        v_capacity: usize,
    ) -> i32;
}

fn map_status(status: i32) -> Result<(), CodecError> {
    match status {
        0 => Ok(()),
        1 => Err(CodecError::InvalidBuffer),
        2 => Err(CodecError::LimitExceeded),
        3 => Err(CodecError::CodecFailure),
        4 => Err(CodecError::IncompleteFrame),
        5 => Err(CodecError::GpuFailure),
        6 => Err(CodecError::InvalidBuffer),
        7 => Err(CodecError::OutOfMemory),
        _ => Err(CodecError::CodecFailure),
    }
}

fn try_zeroed(size: usize) -> Result<Vec<u8>, CodecError> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| CodecError::OutOfMemory)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

fn plane_sizes(config: CodecConfig) -> Result<(usize, usize, usize), CodecError> {
    let config = config.validate()?;
    if config.width > MAX_WIDTH || config.height > MAX_HEIGHT {
        return Err(CodecError::InvalidDimensions);
    }
    if config.frame_budget_bytes > MAX_FRAME_BUDGET {
        return Err(CodecError::InvalidBudget);
    }
    let y_size = (config.width as usize)
        .checked_mul(config.height as usize)
        .ok_or(CodecError::InvalidDimensions)?;
    let c_size = y_size / 4;
    let total = y_size
        .checked_add(c_size)
        .and_then(|n| n.checked_add(c_size))
        .ok_or(CodecError::InvalidDimensions)?;
    Ok((y_size, c_size, total))
}

fn check_extents(
    packets: &[PacketExtent],
    byte_count: usize,
    byte_budget: usize,
) -> Result<(), CodecError> {
    if packets.is_empty() || packets.len() > MAX_PACKETS || byte_count > byte_budget {
        return Err(CodecError::LimitExceeded);
    }
    let mut cursor = 0usize;
    for packet in packets {
        if packet.size == 0 || packet.offset != cursor {
            return Err(CodecError::InvalidBuffer);
        }
        cursor = cursor
            .checked_add(packet.size)
            .filter(|end| *end <= byte_count)
            .ok_or(CodecError::InvalidBuffer)?;
    }
    if cursor != byte_count {
        return Err(CodecError::InvalidBuffer);
    }
    Ok(())
}

/// Native object lifetime is confined to the factory's consuming worker.
/// This marker intentionally keeps the Rust adapter !Send and !Sync.
struct NativeContext {
    raw: NonNull<c_void>,
    config: CodecConfig,
    y_size: usize,
    c_size: usize,
    packed_size: usize,
    packet_bytes: Vec<u8>,
    packet_extents: Vec<PacketExtent>,
    decode_y: Vec<u8>,
    decode_u: Vec<u8>,
    decode_v: Vec<u8>,
    _thread_confined: PhantomData<Rc<()>>,
}

impl NativeContext {
    fn new(config: CodecConfig) -> Result<Self, CodecError> {
        let config = config.validate()?;
        let (y_size, c_size, packed_size) = plane_sizes(config)?;
        let packet_bytes = try_zeroed(config.frame_budget_bytes)?;
        let mut packet_extents = Vec::new();
        packet_extents
            .try_reserve_exact(MAX_PACKETS)
            .map_err(|_| CodecError::OutOfMemory)?;
        packet_extents.resize(MAX_PACKETS, PacketExtent::default());
        let decode_y = try_zeroed(y_size)?;
        let decode_u = try_zeroed(c_size)?;
        let decode_v = try_zeroed(c_size)?;
        let mut raw = std::ptr::null_mut();
        // SAFETY: output points to initialized local storage; validated scalar
        // dimensions and budget cross the C ABI, never Rust enums.
        map_status(unsafe {
            glv_pyro_create(
                config.width,
                config.height,
                config.frame_budget_bytes,
                &mut raw,
            )
        })?;
        let raw = NonNull::new(raw).ok_or(CodecError::CodecFailure)?;
        Ok(Self {
            raw,
            config,
            y_size,
            c_size,
            packed_size,
            packet_bytes,
            packet_extents,
            decode_y,
            decode_u,
            decode_v,
            _thread_confined: PhantomData,
        })
    }

    fn encode(&mut self, i420: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
        if i420.len() != self.packed_size {
            return Err(CodecError::InvalidBuffer);
        }
        let (y, tail) = i420.split_at(self.y_size);
        let (u, v) = tail.split_at(self.c_size);
        let (mut byte_count, mut packet_count) = (0usize, 0usize);
        // SAFETY: all slices are exact fixed-size planes, writable outputs
        // remain owned and valid for the synchronous native call.
        let status = unsafe {
            glv_pyro_encode(
                self.raw.as_ptr(),
                y.as_ptr(),
                y.len(),
                u.as_ptr(),
                u.len(),
                v.as_ptr(),
                v.len(),
                self.packet_bytes.as_mut_ptr(),
                self.packet_bytes.len(),
                self.packet_extents.as_mut_ptr(),
                self.packet_extents.len(),
                &mut byte_count,
                &mut packet_count,
            )
        };
        map_status(status)?;
        if packet_count > self.packet_extents.len() || byte_count > self.packet_bytes.len() {
            return Err(CodecError::CodecFailure);
        }
        let extents = &self.packet_extents[..packet_count];
        check_extents(extents, byte_count, self.config.frame_budget_bytes)?;
        let mut packets = Vec::new();
        packets
            .try_reserve_exact(packet_count)
            .map_err(|_| CodecError::OutOfMemory)?;
        for extent in extents {
            let end = extent
                .offset
                .checked_add(extent.size)
                .ok_or(CodecError::InvalidBuffer)?;
            let source = self
                .packet_bytes
                .get(extent.offset..end)
                .ok_or(CodecError::InvalidBuffer)?;
            let mut packet = Vec::new();
            packet
                .try_reserve_exact(source.len())
                .map_err(|_| CodecError::OutOfMemory)?;
            packet.extend_from_slice(source);
            packets.push(packet);
        }
        Ok(packets)
    }

    fn decode(&mut self, packets: &[&[u8]]) -> Result<Vec<u8>, CodecError> {
        if packets.is_empty() || packets.len() > MAX_PACKETS {
            return Err(CodecError::InvalidBuffer);
        }
        let mut byte_count = 0usize;
        for packet in packets {
            if packet.is_empty() {
                return Err(CodecError::InvalidBuffer);
            }
            byte_count = byte_count
                .checked_add(packet.len())
                .filter(|size| *size <= self.config.frame_budget_bytes)
                .ok_or(CodecError::LimitExceeded)?;
        }
        self.packet_bytes.clear();
        self.packet_bytes
            .try_reserve_exact(byte_count)
            .map_err(|_| CodecError::OutOfMemory)?;
        self.packet_extents.clear();
        self.packet_extents
            .try_reserve_exact(packets.len())
            .map_err(|_| CodecError::OutOfMemory)?;
        for packet in packets {
            let offset = self.packet_bytes.len();
            self.packet_bytes.extend_from_slice(packet);
            self.packet_extents.push(PacketExtent {
                offset,
                size: packet.len(),
            });
        }
        check_extents(
            &self.packet_extents,
            byte_count,
            self.config.frame_budget_bytes,
        )?;
        // SAFETY: packet storage and records are validated, all decoded plane
        // slices have exact dimensions and remain exclusively borrowed.
        let status = unsafe {
            glv_pyro_decode(
                self.raw.as_ptr(),
                self.packet_bytes.as_ptr(),
                byte_count,
                self.packet_extents.as_ptr(),
                self.packet_extents.len(),
                self.decode_y.as_mut_ptr(),
                self.decode_y.len(),
                self.decode_u.as_mut_ptr(),
                self.decode_u.len(),
                self.decode_v.as_mut_ptr(),
                self.decode_v.len(),
            )
        };
        map_status(status)?;
        let mut packed = try_zeroed(self.packed_size)?;
        let (y, tail) = packed.split_at_mut(self.y_size);
        let (u, v) = tail.split_at_mut(self.c_size);
        y.copy_from_slice(&self.decode_y);
        u.copy_from_slice(&self.decode_u);
        v.copy_from_slice(&self.decode_v);
        Ok(packed)
    }
}

impl Drop for NativeContext {
    fn drop(&mut self) {
        // SAFETY: unique owner, destroyed once on the creating thread.
        unsafe { glv_pyro_destroy(self.raw.as_ptr()) }
    }
}

struct PyroEncoder(NativeContext);
impl Encoder for PyroEncoder {
    fn encode(&mut self, i420: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
        self.0.encode(i420)
    }
}

struct PyroDecoder(NativeContext);
impl Decoder for PyroDecoder {
    fn decode(&mut self, packets: &[&[u8]]) -> Result<Vec<u8>, CodecError> {
        self.0.decode(packets)
    }
}

fn make_encoder(config: CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
    Ok(Box::new(PyroEncoder(NativeContext::new(config)?)))
}

fn make_decoder(config: CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
    Ok(Box::new(PyroDecoder(NativeContext::new(config)?)))
}

/// Function-pointer factory for the portable platform contract. Not exported
/// until the Windows target plugin chooses and provisions its native import library.
pub fn backend() -> Backend {
    Backend {
        encoder: make_encoder,
        decoder: make_decoder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_extent_validation_rejects_gaps_overlap_zero_and_overflow() {
        assert_eq!(
            check_extents(
                &[
                    PacketExtent { offset: 0, size: 3 },
                    PacketExtent { offset: 3, size: 2 },
                ],
                5,
                8,
            ),
            Ok(())
        );
        for bad in [
            vec![PacketExtent { offset: 1, size: 2 }],
            vec![PacketExtent { offset: 0, size: 0 }],
            vec![
                PacketExtent { offset: 0, size: 2 },
                PacketExtent { offset: 1, size: 2 },
            ],
            vec![PacketExtent {
                offset: 0,
                size: usize::MAX,
            }],
        ] {
            assert_eq!(check_extents(&bad, 4, 8), Err(CodecError::InvalidBuffer));
        }
        assert_eq!(
            check_extents(&[PacketExtent { offset: 0, size: 9 }], 9, 8),
            Err(CodecError::LimitExceeded)
        );
    }

    #[test]
    fn dimensions_and_budget_caps_match_portable_contract() {
        assert!(plane_sizes(CodecConfig {
            width: 1920,
            height: 1080,
            frame_budget_bytes: MAX_FRAME_BUDGET,
        })
        .is_ok());
        assert_eq!(
            plane_sizes(CodecConfig {
                width: 1922,
                height: 1080,
                frame_budget_bytes: 1024,
            }),
            Err(CodecError::InvalidDimensions)
        );
        assert_eq!(
            plane_sizes(CodecConfig {
                width: 64,
                height: 64,
                frame_budget_bytes: MAX_FRAME_BUDGET + 1,
            }),
            Err(CodecError::InvalidBudget)
        );
    }
}
