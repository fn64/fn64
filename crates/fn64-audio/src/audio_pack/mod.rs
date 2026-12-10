//! Presentation-only custom soundtrack / music pack overrides (OGG, FLAC, WAV).
//!
//! Custom audio packs live strictly on the host presentation side of the N64
//! audio boundary:
//! - Directory layout: `<data_dir>/fn64/audio/<rom_sha>/<track_id>.{flac,wav,ogg}`
//!   plus an optional `pack.json` manifest (`fn64.audio-pack.v1`) for loop points
//!   and per-track gain / guest-duck tuning.
//! - Format precedence when multiple files share one track ID:
//!   `FLAC > WAV > OGG`.
//! - Decoding and resampling to the host stream's `HostSampleRateHz` run off both
//!   the emulation thread and the realtime cpal audio callback on
//!   `fn64-audio-pack-loader`.
//! - Never writes to guest RDRAM, AI DMA registers, or simulation timers; leaves
//!   `SimulationStateDigest` byte-identical.

mod loader;
mod wav;

#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod tests;

pub use loader::AudioPackLoader;
pub use wav::decode_wav;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::HostSampleRateHz;

/// Schema tag for optional `<pack_dir>/pack.json` manifests.
pub const AUDIO_PACK_MANIFEST_SCHEMA_V1: &str = "fn64.audio-pack.v1";

/// Maximum accepted raw audio file size (64 MiB).
pub const MAX_AUDIO_PACK_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum accepted decoded track duration (20 minutes).
pub const MAX_AUDIO_PACK_DURATION_SECS: u64 = 20 * 60;

/// Maximum accepted host-rate stereo frame count (20 minutes at 48 kHz =
/// 57,600,000 stereo frames). Checked both by source duration and after
/// calculating post-resample frame count before allocating.
pub const MAX_DECODED_STEREO_FRAMES: usize = 48_000 * 60 * 20;

/// Compute the maximum allowed source frame count for `sample_rate_hz` under
/// [`MAX_AUDIO_PACK_DURATION_SECS`] and [`MAX_DECODED_STEREO_FRAMES`].
pub const fn max_source_frames_for_rate(sample_rate_hz: u32) -> usize {
    let by_duration = (sample_rate_hz as u64) * MAX_AUDIO_PACK_DURATION_SECS;
    if by_duration > MAX_DECODED_STEREO_FRAMES as u64 {
        MAX_DECODED_STEREO_FRAMES
    } else {
        by_duration as usize
    }
}

/// Minimum supported source sample rate (Hz).
pub const MIN_SAMPLE_RATE_HZ: u32 = 8_000;

/// Maximum supported source sample rate (Hz).
pub const MAX_SAMPLE_RATE_HZ: u32 = 192_000;

/// Maximum accepted `pack.json` manifest size (1 MiB).
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Maximum length of a validated [`AudioTrackId`].
pub const MAX_TRACK_ID_LEN: usize = 128;

/// Supported custom audio pack container/codec formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    Flac,
    Wav,
    Ogg,
}

impl AudioFormat {
    /// Classify a file extension (`flac`, `wav`, `ogg`, case-insensitive).
    pub fn from_extension(ext: &str) -> Option<Self> {
        if ext.eq_ignore_ascii_case("flac") {
            Some(Self::Flac)
        } else if ext.eq_ignore_ascii_case("wav") {
            Some(Self::Wav)
        } else if ext.eq_ignore_ascii_case("ogg") {
            Some(Self::Ogg)
        } else {
            None
        }
    }

    /// Detect format strictly from container magic bytes.
    pub fn detect_magic(bytes: &[u8]) -> Option<Self> {
        if bytes.len() >= 4 && &bytes[0..4] == b"fLaC" {
            Some(Self::Flac)
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
            Some(Self::Wav)
        } else if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
            Some(Self::Ogg)
        } else {
            None
        }
    }

    /// Precedence rank when multiple formats share one track ID (`Flac > Wav > Ogg`).
    pub const fn precedence(self) -> u8 {
        match self {
            Self::Flac => 3,
            Self::Wav => 2,
            Self::Ogg => 1,
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Wav => "wav",
            Self::Ogg => "ogg",
        }
    }
}

