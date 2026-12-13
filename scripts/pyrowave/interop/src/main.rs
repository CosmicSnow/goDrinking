use golive_platform::pyrowave::{Backend, CodecConfig, CodecError};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const FRAME_BUDGET: usize = 96 * 1024;
const MAGIC: &[u8; 8] = b"GLVPW420";
const VERSION: u16 = 1;
const HEADER_LEN: usize = 36;
const MAX_PACKETS: usize = 8192;
const MAX_FIXTURE_LEN: usize = HEADER_LEN + FRAME_BUDGET + MAX_PACKETS * 4;
const QUALITY_LIMITS: [u64; 3] = [18, 24, 24];

#[cfg(all(
    feature = "windows-backend",
    target_os = "windows",
    target_env = "msvc",
    target_arch = "x86_64"
))]
#[path = "../../../../platform-windows/src/pyrowave/mod.rs"]
mod windows_adapter;

#[cfg(feature = "macos-backend")]
fn selected_backend() -> Backend {
    golive_platform_macos::pyrowave::backend()
}

#[cfg(all(
    feature = "windows-backend",
    target_os = "windows",
    target_env = "msvc",
    target_arch = "x86_64"
))]
fn selected_backend() -> Backend {
    windows_adapter::backend()
}

#[derive(Debug, PartialEq, Eq)]
enum FixtureError {
    Truncated,
    Magic,
    Version,
    Header,
    Config,
    PacketCount,
    PacketLength,
    PayloadLength,
    TrailingData,
    FrameSize,
    Quality,
}

impl std::fmt::Display for FixtureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for FixtureError {}

#[derive(Debug, PartialEq, Eq)]
struct Fixture {
    packets: Vec<Vec<u8>>,
}

fn config() -> CodecConfig {
    CodecConfig {
        width: WIDTH,
        height: HEIGHT,
        frame_budget_bytes: FRAME_BUDGET,
    }
}

fn packed_i420_len() -> usize {
    WIDTH as usize * HEIGHT as usize * 3 / 2
}

fn synthetic_i420() -> Vec<u8> {
    let w = WIDTH as usize;
    let h = HEIGHT as usize;
    let y_len = w * h;
    let c_len = y_len / 4;
    let mut frame = Vec::with_capacity(y_len + 2 * c_len);
    for y in 0..h {
        for x in 0..w {
            frame.push(((x * 3 + y * 5 + ((x / 32 ^ y / 24) & 1) * 37) & 0xff) as u8);
        }
    }
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            frame.push(((x * 7 + y * 11 + 31) & 0xff) as u8);
        }
    }
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            frame.push(((x * 13 + y * 3 + 97) & 0xff) as u8);
        }
    }
    frame
}

fn encode(backend: Backend, frame: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
    if frame.len() != packed_i420_len() {
        return Err(CodecError::InvalidBuffer);
    }
    let mut encoder = (backend.encoder)(config())?;
    let packets = encoder.encode(frame)?;
    validate_packets(&packets)?;
    Ok(packets)
}

fn validate_packets(packets: &[Vec<u8>]) -> Result<usize, CodecError> {
    if packets.is_empty() || packets.len() > config().max_packets() || packets.len() > MAX_PACKETS {
        return Err(CodecError::LimitExceeded);
    }
    let mut bytes = 0usize;
    for packet in packets {
        if packet.is_empty() {
            return Err(CodecError::InvalidBuffer);
        }
        bytes = bytes
            .checked_add(packet.len())
            .ok_or(CodecError::LimitExceeded)?;
        if bytes > FRAME_BUDGET {
            return Err(CodecError::LimitExceeded);
        }
    }
    Ok(bytes)
}

fn serialize(packets: &[Vec<u8>]) -> Result<Vec<u8>, FixtureError> {
    let total = validate_packets(packets).map_err(|_| FixtureError::PacketLength)?;
    let mut bytes = Vec::with_capacity(HEADER_LEN + total + packets.len() * 4);
    bytes.extend_from_slice(MAGIC);
    put_u16(&mut bytes, VERSION);
    put_u16(&mut bytes, HEADER_LEN as u16);
    put_u32(&mut bytes, WIDTH);
    put_u32(&mut bytes, HEIGHT);
    put_u32(&mut bytes, FRAME_BUDGET as u32);
    put_u32(&mut bytes, packets.len() as u32);
    put_u32(&mut bytes, total as u32);
    put_u32(&mut bytes, 0); // reserved; must remain zero in v1
    for packet in packets {
        put_u32(&mut bytes, packet.len() as u32);
        bytes.extend_from_slice(packet);
    }
    Ok(bytes)
}

