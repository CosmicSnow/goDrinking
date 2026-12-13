//! Opt-in safe I420 wrapper around the bounded native PyroWave adapter.
//! This module is compiled only with `pyrowave-experimental` on macOS.
mod backend;
pub use backend::backend;
use std::ffi::{c_int, c_void};
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;

const MAX_WIDTH: u32 = 1920;
const MAX_HEIGHT: u32 = 1080;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_PACKETS: usize = 8192;

#[repr(C)]
#[derive(Clone, Debug)]
struct NativePacket {
    offset: usize,
    size: usize,
}

unsafe extern "C" {
    fn glv_pyrowave_create(w: u32, h: u32, budget: usize, out: *mut *mut c_void) -> c_int;
    fn glv_pyrowave_destroy(context: *mut c_void);
    fn glv_pyrowave_encode(
        context: *mut c_void,
        y: *const u8,
        ys: usize,
        u: *const u8,
        us: usize,
        v: *const u8,
        vs: usize,
        bytes: *mut u8,
        capacity: usize,
        packets: *mut NativePacket,
        packet_capacity: usize,
        out_bytes: *mut usize,
        out_packets: *mut usize,
    ) -> c_int;
    fn glv_pyrowave_decode(
        context: *mut c_void,
        bytes: *const u8,
        byte_count: usize,
        packets: *const NativePacket,
        packet_count: usize,
        y: *mut u8,
        ys: usize,
        u: *mut u8,
        us: usize,
        v: *mut u8,
        vs: usize,
    ) -> c_int;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidDimensions,
    InvalidBuffer,
    InvalidBudget,
    LimitExceeded,
    CodecFailure,
    IncompleteFrame,
    GpuFailure,
    OutOfMemory,
}

fn map_result(r: c_int) -> Result<(), Error> {
    match r {
        0 => Ok(()),
        1 => Err(Error::InvalidBuffer),
        2 => Err(Error::LimitExceeded),
        3 => Err(Error::CodecFailure),
        4 => Err(Error::IncompleteFrame),
        5 => Err(Error::GpuFailure),
        6 => Err(Error::InvalidBuffer),
        7 => Err(Error::OutOfMemory),
        _ => Err(Error::CodecFailure),
    }
}

fn plane_sizes(width: u32, height: u32) -> Result<(usize, usize), Error> {
    if width < 32
        || height < 32
        || width > MAX_WIDTH
        || height > MAX_HEIGHT
        || width % 2 != 0
        || height % 2 != 0
    {
        return Err(Error::InvalidDimensions);
    }
    let y = (width as usize)
        .checked_mul(height as usize)
        .ok_or(Error::InvalidDimensions)?;
    Ok((y, y / 4))
}

fn zeroed(size: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    out.try_reserve_exact(size)
        .map_err(|_| Error::OutOfMemory)?;
    out.resize(size, 0);
    Ok(out)
}

/// Tight 8-bit planar I420 frame. Plane storage is owned by Rust.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct I420Frame {
    width: u32,
    height: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl I420Frame {
    pub fn new(width: u32, height: u32) -> Result<Self, Error> {
        let (ys, cs) = plane_sizes(width, height)?;
        Ok(Self {
            width,
            height,
            y: zeroed(ys)?,
            u: zeroed(cs)?,
            v: zeroed(cs)?,
        })
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn planes(&self) -> (&[u8], &[u8], &[u8]) {
        (&self.y, &self.u, &self.v)
    }
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        (&mut self.y, &mut self.u, &mut self.v)
    }
}

/// Reusable encoded packet batch. Packet records and encoded bytes are
/// deliberately exposed as read-only slices; raw native pointers never escape.
#[derive(Clone, Debug)]
pub struct EncodedBatch {
    bytes: Vec<u8>,
    packets: Vec<NativePacket>,
    byte_count: usize,
    packet_count: usize,
}