/// Loud, named errors for custom audio pack indexing, validation, and decoding.
#[derive(Debug, thiserror::Error)]
pub enum AudioPackError {
    #[error("invalid audio track id {raw:?}: {reason}")]
    InvalidTrackId { raw: String, reason: &'static str },
    #[error("invalid audio track parameter `{field}`: {reason}")]
    InvalidParameter {
        field: &'static str,
        reason: &'static str,
    },
    #[error("audio pack file exceeds {max_bytes}-byte cap ({bytes} bytes)")]
    FileTooLarge { bytes: usize, max_bytes: usize },
    #[error("decoded audio track exceeds {max_frames}-frame cap ({frames} frames)")]
    DecodedTrackTooLarge { frames: usize, max_frames: usize },
    #[error("audio track has invalid channel count {channels} (expected 1 or 2)")]
    InvalidChannelCount { channels: usize },
    #[error("audio track sample rate {sample_rate_hz} Hz outside supported range {min}..={max} Hz")]
    InvalidSampleRate {
        sample_rate_hz: u32,
        min: u32,
        max: u32,
    },
    #[error("prepared music track rate ({track_rate_hz} Hz) does not match host stream rate ({host_rate_hz} Hz)")]
    SampleRateMismatch {
        track_rate_hz: u32,
        host_rate_hz: u32,
    },
    #[error("audio track contains non-finite floating-point sample")]
    NonFiniteSample,
    #[error("decoded audio track is empty (0 frames)")]
    EmptyTrack,
    #[error("unrecognized audio format header (expected FLAC, WAV, or OGG)")]
    UnknownFormat,
    #[error("invalid WAV stream: {0}")]
    InvalidWav(String),
    #[error("invalid FLAC stream: {0}")]
    InvalidFlac(String),
    #[error("invalid Ogg Vorbis stream: {0}")]
    InvalidOgg(String),
    #[error("invalid audio pack manifest {path}: {reason}")]
    InvalidManifest { path: PathBuf, reason: String },
    #[error("audio pack track `{0}` not found in index")]
    TrackNotFound(String),
    #[error("refusing non-regular or symlinked audio pack file: {0}")]
    UnsafePath(PathBuf),
    #[error("audio pack I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Validated track identifier (`[A-Za-z0-9_-]`, non-empty, `<= 128` bytes).
///
/// Rejects path separators, dots, whitespace, and control characters at the
/// boundary so track IDs cannot traverse directories.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct AudioTrackId(String);

impl AudioTrackId {
    pub fn try_new(raw: impl Into<String>) -> Result<Self, AudioPackError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(AudioPackError::InvalidTrackId {
                raw,
                reason: "track id must not be empty",
            });
        }
        if raw.len() > MAX_TRACK_ID_LEN {
            return Err(AudioPackError::InvalidTrackId {
                raw,
                reason: "track id exceeds 128 bytes",
            });
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(AudioPackError::InvalidTrackId {
                raw,
                reason: "track id may contain only ASCII letters, digits, '_' or '-'",
            });
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AudioTrackId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Request returned by a per-title Presentation-only `AudioPackHook` naming
/// which custom soundtrack track should play right now.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioTrackRequest {
    pub track_id: AudioTrackId,
    pub loop_track: bool,
    /// Presentation-only multiplier applied to the guest AI DMA stream while
    /// this custom track plays (`0.0` mutes guest BGM/audio completely; `1.0`
    /// preserves full guest audio at `sfx_volume`).
    pub guest_duck_gain: f32,
}

impl AudioTrackRequest {
    pub fn try_new(
        track_id: AudioTrackId,
        loop_track: bool,
        guest_duck_gain: f32,
    ) -> Result<Self, AudioPackError> {
        if !guest_duck_gain.is_finite() || !(0.0..=1.0).contains(&guest_duck_gain) {
            return Err(AudioPackError::InvalidParameter {
                field: "guest_duck_gain",
                reason: "must be finite and within 0.0..=1.0",
            });
        }
        Ok(Self {
            track_id,
            loop_track,
            guest_duck_gain,
        })
    }

    pub fn looping(track_id: AudioTrackId) -> Self {
        Self {
            track_id,
            loop_track: true,
            guest_duck_gain: 1.0,
        }
    }
}

/// Decoded stereo `f32` audio track at its original source sample rate.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedAudioTrack {
    pub sample_rate_hz: u32,
    /// Interleaved stereo samples (`[L0, R0, L1, R1, ...]`), length always even.
    pub stereo_samples: Vec<f32>,
}

impl DecodedAudioTrack {
    pub fn frame_count(&self) -> usize {
        self.stereo_samples.len() / 2
    }
}

/// Decode FLAC bytes via `claxon` (Apache-2.0, pure Rust) into normalized stereo `f32`.
pub fn decode_flac(bytes: &[u8]) -> Result<DecodedAudioTrack, AudioPackError> {
    if bytes.len() > MAX_AUDIO_PACK_FILE_BYTES {
        return Err(AudioPackError::FileTooLarge {
            bytes: bytes.len(),
            max_bytes: MAX_AUDIO_PACK_FILE_BYTES,
        });
    }
    if bytes.len() < 4 || &bytes[0..4] != b"fLaC" {
        return Err(AudioPackError::InvalidFlac("missing fLaC header".into()));
    }
    let mut reader = claxon::FlacReader::new(Cursor::new(bytes))
        .map_err(|err| AudioPackError::InvalidFlac(err.to_string()))?;
    let info = reader.streaminfo();
    let channels = info.channels as usize;
    if !(1..=2).contains(&channels) {
        return Err(AudioPackError::InvalidChannelCount { channels });
    }
    let sample_rate_hz = info.sample_rate;
    if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
        return Err(AudioPackError::InvalidSampleRate {
            sample_rate_hz,
            min: MIN_SAMPLE_RATE_HZ,
            max: MAX_SAMPLE_RATE_HZ,
        });
    }
    if info.bits_per_sample == 0 || info.bits_per_sample > 32 {
        return Err(AudioPackError::InvalidFlac(format!(
            "invalid FLAC bit depth {}",
            info.bits_per_sample
        )));
    }
    let max_source_frames = max_source_frames_for_rate(sample_rate_hz);
    if let Some(total) = info.samples {
        if total > max_source_frames as u64 {
            return Err(AudioPackError::DecodedTrackTooLarge {
                frames: total.min(usize::MAX as u64) as usize,
                max_frames: max_source_frames,
            });
        }
    }