fn parse(bytes: &[u8]) -> Result<Fixture, FixtureError> {
    if bytes.len() > MAX_FIXTURE_LEN {
        return Err(FixtureError::PayloadLength);
    }
    if bytes.len() < HEADER_LEN {
        return Err(FixtureError::Truncated);
    }
    if &bytes[..8] != MAGIC {
        return Err(FixtureError::Magic);
    }
    if read_u16(bytes, 8)? != VERSION {
        return Err(FixtureError::Version);
    }
    if read_u16(bytes, 10)? as usize != HEADER_LEN {
        return Err(FixtureError::Header);
    }
    if read_u32(bytes, 12)? != WIDTH
        || read_u32(bytes, 16)? != HEIGHT
        || read_u32(bytes, 20)? != FRAME_BUDGET as u32
    {
        return Err(FixtureError::Config);
    }
    let count = read_u32(bytes, 24)? as usize;
    let declared_payload = read_u32(bytes, 28)? as usize;
    if read_u32(bytes, 32)? != 0 {
        return Err(FixtureError::Header);
    }
    if count == 0 || count > MAX_PACKETS || count > config().max_packets() {
        return Err(FixtureError::PacketCount);
    }
    if declared_payload == 0 || declared_payload > FRAME_BUDGET {
        return Err(FixtureError::PayloadLength);
    }
    let mut cursor = HEADER_LEN;
    let mut payload_sum = 0usize;
    let mut packets = Vec::with_capacity(count);
    for _ in 0..count {
        let len = read_u32(bytes, cursor).map_err(|_| FixtureError::Truncated)? as usize;
        cursor = cursor.checked_add(4).ok_or(FixtureError::PacketLength)?;
        if len == 0 {
            return Err(FixtureError::PacketLength);
        }
        payload_sum = payload_sum
            .checked_add(len)
            .ok_or(FixtureError::PayloadLength)?;
        if payload_sum > FRAME_BUDGET || payload_sum > declared_payload {
            return Err(FixtureError::PayloadLength);
        }
        let end = cursor.checked_add(len).ok_or(FixtureError::PacketLength)?;
        if end > bytes.len() {
            return Err(FixtureError::Truncated);
        }
        packets.push(bytes[cursor..end].to_vec());
        cursor = end;
    }
    if payload_sum != declared_payload {
        return Err(FixtureError::PayloadLength);
    }
    if cursor != bytes.len() {
        return Err(FixtureError::TrailingData);
    }
    Ok(Fixture { packets })
}

fn decode(backend: Backend, fixture: &Fixture) -> Result<Vec<u8>, CodecError> {
    let mut decoder = (backend.decoder)(config())?;
    let refs: Vec<&[u8]> = fixture.packets.iter().map(Vec::as_slice).collect();
    let frame = decoder.decode(&refs)?;
    if frame.len() != packed_i420_len() {
        return Err(CodecError::InvalidBuffer);
    }
    Ok(frame)
}

fn quality(source: &[u8], decoded: &[u8]) -> Result<[u64; 3], FixtureError> {
    if source.len() != packed_i420_len() || decoded.len() != source.len() {
        return Err(FixtureError::FrameSize);
    }
    let y = WIDTH as usize * HEIGHT as usize;
    let c = y / 4;
    let ranges = [0..y, y..y + c, y + c..y + 2 * c];
    let mut means = [0; 3];
    for (plane, range) in ranges.into_iter().enumerate() {
        let sum: u64 = range
            .map(|index| u64::from(source[index].abs_diff(decoded[index])))
            .sum();
        means[plane] = sum / (if plane == 0 { y } else { c }) as u64;
        if means[plane] > QUALITY_LIMITS[plane] {
            return Err(FixtureError::Quality);
        }
    }
    Ok(means)
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_FIXTURE_LEN as u64 {
        return Err("fixture exceeds the maximum format size".into());
    }
    let file = fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_FIXTURE_LEN as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FIXTURE_LEN {
        return Err("fixture exceeds the maximum format size".into());
    }
    Ok(bytes)
}

