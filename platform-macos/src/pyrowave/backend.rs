use super::{Context, EncodedBatch, Error, I420Frame};
use golive_platform::pyrowave::{Backend, CodecConfig, CodecError, Decoder, Encoder};

fn map_error(error: Error) -> CodecError {
    match error {
        Error::InvalidDimensions => CodecError::InvalidDimensions,
        Error::InvalidBuffer => CodecError::InvalidBuffer,
        Error::InvalidBudget => CodecError::InvalidBudget,
        Error::LimitExceeded => CodecError::LimitExceeded,
        Error::CodecFailure => CodecError::CodecFailure,
        Error::IncompleteFrame => CodecError::IncompleteFrame,
        Error::GpuFailure => CodecError::GpuFailure,
        Error::OutOfMemory => CodecError::OutOfMemory,
    }
}

fn packed_size(config: CodecConfig) -> Result<(usize, usize, usize), CodecError> {
    let y = (config.width as usize)
        .checked_mul(config.height as usize)
        .ok_or(CodecError::InvalidDimensions)?;
    let c = y.checked_div(4).ok_or(CodecError::InvalidDimensions)?;
    let total = y
        .checked_add(c)
        .and_then(|n| n.checked_add(c))
        .ok_or(CodecError::InvalidDimensions)?;
    Ok((y, c, total))
}

fn reserve_vec<T>(size: usize) -> Result<Vec<T>, CodecError> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(size)
        .map_err(|_| CodecError::OutOfMemory)?;
    Ok(values)
}

struct PyroEncoder {
    context: Context,
    input: I420Frame,
    batch: EncodedBatch,
    config: CodecConfig,
    y_size: usize,
    c_size: usize,
}

impl Encoder for PyroEncoder {
    fn encode(&mut self, i420: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
        let (_, _, total) = packed_size(self.config)?;
        if i420.len() != total {
            return Err(CodecError::InvalidBuffer);
        }
        let (y, u, v) = self.input.planes_mut();
        y.copy_from_slice(&i420[..self.y_size]);
        u.copy_from_slice(&i420[self.y_size..self.y_size + self.c_size]);
        v.copy_from_slice(&i420[self.y_size + self.c_size..]);
        self.context
            .encode(&self.input, &mut self.batch)
            .map_err(map_error)?;
        let slices = self.batch.packet_slices().map_err(map_error)?;
        let mut output = reserve_vec(slices.len())?;
        let mut total_bytes = 0usize;
        for packet in slices {
            if packet.is_empty() || packet.len() > self.config.frame_budget_bytes {
                return Err(CodecError::LimitExceeded);
            }
            total_bytes = total_bytes
                .checked_add(packet.len())
                .ok_or(CodecError::LimitExceeded)?;
            if total_bytes > self.config.frame_budget_bytes {
                return Err(CodecError::LimitExceeded);
            }
            let mut copy = reserve_vec(packet.len())?;
            copy.extend_from_slice(packet);
            output.push(copy);
        }
        Ok(output)
    }
}

struct PyroDecoder {
    context: Context,
    batch: EncodedBatch,
    output: I420Frame,
    config: CodecConfig,
}

impl Decoder for PyroDecoder {
    fn decode(&mut self, packets: &[&[u8]]) -> Result<Vec<u8>, CodecError> {
        if packets.is_empty() || packets.len() > self.config.max_packets() {
            return Err(CodecError::InvalidBuffer);
        }
        self.batch.replace_packets(packets).map_err(map_error)?;
        self.context
            .decode(&self.batch, &mut self.output)
            .map_err(map_error)?;
        let (_, _, total) = packed_size(self.config)?;
        let mut packed = reserve_vec(total)?;
        let (y, u, v) = self.output.planes();
        packed.extend_from_slice(y);
        packed.extend_from_slice(u);
        packed.extend_from_slice(v);
        Ok(packed)
    }
}

