//! Clean-room 16 kHz wideband mono IMA-ADPCM voice codec.
//!
//! Each 20 ms frame (320 samples at 16 kHz) encodes into a self-contained
//! 164-byte payload:
//! - bytes `0..2`: initial predictor (`i16`, little-endian) = `pcm[0]`
//! - byte `2`: initial step index (`u8`, `0..=88`)
//! - byte `3`: reserved (`0`)
//! - bytes `4..164`: 319 packed 4-bit ADPCM nibbles (low nibble first; high
//!   nibble of byte 163 is unused and must be `0`).
//!
//! Self-contained per-frame headers guarantee that dropping or reordering any
//! packet never corrupts subsequent frames.

use thiserror::Error;

/// Voice sample rate in Hz (wideband 16 kHz mono).
pub const VOICE_SAMPLE_RATE_HZ: u32 = 16_000;
/// Voice packet cadence in milliseconds.
pub const VOICE_FRAME_MS: u32 = 20;
/// Mono PCM samples per 20 ms voice frame (`16_000 * 20 / 1000 = 320`).
pub const VOICE_FRAME_SAMPLES: usize =
    (VOICE_SAMPLE_RATE_HZ as usize * VOICE_FRAME_MS as usize) / 1000;
/// Maximum outbound voice frames per second (`1000 / 20 = 50`).
pub const VOICE_MAX_PACKETS_PER_SEC: u32 = 1000 / VOICE_FRAME_MS;

/// IMA-ADPCM per-frame header length in bytes.
pub const IMA_ADPCM_HEADER_BYTES: usize = 4;
/// IMA-ADPCM packed nibble bytes for the remaining 319 samples (`ceil(319 / 2) = 160`).
pub const IMA_ADPCM_DATA_BYTES: usize = VOICE_FRAME_SAMPLES.div_ceil(2);
/// Exact encoded payload size for one 20 ms 16 kHz mono IMA-ADPCM frame (`164` bytes).
pub const IMA_ADPCM_PAYLOAD_BYTES: usize = IMA_ADPCM_HEADER_BYTES + IMA_ADPCM_DATA_BYTES;

/// Standard IMA/DVI ADPCM 89-entry step-size table.
const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408,
    449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066,
    2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630,
    9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794,
    32767,
];

/// Standard IMA/DVI ADPCM step-index delta table indexed by the 4-bit nibble.
const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// Wire identifier for the voice codec so alternative codecs can plug in
/// cleanly without breaking the voice transport header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VoiceCodecId {
    /// 16 kHz wideband mono IMA-ADPCM (20 ms = 320 samples -> 164 bytes).
    ImaAdpcm16kMono = 1,
}