    let scale = 1.0f64 / ((1u64 << (info.bits_per_sample - 1)) as f64);
    let mut stereo_samples = Vec::new();
    let mut frame_reader = reader.blocks();
    let mut block_buf = Vec::new();

    loop {
        match frame_reader.read_next_or_eof(block_buf) {
            Ok(Some(block)) => {
                let block_frames = block.duration() as usize;
                let total_frames = (stereo_samples.len() / 2) + block_frames;
                if total_frames > max_source_frames {
                    return Err(AudioPackError::DecodedTrackTooLarge {
                        frames: total_frames,
                        max_frames: max_source_frames,
                    });
                }
                stereo_samples.reserve(block_frames * 2);
                if channels == 1 {
                    for &s in block.channel(0) {
                        let v = ((f64::from(s) * scale) as f32).clamp(-1.0, 1.0);
                        stereo_samples.push(v);
                        stereo_samples.push(v);
                    }
                } else {
                    let left = block.channel(0);
                    let right = block.channel(1);
                    for (&l, &r) in left.iter().zip(right.iter()) {
                        stereo_samples.push(((f64::from(l) * scale) as f32).clamp(-1.0, 1.0));
                        stereo_samples.push(((f64::from(r) * scale) as f32).clamp(-1.0, 1.0));
                    }
                }
                block_buf = block.into_buffer();
            }
            Ok(None) => break,
            Err(err) => return Err(AudioPackError::InvalidFlac(err.to_string())),
        }
    }

    if stereo_samples.is_empty() {
        return Err(AudioPackError::EmptyTrack);
    }

    Ok(DecodedAudioTrack {
        sample_rate_hz,
        stereo_samples,
    })
}

