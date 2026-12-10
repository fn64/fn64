//! Clean-room pure-Rust RIFF/WAVE decoder for Presentation-only custom audio packs.
//!
//! Supports uncompressed PCM (8-bit unsigned, 16/24/32-bit signed little-endian),
//! 32-bit IEEE float, and `WAVE_FORMAT_EXTENSIBLE` carrying PCM or IEEE float,
//! for mono (upmixed to stereo) and stereo streams. Enforces strict file-size,
//! sample-rate, channel-count, and decoded-frame bounds; malformed or unsupported
//! encodings fail loudly with [`AudioPackError`].

use super::{
    max_source_frames_for_rate, AudioPackError, DecodedAudioTrack, MAX_AUDIO_PACK_FILE_BYTES,
    MAX_SAMPLE_RATE_HZ, MIN_SAMPLE_RATE_HZ,
};

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// Public Microsoft WAVEFORMATEXTENSIBLE KSDATAFORMAT_SUBTYPE_PCM GUID.
const SUBFORMAT_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

// Public Microsoft WAVEFORMATEXTENSIBLE KSDATAFORMAT_SUBTYPE_IEEE_FLOAT GUID.
const SUBFORMAT_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleEncoding {
    Pcm8,
    Pcm16,
    Pcm24,
    Pcm32,
    Float32,
}