impl EncodedBatch {
    pub fn new(frame_bit_budget: usize) -> Result<Self, Error> {
        if frame_bit_budget == 0 || frame_bit_budget > MAX_BYTES {
            return Err(Error::InvalidBudget);
        }
        let mut packets = Vec::new();
        packets
            .try_reserve_exact(MAX_PACKETS)
            .map_err(|_| Error::OutOfMemory)?;
        packets.resize_with(MAX_PACKETS, || NativePacket { offset: 0, size: 0 });
        Ok(Self {
            bytes: zeroed(frame_bit_budget)?,
            packets,
            byte_count: 0,
            packet_count: 0,
        })
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.byte_count]
    }
    pub fn packet_count(&self) -> usize {
        self.packet_count
    }

    /// Return validated packet extents as safe slices. Native extents are
    /// rechecked here rather than trusted merely because they came from encode.
    pub fn packet_slices(&self) -> Result<Vec<&[u8]>, Error> {
        let records = self.validated_records()?;
        Ok(records
            .iter()
            .map(|record| &self.bytes[record.offset..record.offset + record.size])
            .collect())
    }

    /// Replace contents with received native packet records. Validation is
    /// completed before publishing counters; on any error this batch becomes
    /// empty and cannot expose stale or partially written data.
    pub fn replace_packets(&mut self, packets: &[&[u8]]) -> Result<(), Error> {
        self.byte_count = 0;
        self.packet_count = 0;
        if packets.is_empty() || packets.len() > MAX_PACKETS || packets.len() > self.packets.len() {
            return Err(Error::InvalidBuffer);
        }
        let mut total = 0usize;
        for packet in packets {
            if packet.is_empty() {
                return Err(Error::InvalidBuffer);
            }
            total = total
                .checked_add(packet.len())
                .ok_or(Error::InvalidBuffer)?;
            if total > self.bytes.len() || total > MAX_BYTES {
                return Err(Error::LimitExceeded);
            }
        }

        let mut cursor = 0usize;
        for (record, packet) in self.packets.iter_mut().zip(packets) {
            let end = cursor + packet.len();
            self.bytes[cursor..end].copy_from_slice(packet);
            *record = NativePacket {
                offset: cursor,
                size: packet.len(),
            };
            cursor = end;
        }
        self.byte_count = total;
        self.packet_count = packets.len();
        Ok(())
    }

    /// Construct a bounded batch from a complete set of received packets.
    pub fn from_received_packets(
        packets: &[&[u8]],
        frame_bit_budget: usize,
    ) -> Result<Self, Error> {
        let mut batch = Self::new(frame_bit_budget)?;
        batch.replace_packets(packets)?;
        Ok(batch)
    }

    fn validated_records(&self) -> Result<&[NativePacket], Error> {
        if self.byte_count > self.bytes.len()
            || self.byte_count > MAX_BYTES
            || self.packet_count == 0
            || self.packet_count > self.packets.len()
            || self.packet_count > MAX_PACKETS
        {
            return Err(Error::InvalidBuffer);
        }
        let records = &self.packets[..self.packet_count];
        let mut cursor = 0usize;
        for record in records {
            if record.size == 0
                || record.offset != cursor
                || record.size > self.byte_count.saturating_sub(cursor)
            {
                return Err(Error::InvalidBuffer);
            }
            cursor = cursor
                .checked_add(record.size)
                .ok_or(Error::InvalidBuffer)?;
        }
        if cursor != self.byte_count {
            return Err(Error::InvalidBuffer);
        }
        Ok(records)
    }
}

/// One fixed-size codec context. `Rc` phantom makes it !Send and !Sync:
/// native encoder/decoder state and Metal work are only used serially on the
/// creating Rust thread. Drop destroys decoder, encoder, then device natively.
pub struct Context {
    native: NonNull<c_void>,
    width: u32,
    height: u32,
    y_size: usize,
    c_size: usize,
    _thread_confined: PhantomData<Rc<()>>,
}