/// Decode Ogg Vorbis bytes via `lewton` (MIT OR Apache-2.0, pure Rust) into
/// normalized stereo `f32`.
pub fn decode_ogg_vorbis(bytes: &[u8]) -> Result<DecodedAudioTrack, AudioPackError> {
    if bytes.len() > MAX_AUDIO_PACK_FILE_BYTES {
        return Err(AudioPackError::FileTooLarge {
            bytes: bytes.len(),
            max_bytes: MAX_AUDIO_PACK_FILE_BYTES,
        });
    }
    if bytes.len() < 4 || &bytes[0..4] != b"OggS" {
        return Err(AudioPackError::InvalidOgg("missing OggS header".into()));
    }
    let mut reader = lewton::inside_ogg::OggStreamReader::new(Cursor::new(bytes))
        .map_err(|err| AudioPackError::InvalidOgg(format!("{err:?}")))?;
    let channels = usize::from(reader.ident_hdr.audio_channels);
    if !(1..=2).contains(&channels) {
        return Err(AudioPackError::InvalidChannelCount { channels });
    }
    let sample_rate_hz = reader.ident_hdr.audio_sample_rate;
    if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
        return Err(AudioPackError::InvalidSampleRate {
            sample_rate_hz,
            min: MIN_SAMPLE_RATE_HZ,
            max: MAX_SAMPLE_RATE_HZ,
        });
    }

    let max_source_frames = max_source_frames_for_rate(sample_rate_hz);
    let mut stereo_samples = Vec::new();
    while let Some(packet) = reader
        .read_dec_packet_itl()
        .map_err(|err| AudioPackError::InvalidOgg(format!("{err:?}")))?
    {
        if !packet.len().is_multiple_of(channels) {
            return Err(AudioPackError::InvalidOgg(
                "decoded Vorbis packet length is not a multiple of channel count".into(),
            ));
        }
        let packet_frames = packet.len() / channels;
        let total_frames = (stereo_samples.len() / 2) + packet_frames;
        if total_frames > max_source_frames {
            return Err(AudioPackError::DecodedTrackTooLarge {
                frames: total_frames,
                max_frames: max_source_frames,
            });
        }
        stereo_samples.reserve(packet_frames * 2);
        if channels == 1 {
            for s in packet {
                let v = f32::from(s) / 32768.0;
                stereo_samples.push(v);
                stereo_samples.push(v);
            }
        } else {
            for pair in packet.chunks_exact(2) {
                stereo_samples.push(f32::from(pair[0]) / 32768.0);
                stereo_samples.push(f32::from(pair[1]) / 32768.0);
            }
        }
    }

    if stereo_samples.is_empty() {
        return Err(AudioPackError::EmptyTrack);
    }

    Ok(DecodedAudioTrack {
        sample_rate_hz,
        stereo_samples,
    })
}

/// Decode an OGG, FLAC, or WAV byte buffer by magic bytes (cross-checked against
/// `expected_format` when supplied).
pub fn decode_audio_bytes(
    bytes: &[u8],
    expected_format: Option<AudioFormat>,
) -> Result<DecodedAudioTrack, AudioPackError> {
    let detected = AudioFormat::detect_magic(bytes).ok_or(AudioPackError::UnknownFormat)?;
    if let Some(expected) = expected_format {
        if detected != expected {
            return Err(match expected {
                AudioFormat::Flac => AudioPackError::InvalidFlac(format!(
                    "expected FLAC magic but found {:?}",
                    detected
                )),
                AudioFormat::Wav => AudioPackError::InvalidWav(format!(
                    "expected WAV magic but found {:?}",
                    detected
                )),
                AudioFormat::Ogg => AudioPackError::InvalidOgg(format!(
                    "expected OGG magic but found {:?}",
                    detected
                )),
            });
        }
    }
    match detected {
        AudioFormat::Flac => decode_flac(bytes),
        AudioFormat::Wav => decode_wav(bytes),
        AudioFormat::Ogg => decode_ogg_vorbis(bytes),
    }
}