const PROOF_WIDTH_640: u32 = 640;
const PROOF_HEIGHT_360: u32 = 360;
const PROOF_WIDTH_960: u32 = 960;
const PROOF_HEIGHT_540: u32 = 540;
// Nominal wire rates from the profile contract. The codec config carries no
// rate: fps selects the RTP timestamp step (90 kHz clock) and is reported
// per profile as config evidence. No frame-rate claim is made or implied.
const PROOF_FPS_15: u32 = 15;
const PROOF_FPS_30: u32 = 30;
const PROOF_RTP_CLOCK: u32 = 90_000;
const PROOF_PATTERNS: u8 = 3;
const PROOF_STEPS: u32 = 3;

/// One allowlisted profile tuple. Mirrors the normative contract in
/// `core/src/pyrowave_profile.rs` (`PyrowaveProfile::new` allowlist,
/// width-keyed budget rule, 90 kHz timestamp step); this CLI cannot depend
/// on `golive-core` without dragging the WebRTC/openh264 build into a small
/// evidence tool, so the four tuples and the derivation rule are quoted
/// here with their derivation checked by unit tests below.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ProofProfile {
    width: u32,
    height: u32,
    fps: u32,
}

fn proof_profiles() -> [ProofProfile; 4] {
    [
        ProofProfile {
            width: PROOF_WIDTH_640,
            height: PROOF_HEIGHT_360,
            fps: PROOF_FPS_15,
        },
        ProofProfile {
            width: PROOF_WIDTH_640,
            height: PROOF_HEIGHT_360,
            fps: PROOF_FPS_30,
        },
        ProofProfile {
            width: PROOF_WIDTH_960,
            height: PROOF_HEIGHT_540,
            fps: PROOF_FPS_15,
        },
        ProofProfile {
            width: PROOF_WIDTH_960,
            height: PROOF_HEIGHT_540,
            fps: PROOF_FPS_30,
        },
    ]
}

fn proof_budget_bytes(width: u32) -> usize {
    if width == PROOF_WIDTH_640 {
        96 * 1024
    } else {
        144 * 1024
    }
}

fn proof_timestamp_step(fps: u32) -> u32 {
    PROOF_RTP_CLOCK / fps
}

fn proof_config(profile: ProofProfile) -> CodecConfig {
    CodecConfig {
        width: profile.width,
        height: profile.height,
        frame_budget_bytes: proof_budget_bytes(profile.width),
    }
}

/// Strict typed proof failure. `OverBudget` is the design gate: if 144 KiB
/// cannot carry reasonable 960x540 synthetic content the budget must be
/// re-decided, never silently stretched here.
#[derive(Debug, PartialEq, Eq)]
enum ProofFailure {
    Config,
    Create(String),
    OverBudget {
        profile: ProofProfile,
        pattern: u8,
        step: u32,
        bytes: usize,
        budget: usize,
    },
    EmptyBatch {
        profile: ProofProfile,
        pattern: u8,
        step: u32,
    },
    Decode {
        profile: ProofProfile,
        pattern: u8,
        step: u32,
        error: CodecError,
    },
    FrameSize {
        profile: ProofProfile,
        pattern: u8,
        step: u32,
    },
    Quality {
        profile: ProofProfile,
        pattern: u8,
        step: u32,
        mae: [u64; 3],
    },
    WeakOutput {
        profile: ProofProfile,
        pattern: u8,
        step: u32,
        source_distinct: usize,
        decoded_distinct: usize,
    },
}