impl Context {
    pub fn new(width: u32, height: u32, frame_bit_budget: usize) -> Result<Self, Error> {
        let (y_size, c_size) = plane_sizes(width, height)?;
        if frame_bit_budget == 0 || frame_bit_budget > MAX_BYTES {
            return Err(Error::InvalidBudget);
        }
        let mut raw = std::ptr::null_mut();
        // SAFETY: output pointer is valid and native API initializes it to null
        // on failure; dimensions/budget were validated above.
        let status = unsafe { glv_pyrowave_create(width, height, frame_bit_budget, &mut raw) };
        map_result(status)?;
        let native = NonNull::new(raw).ok_or(Error::CodecFailure)?;
        Ok(Self {
            native,
            width,
            height,
            y_size,
            c_size,
            _thread_confined: PhantomData,
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn encode(&mut self, input: &I420Frame, output: &mut EncodedBatch) -> Result<(), Error> {
        if (input.width, input.height) != (self.width, self.height)
            || input.y.len() != self.y_size
            || input.u.len() != self.c_size
            || input.v.len() != self.c_size
        {
            return Err(Error::InvalidBuffer);
        }
        output.byte_count = 0;
        output.packet_count = 0;
        // SAFETY: frame shape checked; output vectors own contiguous capacity
        // with lengths exactly matching the writable native regions.
        let status = unsafe {
            glv_pyrowave_encode(
                self.native.as_ptr(),
                input.y.as_ptr(),
                input.y.len(),
                input.u.as_ptr(),
                input.u.len(),
                input.v.as_ptr(),
                input.v.len(),
                output.bytes.as_mut_ptr(),
                output.bytes.len(),
                output.packets.as_mut_ptr(),
                output.packets.len(),
                &mut output.byte_count,
                &mut output.packet_count,
            )
        };
        map_result(status)?;
        if output.byte_count > output.bytes.len() || output.packet_count > output.packets.len() {
            output.byte_count = 0;
            output.packet_count = 0;
            return Err(Error::CodecFailure);
        }
        Ok(())
    }

    pub fn decode(&mut self, input: &EncodedBatch, output: &mut I420Frame) -> Result<(), Error> {
        if (output.width, output.height) != (self.width, self.height) {
            return Err(Error::InvalidBuffer);
        }
        let records = input.validated_records()?;
        // SAFETY: private batch records validated as contiguous; all output
        // slices have fixed exact dimensions and remain exclusively borrowed.
        let status = unsafe {
            glv_pyrowave_decode(
                self.native.as_ptr(),
                input.bytes.as_ptr(),
                input.byte_count,
                records.as_ptr(),
                records.len(),
                output.y.as_mut_ptr(),
                output.y.len(),
                output.u.as_mut_ptr(),
                output.u.len(),
                output.v.as_mut_ptr(),
                output.v.len(),
            )
        };
        map_result(status)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: this unique owner destroys its live native context exactly once.
        unsafe { glv_pyrowave_destroy(self.native.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_and_typed_errors() {
        assert_eq!(
            I420Frame::new(31, 32).unwrap_err(),
            Error::InvalidDimensions
        );
        assert_eq!(
            I420Frame::new(1922, 1080).unwrap_err(),
            Error::InvalidDimensions
        );
        assert_eq!(EncodedBatch::new(0).unwrap_err(), Error::InvalidBudget);
        let mut context = Context::new(128, 128, 1024 * 1024).expect("Metal codec context");
        let wrong = I420Frame::new(64, 64).unwrap();
        let mut batch = EncodedBatch::new(1024 * 1024).unwrap();
        assert_eq!(
            context.encode(&wrong, &mut batch),
            Err(Error::InvalidBuffer)
        );
    }

    #[test]
    fn safe_i420_roundtrip_reuses_buffers() {
        let mut context = Context::new(128, 128, 1024 * 1024).expect("Metal codec context");
        let mut source = I420Frame::new(128, 128).unwrap();
        let (y, u, v) = source.planes_mut();
        for (i, p) in y.iter_mut().enumerate() {
            *p = (i.wrapping_mul(3) & 255) as u8;
        }
        for (i, p) in u.iter_mut().enumerate() {
            *p = (i.wrapping_mul(7) & 255) as u8;
        }
        for (i, p) in v.iter_mut().enumerate() {
            *p = (255usize.wrapping_sub(i) & 255) as u8;
        }
        let mut batch = EncodedBatch::new(1024 * 1024).unwrap();
        let mut decoded = I420Frame::new(128, 128).unwrap();
        for _ in 0..2 {
            context.encode(&source, &mut batch).unwrap();
            assert!(!batch.bytes().is_empty());
            assert!(batch.packet_count() > 0);
            context.decode(&batch, &mut decoded).unwrap();
            let (dy, du, dv) = decoded.planes();
            assert!(dy.iter().any(|&x| x != dy[0]));
            assert!(du.iter().any(|&x| x != du[0]));
            assert!(dv.iter().any(|&x| x != dv[0]));
        }
    }

    #[test]
    fn received_packets_validate_extents_roundtrip_and_clear_on_error() {
        let source = [b"packet-one".as_slice(), b"packet-two".as_slice()];
        let mut batch = EncodedBatch::from_received_packets(&source, 1024).unwrap();
        assert_eq!(batch.packet_slices().unwrap(), source);
        assert_eq!(batch.bytes(), b"packet-onepacket-two");
        assert_eq!(batch.packet_count(), 2);

        assert_eq!(batch.replace_packets(&[b""]), Err(Error::InvalidBuffer));
        assert_eq!(batch.bytes(), &[]);
        assert_eq!(batch.packet_count(), 0);
        assert_eq!(batch.packet_slices(), Err(Error::InvalidBuffer));

        let too_many = vec![b"x".as_slice(); MAX_PACKETS + 1];
        assert_eq!(batch.replace_packets(&too_many), Err(Error::InvalidBuffer));
        assert_eq!(batch.bytes(), &[]);
        assert_eq!(
            EncodedBatch::from_received_packets(&[&[7; 16]], 8).unwrap_err(),
            Error::LimitExceeded
        );
    }

    #[test]
    fn packet_slices_revalidate_native_extents() {
        let mut batch = EncodedBatch::from_received_packets(&[b"abc", b"def"], 32).unwrap();
        batch.packets[1].offset = 0;
        assert_eq!(batch.packet_slices(), Err(Error::InvalidBuffer));
    }
}