/// Resample interleaved stereo `f32` samples from `decoded.sample_rate_hz` to
/// `target_rate_hz` using 4-tap Catmull-Rom cubic Hermite interpolation.
///
/// Exact identity fast path when source and target rates match. Enforces
/// [`MAX_DECODED_STEREO_FRAMES`] on the post-resample frame count before
/// allocating. Note: Catmull-Rom has no pre-decimation low-pass filter when
/// downsampling from high source rates (96/192 kHz) to 44.1/48 kHz.
pub fn resample_stereo_to_host(
    decoded: &DecodedAudioTrack,
    target_rate_hz: HostSampleRateHz,
) -> Result<Vec<f32>, AudioPackError> {
    let src_frames = decoded.frame_count();
    if src_frames == 0 {
        return Err(AudioPackError::EmptyTrack);
    }
    let src_rate = decoded.sample_rate_hz;
    let dst_rate = target_rate_hz.get();
    if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&src_rate) {
        return Err(AudioPackError::InvalidSampleRate {
            sample_rate_hz: src_rate,
            min: MIN_SAMPLE_RATE_HZ,
            max: MAX_SAMPLE_RATE_HZ,
        });
    }
    if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&dst_rate) {
        return Err(AudioPackError::InvalidSampleRate {
            sample_rate_hz: dst_rate,
            min: MIN_SAMPLE_RATE_HZ,
            max: MAX_SAMPLE_RATE_HZ,
        });
    }
    if src_rate == dst_rate {
        if src_frames > MAX_DECODED_STEREO_FRAMES {
            return Err(AudioPackError::DecodedTrackTooLarge {
                frames: src_frames,
                max_frames: MAX_DECODED_STEREO_FRAMES,
            });
        }
        return Ok(decoded.stereo_samples.clone());
    }

    let ratio = f64::from(src_rate) / f64::from(dst_rate);
    let dst_frames_f = ((src_frames as f64) * f64::from(dst_rate) / f64::from(src_rate))
        .round()
        .max(1.0);
    if !dst_frames_f.is_finite() || dst_frames_f > MAX_DECODED_STEREO_FRAMES as f64 {
        return Err(AudioPackError::DecodedTrackTooLarge {
            frames: dst_frames_f.min(usize::MAX as f64) as usize,
            max_frames: MAX_DECODED_STEREO_FRAMES,
        });
    }
    let dst_frames = dst_frames_f as usize;
    let mut out = Vec::with_capacity(dst_frames * 2);
    let last = src_frames - 1;

    let sample_at = |frame: isize, ch: usize| -> f32 {
        let clamped = frame.clamp(0, last as isize) as usize;
        decoded.stereo_samples[clamped * 2 + ch]
    };

    for i in 0..dst_frames {
        let pos = (i as f64) * ratio;
        let idx = pos.floor() as isize;
        let t = (pos - (idx as f64)) as f32;
        let t2 = t * t;
        let t3 = t2 * t;

        for ch in 0..2 {
            let y0 = sample_at(idx - 1, ch);
            let y1 = sample_at(idx, ch);
            let y2 = sample_at(idx + 1, ch);
            let y3 = sample_at(idx + 2, ch);
            // Catmull-Rom spline coefficients.
            let c0 = 2.0 * y1;
            let c1 = -y0 + y2;
            let c2 = 2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3;
            let c3 = -y0 + 3.0 * y1 - 3.0 * y2 + y3;
            let val = 0.5 * (c0 + c1 * t + c2 * t2 + c3 * t3);
            out.push(val.clamp(-1.0, 1.0));
        }
    }

    Ok(out)
}

/// Host-rate resampled, immutable stereo music track ready for zero-allocation
/// mixing in the realtime audio callback.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedMusicTrack {
    track_id: AudioTrackId,
    sample_rate_hz: HostSampleRateHz,
    stereo_samples: Vec<f32>,
    loop_track: bool,
    loop_start_frame: usize,
    loop_end_frame: usize,
    track_gain: f32,
    guest_duck_gain: f32,
}