impl std::fmt::Display for ProofFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config => write!(formatter, "kind=Config"),
            Self::Create(error) => write!(formatter, "kind=Create error={error}"),
            Self::OverBudget {
                profile,
                pattern,
                step,
                bytes,
                budget,
            } => write!(
                formatter,
                "kind=OverBudget profile={}x{}@{} pattern={pattern} step={step} bytes={bytes} budget={budget}",
                profile.width, profile.height, profile.fps
            ),
            Self::EmptyBatch {
                profile,
                pattern,
                step,
            } => write!(
                formatter,
                "kind=EmptyBatch profile={}x{}@{} pattern={pattern} step={step}",
                profile.width, profile.height, profile.fps
            ),
            Self::Decode {
                profile,
                pattern,
                step,
                error,
            } => write!(
                formatter,
                "kind=Decode profile={}x{}@{} pattern={pattern} step={step} error={error}",
                profile.width, profile.height, profile.fps
            ),
            Self::FrameSize {
                profile,
                pattern,
                step,
            } => write!(
                formatter,
                "kind=FrameSize profile={}x{}@{} pattern={pattern} step={step}",
                profile.width, profile.height, profile.fps
            ),
            Self::Quality {
                profile,
                pattern,
                step,
                mae,
            } => write!(
                formatter,
                "kind=Quality profile={}x{}@{} pattern={pattern} step={step} mae={}/{}/{} limits={}/{}/{}",
                profile.width,
                profile.height,
                profile.fps,
                mae[0],
                mae[1],
                mae[2],
                QUALITY_LIMITS[0],
                QUALITY_LIMITS[1],
                QUALITY_LIMITS[2]
            ),
            Self::WeakOutput {
                profile,
                pattern,
                step,
                source_distinct,
                decoded_distinct,
            } => write!(
                formatter,
                "kind=WeakOutput profile={}x{}@{} pattern={pattern} step={step} luma_distinct={source_distinct}->{decoded_distinct}",
                profile.width, profile.height, profile.fps
            ),
        }
    }
}

impl ProofFailure {
    fn code(&self) -> i32 {
        match self {
            Self::Config | Self::Create(_) => 10,
            Self::OverBudget { .. } => 11,
            Self::Decode { .. } | Self::FrameSize { .. } => 12,
            Self::Quality { .. } => 13,
            Self::EmptyBatch { .. } | Self::WeakOutput { .. } => 14,
        }
    }
}

/// Desktop-relevant synthetic I420 patterns, tight packed. Every pattern is
/// a pure function of (width, height, pattern, step): deterministic for a
/// fixed input, and strictly changing across steps to defeat static-frame
/// shortcuts. Integer arithmetic only.
fn proof_frame(width: u32, height: u32, pattern: u8, step: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let y_len = w * h;
    let c_len = y_len / 4;
    let mut frame = Vec::with_capacity(y_len + 2 * c_len);
    match pattern {
        // P0: high-frequency gradient + checker (dense text-like detail).
        0 => {
            for y in 0..h {
                for x in 0..w {
                    frame.push(
                        ((x * 3
                            + y * 5
                            + ((x / 8 + y / 8 + step as usize) & 1) * 60
                            + step as usize * 17)
                            & 0xff) as u8,
                    );
                }
            }
            for y in 0..h / 2 {
                for x in 0..w / 2 {
                    frame.push(((128 + x * 2 + step as usize * 5).wrapping_sub(y) & 0xff) as u8);
                }
            }
            for y in 0..h / 2 {
                for x in 0..w / 2 {
                    frame.push(
                        ((128 + step as usize * 11)
                            .wrapping_add(x)
                            .wrapping_add(y * 2)
                            & 0xff) as u8,
                    );
                }
            }
        }
        // P1: text-like line stripes plus a moving solid block (cursor/window).
        1 => {
            let block_w = 48usize.min(w);
            let block_h = 32usize.min(h);
            let bx = (step as usize * 53) % (w - block_w + 1);
            let by = (step as usize * 37) % (h - block_h + 1);
            for y in 0..h {
                let stripe = (y % 12) < 2;
                for x in 0..w {
                    let text = if stripe {
                        (((x / 6) % 2) * 180 + 20) as u8
                    } else {
                        200u8.wrapping_sub((y % 3) as u8 * 8)
                    };
                    let in_block = x >= bx && x < bx + block_w && y >= by && y < by + block_h;
                    frame.push(if in_block { 30 } else { text });
                }
            }
            for y in 0..h / 2 {
                for x in 0..w / 2 {
                    let drift = ((x + y + step as usize) % 5) as u8 * 3;
                    frame.push(128u8.wrapping_add(drift));
                }
            }
            for y in 0..h / 2 {
                for x in 0..w / 2 {
                    frame.push(128u8.wrapping_add(((x.wrapping_mul(y) + step as usize) % 7) as u8));
                }
            }
        }
        // P2: smooth photo-like gradients with slowly drifting chroma.
        _ => {
            for y in 0..h {
                for x in 0..w {
                    let luma = (x * 255 / w + y * 255 / h) / 2;
                    frame.push((luma + step as usize * 5 & 0xff) as u8);
                }
            }
            for _y in 0..h / 2 {
                for x in 0..w / 2 {
                    frame.push((128 + x * 64 / (w / 2) + step as usize * 3 & 0xff) as u8);
                }
            }
            for y in 0..h / 2 {
                for _x in 0..w / 2 {
                    frame.push(
                        (128u8 as usize + (h / 2 - y) * 64 / (h / 2) + step as usize * 7 & 0xff)
                            as u8,
                    );
                }
            }
        }
    }
    frame
}