fn make_encoder(config: CodecConfig) -> Result<Box<dyn Encoder>, CodecError> {
    let config = config.validate()?;
    let (y_size, c_size, _) = packed_size(config)?;
    let context =
        Context::new(config.width, config.height, config.frame_budget_bytes).map_err(map_error)?;
    let input = I420Frame::new(config.width, config.height).map_err(map_error)?;
    let batch = EncodedBatch::new(config.frame_budget_bytes).map_err(map_error)?;
    Ok(Box::new(PyroEncoder {
        context,
        input,
        batch,
        config,
        y_size,
        c_size,
    }))
}

fn make_decoder(config: CodecConfig) -> Result<Box<dyn Decoder>, CodecError> {
    let config = config.validate()?;
    let context =
        Context::new(config.width, config.height, config.frame_budget_bytes).map_err(map_error)?;
    let batch = EncodedBatch::new(config.frame_budget_bytes).map_err(map_error)?;
    let output = I420Frame::new(config.width, config.height).map_err(map_error)?;
    Ok(Box::new(PyroDecoder {
        context,
        batch,
        output,
        config,
    }))
}

/// Factories must be invoked on the worker thread that will consume the codec.
pub fn backend() -> Backend {
    Backend {
        encoder: make_encoder,
        decoder: make_decoder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_BUDGET: usize = 1024 * 1024;

    #[test]
    fn factories_reject_out_of_bounds_config_before_native_setup() {
        let factories = backend();
        let invalid = CodecConfig {
            width: 1922,
            height: 1080,
            frame_budget_bytes: TEST_BUDGET,
        };
        assert!(matches!(
            (factories.encoder)(invalid),
            Err(CodecError::InvalidDimensions)
        ));
        assert!(matches!(
            (factories.decoder)(invalid),
            Err(CodecError::InvalidDimensions)
        ));
        let invalid_budget = CodecConfig {
            width: 128,
            height: 128,
            frame_budget_bytes: 0,
        };
        assert!(matches!(
            (factories.encoder)(invalid_budget),
            Err(CodecError::InvalidBudget)
        ));
        assert!(matches!(
            (factories.decoder)(invalid_budget),
            Err(CodecError::InvalidBudget)
        ));
    }

    #[test]
    fn factory_encoder_packets_decode_to_packed_i420() {
        let factories = backend();
        let config = CodecConfig {
            width: 128,
            height: 128,
            frame_budget_bytes: TEST_BUDGET,
        };
        // Both factories and all codec calls are deliberately made on this
        // consuming test thread, matching the backend's thread-confined native context.
        let mut encoder = (factories.encoder)(config).expect("create encoder");
        let mut decoder = (factories.decoder)(config).expect("create decoder");

        let width = config.width as usize;
        let height = config.height as usize;
        let y_size = width * height;
        let chroma_size = y_size / 4;
        let mut source = Vec::with_capacity(y_size + 2 * chroma_size);
        source.extend((0..y_size).map(|i| ((i / width * 3 + i % width * 5) & 0xff) as u8));
        source.extend((0..chroma_size).map(|i| ((i * 7 + 31) & 0xff) as u8));
        source.extend((0..chroma_size).map(|i| ((i * 11 + 97) & 0xff) as u8));

        let packet_storage = encoder.encode(&source).expect("encode I420");
        assert!(!packet_storage.is_empty());
        assert!(packet_storage.iter().all(|packet| !packet.is_empty()));
        let packet_refs: Vec<&[u8]> = packet_storage.iter().map(Vec::as_slice).collect();
        let decoded = decoder.decode(&packet_refs).expect("decode packets");

        assert_eq!(decoded.len(), y_size + 2 * chroma_size);
        assert!(decoded[..y_size].iter().any(|&pixel| pixel != decoded[0]));
        assert!(decoded[y_size..y_size + chroma_size]
            .iter()
            .any(|&pixel| pixel != decoded[y_size]));
        assert!(decoded[y_size + chroma_size..]
            .iter()
            .any(|&pixel| pixel != decoded[y_size + chroma_size]));
        assert_eq!(
            encoder.encode(&source[..source.len() - 1]),
            Err(CodecError::InvalidBuffer)
        );
    }
}