impl PreparedMusicTrack {
    /// Prepare a decoded track for playback at `target_rate_hz`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_decoded(
        track_id: AudioTrackId,
        decoded: &DecodedAudioTrack,
        target_rate_hz: HostSampleRateHz,
        loop_track: bool,
        loop_start_source_frame: Option<u64>,
        loop_end_source_frame: Option<u64>,
        track_gain: f32,
        guest_duck_gain: f32,
    ) -> Result<Self, AudioPackError> {
        let src_frames = decoded.frame_count() as u64;
        if src_frames == 0 {
            return Err(AudioPackError::EmptyTrack);
        }
        if let Some(start) = loop_start_source_frame {
            if start >= src_frames {
                return Err(AudioPackError::InvalidParameter {
                    field: "loop_start_frame",
                    reason: "loop_start_frame exceeds decoded track length",
                });
            }
        }
        if let Some(end) = loop_end_source_frame {
            if end == 0 || end > src_frames {
                return Err(AudioPackError::InvalidParameter {
                    field: "loop_end_frame",
                    reason: "loop_end_frame must be in 1..=track_frame_count",
                });
            }
        }
        if let (Some(start), Some(end)) = (loop_start_source_frame, loop_end_source_frame) {
            if start >= end {
                return Err(AudioPackError::InvalidParameter {
                    field: "loop_start_frame",
                    reason: "loop_start_frame must be strictly less than loop_end_frame",
                });
            }
        }
        if !track_gain.is_finite() || !(0.0..=2.0).contains(&track_gain) {
            return Err(AudioPackError::InvalidParameter {
                field: "track_gain",
                reason: "must be finite and within 0.0..=2.0",
            });
        }
        if !guest_duck_gain.is_finite() || !(0.0..=1.0).contains(&guest_duck_gain) {
            return Err(AudioPackError::InvalidParameter {
                field: "guest_duck_gain",
                reason: "must be finite and within 0.0..=1.0",
            });
        }
        let stereo_samples = resample_stereo_to_host(decoded, target_rate_hz)?;
        let dst_frames = stereo_samples.len() / 2;
        let scale_frame = |src_frame: u64| -> usize {
            let scaled = (src_frame as f64) * f64::from(target_rate_hz.get())
                / f64::from(decoded.sample_rate_hz);
            (scaled.round() as usize).min(dst_frames)
        };
        let loop_start_frame = loop_start_source_frame.map_or(0, scale_frame);
        let loop_end_frame = loop_end_source_frame.map_or(dst_frames, scale_frame);
        if loop_start_frame >= loop_end_frame || loop_end_frame > dst_frames {
            return Err(AudioPackError::InvalidParameter {
                field: "loop_start_frame",
                reason: "resampled loop_start_frame must be strictly less than loop_end_frame",
            });
        }

        Ok(Self {
            track_id,
            sample_rate_hz: target_rate_hz,
            stereo_samples,
            loop_track,
            loop_start_frame,
            loop_end_frame,
            track_gain,
            guest_duck_gain,
        })
    }

    pub fn track_id(&self) -> &AudioTrackId {
        &self.track_id
    }

    pub fn sample_rate_hz(&self) -> HostSampleRateHz {
        self.sample_rate_hz
    }

    pub fn frame_count(&self) -> usize {
        self.stereo_samples.len() / 2
    }

    pub fn stereo_samples(&self) -> &[f32] {
        &self.stereo_samples
    }

    pub fn loop_track(&self) -> bool {
        self.loop_track
    }

    pub fn loop_start_frame(&self) -> usize {
        self.loop_start_frame
    }

    pub fn loop_end_frame(&self) -> usize {
        self.loop_end_frame
    }

    pub fn track_gain(&self) -> f32 {
        self.track_gain
    }

    pub fn guest_duck_gain(&self) -> f32 {
        self.guest_duck_gain
    }
}

/// Optional JSON manifest (`pack.json`) inside an audio pack directory.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AudioPackManifest {
    pub schema: String,
    #[serde(default)]
    pub tracks: BTreeMap<String, AudioPackTrackMetadata>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AudioPackTrackMetadata {
    /// Optional filename relative to the pack directory (single path component).
    pub file: Option<String>,
    pub loop_start_frame: Option<u64>,
    pub loop_end_frame: Option<u64>,
    pub gain: Option<f32>,
    pub guest_duck: Option<f32>,
}

/// One resolved track entry inside an [`AudioPackIndex`].
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPackEntry {
    pub track_id: AudioTrackId,
    pub path: PathBuf,
    pub format: AudioFormat,
    pub loop_start_frame: Option<u64>,
    pub loop_end_frame: Option<u64>,
    pub gain: f32,
    pub guest_duck: Option<f32>,
}

/// Configuration for one ROM's Presentation-only custom audio pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPackConfig {
    pub pack_dir: PathBuf,
    pub enabled: bool,
}

impl AudioPackConfig {
    /// Standard per-ROM audio pack location: `<audio_root>/<rom_sha>`.
    pub fn for_rom(audio_root: &Path, rom_sha256: &str) -> Self {
        Self {
            pack_dir: audio_root.join(rom_sha256),
            enabled: true,
        }
    }
}

/// Indexed map of discovered custom audio tracks for one ROM.
#[derive(Clone, Debug, Default)]
pub struct AudioPackIndex {
    pack_dir: PathBuf,
    entries: BTreeMap<AudioTrackId, AudioPackEntry>,
}

fn validate_single_relative_filename(raw: &str, manifest_path: &Path) -> Result<PathBuf, AudioPackError> {
    let rel = Path::new(raw);
    let mut components = rel.components();
    let Some(Component::Normal(name)) = components.next() else {
        return Err(AudioPackError::InvalidManifest {
            path: manifest_path.to_path_buf(),
            reason: format!("track file {raw:?} must be a plain relative filename"),
        });
    };
    if components.next().is_some() {
        return Err(AudioPackError::InvalidManifest {
            path: manifest_path.to_path_buf(),
            reason: format!("track file {raw:?} must not contain directory separators"),
        });
    }
    Ok(PathBuf::from(name))
}