fn proof_quality(
    width: u32,
    height: u32,
    source: &[u8],
    decoded: &[u8],
) -> Result<[u64; 3], FixtureError> {
    let y = width as usize * height as usize;
    let c = y / 4;
    if source.len() != y + 2 * c || decoded.len() != source.len() {
        return Err(FixtureError::FrameSize);
    }
    let ranges = [0..y, y..y + c, y + c..y + 2 * c];
    let mut means = [0; 3];
    for (plane, range) in ranges.into_iter().enumerate() {
        let sum: u64 = range
            .map(|index| u64::from(source[index].abs_diff(decoded[index])))
            .sum();
        means[plane] = sum / (if plane == 0 { y } else { c }) as u64;
    }
    Ok(means)
}

fn plane_distinct(values: &[u8]) -> usize {
    let mut seen = [false; 256];
    let mut distinct = 0;
    for &value in values {
        if !seen[value as usize] {
            seen[value as usize] = true;
            distinct += 1;
        }
    }
    distinct
}

fn proof(backend: Backend) -> Result<(), ProofFailure> {
    let mut total_samples = 0u32;
    let mut total_encode_ms = 0.0;
    let mut total_decode_ms = 0.0;
    for profile in proof_profiles() {
        let config = proof_config(profile);
        if config.validate().is_err() {
            return Err(ProofFailure::Config);
        }
        println!(
            "PROOF_PROFILE width={} height={} fps={} timestamp_step={} budget={}",
            profile.width,
            profile.height,
            profile.fps,
            proof_timestamp_step(profile.fps),
            config.frame_budget_bytes
        );
        let mut encoder = (backend.encoder)(config)
            .map_err(|error| ProofFailure::Create(format!("encoder: {error}")))?;
        let mut decoder = (backend.decoder)(config)
            .map_err(|error| ProofFailure::Create(format!("decoder: {error}")))?;
        let mut profile_bytes_max = 0usize;
        let mut profile_mae_max = [0; 3];
        for pattern in 0..PROOF_PATTERNS {
            for step in 0..PROOF_STEPS {
                let source = proof_frame(profile.width, profile.height, pattern, step);
                let encode_start = std::time::Instant::now();
                let encode_result = encoder.encode(&source);
                let encode_ms = encode_start.elapsed().as_secs_f64() * 1000.0;
                let packets = match encode_result {
                    Ok(packets) => packets,
                    Err(CodecError::LimitExceeded) => {
                        return Err(ProofFailure::OverBudget {
                            profile,
                            pattern,
                            step,
                            bytes: usize::MAX,
                            budget: config.frame_budget_bytes,
                        });
                    }
                    Err(error) => {
                        return Err(ProofFailure::Create(format!("encode: {error}")));
                    }
                };
                let total: usize = packets.iter().map(Vec::len).sum();
                if packets.is_empty() || total == 0 {
                    return Err(ProofFailure::EmptyBatch {
                        profile,
                        pattern,
                        step,
                    });
                }
                if total > config.frame_budget_bytes {
                    return Err(ProofFailure::OverBudget {
                        profile,
                        pattern,
                        step,
                        bytes: total,
                        budget: config.frame_budget_bytes,
                    });
                }
                let refs: Vec<&[u8]> = packets.iter().map(Vec::as_slice).collect();
                let decode_start = std::time::Instant::now();
                let decoded = decoder
                    .decode(&refs)
                    .map_err(|error| ProofFailure::Decode {
                        profile,
                        pattern,
                        step,
                        error,
                    })?;
                let decode_ms = decode_start.elapsed().as_secs_f64() * 1000.0;
                if decoded.len() != source.len() {
                    return Err(ProofFailure::FrameSize {
                        profile,
                        pattern,
                        step,
                    });
                }
                let mae = proof_quality(profile.width, profile.height, &source, &decoded).map_err(
                    |_| ProofFailure::FrameSize {
                        profile,
                        pattern,
                        step,
                    },
                )?;
                for plane in 0..3 {
                    if mae[plane] > QUALITY_LIMITS[plane] {
                        return Err(ProofFailure::Quality {
                            profile,
                            pattern,
                            step,
                            mae,
                        });
                    }
                    profile_mae_max[plane] = profile_mae_max[plane].max(mae[plane]);
                }
                // Near-constant luma for non-constant luma input means the
                // picture path is dead even when MAE looks small. Chroma is
                // excluded: near-flat source chroma (a few LSBs, as in the
                // stripes pattern) may legitimately quantize flat at tiny
                // MAE, which the per-plane tolerances already bound.
                let y_len = profile.width as usize * profile.height as usize;
                let source_distinct = plane_distinct(&source[..y_len]);
                let decoded_distinct = plane_distinct(&decoded[..y_len]);
                if source_distinct > 1 && decoded_distinct == 1 {
                    return Err(ProofFailure::WeakOutput {
                        profile,
                        pattern,
                        step,
                        source_distinct,
                        decoded_distinct,
                    });
                }
                profile_bytes_max = profile_bytes_max.max(total);
                total_samples += 1;
                total_encode_ms += encode_ms;
                total_decode_ms += decode_ms;
                println!(
                    "PROOF_SAMPLE profile={}x{}@{} pattern={pattern} step={step} packets={} bytes={total} mae={}/{}/{} luma_distinct={source_distinct}->{decoded_distinct} encode_ms={encode_ms:.1} decode_ms={decode_ms:.1}",
                    profile.width,
                    profile.height,
                    profile.fps,
                    packets.len(),
                    mae[0],
                    mae[1],
                    mae[2]
                );
            }
        }
        println!(
            "PROOF_PROFILE_DONE width={} height={} fps={} max_bytes={profile_bytes_max} budget={} max_mae={}/{}/{}",
            profile.width,
            profile.height,
            profile.fps,
            config.frame_budget_bytes,
            profile_mae_max[0],
            profile_mae_max[1],
            profile_mae_max[2]
        );
    }
    // Wall-clock sums are informational only: single-threaded, cold-start
    // included, not a benchmark and not a frame-rate claim. Decode here is
    // synchronous, so there is no drop/skip path to exercise (dropped=0).
    println!(
        "PROOF_TIMING samples={total_samples} encode_wall_ms={total_encode_ms:.1} decode_wall_ms={total_decode_ms:.1} dropped=0"
    );
    println!("PROOF_PASS profiles=4 samples={total_samples} dropped=0");
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let Some(command) = args.next() else {
        return Err(
            "usage: pyrowave-i420-fixtures <roundtrip|export|verify> <fixture.glvpw> | proof"
                .into(),
        );
    };
    if command.to_string_lossy().as_ref() == "proof" {
        if args.next().is_some() {
            return Err("unexpected extra argument".into());
        }
        let backend = selected_backend();
        match proof(backend) {
            Ok(()) => return Ok(()),
            Err(failure) => {
                println!("PROOF_FAIL {failure}");
                std::process::exit(failure.code());
            }
        }
    }
    let Some(path) = args.next() else {
        return Err("missing fixture path".into());
    };
    if args.next().is_some() {
        return Err("unexpected extra argument".into());
    }
    let path = Path::new(&path);
    let backend = selected_backend();
    match command.to_string_lossy().as_ref() {
        "roundtrip" | "export" => {
            let source = synthetic_i420();
            let packets = encode(backend, &source)?;
            let fixture_bytes = serialize(&packets)?;
            write_new(path, &fixture_bytes)?;
            println!(
                "exported {} bytes in {} packet(s) to {}",
                fixture_bytes.len(),
                packets.len(),
                path.display()
            );
            if command == "roundtrip" {
                let readback = read_bounded(path)?;
                let fixture = parse(&readback)?;
                let decoded = decode(backend, &fixture)?;
                let mae = quality(&source, &decoded)?;
                println!(
                    "readback decoded; mean absolute error Y/U/V = {}/{}/{}",
                    mae[0], mae[1], mae[2]
                );
            }
        }
        "verify" => {
            let fixture = parse(&read_bounded(path)?)?;
            let decoded = decode(backend, &fixture)?;
            let source = synthetic_i420();
            let mae = quality(&source, &decoded)?;
            let total: usize = fixture.packets.iter().map(Vec::len).sum();
            println!(
                "verified {} packet(s), {} payload bytes; mean absolute error Y/U/V = {}/{}/{}",
                fixture.packets.len(),
                total,
                mae[0],
                mae[1],
                mae[2]
            );
        }
        _ => {
            return Err(
                "usage: pyrowave-i420-fixtures <roundtrip|export|verify> <fixture.glvpw> | proof"
                    .into(),
            )
        }
    }
    Ok(())
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn read_u16(bytes: &[u8], at: usize) -> Result<u16, FixtureError> {
    let end = at.checked_add(2).ok_or(FixtureError::Truncated)?;
    let value = bytes.get(at..end).ok_or(FixtureError::Truncated)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}
fn read_u32(bytes: &[u8], at: usize) -> Result<u32, FixtureError> {
    let end = at.checked_add(4).ok_or(FixtureError::Truncated)?;
    let value = bytes.get(at..end).ok_or(FixtureError::Truncated)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_fixture_bytes() -> Vec<u8> {
        serialize(&[vec![1, 2, 3], vec![4, 5]]).unwrap()
    }

    #[test]
    fn v1_fixture_roundtrips_with_exact_lengths() {
        let bytes = valid_fixture_bytes();
        let fixture = parse(&bytes).unwrap();
        assert_eq!(fixture.packets, vec![vec![1, 2, 3], vec![4, 5]]);
        assert_eq!(serialize(&fixture.packets).unwrap(), bytes);
    }

    #[test]
    fn rejects_bad_magic_config_packet_count_and_trailing_data() {
        let mut bytes = valid_fixture_bytes();
        bytes[0] ^= 1;
        assert_eq!(parse(&bytes), Err(FixtureError::Magic));
        let mut bytes = valid_fixture_bytes();
        bytes[12] = 0;
        assert_eq!(parse(&bytes), Err(FixtureError::Config));
        let mut bytes = valid_fixture_bytes();
        bytes[24..28].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse(&bytes), Err(FixtureError::PacketCount));
        let mut bytes = valid_fixture_bytes();
        bytes[32..36].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse(&bytes), Err(FixtureError::Header));
        let mut bytes = valid_fixture_bytes();
        bytes.push(0);
        assert_eq!(parse(&bytes), Err(FixtureError::TrailingData));
    }

    #[test]
    fn rejects_truncated_empty_oversized_and_mismatched_packets() {
        assert_eq!(parse(&[0; 7]), Err(FixtureError::Truncated));
        let mut bytes = valid_fixture_bytes();
        bytes[36..40].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse(&bytes), Err(FixtureError::PacketLength));
        let mut bytes = valid_fixture_bytes();
        bytes[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse(&bytes), Err(FixtureError::PayloadLength));
        let mut bytes = valid_fixture_bytes();
        bytes.truncate(bytes.len() - 1);
        assert_eq!(parse(&bytes), Err(FixtureError::Truncated));
    }

    #[test]
    fn quality_measure_is_deterministic_and_checks_frame_size() {
        let source = vec![42; packed_i420_len()];
        let mut decoded = source.clone();
        decoded[0] = 50;
        assert_eq!(quality(&source, &decoded), Ok([0, 0, 0]));
        assert_eq!(
            quality(&source, &vec![100; source.len()]),
            Err(FixtureError::Quality)
        );
        assert_eq!(
            quality(&source, &decoded[..10]),
            Err(FixtureError::FrameSize)
        );
    }

    #[test]
    fn proof_profiles_mirror_the_four_allowlisted_contract_tuples() {
        // Quoted from core/src/pyrowave_profile.rs: exact 640x360 or
        // 960x540 at 15/30, 96 KiB under 640 wide else 144 KiB, 90 kHz
        // timestamp steps 6000/3000.
        let profiles = proof_profiles();
        assert_eq!(profiles.len(), 4);
        for profile in profiles {
            assert!(profile.width == 640 || profile.width == 960);
            assert!(
                (profile.width == 640 && profile.height == 360)
                    || (profile.width == 960 && profile.height == 540)
            );
            assert!(profile.fps == 15 || profile.fps == 30);
            let budget = proof_budget_bytes(profile.width);
            assert_eq!(
                budget,
                if profile.width == 640 {
                    96 * 1024
                } else {
                    144 * 1024
                }
            );
            assert_eq!(proof_timestamp_step(profile.fps), 90_000 / profile.fps);
            let config = proof_config(profile);
            assert_eq!(config.width, profile.width);
            assert_eq!(config.height, profile.height);
            assert_eq!(config.frame_budget_bytes, budget);
            assert!(config.validate().is_ok());
        }
        assert_eq!(proof_timestamp_step(15), 6_000);
        assert_eq!(proof_timestamp_step(30), 3_000);
    }

    #[test]
    fn proof_patterns_are_deterministic_sized_and_changing() {
        for (width, height) in [(640u32, 360u32), (960u32, 540u32)] {
            let packed = width as usize * height as usize * 3 / 2;
            for pattern in 0..PROOF_PATTERNS {
                let first = proof_frame(width, height, pattern, 0);
                assert_eq!(first.len(), packed);
                assert_eq!(first, proof_frame(width, height, pattern, 0));
                for step in 1..PROOF_STEPS {
                    let frame = proof_frame(width, height, pattern, step);
                    assert_eq!(frame.len(), packed);
                    assert_ne!(frame, first, "pattern {pattern} must change across steps");
                }
            }
        }
    }

    #[test]
    fn proof_quality_uses_fixture_tolerances_per_plane() {
        let w = 64u32;
        let h = 64u32;
        let y = w as usize * h as usize;
        let c = y / 4;
        let source = vec![42u8; y + 2 * c];
        assert_eq!(proof_quality(w, h, &source, &source), Ok([0, 0, 0]));
        assert_eq!(
            proof_quality(w, h, &source, &source[..source.len() - 1]),
            Err(FixtureError::FrameSize)
        );
        let mut decoded = source.clone();
        for pixel in decoded[..y].iter_mut() {
            *pixel = pixel.saturating_add(QUALITY_LIMITS[0] as u8 + 1);
        }
        let mae = proof_quality(w, h, &source, &decoded).unwrap();
        assert!(mae[0] > QUALITY_LIMITS[0]);
        assert_eq!(plane_distinct(&[7, 7, 7]), 1);
        assert_eq!(plane_distinct(&[7, 8, 7]), 2);
    }

    #[test]
    fn proof_failures_carry_stable_exit_codes() {
        let profile = proof_profiles()[0];
        assert_eq!(ProofFailure::Config.code(), 10);
        assert_eq!(
            ProofFailure::OverBudget {
                profile,
                pattern: 0,
                step: 0,
                bytes: 1,
                budget: 1,
            }
            .code(),
            11
        );
        assert_eq!(
            ProofFailure::Quality {
                profile,
                pattern: 0,
                step: 0,
                mae: [99, 99, 99],
            }
            .code(),
            13
        );
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("pyrowave-i420-fixtures: {error}");
        std::process::exit(1);
    }
}