#[derive(Clone, Copy, Debug)]
struct WavFmt {
    channels: u16,
    sample_rate_hz: u32,
    block_align: u16,
    encoding: SampleEncoding,
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, AudioPackError> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| AudioPackError::InvalidWav("unexpected end of file".into()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, AudioPackError> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| AudioPackError::InvalidWav("unexpected end of file".into()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_fmt_chunk(chunk: &[u8]) -> Result<WavFmt, AudioPackError> {
    if chunk.len() < 16 {
        return Err(AudioPackError::InvalidWav(format!(
            "fmt chunk too short ({} bytes, need >= 16)",
            chunk.len()
        )));
    }
    let format_tag = read_u16_le(chunk, 0)?;
    let channels = read_u16_le(chunk, 2)?;
    let sample_rate_hz = read_u32_le(chunk, 4)?;
    let block_align = read_u16_le(chunk, 12)?;
    let bits_per_sample = read_u16_le(chunk, 14)?;

    if !(1..=2).contains(&channels) {
        return Err(AudioPackError::InvalidChannelCount {
            channels: usize::from(channels),
        });
    }
    if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
        return Err(AudioPackError::InvalidSampleRate {
            sample_rate_hz,
            min: MIN_SAMPLE_RATE_HZ,
            max: MAX_SAMPLE_RATE_HZ,
        });
    }

    let resolved_tag = if format_tag == WAVE_FORMAT_EXTENSIBLE {
        if chunk.len() < 40 {
            return Err(AudioPackError::InvalidWav(format!(
                "WAVE_FORMAT_EXTENSIBLE fmt chunk too short ({} bytes, need >= 40)",
                chunk.len()
            )));
        }
        let cb_size = read_u16_le(chunk, 16)?;
        if cb_size < 22 {
            return Err(AudioPackError::InvalidWav(format!(
                "WAVE_FORMAT_EXTENSIBLE extension size {cb_size} < 22"
            )));
        }
        let subformat = &chunk[24..40];
        if subformat == SUBFORMAT_PCM {
            WAVE_FORMAT_PCM
        } else if subformat == SUBFORMAT_IEEE_FLOAT {
            WAVE_FORMAT_IEEE_FLOAT
        } else {
            return Err(AudioPackError::InvalidWav(
                "unsupported WAVE_FORMAT_EXTENSIBLE subformat GUID".into(),
            ));
        }
    } else {
        format_tag
    };

    let (encoding, bytes_per_sample) = match (resolved_tag, bits_per_sample) {
        (WAVE_FORMAT_PCM, 8) => (SampleEncoding::Pcm8, 1u16),
        (WAVE_FORMAT_PCM, 16) => (SampleEncoding::Pcm16, 2u16),
        (WAVE_FORMAT_PCM, 24) => (SampleEncoding::Pcm24, 3u16),
        (WAVE_FORMAT_PCM, 32) => (SampleEncoding::Pcm32, 4u16),
        (WAVE_FORMAT_IEEE_FLOAT, 32) => (SampleEncoding::Float32, 4u16),
        (tag, bps) => {
            return Err(AudioPackError::InvalidWav(format!(
                "unrecognized WAV encoding (format tag {tag:#06x}, {bps} bits/sample)"
            )));
        }
    };

    let expected_align = channels.checked_mul(bytes_per_sample).ok_or_else(|| {
        AudioPackError::InvalidWav("WAV block_align arithmetic overflow".into())
    })?;
    if block_align != expected_align {
        return Err(AudioPackError::InvalidWav(format!(
            "WAV block_align {block_align} does not match channels ({channels}) * bytes/sample ({bytes_per_sample})"
        )));
    }

    Ok(WavFmt {
        channels,
        sample_rate_hz,
        block_align,
        encoding,
    })
}

#[inline]
fn decode_sample(bytes: &[u8], encoding: SampleEncoding) -> Result<f32, AudioPackError> {
    match encoding {
        SampleEncoding::Pcm8 => {
            // 8-bit WAV PCM is unsigned [0, 255] centered at 128.
            Ok((f32::from(bytes[0]) - 128.0) / 128.0)
        }
        SampleEncoding::Pcm16 => {
            let v = i16::from_le_bytes([bytes[0], bytes[1]]);
            Ok(f32::from(v) / 32768.0)
        }
        SampleEncoding::Pcm24 => {
            // Sign-extend 24-bit signed little-endian integer into i32.
            let raw = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
            Ok((raw as f32) / 8_388_608.0)
        }
        SampleEncoding::Pcm32 => {
            let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            Ok((v as f64 / 2_147_483_648.0) as f32)
        }
        SampleEncoding::Float32 => {
            let v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if !v.is_finite() {
                return Err(AudioPackError::NonFiniteSample);
            }
            Ok(v.clamp(-1.0, 1.0))
        }
    }
}

/// Decode a RIFF/WAVE byte buffer into normalized interleaved stereo `f32` PCM.
pub fn decode_wav(bytes: &[u8]) -> Result<DecodedAudioTrack, AudioPackError> {
    if bytes.len() > MAX_AUDIO_PACK_FILE_BYTES {
        return Err(AudioPackError::FileTooLarge {
            bytes: bytes.len(),
            max_bytes: MAX_AUDIO_PACK_FILE_BYTES,
        });
    }
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(AudioPackError::InvalidWav(
            "missing RIFF/WAVE header".into(),
        ));
    }

    let riff_size = read_u32_le(bytes, 4)? as usize;
    let riff_end = riff_size
        .checked_add(8)
        .ok_or_else(|| AudioPackError::InvalidWav("RIFF chunk size overflow".into()))?
        .min(bytes.len());

    let mut offset = 12usize;
    let mut fmt: Option<WavFmt> = None;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= riff_end {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = read_u32_le(bytes, offset + 4)? as usize;
        let payload_start = offset + 8;
        let payload_end = payload_start.checked_add(chunk_size).ok_or_else(|| {
            AudioPackError::InvalidWav("WAV subchunk size overflow".into())
        })?;
        if payload_end > bytes.len() {
            return Err(AudioPackError::InvalidWav(format!(
                "WAV chunk {:?} claims {chunk_size} bytes past end of buffer",
                String::from_utf8_lossy(chunk_id)
            )));
        }
        let payload = &bytes[payload_start..payload_end];
        if chunk_id == b"fmt " {
            if fmt.is_some() {
                return Err(AudioPackError::InvalidWav(
                    "duplicate WAV fmt chunk".into(),
                ));
            }
            fmt = Some(parse_fmt_chunk(payload)?);
        } else if chunk_id == b"data" {
            if data_slice.is_some() {
                return Err(AudioPackError::InvalidWav(
                    "duplicate WAV data chunk".into(),
                ));
            }
            data_slice = Some(payload);
        }
        // RIFF chunks are padded to even byte offsets.
        let padded = chunk_size + (chunk_size & 1);
        offset = payload_start.checked_add(padded).ok_or_else(|| {
            AudioPackError::InvalidWav("WAV offset overflow".into())
        })?;
    }

    let fmt = fmt.ok_or_else(|| AudioPackError::InvalidWav("missing WAV fmt chunk".into()))?;
    let data = data_slice.ok_or_else(|| AudioPackError::InvalidWav("missing WAV data chunk".into()))?;

    let frame_bytes = usize::from(fmt.block_align);
    if !data.len().is_multiple_of(frame_bytes) {
        return Err(AudioPackError::InvalidWav(format!(
            "WAV data chunk size ({}) is not a multiple of block_align ({frame_bytes})",
            data.len()
        )));
    }
    let frame_count = data.len() / frame_bytes;
    if frame_count == 0 {
        return Err(AudioPackError::EmptyTrack);
    }
    let max_frames = max_source_frames_for_rate(fmt.sample_rate_hz);
    if frame_count > max_frames {
        return Err(AudioPackError::DecodedTrackTooLarge {
            frames: frame_count,
            max_frames,
        });
    }

    let sample_bytes = frame_bytes / usize::from(fmt.channels);
    let mut stereo_samples = Vec::with_capacity(frame_count * 2);
    for frame in data.chunks_exact(frame_bytes) {
        if fmt.channels == 1 {
            let mono = decode_sample(&frame[..sample_bytes], fmt.encoding)?;
            stereo_samples.push(mono);
            stereo_samples.push(mono);
        } else {
            let left = decode_sample(&frame[..sample_bytes], fmt.encoding)?;
            let right = decode_sample(&frame[sample_bytes..frame_bytes], fmt.encoding)?;
            stereo_samples.push(left);
            stereo_samples.push(right);
        }
    }

    Ok(DecodedAudioTrack {
        sample_rate_hz: fmt.sample_rate_hz,
        stereo_samples,
    })
}