fn verify_regular_non_symlink(path: &Path) -> Result<u64, AudioPackError> {
    let meta = fs::symlink_metadata(path).map_err(|source| AudioPackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(AudioPackError::UnsafePath(path.to_path_buf()));
    }
    Ok(meta.len())
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, AudioPackError> {
    let _ = verify_regular_non_symlink(path)?;
    let file = File::open(path).map_err(|source| AudioPackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let opened_meta = file.metadata().map_err(|source| AudioPackError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !opened_meta.file_type().is_file() {
        return Err(AudioPackError::UnsafePath(path.to_path_buf()));
    }
    if opened_meta.len() > max_bytes as u64 {
        return Err(AudioPackError::FileTooLarge {
            bytes: opened_meta.len().min(usize::MAX as u64) as usize,
            max_bytes,
        });
    }
    let mut bytes = Vec::with_capacity(opened_meta.len() as usize);
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| AudioPackError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() > max_bytes {
        return Err(AudioPackError::FileTooLarge {
            bytes: bytes.len(),
            max_bytes,
        });
    }
    Ok(bytes)
}

impl AudioPackIndex {
    /// Scan `pack_dir` for `<track_id>.{flac,wav,ogg}` and optional `pack.json`.
    ///
    /// A missing `pack_dir` yields an empty index cleanly (most users have no
    /// custom pack installed). Malformed manifests or unsafe paths fail loudly.
    pub fn scan(pack_dir: &Path) -> Result<Self, AudioPackError> {
        let mut entries: BTreeMap<AudioTrackId, AudioPackEntry> = BTreeMap::new();
        if !pack_dir.exists() {
            return Ok(Self {
                pack_dir: pack_dir.to_path_buf(),
                entries,
            });
        }
        let dir_meta = fs::symlink_metadata(pack_dir).map_err(|source| AudioPackError::Io {
            path: pack_dir.to_path_buf(),
            source,
        })?;
        if !dir_meta.file_type().is_dir() {
            return Err(AudioPackError::UnsafePath(pack_dir.to_path_buf()));
        }

        for dir_entry in fs::read_dir(pack_dir).map_err(|source| AudioPackError::Io {
            path: pack_dir.to_path_buf(),
            source,
        })? {
            let dir_entry = dir_entry.map_err(|source| AudioPackError::Io {
                path: pack_dir.to_path_buf(),
                source,
            })?;
            let path = dir_entry.path();
            let file_type = dir_entry.file_type().map_err(|source| AudioPackError::Io {
                path: path.clone(),
                source,
            })?;
            // Skip subdirectories and symlinks silently during directory scan.
            if !file_type.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let Some(format) = AudioFormat::from_extension(ext) else {
                continue;
            };
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(track_id) = AudioTrackId::try_new(stem) else {
                continue;
            };
            let replace = match entries.get(&track_id) {
                None => true,
                Some(existing) => format.precedence() > existing.format.precedence(),
            };
            if replace {
                entries.insert(
                    track_id.clone(),
                    AudioPackEntry {
                        track_id,
                        path,
                        format,
                        loop_start_frame: None,
                        loop_end_frame: None,
                        gain: 1.0,
                        guest_duck: None,
                    },
                );
            }
        }

        let manifest_path = pack_dir.join("pack.json");
        if manifest_path.exists() {
            let raw_bytes = read_bounded_regular_file(&manifest_path, MAX_MANIFEST_BYTES)
                .map_err(|err| match err {
                    AudioPackError::FileTooLarge { .. } => AudioPackError::InvalidManifest {
                        path: manifest_path.clone(),
                        reason: format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes"),
                    },
                    other => other,
                })?;
            let raw = String::from_utf8(raw_bytes).map_err(|err| {
                AudioPackError::InvalidManifest {
                    path: manifest_path.clone(),
                    reason: format!("manifest is not valid UTF-8: {err}"),
                }
            })?;
            let manifest: AudioPackManifest =
                serde_json::from_str(&raw).map_err(|err| AudioPackError::InvalidManifest {
                    path: manifest_path.clone(),
                    reason: err.to_string(),
                })?;
            if manifest.schema != AUDIO_PACK_MANIFEST_SCHEMA_V1 {
                return Err(AudioPackError::InvalidManifest {
                    path: manifest_path,
                    reason: format!(
                        "unrecognized schema {:?} (expected {AUDIO_PACK_MANIFEST_SCHEMA_V1:?})",
                        manifest.schema
                    ),
                });
            }
            for (raw_id, meta) in manifest.tracks {
                let track_id = AudioTrackId::try_new(raw_id)?;
                if let Some(gain) = meta.gain {
                    if !gain.is_finite() || !(0.0..=2.0).contains(&gain) {
                        return Err(AudioPackError::InvalidManifest {
                            path: manifest_path,
                            reason: format!(
                                "track `{track_id}` gain {gain:?} outside 0.0..=2.0"
                            ),
                        });
                    }
                }
                if let Some(duck) = meta.guest_duck {
                    if !duck.is_finite() || !(0.0..=1.0).contains(&duck) {
                        return Err(AudioPackError::InvalidManifest {
                            path: manifest_path,
                            reason: format!(
                                "track `{track_id}` guest_duck {duck:?} outside 0.0..=1.0"
                            ),
                        });
                    }
                }
                if let (Some(start), Some(end)) = (meta.loop_start_frame, meta.loop_end_frame) {
                    if start >= end {
                        return Err(AudioPackError::InvalidManifest {
                            path: manifest_path,
                            reason: format!(
                                "track `{track_id}` loop_start_frame ({start}) >= loop_end_frame ({end})"
                            ),
                        });
                    }
                }
                if let Some(file_name) = meta.file {
                    let safe_name = validate_single_relative_filename(&file_name, &manifest_path)?;
                    let full_path = pack_dir.join(&safe_name);
                    let _ = verify_regular_non_symlink(&full_path)?;
                    let ext = full_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .ok_or_else(|| AudioPackError::InvalidManifest {
                            path: manifest_path.clone(),
                            reason: format!("track `{track_id}` file {file_name:?} has no extension"),
                        })?;
                    let format = AudioFormat::from_extension(ext).ok_or_else(|| {
                        AudioPackError::InvalidManifest {
                            path: manifest_path.clone(),
                            reason: format!(
                                "track `{track_id}` file {file_name:?} has unrecognized audio extension {ext:?}"
                            ),
                        }
                    })?;
                    entries.insert(
                        track_id.clone(),
                        AudioPackEntry {
                            track_id,
                            path: full_path,
                            format,
                            loop_start_frame: meta.loop_start_frame,
                            loop_end_frame: meta.loop_end_frame,
                            gain: meta.gain.unwrap_or(1.0),
                            guest_duck: meta.guest_duck,
                        },
                    );
                } else if let Some(existing) = entries.get_mut(&track_id) {
                    existing.loop_start_frame = meta.loop_start_frame;
                    existing.loop_end_frame = meta.loop_end_frame;
                    if let Some(gain) = meta.gain {
                        existing.gain = gain;
                    }
                    existing.guest_duck = meta.guest_duck;
                } else {
                    return Err(AudioPackError::InvalidManifest {
                        path: manifest_path,
                        reason: format!(
                            "manifest references track `{track_id}` with no matching audio file"
                        ),
                    });
                }
            }
        }

        Ok(Self {
            pack_dir: pack_dir.to_path_buf(),
            entries,
        })
    }

    pub fn pack_dir(&self) -> &Path {
        &self.pack_dir
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, track_id: &AudioTrackId) -> Option<&AudioPackEntry> {
        self.entries.get(track_id)
    }

    pub fn track_ids(&self) -> impl Iterator<Item = &AudioTrackId> {
        self.entries.keys()
    }

    /// Read, validate, decode, and resample one indexed track to `target_rate_hz`.
    pub fn load_prepared_track(
        &self,
        request: &AudioTrackRequest,
        target_rate_hz: HostSampleRateHz,
    ) -> Result<PreparedMusicTrack, AudioPackError> {
        let entry = self
            .entries
            .get(&request.track_id)
            .ok_or_else(|| AudioPackError::TrackNotFound(request.track_id.as_str().to_owned()))?;
        let bytes = read_bounded_regular_file(&entry.path, MAX_AUDIO_PACK_FILE_BYTES)?;
        let decoded = decode_audio_bytes(&bytes, Some(entry.format))?;
        let guest_duck = entry.guest_duck.unwrap_or(request.guest_duck_gain);
        PreparedMusicTrack::from_decoded(
            request.track_id.clone(),
            &decoded,
            target_rate_hz,
            request.loop_track,
            entry.loop_start_frame,
            entry.loop_end_frame,
            entry.gain,
            guest_duck,
        )
    }
}