impl VoiceCodecId {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::ImaAdpcm16kMono),
            _ => None,
        }
    }

    pub const fn expected_payload_bytes(self) -> usize {
        match self {
            Self::ImaAdpcm16kMono => IMA_ADPCM_PAYLOAD_BYTES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum VoiceCodecError {
    #[error("unsupported voice codec id {0}")]
    UnsupportedCodec(u8),
    #[error("invalid {codec:?} payload length {actual} (expected {expected})")]
    InvalidPayloadLength {
        codec: VoiceCodecId,
        expected: usize,
        actual: usize,
    },
    #[error("invalid IMA-ADPCM step index {0} (must be 0..=88)")]
    InvalidStepIndex(u8),
    #[error("non-zero reserved header byte {0:#04x}")]
    InvalidReservedByte(u8),
    #[error("non-zero trailing padding nibble {0:#x}")]
    InvalidTrailingPadding(u8),
}

/// Stateful encoder that carries step-size adaptation across consecutive 20 ms
/// frames of one talkspurt while still emitting self-contained per-frame
/// headers for loss resilience.
#[derive(Clone, Debug, Default)]
pub struct ImaAdpcmEncoder {
    step_index: u8,
}

impl ImaAdpcmEncoder {
    pub const fn new() -> Self {
        Self { step_index: 0 }
    }

    /// Reset step-size adaptation at the start of a new talkspurt.
    pub fn reset(&mut self) {
        self.step_index = 0;
    }

    /// Encode one 20 ms 16 kHz mono PCM frame into 164 bytes.
    pub fn encode_frame(&mut self, pcm: &[i16; VOICE_FRAME_SAMPLES]) -> [u8; IMA_ADPCM_PAYLOAD_BYTES] {
        let mut out = [0u8; IMA_ADPCM_PAYLOAD_BYTES];
        let mut predictor = i32::from(pcm[0]);
        let mut step_index = self.step_index.min(88) as usize;

        let [lo, hi] = pcm[0].to_le_bytes();
        out[0] = lo;
        out[1] = hi;
        out[2] = step_index as u8;
        out[3] = 0;

        for (i, &sample) in pcm[1..].iter().enumerate() {
            let step = STEP_TABLE[step_index];
            let mut diff = i32::from(sample) - predictor;
            let mut nibble: u8 = 0;
            if diff < 0 {
                nibble = 8;
                diff = -diff;
            }

            let mut delta = step >> 3;
            if diff >= step {
                nibble |= 4;
                diff -= step;
                delta += step;
            }
            if diff >= (step >> 1) {
                nibble |= 2;
                diff -= step >> 1;
                delta += step >> 1;
            }
            if diff >= (step >> 2) {
                nibble |= 1;
                delta += step >> 2;
            }

            if (nibble & 8) != 0 {
                predictor -= delta;
            } else {
                predictor += delta;
            }
            predictor = predictor.clamp(i32::from(i16::MIN), i32::from(i16::MAX));

            let next_index = (step_index as i32 + i32::from(INDEX_TABLE[usize::from(nibble)]))
                .clamp(0, (STEP_TABLE.len() - 1) as i32);
            step_index = next_index as usize;

            let byte_idx = IMA_ADPCM_HEADER_BYTES + (i / 2);
            if i % 2 == 0 {
                out[byte_idx] = nibble & 0x0F;
            } else {
                out[byte_idx] |= (nibble & 0x0F) << 4;
            }
        }

        self.step_index = step_index as u8;
        out
    }
}

/// Stateless decode of one self-contained 20 ms voice frame.
pub fn decode_frame(
    codec: VoiceCodecId,
    payload: &[u8],
) -> Result<[i16; VOICE_FRAME_SAMPLES], VoiceCodecError> {
    match codec {
        VoiceCodecId::ImaAdpcm16kMono => decode_ima_adpcm_frame(payload),
    }
}

/// Stateless decode of one 164-byte IMA-ADPCM 16 kHz mono frame.
pub fn decode_ima_adpcm_frame(
    payload: &[u8],
) -> Result<[i16; VOICE_FRAME_SAMPLES], VoiceCodecError> {
    if payload.len() != IMA_ADPCM_PAYLOAD_BYTES {
        return Err(VoiceCodecError::InvalidPayloadLength {
            codec: VoiceCodecId::ImaAdpcm16kMono,
            expected: IMA_ADPCM_PAYLOAD_BYTES,
            actual: payload.len(),
        });
    }
    let initial_predictor = i16::from_le_bytes([payload[0], payload[1]]);
    let initial_step_index = payload[2];
    if usize::from(initial_step_index) >= STEP_TABLE.len() {
        return Err(VoiceCodecError::InvalidStepIndex(initial_step_index));
    }
    if payload[3] != 0 {
        return Err(VoiceCodecError::InvalidReservedByte(payload[3]));
    }
    let trailing_nibble = payload[IMA_ADPCM_PAYLOAD_BYTES - 1] >> 4;
    if trailing_nibble != 0 {
        return Err(VoiceCodecError::InvalidTrailingPadding(trailing_nibble));
    }

    let mut out = [0i16; VOICE_FRAME_SAMPLES];
    out[0] = initial_predictor;
    let mut predictor = i32::from(initial_predictor);
    let mut step_index = usize::from(initial_step_index);

    for (i, dst) in out[1..].iter_mut().enumerate() {
        let packed = payload[IMA_ADPCM_HEADER_BYTES + (i / 2)];
        let nibble = if i % 2 == 0 {
            packed & 0x0F
        } else {
            packed >> 4
        };
        let step = STEP_TABLE[step_index];
        let mut delta = step >> 3;
        if (nibble & 4) != 0 {
            delta += step;
        }
        if (nibble & 2) != 0 {
            delta += step >> 1;
        }
        if (nibble & 1) != 0 {
            delta += step >> 2;
        }
        if (nibble & 8) != 0 {
            predictor -= delta;
        } else {
            predictor += delta;
        }
        predictor = predictor.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        *dst = predictor as i16;

        let next_index = (step_index as i32 + i32::from(INDEX_TABLE[usize::from(nibble)]))
            .clamp(0, (STEP_TABLE.len() - 1) as i32);
        step_index = next_index as usize;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn sine_frame(freq_hz: f64, amplitude: f64, start_sample: usize) -> [i16; VOICE_FRAME_SAMPLES] {
        std::array::from_fn(|i| {
            let t = (start_sample + i) as f64 / f64::from(VOICE_SAMPLE_RATE_HZ);
            (amplitude * (TAU * freq_hz * t).sin()).round() as i16
        })
    }

    #[test]
    fn ima_adpcm_round_trips_440hz_tone_with_high_snr() {
        let mut encoder = ImaAdpcmEncoder::new();
        let mut signal_energy = 0.0f64;
        let mut error_energy = 0.0f64;
        // Run 10 frames (200 ms) so step adaptation settles and verify every frame.
        for frame_idx in 0..10 {
            let input = sine_frame(440.0, 14_000.0, frame_idx * VOICE_FRAME_SAMPLES);
            let encoded = encoder.encode_frame(&input);
            assert_eq!(encoded.len(), IMA_ADPCM_PAYLOAD_BYTES);
            let decoded = decode_frame(VoiceCodecId::ImaAdpcm16kMono, &encoded).unwrap();
            assert_eq!(decoded[0], input[0]);
            if frame_idx >= 1 {
                for (&src, &dst) in input.iter().zip(decoded.iter()) {
                    let s = f64::from(src);
                    let e = f64::from(src) - f64::from(dst);
                    signal_energy += s * s;
                    error_energy += e * e;
                }
            }
        }
        let snr_db = 10.0 * (signal_energy / error_energy.max(1.0)).log10();
        assert!(
            snr_db >= 28.0,
            "expected >= 28 dB SNR for 440 Hz tone, got {snr_db:.2} dB"
        );
    }

    #[test]
    fn ima_adpcm_frames_decode_independently_after_packet_loss() {
        let mut encoder = ImaAdpcmEncoder::new();
        let f0 = sine_frame(440.0, 12_000.0, 0);
        let f1 = sine_frame(440.0, 12_000.0, VOICE_FRAME_SAMPLES);
        let f2 = sine_frame(440.0, 12_000.0, VOICE_FRAME_SAMPLES * 2);
        let _drop_0 = encoder.encode_frame(&f0);
        let _drop_1 = encoder.encode_frame(&f1);
        let kept_2 = encoder.encode_frame(&f2);

        let decoded = decode_ima_adpcm_frame(&kept_2).unwrap();
        assert_eq!(decoded[0], f2[0]);
        let rms_err = (f2
            .iter()
            .zip(decoded.iter())
            .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
            .sum::<f64>()
            / VOICE_FRAME_SAMPLES as f64)
            .sqrt();
        assert!(rms_err < 600.0, "rms error too high after dropped prefix: {rms_err}");
    }

    #[test]
    fn decode_rejects_truncated_oversized_and_corrupt_packets() {
        let mut encoder = ImaAdpcmEncoder::new();
        let valid = encoder.encode_frame(&[0i16; VOICE_FRAME_SAMPLES]);

        assert!(matches!(
            decode_ima_adpcm_frame(&valid[..0]),
            Err(VoiceCodecError::InvalidPayloadLength { actual: 0, .. })
        ));
        assert!(matches!(
            decode_ima_adpcm_frame(&valid[..IMA_ADPCM_PAYLOAD_BYTES - 1]),
            Err(VoiceCodecError::InvalidPayloadLength { .. })
        ));
        let mut oversized = valid.to_vec();
        oversized.push(0);
        assert!(matches!(
            decode_ima_adpcm_frame(&oversized),
            Err(VoiceCodecError::InvalidPayloadLength { .. })
        ));

        let mut bad_step = valid;
        bad_step[2] = 89;
        assert_eq!(
            decode_ima_adpcm_frame(&bad_step),
            Err(VoiceCodecError::InvalidStepIndex(89))
        );

        let mut bad_reserved = valid;
        bad_reserved[3] = 0x55;
        assert_eq!(
            decode_ima_adpcm_frame(&bad_reserved),
            Err(VoiceCodecError::InvalidReservedByte(0x55))
        );

        let mut bad_pad = valid;
        bad_pad[IMA_ADPCM_PAYLOAD_BYTES - 1] |= 0x30;
        assert_eq!(
            decode_ima_adpcm_frame(&bad_pad),
            Err(VoiceCodecError::InvalidTrailingPadding(0x3))
        );
    }

    #[test]
    fn silence_encodes_and_decodes_cleanly() {
        let mut encoder = ImaAdpcmEncoder::new();
        let encoded = encoder.encode_frame(&[0i16; VOICE_FRAME_SAMPLES]);
        let decoded = decode_ima_adpcm_frame(&encoded).unwrap();
        let peak = decoded.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak <= 4, "silence decoded with unexpected peak {peak}");
    }
}
