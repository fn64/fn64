//! Offline MP4/WebM exporter driven directly from `fn64.flight-recorder.v1`
//! replay logs (`Stage 7b`).
//!
//! Unlike the live windowed presenter (`main.rs` + `emulation_session.rs`),
//! offline export never touches host wall-clock timing, `cpal` audio callbacks,
//! or a latest-wins frame mailbox:
//!
//! 1. Guest execution advances strictly deadline-by-deadline in virtual time
//!    using the shell's [`crate::timing::RetraceDrain`] idle-thread quiescence
//!    rule (`OS_PRIORITY_IDLE` runs at most once per drain, bounded by a
//!    per-drain step budget) plus `next_device_deadline` and
//!    `advance_virtual_time`. On the issue clock a runnable idle thread keeps
//!    the CPU, so a drain also ends at the VI edge its execution reaches.
//! 2. Every committed VI retrace — whether crossed on an explicit virtual-time
//!    advance, a digest settle advance, or inside a guest `run_one_step` —
//!    captures its exact presented field (post-VI backend delivery -> source
//!    backend delivery -> RDRAM RGBA5551 scanout) at the exact `EmulatedInstant`
//!    of commit. Coalesced multi-retrace jumps, mid-run capture failures, and
//!    variable VI field periods fail loudly rather than silently drifting A/V.
//! 3. An [`OfflineAudioCaptureBackend`] implements `fn64_audio::AudioBackend`
//!    and captures every AI DMA PCM payload along with its exact hardware start
//!    instant (`AiDmaStart::started_at`) and DAC period (`AiSamplePeriod`),
//!    including mid-DMA frequency retiming (`notify_dma_retimed`) matching
//!    `DeviceFabric::ai_length()` byte rounding.
//! 4. Captured RGBA fields are buffered in memory up to an explicit byte
//!    ceiling (`max_buffered_rgba_bytes`, default 512 MiB; mid-stream
//!    resolution switches letterbox smaller modes centered on opaque black at
//!    the maximum even YUV420p canvas rather than rescaling). Audio is
//!    resampled onto the exact video timeline using 128-bit integer rational
//!    arithmetic and muxed with normalized RGBA frames into deterministic,
//!    bitexact MP4 (H.264 + AAC) or WebM (VP9 + Opus) via external `ffmpeg`.
//!
//! ## Current scope & nonclaims
//!
//! - Live interactive `--record-flight` capture is not yet wired in the shell,
//!   so no linked retail game flight bundle has been recorded and exported
//!   end-to-end. Automated verification covers content-free synthetic C-ABI
//!   guests (video, double-buffered audio, `OS_PRIORITY_IDLE` idle thread,
//!   mid-DMA retiming, state digests, and deterministic FFmpeg MP4/WebM output)
//!   plus linked C-lane type-checking (`--cfg fn64_game_linked`).
//! - Flight bundles must start at boot (`initial_ordinal` is installed into a
//!   freshly booted session with no mid-session savestate).
//! - The offline loop creates one [`RetraceDrain`] per device deadline rather
//!   than one per VI field (unlike the live pump), which can grant the idle
//!   thread extra turns between sub-field deadlines; recorded
//!   `SimulationStateDigest` checkpoints catch any resulting divergence.
//! - Video frame `i` committed at `retrace_i` is aligned to
//!   `[retrace_i - field_cycles, retrace_i)` so audio submitted during frame 0
//!   before `retrace_0` is preserved cleanly (placing displayed video one field
//!   ahead of post-retrace hardware scanout; audio and video remain locked with
//!   zero cumulative drift).

use super::{
    encode_hex, parse_digest_hex, DigestCheckpoint, FlightManifest, FlightRecorderBundle,
    FlightRecorderError, OrdinalStampedSimulationChange,
};
use crate::framebuffer::{self, FB_HEIGHT, FB_WIDTH};
use crate::timing::{field_ends_at_vi_edge, DrainDecision, RetraceDrain};
use fn64_audio::{
    AudioBackend, AudioConfig, AudioError, GuestPcm16, GuestSampleRateHz, HostFrameCount,
};
use fn64_runtime::{
    device::AiSamplePeriod, AiDmaId, AiDmaStart, ControllerInputSource, ControllerInputWait,
    ControllerPollOrdinal, EmulatedInstant, InMemorySaveStorage, InputBundle, InputPollRequest,
    InputSourceError, RdramAddr, RdramView, ReplayInputSource, SaveStorage, SaveType, ThreadId,
    TvType, CPU_CLOCK_HZ,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;

/// Default output audio sample rate (Hz) for offline MP4/WebM exports.
/// 48 kHz is native for Opus (WebM) and standard for AAC (MP4).
pub const DEFAULT_OUTPUT_AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;

/// Default per-drain guest scheduling step budget (matching `STEPS_PER_PUMP`
/// in `main.rs`) so a wedged non-idle guest cannot spin indefinitely.
pub const DEFAULT_MAX_STEPS_PER_DRAIN: u64 = 200_000;

/// Default upper bound on buffered RGBA field bytes held in memory during one
/// offline capture (512 MiB, ~30 seconds at 320x240 @ 60 fps). Bounds peak
/// memory loudly rather than letting multi-minute replays OOM the host.
pub const DEFAULT_MAX_BUFFERED_RGBA_BYTES: usize = 512 * 1024 * 1024;

/// Supported offline video container formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoContainer {
    Mp4,
    Webm,
}

impl VideoContainer {
    /// Infer container format strictly from the output file extension.
    /// Rejects missing or unknown extensions loudly rather than guessing.
    pub fn from_output_path(path: &Path) -> Result<Self, OfflineVideoError> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("mp4") => Ok(Self::Mp4),
            Some("webm") => Ok(Self::Webm),
            _ => Err(OfflineVideoError::UnsupportedContainer {
                path: path.to_path_buf(),
            }),
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    pub const fn ffmpeg_format(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }
}

/// Reduced exact rational frame rate (`num / den` fields per second).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RationalFps {
    pub num: u64,
    pub den: u64,
}

impl RationalFps {
    pub fn new(num: u64, den: u64) -> Self {
        assert!(num > 0 && den > 0, "RationalFps requires positive num/den");
        let g = gcd_u64(num, den);
        Self {
            num: num / g,
            den: den / g,
        }
    }

    pub fn from_field_cycles(field_cycles: u64) -> Self {
        assert!(field_cycles > 0, "field_cycles must be nonzero");
        Self::new(CPU_CLOCK_HZ, field_cycles)
    }

    pub fn from_tv_type(tv_type: TvType) -> Self {
        Self::new(u64::from(tv_type.nominal_field_hz()), 1)
    }

    pub fn ffmpeg_arg(self) -> String {
        format!("{}/{}", self.num, self.den)
    }
}

/// Canonical manifest `save_type` identifier for a [`SaveType`] (or `"none"`).
pub const fn canonical_save_type_name(save_type: Option<SaveType>) -> &'static str {
    match save_type {
        None => "none",
        Some(SaveType::Eeprom4k) => "eeprom-4k",
        Some(SaveType::Eeprom16k) => "eeprom-16k",
        Some(SaveType::SramBanked) => "sram-32k",
        Some(SaveType::FlashRam) => "flash-1m",
        Some(SaveType::ControllerPak) => "controller-pak",
    }
}

/// Validate a flight bundle's manifest against the linked title's ROM digest,
/// TV standard, cartridge save device, and optional boot-context digest.
pub fn validate_bundle_against_linked_title(
    manifest: &FlightManifest,
    linked_rom_sha256: &str,
    linked_tv_type: TvType,
    linked_save_type: Option<SaveType>,
    linked_boot_context_sha256: Option<&str>,
) -> Result<(), OfflineVideoError> {
    if manifest.normalized_rom_sha256 != linked_rom_sha256 {
        return Err(OfflineVideoError::RomIdentityMismatch {
            expected: manifest.normalized_rom_sha256.clone(),
            actual: linked_rom_sha256.to_owned(),
        });
    }
    let bundle_tv = parse_manifest_tv_type(&manifest.tv_type)?;
    if bundle_tv != linked_tv_type {
        return Err(OfflineVideoError::TvTypeMismatch {
            expected: bundle_tv,
            actual: linked_tv_type,
        });
    }
    let expected_save = canonical_save_type_name(linked_save_type);
    if !manifest.save_type.eq_ignore_ascii_case(expected_save) {
        return Err(OfflineVideoError::SaveTypeMismatch {
            expected: manifest.save_type.clone(),
            actual: expected_save.to_owned(),
        });
    }
    match (
        manifest.boot_context_sha256.as_deref(),
        linked_boot_context_sha256,
    ) {
        (Some(expected), Some(actual)) if expected != actual => {
            return Err(OfflineVideoError::BootContextMismatch {
                expected: expected.to_owned(),
                actual: actual.to_owned(),
            });
        }
        (Some(expected), None) => {
            return Err(OfflineVideoError::BootContextUnavailable {
                expected: expected.to_owned(),
            });
        }
        // A bundle with `boot_context_sha256: None` (e.g. recorded without a
        // pinned boot-context hash) is intentionally accepted on lanes that
        // supply their own manifest-validated boot context.
        _ => {}
    }
    Ok(())
}

/// Build an isolated in-memory cartridge save storage for offline replay so
/// replaying a flight bundle never reads or overwrites the player's local save.
pub fn build_offline_save_storage(
    save_type: Option<SaveType>,
    boot_save_snapshot: Option<&[u8]>,
) -> Result<Option<Box<dyn SaveStorage>>, OfflineVideoError> {
    match (save_type, boot_save_snapshot) {
        (None, None) => Ok(None),
        (None, Some(bytes)) => Err(OfflineVideoError::UnexpectedBootSave {
            actual: bytes.len(),
        }),
        (Some(ty), None) => Ok(Some(Box::new(InMemorySaveStorage::for_device(ty)))),
        (Some(ty), Some(bytes)) => {
            let expected = ty.byte_len();
            if bytes.len() != expected {
                return Err(OfflineVideoError::BootSaveLengthMismatch {
                    expected,
                    actual: bytes.len(),
                });
            }
            let mut storage = InMemorySaveStorage::for_device(ty);
            storage.write_from(0, bytes);
            Ok(Some(Box::new(storage)))
        }
    }
}

/// Parse an ordinal-stamped simulation change string into a typed
/// `fn64_ui::SettingValue` according to its declared `SettingKind`.
pub fn parse_simulation_setting_value(
    key: &str,
    kind: fn64_ui::SettingKind,
    raw: &str,
) -> Result<fn64_ui::SettingValue, OfflineVideoError> {
    let err = |reason: String| OfflineVideoError::InvalidSimulationChange {
        key: key.to_owned(),
        value: raw.to_owned(),
        reason,
    };
    match kind {
        fn64_ui::SettingKind::Bool => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" => Ok(fn64_ui::SettingValue::Bool(true)),
            "false" | "0" | "off" => Ok(fn64_ui::SettingValue::Bool(false)),
            _ => Err(err("expected boolean (`true`/`false`)".to_owned())),
        },
        fn64_ui::SettingKind::Enum { variants } => {
            if variants.iter().any(|(variant_key, _)| *variant_key == raw) {
                Ok(fn64_ui::SettingValue::Enum(raw.to_owned()))
            } else {
                let allowed: Vec<&str> = variants.iter().map(|(k, _)| *k).collect();
                Err(err(format!("expected one of {allowed:?}")))
            }
        }
        fn64_ui::SettingKind::IntRange { min, max, .. } => {
            let parsed = raw
                .trim()
                .parse::<i64>()
                .map_err(|e| err(format!("invalid integer: {e}")))?;
            if !(min..=max).contains(&parsed) {
                return Err(err(format!("out of range {min}..={max}")));
            }
            Ok(fn64_ui::SettingValue::Int(parsed))
        }
        fn64_ui::SettingKind::FloatRange { min, max, .. } => {
            let parsed = raw
                .trim()
                .parse::<f32>()
                .map_err(|e| err(format!("invalid float: {e}")))?;
            if !parsed.is_finite() || parsed < min || parsed > max {
                return Err(err(format!("out of range {min}..={max}")));
            }
            Ok(fn64_ui::SettingValue::Float(parsed))
        }
    }
}

/// Parse `FlightManifest::tv_type` into a typed [`TvType`], failing loudly on
/// unknown television standards.
pub fn parse_manifest_tv_type(raw: &str) -> Result<TvType, OfflineVideoError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ntsc" => Ok(TvType::Ntsc),
        "pal" => Ok(TvType::Pal),
        "mpal" => Ok(TvType::Mpal),
        other => Err(OfflineVideoError::UnsupportedTvType(other.to_owned())),
    }
}

/// Stop condition governing when the virtual-time offline replay loop ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfflineReplayStopPolicy {
    /// Maximum committed VI fields allowed after the final recorded controller
    /// poll is consumed before stopping (covers 20/30 fps games that render
    /// multiple VI fields per controller poll before hitting the next poll).
    pub max_trailing_fields: u64,
    /// Optional absolute cap on total captured VI fields.
    pub max_total_fields: Option<u64>,
    /// Optional boot thread whose clean exit after all recorded polls are
    /// consumed terminates capture after its trailing VI field commits.
    pub boot_thread_id: Option<ThreadId>,
    /// Per-drain guest scheduling step cap before declaring a non-idle hang.
    pub max_steps_per_drain: u64,
    /// Hard safety ceiling on total virtual-time loop iterations so a wedged
    /// guest cannot spin forever offline.
    pub max_loop_iterations: u64,
}

impl Default for OfflineReplayStopPolicy {
    fn default() -> Self {
        Self {
            max_trailing_fields: 6,
            max_total_fields: None,
            boot_thread_id: None,
            max_steps_per_drain: DEFAULT_MAX_STEPS_PER_DRAIN,
            max_loop_iterations: 5_000_000,
        }
    }
}

/// Configuration for one offline replay-to-video export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineVideoConfig {
    pub output_path: PathBuf,
    pub container: VideoContainer,
    pub output_sample_rate_hz: u32,
    pub overscan: u32,
    pub verify_state_digests: bool,
    pub stop_policy: OfflineReplayStopPolicy,
    /// Explicit memory ceiling for buffered RGBA frames during capture.
    pub max_buffered_rgba_bytes: usize,
    pub ffmpeg_bin: PathBuf,
    pub tv_type: TvType,
}

impl OfflineVideoConfig {
    pub fn from_output_path(
        output_path: PathBuf,
        tv_type: TvType,
    ) -> Result<Self, OfflineVideoError> {
        let container = VideoContainer::from_output_path(&output_path)?;
        Ok(Self {
            output_path,
            container,
            output_sample_rate_hz: DEFAULT_OUTPUT_AUDIO_SAMPLE_RATE_HZ,
            overscan: 0,
            verify_state_digests: true,
            stop_policy: OfflineReplayStopPolicy::default(),
            max_buffered_rgba_bytes: DEFAULT_MAX_BUFFERED_RGBA_BYTES,
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            tv_type,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OfflineVideoError {
    #[error(transparent)]
    FlightRecorder(#[from] FlightRecorderError),
    #[error(
        "unsupported video container for `{}` (expected `.mp4` or `.webm`)",
        path.display()
    )]
    UnsupportedContainer { path: PathBuf },
    #[error("unsupported flight manifest tv_type `{0}` (expected `ntsc`, `pal`, or `mpal`)")]
    UnsupportedTvType(String),
    #[error("output audio sample rate must be nonzero")]
    InvalidSampleRate,
    #[error("authoritative replay input install failed: {0}")]
    InputInstall(String),
    #[error("replay halted on unexpected controller input wait: {0}")]
    UnexpectedInputWait(ControllerInputWait),
    #[error(
        "virtual-time advance coalesced {ticks} VI retraces in one step (frame-perfect capture requires 1)"
    )]
    CoalescedViRetrace { ticks: u32 },
    #[error("failed to capture committed VI field #{field_index} at cycle {retrace_at}: {reason}")]
    MidRunFieldCaptureFailed {
        field_index: u64,
        retrace_at: u64,
        reason: String,
    },
    #[error(
        "non-monotonic VI retrace at field #{field_index}: cycle {actual_cycle} <= previous {prev_cycle}"
    )]
    NonMonotonicViRetrace {
        field_index: u64,
        prev_cycle: u64,
        actual_cycle: u64,
    },
    #[error(
        "variable VI field period at field #{field_index}: expected {expected_cycles} cycles, got {actual_cycles} (constant-frame-rate muxing would drift A/V)"
    )]
    VariableFieldPeriod {
        field_index: u64,
        expected_cycles: u64,
        actual_cycles: u64,
    },
    #[error(
        "offline capture exceeded RGBA frame memory budget ({buffered_bytes} bytes > {limit_bytes} bytes after {frames_captured} frames); pass --export-video-max-fields to bound export length"
    )]
    FrameBufferMemoryLimitExceeded {
        buffered_bytes: usize,
        limit_bytes: usize,
        frames_captured: usize,
    },
    #[error("non-idle guest work exceeded {limit} scheduling steps in one drain")]
    StepBudgetExceeded { limit: u64 },
    #[error(
        "simulation state digest mismatch at poll {poll_ordinal}: expected {expected}, got {actual}"
    )]
    StateDigestMismatch {
        poll_ordinal: u64,
        expected: String,
        actual: String,
    },
    #[error("simulation state digest unavailable at poll {poll_ordinal}: {reason}")]
    StateDigestUnavailable { poll_ordinal: u64, reason: String },
    #[error(
        "recorded simulation state digest checkpoint at poll {poll_ordinal} was never verified during replay"
    )]
    UnverifiedStateDigest { poll_ordinal: u64 },
    #[error(
        "recorded simulation change `{setting_key}` at poll {poll_ordinal} was never applied during replay"
    )]
    UnappliedSimulationChange {
        poll_ordinal: u64,
        setting_key: String,
    },
    #[error(
        "offline audio capture received {chunks} unattributed sample chunk(s) without an AI DMA identity"
    )]
    UnattributedAudioSamples { chunks: u64 },
    #[error("offline audio backend reported an error during replay: {0}")]
    AudioBackendError(String),
    #[error("offline replay loop exceeded {limit} iterations without completing")]
    LoopLimitExceeded { limit: u64 },
    #[error(
        "offline replay produced zero committed VI video fields; refusing to encode empty video"
    )]
    NoVideoFrames,
    #[error("ROM identity mismatch: flight bundle expects `{expected}`, linked ROM is `{actual}`")]
    RomIdentityMismatch { expected: String, actual: String },
    #[error("TV standard mismatch: flight bundle expects `{expected:?}`, linked title uses `{actual:?}`")]
    TvTypeMismatch { expected: TvType, actual: TvType },
    #[error("cartridge save type mismatch: flight bundle expects `{expected}`, linked title uses `{actual}`")]
    SaveTypeMismatch { expected: String, actual: String },
    #[error(
        "boot context SHA-256 mismatch: flight bundle expects `{expected}`, supplied boot context is `{actual}`"
    )]
    BootContextMismatch { expected: String, actual: String },
    #[error(
        "flight bundle binds boot context `{expected}`, which is unavailable on this build lane"
    )]
    BootContextUnavailable { expected: String },
    #[error(
        "boot save snapshot length mismatch: flight bundle has {actual} bytes, save device expects {expected} bytes"
    )]
    BootSaveLengthMismatch { expected: usize, actual: usize },
    #[error(
        "boot save snapshot provided ({actual} bytes) for a title with no cartridge save device"
    )]
    UnexpectedBootSave { actual: usize },
    #[error("invalid simulation setting change `{key}` = `{value}`: {reason}")]
    InvalidSimulationChange {
        key: String,
        value: String,
        reason: String,
    },
    #[error(
        "ffmpeg binary `{}` not found (install ffmpeg or pass --ffmpeg-bin <PATH>)",
        bin.display()
    )]
    FfmpegNotFound { bin: PathBuf },
    #[error("ffmpeg exited with {status}: {stderr}")]
    FfmpegFailed { status: String, stderr: String },
    #[error("offline video I/O error: {0}")]
    Io(#[from] io::Error),
}

// ---------------------------------------------------------------------------
// FlightReplayInputSource: observes poll ordinals & catches ReplayExhausted
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct FlightReplayInputState {
    consumed_ordinals: Vec<u64>,
    exhausted_at_ordinal: Option<u64>,
    total_recorded_polls: usize,
    last_recorded_ordinal: Option<u64>,
}

/// Shared handle held by the offline replay driver to observe which poll
/// ordinals `AuthoritativeControllerInput` has admitted and whether the
/// recorded log has reached its clean end.
#[derive(Debug, Clone)]
pub struct FlightReplayInputHandle {
    state: Rc<RefCell<FlightReplayInputState>>,
}

impl FlightReplayInputHandle {
    /// Drain poll ordinals admitted since the previous call, in exact admission order.
    pub fn drain_consumed_ordinals(&self) -> Vec<u64> {
        let mut st = self.state.borrow_mut();
        std::mem::take(&mut st.consumed_ordinals)
    }

    pub fn exhausted_at_ordinal(&self) -> Option<u64> {
        self.state.borrow().exhausted_at_ordinal
    }

    pub fn total_recorded_polls(&self) -> usize {
        self.state.borrow().total_recorded_polls
    }

    pub fn last_recorded_ordinal(&self) -> Option<u64> {
        self.state.borrow().last_recorded_ordinal
    }
}

/// `ControllerInputSource` adapter around [`ReplayInputSource`] for offline
/// replay.
///
/// `fn64_abi::advance_virtual_time` panics on `InputSourceError::ReplayExhausted`
/// (which is the right trap for netplay/desync tests) and freezes device time
/// cleanly on `InputSourceError::Missing`. This wrapper records
/// `exhausted_at_ordinal` and translates `ReplayExhausted` into `Missing` so
/// offline rendering terminates cleanly on the exact final recorded frame.
/// Simulation-setting changes are deliberately NOT applied inside
/// `take_for_poll`; they run in the host loop outside the SI gate.
pub struct FlightReplayInputSource {
    inner: ReplayInputSource,
    state: Rc<RefCell<FlightReplayInputState>>,
}

impl FlightReplayInputSource {
    pub fn from_bundle(
        bundle: &FlightRecorderBundle,
    ) -> Result<(Self, FlightReplayInputHandle), OfflineVideoError> {
        bundle.validate()?;
        let recording = bundle.to_input_recording()?;
        let total_recorded_polls = recording.bundles().len();
        let last_recorded_ordinal = recording.bundles().last().map(|b| b.poll_ordinal().get());
        let state = Rc::new(RefCell::new(FlightReplayInputState {
            consumed_ordinals: Vec::new(),
            exhausted_at_ordinal: None,
            total_recorded_polls,
            last_recorded_ordinal,
        }));
        let handle = FlightReplayInputHandle {
            state: Rc::clone(&state),
        };
        Ok((
            Self {
                inner: ReplayInputSource::new(recording),
                state,
            },
            handle,
        ))
    }
}

impl ControllerInputSource for FlightReplayInputSource {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        match self.inner.take_for_poll(request) {
            Ok(bundle) => {
                self.state
                    .borrow_mut()
                    .consumed_ordinals
                    .push(bundle.poll_ordinal().get());
                Ok(bundle)
            }
            Err(InputSourceError::ReplayExhausted { ordinal }) => {
                self.state.borrow_mut().exhausted_at_ordinal = Some(ordinal.get());
                Err(InputSourceError::Missing { ordinal })
            }
            Err(other) => Err(other),
        }
    }
}

/// Install a flight recorder bundle as the active thread's
/// [`fn64_abi::AuthoritativeControllerInput`] source and return the live guard
/// + observation handle.
pub fn install_flight_replay_input(
    bundle: &FlightRecorderBundle,
) -> Result<
    (
        fn64_abi::AuthoritativeControllerInput,
        FlightReplayInputHandle,
    ),
    OfflineVideoError,
> {
    let (source, handle) = FlightReplayInputSource::from_bundle(bundle)?;
    let session = bundle.session_id()?;
    let ports = bundle.port_set()?;
    let initial = ControllerPollOrdinal::new(bundle.initial_ordinal);
    let guard =
        fn64_abi::AuthoritativeControllerInput::install(Box::new(source), session, ports, initial)
            .map_err(|err| OfflineVideoError::InputInstall(err.to_string()))?;
    Ok((guard, handle))
}

// ---------------------------------------------------------------------------
// OfflineAudioCaptureBackend: cycle-exact AI DMA PCM capture (zero wall clock)
// ---------------------------------------------------------------------------

/// One AI DMA audio segment anchored to its exact emulated start cycle and
/// hardware DAC clock period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedAudioSegment {
    pub dma_id: AiDmaId,
    pub started_at: EmulatedInstant,
    pub video_clock_hz: u32,
    pub dacrate_plus_one: u32,
    pub duration_cycles: u64,
    /// Interleaved stereo 16-bit PCM (`[L0, R0, L1, R1, ...]`).
    pub interleaved_i16: Vec<i16>,
    pub retimed: bool,
}

impl CapturedAudioSegment {
    pub fn stereo_frame_count(&self) -> usize {
        self.interleaved_i16.len() / 2
    }

    pub fn end_cycle(&self) -> u64 {
        self.started_at.get().saturating_add(self.duration_cycles)
    }
}

fn ai_dma_duration_cycles(stereo_frames: usize, video_clock_hz: u32, dacrate_plus_one: u32) -> u64 {
    let duration = (u128::from(stereo_frames as u64)
        * u128::from(CPU_CLOCK_HZ)
        * u128::from(dacrate_plus_one))
    .div_ceil(u128::from(video_clock_hz));
    u64::try_from(duration.max(1)).expect("AI DMA cycle duration exceeds u64")
}

/// Mirror `DeviceFabric::ai_length()` (`crates/fn64-runtime/src/device/fabric.rs`)
/// so a mid-DMA `osAiSetFrequency` split uses the exact same remaining byte
/// rounding as the device fabric's rescheduled completion deadline.
fn fabric_remaining_frames_at_retime(seg: &CapturedAudioSegment, now_cycle: u64) -> usize {
    let duration = seg.duration_cycles;
    let remaining_cycles = seg.end_cycle().saturating_sub(now_cycle);
    if duration == 0 || remaining_cycles == 0 {
        return 0;
    }
    let interval_frames = (u128::from(duration) * u128::from(seg.video_clock_hz))
        / (u128::from(CPU_CLOCK_HZ) * u128::from(seg.dacrate_plus_one));
    let interval_len = interval_frames * 4;
    let remaining_bytes =
        (interval_len * u128::from(remaining_cycles)).div_ceil(u128::from(duration));
    let remaining_bytes = remaining_bytes.div_ceil(8) * 8;
    usize::try_from(remaining_bytes / 4)
        .unwrap_or(seg.stereo_frame_count())
        .min(seg.stereo_frame_count())
}

#[derive(Debug)]
struct OfflineAudioCaptureState {
    tv_type: TvType,
    configured: bool,
    current_period: Option<AiSamplePeriod>,
    pending_dmas: BTreeMap<AiDmaId, Vec<i16>>,
    segments: Vec<CapturedAudioSegment>,
    unattributed_chunks: u64,
}

/// Shared handle to inspect captured AI DMA audio segments after offline replay.
#[derive(Debug, Clone)]
pub struct OfflineAudioCaptureHandle {
    state: Rc<RefCell<OfflineAudioCaptureState>>,
}

impl OfflineAudioCaptureHandle {
    pub fn snapshot_segments(&self) -> Vec<CapturedAudioSegment> {
        self.state.borrow().segments.clone()
    }

    pub fn unattributed_chunks(&self) -> u64 {
        self.state.borrow().unattributed_chunks
    }
}

/// Deterministic headless [`AudioBackend`] capturing every guest AI DMA on the
/// emulated cycle timeline with zero host audio device or wall-clock calls.
pub struct OfflineAudioCaptureBackend {
    state: Rc<RefCell<OfflineAudioCaptureState>>,
}

impl OfflineAudioCaptureBackend {
    pub fn new(tv_type: TvType) -> (Self, OfflineAudioCaptureHandle) {
        let state = Rc::new(RefCell::new(OfflineAudioCaptureState {
            tv_type,
            configured: false,
            current_period: None,
            pending_dmas: BTreeMap::new(),
            segments: Vec::new(),
            unattributed_chunks: 0,
        }));
        let handle = OfflineAudioCaptureHandle {
            state: Rc::clone(&state),
        };
        (Self { state }, handle)
    }

    fn resolve_period(state: &OfflineAudioCaptureState, start: AiDmaStart) -> (u32, u32) {
        let video_clock_hz = state.current_period.map_or_else(
            || state.tv_type.vi_clock_hz(),
            AiSamplePeriod::video_clock_hz,
        );
        // `DeviceFabric::ai_dma_deadline` always uses `dacrate + 1` on the
        // authoritative TV clock.
        let dacrate_plus_one = start.dacrate.saturating_add(1);
        (video_clock_hz, dacrate_plus_one)
    }
}

impl AudioBackend for OfflineAudioCaptureBackend {
    fn create(&mut self, cfg: &AudioConfig) -> Result<(), AudioError> {
        if cfg.channels.get() != 2 {
            return Err(AudioError::Backend {
                backend: "offline-capture",
                reason: format!(
                    "offline video capture requires stereo (2 channels), got {}",
                    cfg.channels.get()
                ),
            });
        }
        self.state.borrow_mut().configured = true;
        Ok(())
    }

    fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        let mut st = self.state.borrow_mut();
        if !st.configured {
            return Err(AudioError::NotReady(
                "offline audio capture backend not created",
            ));
        }
        let _ = pcm;
        st.unattributed_chunks += 1;
        Ok(())
    }

    fn queue_dma(&mut self, id: AiDmaId, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        let mut st = self.state.borrow_mut();
        if !st.configured {
            return Err(AudioError::NotReady(
                "offline audio capture backend not created",
            ));
        }
        if pcm.channels().get() != 2 {
            return Err(AudioError::Backend {
                backend: "offline-capture",
                reason: format!(
                    "offline video capture requires stereo PCM, got {} channels",
                    pcm.channels().get()
                ),
            });
        }
        st.pending_dmas.insert(id, pcm.samples().to_vec());
        Ok(())
    }

    fn notify_dma_started(&mut self, start: AiDmaStart) -> Result<(), AudioError> {
        let mut st = self.state.borrow_mut();
        if !st.configured {
            return Err(AudioError::NotReady(
                "offline audio capture backend not created",
            ));
        }
        let Some(samples) = st.pending_dmas.remove(&start.id) else {
            return Ok(());
        };
        if samples.is_empty() {
            return Ok(());
        }
        let (video_clock_hz, dacrate_plus_one) = Self::resolve_period(&st, start);
        let stereo_frames = samples.len() / 2;
        let duration_cycles =
            ai_dma_duration_cycles(stereo_frames, video_clock_hz, dacrate_plus_one);
        st.segments.push(CapturedAudioSegment {
            dma_id: start.id,
            started_at: start.started_at,
            video_clock_hz,
            dacrate_plus_one,
            duration_cycles,
            interleaved_i16: samples,
            retimed: false,
        });
        Ok(())
    }

    fn notify_dma_retimed(&mut self, id: AiDmaId) {
        let now = fn64_abi::emulated_now();
        let mut st = self.state.borrow_mut();
        let Some(new_period) = st.current_period else {
            return;
        };
        // Only an already-started segment needs splitting; a queued FIFO entry
        // still in `pending_dmas` will observe the updated `dacrate` when its
        // `notify_dma_started` fires.
        let Some(idx) = st.segments.iter().rposition(|seg| seg.dma_id == id) else {
            return;
        };
        let seg = &st.segments[idx];
        let seg_start = seg.started_at.get();
        let seg_end = seg.end_cycle();
        if now.get() >= seg_end {
            return;
        }
        let elapsed_cycles = now.get().saturating_sub(seg_start);
        let total_frames = seg.stereo_frame_count();
        let remaining_frames = fabric_remaining_frames_at_retime(seg, now.get());
        if remaining_frames == 0 {
            return;
        }
        let played_frames = total_frames.saturating_sub(remaining_frames);
        let tail_samples = seg.interleaved_i16[played_frames * 2..].to_vec();
        let new_duration = ai_dma_duration_cycles(
            remaining_frames,
            new_period.video_clock_hz(),
            new_period.dacrate_plus_one(),
        );
        if played_frames == 0 || elapsed_cycles == 0 {
            let seg_mut = &mut st.segments[idx];
            seg_mut.started_at = now;
            seg_mut.video_clock_hz = new_period.video_clock_hz();
            seg_mut.dacrate_plus_one = new_period.dacrate_plus_one();
            seg_mut.duration_cycles = new_duration;
            seg_mut.retimed = true;
        } else {
            {
                let seg_mut = &mut st.segments[idx];
                seg_mut.interleaved_i16.truncate(played_frames * 2);
                seg_mut.duration_cycles = elapsed_cycles;
                seg_mut.retimed = true;
            }
            st.segments.push(CapturedAudioSegment {
                dma_id: id,
                started_at: now,
                video_clock_hz: new_period.video_clock_hz(),
                dacrate_plus_one: new_period.dacrate_plus_one(),
                duration_cycles: new_duration,
                interleaved_i16: tail_samples,
                retimed: true,
            });
        }
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        if !self.state.borrow().configured {
            return Err(AudioError::NotReady(
                "offline audio capture backend not created",
            ));
        }
        Ok(HostFrameCount::new(0))
    }

    fn set_frequency(&mut self, sample_rate_hz: GuestSampleRateHz) {
        let mut st = self.state.borrow_mut();
        let video_clock_hz = st.tv_type.vi_clock_hz();
        if let Some(div) = video_clock_hz.checked_div(sample_rate_hz.get()) {
            let dacrate_plus_one = div.max(1);
            st.current_period = Some(AiSamplePeriod::new(video_clock_hz, dacrate_plus_one));
        }
    }

    fn set_sample_period(&mut self, period: AiSamplePeriod) {
        self.state.borrow_mut().current_period = Some(period);
    }
}

// ---------------------------------------------------------------------------
// Video field capture & timeline assembly
// ---------------------------------------------------------------------------

/// One committed N64 VI field captured at its exact emulated retrace instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedVideoField {
    pub field_index: u64,
    pub retrace_at: EmulatedInstant,
    pub width: usize,
    pub height: usize,
    pub blanked: bool,
    pub rgba: Vec<u8>,
    pub sha256: [u8; 32],
}

impl CapturedVideoField {
    fn from_rgba(
        field_index: u64,
        retrace_at: EmulatedInstant,
        width: usize,
        height: usize,
        blanked: bool,
        rgba: Vec<u8>,
    ) -> Self {
        assert_eq!(
            rgba.len(),
            width * height * 4,
            "CapturedVideoField RGBA length mismatch"
        );
        let sha256: [u8; 32] = Sha256::digest(&rgba).into();
        Self {
            field_index,
            retrace_at,
            width,
            height,
            blanked,
            rgba,
            sha256,
        }
    }
}

/// Complete virtual-time capture of committed VI fields and synchronized guest
/// AI audio segments from one deterministic flight replay.
///
/// Mid-stream resolution changes are letterboxed (centered onto opaque black at
/// the maximum even YUV420p canvas) rather than rescaled.
#[derive(Debug, Clone)]
pub struct OfflineCaptureTimeline {
    pub tv_type: TvType,
    pub fields: Vec<CapturedVideoField>,
    pub audio_segments: Vec<CapturedAudioSegment>,
    pub verified_digests: Vec<DigestCheckpoint>,
    pub output_width: usize,
    pub output_height: usize,
    pub field_cycles: u64,
    pub fps: RationalFps,
    pub capture_start_cycle: u64,
    pub capture_end_cycle: u64,
}

impl OfflineCaptureTimeline {
    pub fn build(
        tv_type: TvType,
        fields: Vec<CapturedVideoField>,
        mut audio_segments: Vec<CapturedAudioSegment>,
        verified_digests: Vec<DigestCheckpoint>,
    ) -> Result<Self, OfflineVideoError> {
        if fields.is_empty() {
            return Err(OfflineVideoError::NoVideoFrames);
        }
        audio_segments.sort_by_key(|seg| (seg.started_at.get(), seg.dma_id.get()));

        let max_w = fields.iter().map(|f| f.width).max().unwrap_or(FB_WIDTH);
        let max_h = fields.iter().map(|f| f.height).max().unwrap_or(FB_HEIGHT);
        // YUV420p (H.264 / VP9) requires even width and height. Guests can
        // program odd active heights (e.g. 237 lines), so round
        // up to the nearest even canvas dimension deterministically.
        let output_width = round_up_even(max_w.max(2));
        let output_height = round_up_even(max_h.max(2));

        let field_cycles = validated_uniform_field_cycles(&fields, tv_type)?;
        let fps = RationalFps::from_field_cycles(field_cycles);
        let capture_start_cycle = fields[0].retrace_at.get().saturating_sub(field_cycles);
        let capture_end_cycle =
            capture_start_cycle.saturating_add((fields.len() as u64).saturating_mul(field_cycles));

        Ok(Self {
            tv_type,
            fields,
            audio_segments,
            verified_digests,
            output_width,
            output_height,
            field_cycles,
            fps,
            capture_start_cycle,
            capture_end_cycle,
        })
    }

    /// Normalize a captured field onto the timeline's even `(output_width, output_height)`
    /// RGBA8888 canvas, centering smaller modes (letterboxing) or padding odd
    /// rows with opaque black without rescaling.
    pub fn normalize_field_rgba(&self, field: &CapturedVideoField, dst: &mut Vec<u8>) {
        let out_len = self.output_width * self.output_height * 4;
        dst.resize(out_len, 0);
        if field.width == self.output_width && field.height == self.output_height {
            dst.copy_from_slice(&field.rgba);
            return;
        }
        framebuffer::fill_opaque_black(dst);
        let copy_w = field.width.min(self.output_width);
        let copy_h = field.height.min(self.output_height);
        let x_off = (self.output_width - copy_w) / 2;
        let y_off = (self.output_height - copy_h) / 2;
        let src_row_bytes = field.width * 4;
        let dst_row_bytes = self.output_width * 4;
        let copy_bytes = copy_w * 4;
        for row in 0..copy_h {
            let src_start = row * src_row_bytes;
            let dst_start = (y_off + row) * dst_row_bytes + x_off * 4;
            dst[dst_start..dst_start + copy_bytes]
                .copy_from_slice(&field.rgba[src_start..src_start + copy_bytes]);
        }
    }

    /// Deterministic SHA-256 over all normalized RGBA video frames in order.
    pub fn video_frames_sha256(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        let mut scratch = Vec::with_capacity(self.output_width * self.output_height * 4);
        for field in &self.fields {
            self.normalize_field_rgba(field, &mut scratch);
            hasher.update(&scratch);
        }
        hasher.finalize().into()
    }

    /// Exact number of stereo output audio frames corresponding to the video
    /// timeline `[capture_start_cycle, capture_end_cycle)` at `output_sample_rate_hz`.
    pub fn synchronized_audio_frame_count(
        &self,
        output_sample_rate_hz: u32,
    ) -> Result<usize, OfflineVideoError> {
        if output_sample_rate_hz == 0 {
            return Err(OfflineVideoError::InvalidSampleRate);
        }
        let total_cycles = u128::from(
            self.capture_end_cycle
                .saturating_sub(self.capture_start_cycle),
        );
        let frames = (total_cycles * u128::from(output_sample_rate_hz)
            + u128::from(CPU_CLOCK_HZ) / 2)
            / u128::from(CPU_CLOCK_HZ);
        Ok(usize::try_from(frames).expect("audio frame count exceeds usize"))
    }

    /// Render all captured AI DMA segments onto a cycle-locked, uniform
    /// interleaved stereo i16 PCM timeline matching the exact video duration.
    ///
    /// Uses pure 128-bit integer rational arithmetic so output PCM is bit-for-bit
    /// identical across platforms and repeated runs.
    pub fn render_synchronized_pcm(
        &self,
        output_sample_rate_hz: u32,
    ) -> Result<Vec<i16>, OfflineVideoError> {
        const FRAC_BITS: u32 = 16;
        const FRAC_SCALE: i64 = 1 << FRAC_BITS;
        const FRAC_MASK: u128 = (1u128 << FRAC_BITS) - 1;

        let total_frames = self.synchronized_audio_frame_count(output_sample_rate_hz)?;
        let mut out = vec![0i16; total_frames * 2];
        if self.audio_segments.is_empty() || total_frames == 0 {
            return Ok(out);
        }

        let sr = u128::from(output_sample_rate_hz);
        let cpu_hz = u128::from(CPU_CLOCK_HZ);
        let base_cycle_num = u128::from(self.capture_start_cycle) * sr;
        let mut seg_cursor = 0usize;

        for out_frame in 0..total_frames {
            let cycle_num = base_cycle_num + u128::from(out_frame as u64) * cpu_hz;
            while seg_cursor < self.audio_segments.len()
                && u128::from(self.audio_segments[seg_cursor].end_cycle()) * sr <= cycle_num
            {
                seg_cursor += 1;
            }
            if seg_cursor >= self.audio_segments.len() {
                break;
            }
            let seg = &self.audio_segments[seg_cursor];
            let seg_start_num = u128::from(seg.started_at.get()) * sr;
            if cycle_num < seg_start_num {
                continue;
            }
            let seg_frames = seg.stereo_frame_count();
            if seg_frames == 0 {
                continue;
            }

            let delta_num = cycle_num - seg_start_num;
            let denom = sr * cpu_hz * u128::from(seg.dacrate_plus_one);
            let scaled = (delta_num * u128::from(seg.video_clock_hz)) << FRAC_BITS;
            let fixed = scaled / denom;
            let idx = usize::try_from(fixed >> FRAC_BITS).unwrap_or(seg_frames);
            if idx >= seg_frames {
                continue;
            }
            let frac = (fixed & FRAC_MASK) as i64;
            let inv_frac = FRAC_SCALE - frac;

            let l0 = i64::from(seg.interleaved_i16[idx * 2]);
            let r0 = i64::from(seg.interleaved_i16[idx * 2 + 1]);
            let (l1, r1) = if idx + 1 < seg_frames {
                (
                    i64::from(seg.interleaved_i16[(idx + 1) * 2]),
                    i64::from(seg.interleaved_i16[(idx + 1) * 2 + 1]),
                )
            } else if let Some(next_seg) = self.audio_segments.get(seg_cursor + 1) {
                // Seamlessly interpolate across contiguous double-buffered AI DMAs.
                if next_seg.started_at.get() == seg.end_cycle() && next_seg.stereo_frame_count() > 0
                {
                    (
                        i64::from(next_seg.interleaved_i16[0]),
                        i64::from(next_seg.interleaved_i16[1]),
                    )
                } else {
                    (l0, r0)
                }
            } else {
                (l0, r0)
            };

            let l = ((l0 * inv_frac + l1 * frac + (FRAC_SCALE / 2)) >> FRAC_BITS)
                .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            let r = ((r0 * inv_frac + r1 * frac + (FRAC_SCALE / 2)) >> FRAC_BITS)
                .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            out[out_frame * 2] = l;
            out[out_frame * 2 + 1] = r;
        }

        Ok(out)
    }
}

/// Write a canonical little-endian 16-bit stereo RIFF/WAVE file streaming
/// directly through `writer` without allocating a duplicate PCM byte buffer.
pub fn write_wav_pcm16_stereo<W: Write>(
    writer: &mut W,
    sample_rate_hz: u32,
    interleaved_i16: &[i16],
) -> Result<(), OfflineVideoError> {
    if sample_rate_hz == 0 {
        return Err(OfflineVideoError::InvalidSampleRate);
    }
    assert!(
        interleaved_i16.len().is_multiple_of(2),
        "stereo PCM slice must contain complete L/R pairs"
    );
    let data_bytes = u32::try_from(interleaved_i16.len().saturating_mul(2)).map_err(|_| {
        OfflineVideoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAV audio payload exceeds 4 GiB RIFF limit",
        ))
    })?;
    let riff_size = 36u32.checked_add(data_bytes).ok_or_else(|| {
        OfflineVideoError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WAV RIFF chunk exceeds u32 size",
        ))
    })?;
    let channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = sample_rate_hz.saturating_mul(u32::from(block_align));

    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&channels.to_le_bytes());
    header[24..28].copy_from_slice(&sample_rate_hz.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&block_align.to_le_bytes());
    header[34..36].copy_from_slice(&bits_per_sample.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    writer.write_all(&header)?;

    let mut chunk_buf = [0u8; 8192];
    let mut offset = 0usize;
    for &sample in interleaved_i16 {
        let le = sample.to_le_bytes();
        chunk_buf[offset] = le[0];
        chunk_buf[offset + 1] = le[1];
        offset += 2;
        if offset == chunk_buf.len() {
            writer.write_all(&chunk_buf)?;
            offset = 0;
        }
    }
    if offset > 0 {
        writer.write_all(&chunk_buf[..offset])?;
    }
    Ok(())
}

/// Capture the committed VI field from the current thread's `fn64-abi` state,
/// following the same post-VI -> source -> RDRAM scanout precedence as
/// `Shell::present` (`main.rs`).
///
/// Returns `Ok(None)` ONLY before the first field has been established (when
/// `allow_pre_first_field_absent` is `true` and no framebuffer exists yet).
/// Once a field has been captured, any missing/invalid/unaligned framebuffer
/// fails loudly with [`OfflineVideoError::MidRunFieldCaptureFailed`].
fn capture_committed_vi_field(
    field_index: u64,
    capture_rdram: impl FnOnce(RdramScanout) -> Result<CapturedVideoField, OfflineVideoError>,
    overscan: u32,
    allow_pre_first_field_absent: bool,
    require_backend_delivery: bool,
    fallback_retrace_cycle: Option<u64>,
) -> Result<Option<CapturedVideoField>, OfflineVideoError> {
    let post_vi = fn64_abi::take_presented_post_vi_field();
    let source = fn64_abi::take_presented_source_field();
    let saw_any_delivery = post_vi.is_some() || source.is_some();
    if require_backend_delivery && !saw_any_delivery {
        let at = fallback_retrace_cycle.unwrap_or_else(|| fn64_abi::emulated_now().get());
        return Err(OfflineVideoError::MidRunFieldCaptureFailed {
            field_index,
            retrace_at: at,
            reason: "render backend produced no VI delivery after prior deliveries succeeded"
                .to_owned(),
        });
    }
    let fallback_retrace_at = post_vi
        .as_ref()
        .map(fn64_abi::PresentedPostViFieldDelivery::retrace_at)
        .or_else(|| {
            source
                .as_ref()
                .map(fn64_abi::PresentedSourceFieldDelivery::retrace_at)
        })
        .or_else(|| fallback_retrace_cycle.map(EmulatedInstant::new))
        .unwrap_or_else(fn64_abi::emulated_now);

    if let Some(fn64_abi::PresentedPostViFieldDelivery::Ready {
        retrace_at, field, ..
    }) = post_vi
    {
        let src_width = field.width() as usize;
        let target_height = field.height() as usize;
        if src_width == 0 || target_height == 0 {
            return Err(OfflineVideoError::MidRunFieldCaptureFailed {
                field_index,
                retrace_at: retrace_at.get(),
                reason: format!("post-VI field reported empty extent {src_width}x{target_height}"),
            });
        }
        let presentation = field.presentation();
        let vi_blanked = presentation.blanked
            || matches!(
                presentation.scanout.filters().pixel_type,
                fn64_render::ViPixelType::Blank
            );
        let target_width = crate::present_policy::presented_width(src_width, overscan as usize);
        let mut rgba = vec![0u8; target_width * target_height * 4];
        framebuffer::copy_presented_post_vi_field(&field, target_width, target_height, &mut rgba);
        return Ok(Some(CapturedVideoField::from_rgba(
            field_index,
            retrace_at,
            target_width,
            target_height,
            vi_blanked,
            rgba,
        )));
    }

    if let Some(fn64_abi::PresentedSourceFieldDelivery::Ready {
        retrace_at, field, ..
    }) = source
    {
        let src_stride = field.stride_pixels() as usize;
        let target_height = field.height() as usize;
        if src_stride == 0 || target_height == 0 {
            return Err(OfflineVideoError::MidRunFieldCaptureFailed {
                field_index,
                retrace_at: retrace_at.get(),
                reason: format!("source field reported empty extent {src_stride}x{target_height}"),
            });
        }
        let presentation = field.presentation();
        let vi_blanked = presentation.blanked
            || matches!(
                presentation.scanout.filters().pixel_type,
                fn64_render::ViPixelType::Blank
            );
        let target_width = crate::present_policy::presented_width(src_stride, overscan as usize);
        let mut rgba = vec![0u8; target_width * target_height * 4];
        framebuffer::copy_presented_source_field(&field, target_width, target_height, &mut rgba);
        return Ok(Some(CapturedVideoField::from_rgba(
            field_index,
            retrace_at,
            target_width,
            target_height,
            vi_blanked,
            rgba,
        )));
    }

    let now = fallback_retrace_at;
    let Some(fb_offset_u32) =
        fn64_abi::scanout_vi_framebuffer().or_else(fn64_abi::current_vi_framebuffer)
    else {
        if allow_pre_first_field_absent {
            return Ok(None);
        }
        return Err(OfflineVideoError::MidRunFieldCaptureFailed {
            field_index,
            retrace_at: now.get(),
            reason: "VI framebuffer address became absent mid-replay".to_owned(),
        });
    };
    let src_stride = fn64_abi::vi_width().map_or(FB_WIDTH, |w| w as usize);
    let target_height = fn64_abi::vi_output_height().map_or(FB_HEIGHT, |h| {
        crate::present_policy::presented_height(h as usize)
    });
    let target_width = crate::present_policy::presented_width(src_stride, overscan as usize);
    let vi_blanked = fn64_abi::vi_blanked();
    capture_rdram(RdramScanout {
        field_index,
        retrace_at: now,
        fb_offset: fb_offset_u32,
        src_stride,
        target_width,
        target_height,
        vi_blanked,
    })
    .map(Some)
}

/// VI registers sampled before borrowing guest memory for this field.
pub(crate) struct RdramScanout {
    field_index: u64,
    retrace_at: EmulatedInstant,
    fb_offset: u32,
    src_stride: usize,
    target_width: usize,
    target_height: usize,
    vi_blanked: bool,
}

impl RdramScanout {
    pub(crate) fn capture(self, rdram: &[u8]) -> Result<CapturedVideoField, OfflineVideoError> {
        let Self {
            field_index,
            retrace_at: now,
            fb_offset: fb_offset_u32,
            src_stride,
            target_width,
            target_height,
            vi_blanked,
        } = self;
        let fb_offset = fb_offset_u32 as usize;
        if !fb_offset.is_multiple_of(4) || fb_offset >= rdram.len() {
            return Err(OfflineVideoError::MidRunFieldCaptureFailed {
                field_index,
                retrace_at: now.get(),
                reason: format!(
                    "VI framebuffer offset {fb_offset:#x} is unaligned or outside {} bytes of RDRAM",
                    rdram.len()
                ),
            });
        }
        if !vi_blanked && target_width > 0 && target_height > 0 {
            let required_end = fb_offset
                .saturating_add(
                    target_height
                        .saturating_sub(1)
                        .saturating_mul(src_stride)
                        .saturating_mul(2),
                )
                .saturating_add(target_width.saturating_mul(2));
            if required_end > rdram.len() {
                return Err(OfflineVideoError::MidRunFieldCaptureFailed {
                    field_index,
                    retrace_at: now.get(),
                    reason: format!(
                        "VI framebuffer {target_width}x{target_height} (stride {src_stride}) at \
                         {fb_offset:#x}..{required_end:#x} extends past {} bytes of RDRAM",
                        rdram.len()
                    ),
                });
            }
        }
        let mut rgba = vec![0u8; target_width * target_height * 4];
        if vi_blanked {
            framebuffer::fill_opaque_black(&mut rgba);
        } else {
            framebuffer::rgba5551_to_rgba8888(
                RdramView::from_storage(rdram),
                RdramAddr::from_offset(fb_offset_u32),
                src_stride,
                target_width,
                target_height,
                &mut rgba,
            );
        }
        Ok(CapturedVideoField::from_rgba(
            field_index,
            now,
            target_width,
            target_height,
            vi_blanked,
            rgba,
        ))
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ViRetraceTracker {
    last_post_vi_gen: Option<u64>,
    last_source_gen: Option<u64>,
    seen_backend_delivery: bool,
}

impl ViRetraceTracker {
    fn pending_generations() -> (Option<u64>, Option<u64>) {
        fn64_abi::inspect_pending_vi_fields(|post_vi, source| {
            (
                post_vi.map(|d| d.generation().get()),
                source.map(|d| d.generation().get()),
            )
        })
    }

    /// Detect how many VI retraces committed since the previous observation,
    /// combining explicit `vi_ticks`, backend delivery generations, and
    /// `prev_vi_deadline` crossings (for `run_one_step` internal advances).
    fn detect_retrace_ticks(
        &mut self,
        explicit_vi_ticks: u32,
        prev_vi_deadline: Option<u64>,
    ) -> Result<u32, OfflineVideoError> {
        let (pending_post, pending_src) = Self::pending_generations();
        let mut gen_ticks = 0u64;
        if let Some(gen) = pending_post {
            let delta = gen.saturating_sub(self.last_post_vi_gen.unwrap_or(0));
            gen_ticks = gen_ticks.max(delta);
        }
        if let Some(gen) = pending_src {
            let delta = gen.saturating_sub(self.last_source_gen.unwrap_or(0));
            gen_ticks = gen_ticks.max(delta);
        }
        let deadline_crossed = prev_vi_deadline.is_some_and(|d| fn64_abi::sim_time() >= d);
        let ticks = u64::from(explicit_vi_ticks)
            .max(gen_ticks)
            .max(u64::from(deadline_crossed));
        if ticks > 1 {
            return Err(OfflineVideoError::CoalescedViRetrace {
                ticks: u32::try_from(ticks).unwrap_or(u32::MAX),
            });
        }
        Ok(ticks as u32)
    }

    fn note_consumed(&mut self, post_gen: Option<u64>, src_gen: Option<u64>) {
        if let Some(g) = post_gen {
            self.last_post_vi_gen = Some(g);
            self.seen_backend_delivery = true;
        }
        if let Some(g) = src_gen {
            self.last_source_gen = Some(g);
            self.seen_backend_delivery = true;
        }
    }
}

/// Drive an already-booted `fn64-abi` guest strictly in virtual time using a
/// `FlightRecorderBundle`, capturing every committed VI field and all
/// synchronized guest AI audio without host wall-clock jitter.
///
/// The caller must install the replay input source via
/// [`install_flight_replay_input`] and the [`OfflineAudioCaptureBackend`] via
/// `fn64_abi::set_audio_backend` before calling `boot_thread0`.
pub fn drive_offline_flight_replay(
    bundle: &FlightRecorderBundle,
    mut capture_rdram: impl FnMut(RdramScanout) -> Result<CapturedVideoField, OfflineVideoError>,
    input_handle: &FlightReplayInputHandle,
    audio_handle: &OfflineAudioCaptureHandle,
    config: &OfflineVideoConfig,
    mut on_sim_change: impl FnMut(&OrdinalStampedSimulationChange) -> Result<(), OfflineVideoError>,
) -> Result<OfflineCaptureTimeline, OfflineVideoError> {
    bundle.validate()?;
    if config.output_sample_rate_hz == 0 {
        return Err(OfflineVideoError::InvalidSampleRate);
    }

    let mut changes_by_ordinal: BTreeMap<u64, Vec<OrdinalStampedSimulationChange>> =
        BTreeMap::new();
    for change in &bundle.simulation_changes {
        changes_by_ordinal
            .entry(change.poll_ordinal)
            .or_default()
            .push(change.clone());
    }

    let mut digests_by_ordinal: BTreeMap<u64, &DigestCheckpoint> = BTreeMap::new();
    for cp in &bundle.state_digests {
        digests_by_ordinal.insert(cp.poll_ordinal, cp);
    }

    let mut fields: Vec<CapturedVideoField> = Vec::new();
    let mut buffered_rgba_bytes: usize = 0;
    let mut verified_digests: Vec<DigestCheckpoint> = Vec::new();
    let mut pending_digest_ordinals: Vec<u64> = Vec::new();
    let mut all_polls_consumed = input_handle.total_recorded_polls() == 0;
    let last_recorded_ordinal = input_handle.last_recorded_ordinal();
    let mut trailing_fields_after_last_poll = 0u64;
    let mut vi_tracker = ViRetraceTracker::default();

    let check_audio_health = || -> Result<(), OfflineVideoError> {
        let unattributed = audio_handle.unattributed_chunks();
        if unattributed > 0 {
            return Err(OfflineVideoError::UnattributedAudioSamples {
                chunks: unattributed,
            });
        }
        if let Some(err) = fn64_abi::last_audio_error() {
            return Err(OfflineVideoError::AudioBackendError(err));
        }
        Ok(())
    };

    let mut record_vi_if_retrace = |vi_tracker: &mut ViRetraceTracker,
                                    fields: &mut Vec<CapturedVideoField>,
                                    buffered_rgba_bytes: &mut usize,
                                    explicit_vi_ticks: u32,
                                    prev_vi_deadline: Option<u64>,
                                    all_polls_consumed: bool,
                                    trailing_fields_after_last_poll: &mut u64|
     -> Result<bool, OfflineVideoError> {
        let ticks = vi_tracker.detect_retrace_ticks(explicit_vi_ticks, prev_vi_deadline)?;
        if ticks == 0 {
            return Ok(false);
        }
        let (post_gen, src_gen) = ViRetraceTracker::pending_generations();
        let allow_absent = fields.is_empty();
        let captured = capture_committed_vi_field(
            fields.len() as u64,
            &mut capture_rdram,
            config.overscan,
            allow_absent,
            vi_tracker.seen_backend_delivery,
            prev_vi_deadline,
        )?;
        vi_tracker.note_consumed(post_gen, src_gen);
        if let Some(field) = captured {
            let next_bytes = buffered_rgba_bytes.saturating_add(field.rgba.len());
            if next_bytes > config.max_buffered_rgba_bytes {
                return Err(OfflineVideoError::FrameBufferMemoryLimitExceeded {
                    buffered_bytes: next_bytes,
                    limit_bytes: config.max_buffered_rgba_bytes,
                    frames_captured: fields.len(),
                });
            }
            *buffered_rgba_bytes = next_bytes;
            fields.push(field);
            if all_polls_consumed {
                *trailing_fields_after_last_poll += 1;
            }
        }
        Ok(true)
    };

    let mut drain_admitted_polls =
        |pending_digest_ordinals: &mut Vec<u64>,
         all_polls_consumed: &mut bool,
         changes_by_ordinal: &mut BTreeMap<u64, Vec<OrdinalStampedSimulationChange>>|
         -> Result<(), OfflineVideoError> {
            for ordinal in input_handle.drain_consumed_ordinals() {
                if let Some(changes) = changes_by_ordinal.remove(&ordinal) {
                    for change in &changes {
                        on_sim_change(change)?;
                    }
                }
                pending_digest_ordinals.push(ordinal);
                if last_recorded_ordinal == Some(ordinal) {
                    *all_polls_consumed = true;
                }
            }
            Ok(())
        };

    let ends_at_vi_edge = field_ends_at_vi_edge();
    let mut at_vi_edge = false;
    let mut iterations = 0u64;
    loop {
        iterations += 1;
        if iterations > config.stop_policy.max_loop_iterations {
            return Err(OfflineVideoError::LoopLimitExceeded {
                limit: config.stop_policy.max_loop_iterations,
            });
        }

        // Apply any simulation changes for polls admitted during the previous
        // virtual-time advance strictly outside the SI gate before stepping.
        drain_admitted_polls(
            &mut pending_digest_ordinals,
            &mut all_polls_consumed,
            &mut changes_by_ordinal,
        )?;

        // Step guest coroutines using the same idle-thread quiescence rule as
        // the live shell pump (`RetraceDrain`): `OS_PRIORITY_IDLE` gets at most
        // one turn per drain so priority-0 idle loops never hang offline export.
        // On the issue clock it keeps its turns and the drain stops at the edge.
        let mut drain = RetraceDrain::new(fn64_abi::vi_swap_count());
        let mut ran_non_idle_step = false;
        while !at_vi_edge {
            let next_priority = fn64_abi::next_runnable_priority();
            let guest_thread_started = fn64_abi::has_started_guest_thread();
            if drain.before_step(next_priority, guest_thread_started) == DrainDecision::Quiescent {
                break;
            }
            if drain.steps() >= config.stop_policy.max_steps_per_drain {
                return Err(OfflineVideoError::StepBudgetExceeded {
                    limit: config.stop_policy.max_steps_per_drain,
                });
            }
            let prev_vi = fn64_abi::next_vi_deadline();
            if !fn64_abi::run_one_step() {
                break;
            }
            if let Some(priority) = next_priority {
                drain.record_step(priority, guest_thread_started);
                if !fn64_runtime::is_idle_drain_priority(priority, guest_thread_started) {
                    ran_non_idle_step = true;
                }
            }
            drain_admitted_polls(
                &mut pending_digest_ordinals,
                &mut all_polls_consumed,
                &mut changes_by_ordinal,
            )?;
            let retraced = record_vi_if_retrace(
                &mut vi_tracker,
                &mut fields,
                &mut buffered_rgba_bytes,
                0,
                prev_vi,
                all_polls_consumed,
                &mut trailing_fields_after_last_poll,
            )?;
            at_vi_edge = ends_at_vi_edge && retraced;
            if config
                .stop_policy
                .max_total_fields
                .is_some_and(|max| fields.len() as u64 >= max)
            {
                break;
            }
        }

        // Verify matching recorded `SimulationStateDigest` checkpoints once
        // non-idle guest work has executed after admitting the poll and
        // reached quiescence. A field that ends at the VI edge was recorded
        // exactly there, whatever is still runnable.
        let field_settled = if ends_at_vi_edge {
            at_vi_edge
        } else {
            ran_non_idle_step
        };
        if field_settled && !pending_digest_ordinals.is_empty() {
            for ordinal in std::mem::take(&mut pending_digest_ordinals) {
                if config.verify_state_digests {
                    if let Some(expected_cp) = digests_by_ordinal.remove(&ordinal) {
                        let expected = parse_digest_hex(&expected_cp.digest_sha256_hex)?;
                        let prev_vi = fn64_abi::next_vi_deadline();
                        let settle = fn64_abi::advance_virtual_time(fn64_abi::sim_time());
                        record_vi_if_retrace(
                            &mut vi_tracker,
                            &mut fields,
                            &mut buffered_rgba_bytes,
                            settle.vi_retrace_ticks(),
                            prev_vi,
                            all_polls_consumed,
                            &mut trailing_fields_after_last_poll,
                        )?;
                        if let Some(wait) = settle.controller_input_wait() {
                            return Err(OfflineVideoError::UnexpectedInputWait(wait));
                        }
                        let actual = fn64_abi::simulation_state_digest().map_err(|err| {
                            OfflineVideoError::StateDigestUnavailable {
                                poll_ordinal: ordinal,
                                reason: err.to_string(),
                            }
                        })?;
                        if actual != expected {
                            return Err(OfflineVideoError::StateDigestMismatch {
                                poll_ordinal: ordinal,
                                expected: expected_cp.digest_sha256_hex.clone(),
                                actual: encode_hex(actual.as_bytes()),
                            });
                        }
                        verified_digests.push(expected_cp.clone());
                    }
                }
            }
        }

        check_audio_health()?;

        if config
            .stop_policy
            .max_total_fields
            .is_some_and(|max| fields.len() as u64 >= max)
        {
            break;
        }
        if input_handle.exhausted_at_ordinal().is_some() {
            break;
        }
        if all_polls_consumed
            && trailing_fields_after_last_poll >= 1
            && config
                .stop_policy
                .boot_thread_id
                .is_some_and(fn64_abi::is_thread_dead)
        {
            break;
        }
        if all_polls_consumed
            && trailing_fields_after_last_poll >= config.stop_policy.max_trailing_fields
        {
            break;
        }

        if std::mem::take(&mut at_vi_edge) {
            continue;
        }

        let Some(deadline) = fn64_abi::next_device_deadline() else {
            break;
        };
        let prev_vi = fn64_abi::next_vi_deadline();
        let advance = fn64_abi::advance_virtual_time(deadline);
        let retraced = record_vi_if_retrace(
            &mut vi_tracker,
            &mut fields,
            &mut buffered_rgba_bytes,
            advance.vi_retrace_ticks(),
            prev_vi,
            all_polls_consumed,
            &mut trailing_fields_after_last_poll,
        )?;
        at_vi_edge = ends_at_vi_edge && retraced;
        drain_admitted_polls(
            &mut pending_digest_ordinals,
            &mut all_polls_consumed,
            &mut changes_by_ordinal,
        )?;
        if let Some(wait) = advance.controller_input_wait() {
            if input_handle.exhausted_at_ordinal().is_some() {
                break;
            }
            return Err(OfflineVideoError::UnexpectedInputWait(wait));
        }
    }

    check_audio_health()?;

    if config.stop_policy.max_total_fields.is_none() {
        if let Some((&poll_ordinal, changes)) = changes_by_ordinal.iter().next() {
            let setting_key = changes
                .first()
                .map(|c| c.setting_key.clone())
                .unwrap_or_default();
            return Err(OfflineVideoError::UnappliedSimulationChange {
                poll_ordinal,
                setting_key,
            });
        }
        if config.verify_state_digests {
            if let Some((&poll_ordinal, _)) = digests_by_ordinal.iter().next() {
                return Err(OfflineVideoError::UnverifiedStateDigest { poll_ordinal });
            }
        }
    }

    OfflineCaptureTimeline::build(
        config.tv_type,
        fields,
        audio_handle.snapshot_segments(),
        verified_digests,
    )
}

// ---------------------------------------------------------------------------
// Deterministic FFmpeg MP4 / WebM encoder
// ---------------------------------------------------------------------------

/// Machine-verifiable receipt emitted after encoding an offline replay video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineVideoReceipt {
    pub output_path: PathBuf,
    pub container: VideoContainer,
    pub frame_count: usize,
    pub width: usize,
    pub height: usize,
    pub fps: RationalFps,
    pub audio_sample_rate_hz: u32,
    pub audio_frame_count: usize,
    pub audio_dma_segments: usize,
    pub verified_digest_checkpoints: usize,
    pub video_frames_sha256_hex: String,
    pub audio_pcm_sha256_hex: String,
    pub output_file_sha256_hex: String,
    pub output_bytes: u64,
}

fn ffmpeg_file_protocol_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("file:");
    arg.push(path.as_os_str());
    arg
}

/// Build the exact deterministic FFmpeg argv for encoding raw RGBA frames from
/// `pipe:0` plus a WAV audio file at `wav_path` into `output_path`.
///
/// Uses `OsString` and explicit `file:` protocol prefixes so non-UTF-8 paths
/// and relative filenames containing `:` pass cleanly without URL misparsing.
pub fn build_ffmpeg_args(
    container: VideoContainer,
    width: usize,
    height: usize,
    fps: RationalFps,
    audio_sample_rate_hz: u32,
    wav_path: &Path,
    output_path: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgba".into(),
        "-s:v".into(),
        format!("{width}x{height}").into(),
        "-framerate".into(),
        fps.ffmpeg_arg().into(),
        "-i".into(),
        "pipe:0".into(),
        "-i".into(),
        ffmpeg_file_protocol_arg(wav_path),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a:0".into(),
        "-fflags".into(),
        "+bitexact".into(),
        "-flags:v".into(),
        "+bitexact".into(),
        "-flags:a".into(),
        "+bitexact".into(),
        "-map_metadata".into(),
        "-1".into(),
    ];

    match container {
        VideoContainer::Mp4 => {
            args.extend([
                OsString::from("-c:v"),
                "libx264".into(),
                "-preset".into(),
                "fast".into(),
                "-crf".into(),
                "18".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
                "-threads".into(),
                "1".into(),
                "-x264-params".into(),
                "threads=1:deterministic=1".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
                "-ar".into(),
                audio_sample_rate_hz.to_string().into(),
                "-ac".into(),
                "2".into(),
                "-movflags".into(),
                "+faststart".into(),
                "-f".into(),
                container.ffmpeg_format().into(),
            ]);
        }
        VideoContainer::Webm => {
            args.extend([
                OsString::from("-c:v"),
                "libvpx-vp9".into(),
                "-crf".into(),
                "24".into(),
                "-b:v".into(),
                "0".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
                "-threads".into(),
                "1".into(),
                "-row-mt".into(),
                "0".into(),
                "-cpu-used".into(),
                "4".into(),
                "-c:a".into(),
                "libopus".into(),
                "-b:a".into(),
                "160k".into(),
                "-ar".into(),
                audio_sample_rate_hz.to_string().into(),
                "-ac".into(),
                "2".into(),
                "-f".into(),
                container.ffmpeg_format().into(),
            ]);
        }
    }

    args.push(ffmpeg_file_protocol_arg(output_path));
    args
}

struct TempFileCleanup(PathBuf);

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn hash_file_streaming(path: &Path) -> Result<(u64, String), OfflineVideoError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, encode_hex(&hasher.finalize())))
}

/// Encode a captured [`OfflineCaptureTimeline`] to a deterministic, bitexact
/// MP4 or WebM file via `ffmpeg`.
pub fn encode_timeline_with_ffmpeg(
    timeline: &OfflineCaptureTimeline,
    config: &OfflineVideoConfig,
) -> Result<OfflineVideoReceipt, OfflineVideoError> {
    if timeline.fields.is_empty() {
        return Err(OfflineVideoError::NoVideoFrames);
    }
    if config.output_sample_rate_hz == 0 {
        return Err(OfflineVideoError::InvalidSampleRate);
    }

    let pcm = timeline.render_synchronized_pcm(config.output_sample_rate_hz)?;
    let audio_frame_count = pcm.len() / 2;
    let mut pcm_hasher = Sha256::new();
    for &sample in &pcm {
        pcm_hasher.update(sample.to_le_bytes());
    }
    let audio_pcm_sha256_hex = encode_hex(&pcm_hasher.finalize());
    let video_frames_sha256_hex = encode_hex(&timeline.video_frames_sha256());

    if let Some(parent) = config
        .output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }

    let base_name = config
        .output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("fn64-offline");
    let pid = std::process::id();
    let wav_tmp = config
        .output_path
        .with_file_name(format!(".{base_name}.audio.{pid}.wav"));
    let out_tmp = config.output_path.with_file_name(format!(
        ".{base_name}.tmp.{pid}.{}",
        config.container.extension()
    ));
    let _wav_guard = TempFileCleanup(wav_tmp.clone());
    let _out_guard = TempFileCleanup(out_tmp.clone());

    {
        let wav_file = std::fs::File::create(&wav_tmp)?;
        let mut writer = BufWriter::new(wav_file);
        write_wav_pcm16_stereo(&mut writer, config.output_sample_rate_hz, &pcm)?;
        writer.flush()?;
    }

    let args = build_ffmpeg_args(
        config.container,
        timeline.output_width,
        timeline.output_height,
        timeline.fps,
        config.output_sample_rate_hz,
        &wav_tmp,
        &out_tmp,
    );

    let mut child = Command::new(&config.ffmpeg_bin)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                OfflineVideoError::FfmpegNotFound {
                    bin: config.ffmpeg_bin.clone(),
                }
            } else {
                OfflineVideoError::Io(err)
            }
        })?;

    // Drain stderr concurrently while streaming raw frames to stdin so verbose
    // ffmpeg diagnostics cannot fill the stderr pipe and deadlock both sides.
    let mut stderr_pipe = child.stderr.take();
    let mut stdin_pipe = child.stdin.take();
    let (write_err, stderr_bytes) = std::thread::scope(|scope| {
        let stderr_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = stderr_pipe.take() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });

        let mut write_err: Option<io::Error> = None;
        if let Some(mut stdin) = stdin_pipe.take() {
            let mut scratch =
                Vec::with_capacity(timeline.output_width * timeline.output_height * 4);
            for field in &timeline.fields {
                timeline.normalize_field_rgba(field, &mut scratch);
                if let Err(err) = stdin.write_all(&scratch) {
                    write_err = Some(err);
                    break;
                }
            }
            if write_err.is_none() {
                if let Err(err) = stdin.flush() {
                    write_err = Some(err);
                }
            }
            // Drop `stdin` explicitly so ffmpeg observes EOF before wait.
        }

        let stderr_bytes = stderr_reader.join().unwrap_or_default();
        (write_err, stderr_bytes)
    });

    let status = child.wait()?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
        return Err(OfflineVideoError::FfmpegFailed {
            status: status.to_string(),
            stderr,
        });
    }
    if let Some(err) = write_err {
        return Err(OfflineVideoError::Io(err));
    }

    std::fs::rename(&out_tmp, &config.output_path)?;
    let (output_bytes, output_file_sha256_hex) = hash_file_streaming(&config.output_path)?;

    Ok(OfflineVideoReceipt {
        output_path: config.output_path.clone(),
        container: config.container,
        frame_count: timeline.fields.len(),
        width: timeline.output_width,
        height: timeline.output_height,
        fps: timeline.fps,
        audio_sample_rate_hz: config.output_sample_rate_hz,
        audio_frame_count,
        audio_dma_segments: timeline.audio_segments.len(),
        verified_digest_checkpoints: timeline.verified_digests.len(),
        video_frames_sha256_hex,
        audio_pcm_sha256_hex,
        output_file_sha256_hex,
        output_bytes,
    })
}

fn validated_uniform_field_cycles(
    fields: &[CapturedVideoField],
    tv_type: TvType,
) -> Result<u64, OfflineVideoError> {
    if fields.len() < 2 {
        return Ok(tv_type.nominal_field_cycles());
    }
    let first_prev = fields[0].retrace_at.get();
    let first_next = fields[1].retrace_at.get();
    if first_next <= first_prev {
        return Err(OfflineVideoError::NonMonotonicViRetrace {
            field_index: 1,
            prev_cycle: first_prev,
            actual_cycle: first_next,
        });
    }
    let expected_cycles = first_next - first_prev;
    for (idx, pair) in fields.windows(2).enumerate().skip(1) {
        let prev = pair[0].retrace_at.get();
        let next = pair[1].retrace_at.get();
        if next <= prev {
            return Err(OfflineVideoError::NonMonotonicViRetrace {
                field_index: (idx + 1) as u64,
                prev_cycle: prev,
                actual_cycle: next,
            });
        }
        let delta = next - prev;
        if delta != expected_cycles {
            return Err(OfflineVideoError::VariableFieldPeriod {
                field_index: (idx + 1) as u64,
                expected_cycles,
                actual_cycles: delta,
            });
        }
    }
    Ok(expected_cycles)
}

const fn round_up_even(v: usize) -> usize {
    v + (v & 1)
}

const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight_recorder::{FlightManifest, FlightPolicyIds};
    use fn64_abi::{
        advance_virtual_time, boot_thread0, configure_tv_type, next_device_deadline,
        osAiSetFrequency_recomp, osAiSetNextBuffer_recomp, osContGetReadData_recomp,
        osContInit_recomp, osContStartReadData_recomp, osCreateMesgQueue_recomp,
        osCreateThread_recomp, osInitialize_recomp, osRecvMesg_recomp, osSetEventMesg_recomp,
        osStartThread_recomp, osViSetMode_recomp, osViSwapBuffer_recomp, pause_self,
        register_section, run_one_step, set_audio_backend, set_controller_port_state,
        set_render_backend, set_section_loaded, sim_time, simulation_state_digest,
        AuthoritativeControllerInput, RecompContext,
    };
    use fn64_render::{RenderBackend, RenderConfig};
    use fn64_render_reference::ReferenceBackend;
    use fn64_runtime::{
        bounded_input_loopback, rdram::DEFAULT_RDRAM_SIZE, ContInput, ControllerPort,
        ControllerPortSet, NetplaySessionId, PortState, RdramViewMut, RecordingInputSource,
        OS_PRIORITY_IDLE,
    };
    use std::cell::Cell;
    use std::num::NonZeroUsize;

    const VIDEO_TEST_SESSION: NetplaySessionId = NetplaySessionId::from_bytes([
        0x46, 0x4E, 0x36, 0x34, 0x56, 0x49, 0x44, 0x45, 0x4F, 0x37, 0x42, 0x00, 0x00, 0x00, 0x00,
        0x01,
    ]);
    const AV_SYNTH_POLLS: u64 = 8;
    const SI_Q: u32 = 0x1000;
    const SI_B: u32 = 0x1100;
    const VI_Q: u32 = 0x1200;
    const VI_B: u32 = 0x1300;
    const CONT_STATUS: u32 = 0x1800;
    const CONT_PATTERN: u32 = 0x1880;
    const CONT_PADS: u32 = 0x1900;
    const VI_MODE: u32 = 0x1A00;
    const STATE_ADDR: u32 = 0x2000;
    const IDLE_THREAD_HANDLE: u32 = 0x2400;
    const IDLE_THREAD_SP: u32 = 0x2800;
    const IDLE_CREATE_STACK: u32 = 0x2900;
    const IDLE_COUNT: u32 = 0x2A00;
    const IDLE_ENTRY_VRAM: u32 = 0x8004_0000;
    const FB_ADDR: u32 = 0x10_0000;
    const AI_BUF_0: u32 = 0x14_0000;
    const AI_BUF_1: u32 = 0x14_2000;
    // 536 stereo frames * 4 bytes = 2144 bytes (~16.75 ms @ 32 kHz, aligned to 8 bytes).
    const AI_DMA_BYTES: u32 = 536 * 4;
    const FB_W: usize = 32;
    const FB_H: usize = 16;

    thread_local! {
        static AV_SYNTH_DONE: Cell<u64> = const { Cell::new(0) };
        static AV_SYNTH_CAMERA_WIDE: Cell<bool> = const { Cell::new(false) };
        static AV_SYNTH_SIM_CHANGE_AT: Cell<Option<u64>> = const { Cell::new(None) };
        static AV_SYNTH_SILENT: Cell<bool> = const { Cell::new(false) };
        static AV_SYNTH_RETIME_MID_DMA: Cell<bool> = const { Cell::new(false) };
        static AV_SYNTH_SPAWN_IDLE_THREAD: Cell<bool> = const { Cell::new(false) };
        static AV_SYNTH_DOUBLE_BUFFER_AI: Cell<bool> = const { Cell::new(false) };
        static AV_SYNTH_CROSS_VI_IN_STEP: Cell<bool> = const { Cell::new(false) };
    }

    struct SharedRecordingSource<S>(Rc<RefCell<RecordingInputSource<S>>>);
    impl<S: ControllerInputSource> ControllerInputSource for SharedRecordingSource<S> {
        fn take_for_poll(
            &mut self,
            request: InputPollRequest,
        ) -> Result<InputBundle, InputSourceError> {
            self.0.borrow_mut().take_for_poll(request)
        }
    }

    fn kseg0(offset: u32) -> u64 {
        0xFFFF_FFFF_8000_0000u64 | u64::from(offset)
    }

    fn ctx0() -> RecompContext {
        unsafe { std::mem::zeroed() }
    }

    fn encode_rgba5551(r5: u16, g5: u16, b5: u16) -> u16 {
        ((r5 & 0x1F) << 11) | ((g5 & 0x1F) << 6) | ((b5 & 0x1F) << 1) | 1
    }

    /// Priority-0 idle thread that calls `pause_self` in an
    /// infinite loop, staying runnable forever so a naive `while run_one_step()`
    /// loop hangs indefinitely.
    unsafe extern "C" fn idle_spin_thread(rdram: *mut u8, _ctx: *mut RecompContext) {
        loop {
            pause_self(rdram);
        }
    }

    unsafe extern "C" fn av_synth_guest(rdram: *mut u8, _ctx: *mut RecompContext) {
        let mut ctx = ctx0();
        osInitialize_recomp(rdram, &mut ctx);

        if AV_SYNTH_SPAWN_IDLE_THREAD.get() {
            {
                let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
                let mut view = RdramViewMut::from_storage(slice);
                view.write_u32(
                    RdramAddr::from_offset(IDLE_CREATE_STACK + 0x10),
                    0x8000_0000 | IDLE_THREAD_SP,
                );
                view.write_u32(
                    RdramAddr::from_offset(IDLE_CREATE_STACK + 0x14),
                    OS_PRIORITY_IDLE as u32,
                );
            }
            let mut create = ctx0();
            create.r4 = kseg0(IDLE_THREAD_HANDLE);
            create.r5 = 99;
            create.r6 = u64::from(IDLE_ENTRY_VRAM);
            create.r7 = 0;
            create.r29 = kseg0(IDLE_CREATE_STACK);
            osCreateThread_recomp(rdram, &mut create);
            let mut start = ctx0();
            start.r4 = kseg0(IDLE_THREAD_HANDLE);
            osStartThread_recomp(rdram, &mut start);
        }

        for (q, b) in [(SI_Q, SI_B), (VI_Q, VI_B)] {
            let mut c = ctx0();
            c.r4 = kseg0(q);
            c.r5 = kseg0(b);
            c.r6 = 4;
            osCreateMesgQueue_recomp(rdram, &mut c);
        }
        for (ev, q, msg) in [
            (5u32, SI_Q, 0x51u32),
            (fn64_runtime::executor::OS_EVENT_VI, VI_Q, 0x71),
        ] {
            let mut c = ctx0();
            c.r4 = u64::from(ev);
            c.r5 = kseg0(q);
            c.r6 = u64::from(msg);
            osSetEventMesg_recomp(rdram, &mut c);
        }

        // Write NTSC LAN1 VI mode struct (32x16 active output).
        {
            let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
            let mut view = RdramViewMut::from_storage(slice);
            let words: [(u32, u32); 15] = [
                (0x00, 2),
                (0x04, 0x0000_320E),
                (0x08, FB_W as u32),
                (0x0C, 0x03E5_2239),
                (0x10, 0x0000_020D),
                (0x14, 0x0000_0C15),
                (0x18, 0x0C15_0C15),
                (0x1C, 0x006C_02EC),
                (0x20, 0x0000_0200),
                (0x24, 0),
                (0x28, (FB_W as u32) * 2),
                (0x2C, 0x0000_0400),
                (0x30, 0x0025_0045), // V_START: 0x025..0x045 -> (0x45 - 0x25) / 2 = 16 lines
                (0x34, 0x000E_0204),
                (0x38, 0x0000_0200),
            ];
            for (off, val) in words {
                view.write_u32(RdramAddr::from_offset(VI_MODE + off), val);
            }
        }
        let mut vi = ctx0();
        vi.r4 = kseg0(VI_MODE);
        osViSetMode_recomp(rdram, &mut vi);

        let silent = AV_SYNTH_SILENT.get();
        if !silent {
            let mut freq = ctx0();
            freq.r4 = 32_000;
            osAiSetFrequency_recomp(rdram, &mut freq);
        }

        let mut init = ctx0();
        init.r4 = kseg0(SI_Q);
        init.r5 = kseg0(CONT_PATTERN);
        init.r6 = kseg0(CONT_STATUS);
        osContInit_recomp(rdram, &mut init);

        let change_at = AV_SYNTH_SIM_CHANGE_AT.get();
        let retime_mid_dma = AV_SYNTH_RETIME_MID_DMA.get();
        let double_buffer_ai = AV_SYNTH_DOUBLE_BUFFER_AI.get();
        let cross_vi_in_step = AV_SYNTH_CROSS_VI_IN_STEP.get();
        let mut acc = 0x1357_9BDFu32;

        for poll in 0..AV_SYNTH_POLLS {
            let mut sr = ctx0();
            sr.r4 = kseg0(SI_Q);
            osContStartReadData_recomp(rdram, &mut sr);
            let mut recv = ctx0();
            recv.r4 = kseg0(SI_Q);
            recv.r6 = 1;
            osRecvMesg_recomp(rdram, &mut recv);

            let mut gr = ctx0();
            gr.r4 = kseg0(CONT_PADS);
            osContGetReadData_recomp(rdram, &mut gr);

            let pad_word = {
                let slice = std::slice::from_raw_parts(rdram, DEFAULT_RDRAM_SIZE);
                let view = RdramView::from_storage(slice);
                let b = u32::from(view.read_u16(RdramAddr::from_offset(CONT_PADS)));
                let x = u32::from(view.read_u8(RdramAddr::from_offset(CONT_PADS + 2)));
                let y = u32::from(view.read_u8(RdramAddr::from_offset(CONT_PADS + 3)));
                (b << 16) | (x << 8) | y
            };

            let wide = AV_SYNTH_CAMERA_WIDE.get() || change_at.is_some_and(|at| poll >= at);
            let sim_flag = u32::from(wide);
            acc = acc
                .wrapping_mul(1_664_525)
                .wrapping_add(pad_word ^ (sim_flag << 24));

            {
                let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
                let mut view = RdramViewMut::from_storage(slice);
                view.write_u32(RdramAddr::from_offset(STATE_ADDR), acc);
                view.write_u32(RdramAddr::from_offset(STATE_ADDR + 4), poll as u32);

                for y in 0..FB_H {
                    for x in 0..FB_W {
                        let r5 =
                            ((x as u16 + (poll as u16) * 3 + (sim_flag as u16) * 9) & 0x1F).max(1);
                        let g5 = ((y as u16 * 2 + ((pad_word >> 16) as u16 & 0x0F)) & 0x1F).max(1);
                        let b5 = (((poll as u16) * 5 + (pad_word as u16 & 0x0F)) & 0x1F).max(1);
                        let px = encode_rgba5551(r5, g5, b5);
                        let off = FB_ADDR + ((y * FB_W + x) * 2) as u32;
                        view.write_u16(RdramAddr::from_offset(off), px);
                    }
                }

                if !silent {
                    let ai_buf = if poll % 2 == 0 { AI_BUF_0 } else { AI_BUF_1 };
                    let period = 32usize + ((poll as usize + (sim_flag as usize) * 5) * 4);
                    let frames = (AI_DMA_BYTES / 4) as usize;
                    for i in 0..frames {
                        let phase = i % period;
                        let half = period / 2;
                        let tri = if phase < half {
                            (phase as i32 * 24_000 / half as i32) - 12_000
                        } else {
                            12_000 - ((phase - half) as i32 * 24_000 / half as i32)
                        };
                        let left = tri as i16;
                        let right = (-tri / 2) as i16;
                        let base = ai_buf + (i * 4) as u32;
                        view.write_u16(RdramAddr::from_offset(base), left as u16);
                        view.write_u16(RdramAddr::from_offset(base + 2), right as u16);
                    }
                    if double_buffer_ai && poll == 0 {
                        // Seed second FIFO slot immediately for contiguous retime testing.
                        for i in 0..frames {
                            let base = AI_BUF_1 + (i * 4) as u32;
                            view.write_u16(RdramAddr::from_offset(base), 4000u16);
                            view.write_u16(RdramAddr::from_offset(base + 2), (-4000i16) as u16);
                        }
                    }
                }
            }

            if !silent {
                let ai_buf = if poll % 2 == 0 { AI_BUF_0 } else { AI_BUF_1 };
                let mut ai = ctx0();
                ai.r4 = kseg0(ai_buf);
                ai.r5 = u64::from(AI_DMA_BYTES);
                osAiSetNextBuffer_recomp(rdram, &mut ai);

                if double_buffer_ai && poll == 0 {
                    let mut ai2 = ctx0();
                    ai2.r4 = kseg0(AI_BUF_1);
                    ai2.r5 = u64::from(AI_DMA_BYTES);
                    osAiSetNextBuffer_recomp(rdram, &mut ai2);
                }

                if retime_mid_dma && poll == 3 {
                    let mut ai2 = ctx0();
                    ai2.r4 = kseg0(if poll % 2 == 0 { AI_BUF_1 } else { AI_BUF_0 });
                    ai2.r5 = u64::from(AI_DMA_BYTES);
                    osAiSetNextBuffer_recomp(rdram, &mut ai2);

                    let mut freq = ctx0();
                    freq.r4 = 22_050;
                    osAiSetFrequency_recomp(rdram, &mut freq);
                }
            }

            let mut swap = ctx0();
            swap.r4 = kseg0(FB_ADDR);
            osViSwapBuffer_recomp(rdram, &mut swap);

            // B2 regression trigger: on poll 2, advance the virtual clock right
            // across the VI retrace from *inside* the guest coroutine step so
            // `run_one_step` itself crosses a VI boundary.
            if cross_vi_in_step && poll == 2 {
                if let Some(vi_deadline) = fn64_abi::next_vi_deadline() {
                    let _ = advance_virtual_time(vi_deadline);
                }
                AV_SYNTH_DONE.set(poll + 1);
                let mut vi_recv = ctx0();
                vi_recv.r4 = kseg0(VI_Q);
                vi_recv.r6 = 1;
                osRecvMesg_recomp(rdram, &mut vi_recv);
                continue;
            }

            AV_SYNTH_DONE.set(poll + 1);
            let mut vi_recv = ctx0();
            vi_recv.r4 = kseg0(VI_Q);
            vi_recv.r6 = 1;
            osRecvMesg_recomp(rdram, &mut vi_recv);
        }
    }

    #[derive(Clone, Copy, Default)]
    struct SynthGuestOptions {
        sim_change_at: Option<u64>,
        silent: bool,
        retime_mid_dma: bool,
        spawn_idle_thread: bool,
        double_buffer_ai: bool,
        cross_vi_in_step: bool,
        /// Run on the issue clock. An idle thread then keeps counting.
        issue_clock: bool,
    }

    /// Idle loop that spends guest time. Its count is guest state, so a state
    /// digest shows whether it had all the CPU time up to that instant.
    unsafe extern "C" fn idle_count_thread(rdram: *mut u8, _ctx: *mut RecompContext) {
        loop {
            {
                let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
                let count = RdramAddr::from_offset(IDLE_COUNT);
                let turns = RdramView::from_storage(slice).read_u32(count);
                RdramViewMut::from_storage(slice).write_u32(count, turns + 1);
            }
            fn64_abi::fn64_c_backedge();
        }
    }

    /// The issue clock is part of the recompiled CPU, which only `runtime-rom`
    /// builds in.
    fn select_issue_clock() {
        #[cfg(feature = "runtime-rom")]
        fn64_abi::select_issue_clock_for_tests();
        #[cfg(not(feature = "runtime-rom"))]
        panic!("the issue clock needs the `runtime-rom` feature");
    }

    /// One field of the live pump on the issue clock.
    fn run_to_vi_edge() {
        let vi_interrupts = || fn64_abi::device_trace_summary().vi_interrupts;
        let start = vi_interrupts();
        let mut turns = 0;
        while vi_interrupts() == start {
            turns += 1;
            assert!(turns < 10_000, "the guest never reached the VI edge");
            if !run_one_step() {
                let deadline = next_device_deadline().expect("next device deadline");
                assert_eq!(advance_virtual_time(deadline).controller_input_wait(), None);
            }
        }
    }

    fn register_idle_section_if_needed(opts: SynthGuestOptions) {
        if !opts.spawn_idle_thread {
            return;
        }
        let idle = if opts.issue_clock {
            idle_count_thread
        } else {
            idle_spin_thread
        };
        // SAFETY: both idle loops are valid `'static` `RecompFunc` items.
        let idx = unsafe { register_section(0x1000, IDLE_ENTRY_VRAM, 0x100, &[(0, 0x10, idle)]) };
        set_section_loaded(idx);
    }

    fn record_av_bundle(boot_save: Option<&[u8]>, opts: SynthGuestOptions) -> FlightRecorderBundle {
        let save_cloned = boot_save.map(|s| s.to_vec());
        std::thread::spawn(move || {
            AV_SYNTH_DONE.set(0);
            AV_SYNTH_CAMERA_WIDE.set(false);
            AV_SYNTH_SIM_CHANGE_AT.set(opts.sim_change_at);
            AV_SYNTH_SILENT.set(opts.silent);
            AV_SYNTH_RETIME_MID_DMA.set(opts.retime_mid_dma);
            AV_SYNTH_SPAWN_IDLE_THREAD.set(opts.spawn_idle_thread);
            AV_SYNTH_DOUBLE_BUFFER_AI.set(opts.double_buffer_ai);
            AV_SYNTH_CROSS_VI_IN_STEP.set(opts.cross_vi_in_step);

            let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
            if let Some(save) = save_cloned.as_deref() {
                let mut view = RdramViewMut::from_storage(&mut rdram);
                view.write_logical_bytes(RdramAddr::from_offset(0x3000), save);
            }

            configure_tv_type(TvType::Ntsc);
            register_idle_section_if_needed(opts);

            let mut render = ReferenceBackend::new();
            render
                .create(&RenderConfig::ntsc(FB_W as u32, FB_H as u32))
                .unwrap();
            set_render_backend(Box::new(render), rdram.len());

            let (mut audio_backend, _audio_handle) = OfflineAudioCaptureBackend::new(TvType::Ntsc);
            audio_backend.create(&AudioConfig::new(48_000, 2)).unwrap();
            set_audio_backend(Box::new(audio_backend), rdram.len());

            set_controller_port_state(0, PortState::StandardControllerNoPak);
            for p in 1..4 {
                set_controller_port_state(p, PortState::Absent);
            }

            let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
            let (ingress, broker) = bounded_input_loopback(
                VIDEO_TEST_SESSION,
                ports,
                NonZeroUsize::new(16).unwrap(),
                ControllerPollOrdinal::ZERO,
            )
            .unwrap();
            for poll in 0..AV_SYNTH_POLLS {
                let b = InputBundle::try_new(
                    VIDEO_TEST_SESSION,
                    ControllerPollOrdinal::new(poll),
                    [(
                        ControllerPort::PORT_1,
                        ContInput {
                            button: if poll % 2 == 0 { 0x8000 } else { 0x4000 },
                            stick_x: ((poll as i8) * 9).wrapping_sub(30),
                            stick_y: 45 - (poll as i8) * 6,
                        },
                    )],
                )
                .unwrap();
                ingress.try_submit(b).unwrap();
            }
            let rec = Rc::new(RefCell::new(
                RecordingInputSource::new(
                    broker,
                    VIDEO_TEST_SESSION,
                    ports,
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap(),
            ));
            let gate = AuthoritativeControllerInput::install(
                Box::new(SharedRecordingSource(Rc::clone(&rec))),
                VIDEO_TEST_SESSION,
                ports,
                ControllerPollOrdinal::ZERO,
            )
            .unwrap();

            unsafe {
                boot_thread0(rdram.as_mut_ptr(), rdram.len(), av_synth_guest, 1, 10);
            }
            if opts.issue_clock {
                select_issue_clock();
            }

            let mut checkpoints = Vec::new();
            let mut captured = 0u64;
            while opts.issue_clock && captured < AV_SYNTH_POLLS {
                run_to_vi_edge();
                let polls = fn64_abi::last_committed_controller_poll()
                    .map_or(0, |poll| poll.ordinal.get() + 1);
                if polls > captured {
                    let digest = simulation_state_digest().expect("state digest");
                    checkpoints.push(DigestCheckpoint {
                        poll_ordinal: polls - 1,
                        digest_sha256_hex: encode_hex(digest.as_bytes()),
                    });
                    captured = polls;
                }
            }
            for _ in 0..50_000 {
                if opts.issue_clock {
                    break;
                }
                let mut drain = RetraceDrain::new(fn64_abi::vi_swap_count());
                loop {
                    let prio = fn64_abi::next_runnable_priority();
                    let started = fn64_abi::has_started_guest_thread();
                    if drain.before_step(prio, started) == DrainDecision::Quiescent {
                        break;
                    }
                    if !run_one_step() {
                        break;
                    }
                    if let Some(p) = prio {
                        drain.record_step(p, started);
                    }
                }
                let done = AV_SYNTH_DONE.get();
                if done > captured {
                    assert_eq!(
                        advance_virtual_time(sim_time()).controller_input_wait(),
                        None
                    );
                    let digest = simulation_state_digest().expect("state digest");
                    checkpoints.push(DigestCheckpoint {
                        poll_ordinal: done - 1,
                        digest_sha256_hex: encode_hex(digest.as_bytes()),
                    });
                    captured = done;
                    if captured == AV_SYNTH_POLLS {
                        if let Some(vi_deadline) = fn64_abi::next_vi_deadline() {
                            assert_eq!(
                                advance_virtual_time(vi_deadline).controller_input_wait(),
                                None
                            );
                        }
                        let mut final_drain = RetraceDrain::new(fn64_abi::vi_swap_count());
                        loop {
                            let prio = fn64_abi::next_runnable_priority();
                            let started = fn64_abi::has_started_guest_thread();
                            if final_drain.before_step(prio, started) != DrainDecision::Step {
                                break;
                            }
                            if !run_one_step() {
                                break;
                            }
                            if let Some(p) = prio {
                                final_drain.record_step(p, started);
                            }
                        }
                        break;
                    }
                }
                let deadline = next_device_deadline().expect("next device deadline");
                assert_eq!(advance_virtual_time(deadline).controller_input_wait(), None);
            }
            assert_eq!(captured, AV_SYNTH_POLLS);
            drop(gate);
            let _ = fn64_abi::teardown_and_reset_session();

            let mut changes = Vec::new();
            if let Some(at) = opts.sim_change_at {
                changes.push(OrdinalStampedSimulationChange {
                    poll_ordinal: at,
                    setting_key: "camera".to_owned(),
                    value_repr: "widescreen".to_owned(),
                });
            }
            let bundle = FlightRecorderBundle::from_recording(
                FlightManifest {
                    title_id: "synthetic-av-flight-guest".to_owned(),
                    normalized_rom_sha256: "a".repeat(64),
                    boot_context_sha256: Some("b".repeat(64)),
                    save_type: "sram-32k".to_owned(),
                    tv_type: "ntsc".to_owned(),
                },
                FlightPolicyIds {
                    rdp_retirement_policy: "raw-dpc-deterministic-v1".to_owned(),
                    audio_policy: if opts.silent {
                        "disabled".to_owned()
                    } else {
                        "lle-deterministic-v1".to_owned()
                    },
                    simulation_settings_digest_sha256: "c".repeat(64),
                    widescreen_profile_id: Some("synthetic".to_owned()),
                    memory_rules_digest_sha256: None,
                },
                save_cloned.as_deref(),
                changes,
                rec.borrow().recording(),
                checkpoints,
            );
            bundle
        })
        .join()
        .expect("recording thread panicked")
    }

    fn replay_av_bundle_to_timeline(
        bundle: &FlightRecorderBundle,
        config: &OfflineVideoConfig,
        opts: SynthGuestOptions,
    ) -> Result<OfflineCaptureTimeline, OfflineVideoError> {
        let bundle = bundle.clone();
        let config = config.clone();
        std::thread::spawn(move || {
            AV_SYNTH_DONE.set(0);
            AV_SYNTH_CAMERA_WIDE.set(false);
            // Notice: do NOT pass sim_change_at via thread-local; prove that
            // `drive_offline_flight_replay`'s host-side `on_sim_change` callback
            // applies the ordinal-stamped simulation change outside the SI gate!
            AV_SYNTH_SIM_CHANGE_AT.set(None);
            AV_SYNTH_SILENT.set(opts.silent);
            AV_SYNTH_RETIME_MID_DMA.set(opts.retime_mid_dma);
            AV_SYNTH_SPAWN_IDLE_THREAD.set(opts.spawn_idle_thread);
            AV_SYNTH_DOUBLE_BUFFER_AI.set(opts.double_buffer_ai);
            AV_SYNTH_CROSS_VI_IN_STEP.set(opts.cross_vi_in_step);

            let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
            if let Some(save) = bundle.boot_save_snapshot()? {
                let mut view = RdramViewMut::from_storage(&mut rdram);
                view.write_logical_bytes(RdramAddr::from_offset(0x3000), &save);
            }

            let tv_type = parse_manifest_tv_type(&bundle.manifest.tv_type)?;
            configure_tv_type(tv_type);
            register_idle_section_if_needed(opts);

            let mut render = ReferenceBackend::new();
            render
                .create(&RenderConfig::ntsc(FB_W as u32, FB_H as u32))
                .unwrap();
            set_render_backend(Box::new(render), rdram.len());

            let (mut audio_backend, audio_handle) = OfflineAudioCaptureBackend::new(tv_type);
            audio_backend
                .create(&AudioConfig::new(config.output_sample_rate_hz, 2))
                .unwrap();
            set_audio_backend(Box::new(audio_backend), rdram.len());

            set_controller_port_state(0, PortState::StandardControllerNoPak);
            for p in 1..4 {
                set_controller_port_state(p, PortState::Absent);
            }

            let (gate, input_handle) = install_flight_replay_input(&bundle)?;
            unsafe {
                boot_thread0(rdram.as_mut_ptr(), rdram.len(), av_synth_guest, 1, 10);
            }
            if opts.issue_clock {
                select_issue_clock();
            }

            let mut run_cfg = config;
            run_cfg.stop_policy.boot_thread_id = Some(1);

            let result = drive_offline_flight_replay(
                &bundle,
                |scanout| scanout.capture(&rdram),
                &input_handle,
                &audio_handle,
                &run_cfg,
                |change| {
                    if change.setting_key == "camera" && change.value_repr == "widescreen" {
                        AV_SYNTH_CAMERA_WIDE.set(true);
                    }
                    Ok(())
                },
            );
            drop(gate);
            let _ = fn64_abi::teardown_and_reset_session();
            result
        })
        .join()
        .expect("replay thread panicked")
    }

    fn host_ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn host_ffprobe_available() -> bool {
        Command::new("ffprobe")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn flight_recorder_video_capture_is_frame_perfect_and_audio_synced_across_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle_path = tmp.path().join("av-replay.json");
        let boot_save = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let opts = SynthGuestOptions {
            sim_change_at: Some(3),
            ..Default::default()
        };

        let bundle = record_av_bundle(Some(&boot_save), opts);
        bundle.write_json(&bundle_path).unwrap();
        let reloaded = FlightRecorderBundle::read_json(&bundle_path).unwrap();

        let cfg =
            OfflineVideoConfig::from_output_path(tmp.path().join("out.mp4"), TvType::Ntsc).unwrap();

        let t1 = replay_av_bundle_to_timeline(&reloaded, &cfg, opts).unwrap();
        let t2 = replay_av_bundle_to_timeline(&reloaded, &cfg, opts).unwrap();

        assert_eq!(t1.fields.len(), AV_SYNTH_POLLS as usize);
        assert_eq!(t2.fields.len(), AV_SYNTH_POLLS as usize);
        assert_eq!(t1.verified_digests.len(), AV_SYNTH_POLLS as usize);
        assert_eq!(t1.verified_digests, reloaded.state_digests);
        assert_eq!(t1.output_width, FB_W);
        assert_eq!(t1.output_height, FB_H);

        for pair in t1.fields.windows(2) {
            assert!(pair[1].retrace_at > pair[0].retrace_at);
            assert_ne!(pair[0].sha256, pair[1].sha256);
        }
        assert_eq!(t1.video_frames_sha256(), t2.video_frames_sha256());

        assert_eq!(t1.audio_segments.len(), AV_SYNTH_POLLS as usize);
        let pcm1 = t1.render_synchronized_pcm(48_000).unwrap();
        let pcm2 = t2.render_synchronized_pcm(48_000).unwrap();
        assert_eq!(pcm1, pcm2);
        assert!(
            pcm1.iter().any(|&s| s.abs() > 1_000),
            "expected non-silent resampled guest PCM waveform"
        );

        let mut wav1 = Vec::new();
        let mut wav2 = Vec::new();
        write_wav_pcm16_stereo(&mut wav1, 48_000, &pcm1).unwrap();
        write_wav_pcm16_stereo(&mut wav2, 48_000, &pcm2).unwrap();
        assert_eq!(wav1, wav2);
        assert_eq!(&wav1[0..4], b"RIFF");
        assert_eq!(&wav1[8..12], b"WAVE");
        assert_eq!(wav1.len(), 44 + pcm1.len() * 2);
    }

    #[test]
    fn flight_recorder_video_idle_thread_and_in_step_vi_retrace_never_hang_or_drop_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = OfflineVideoConfig::from_output_path(tmp.path().join("idle.mp4"), TvType::Ntsc)
            .unwrap();

        // B1 regression: priority-0 idle thread calling `pause_self` in an
        // infinite loop must drain cleanly without hanging.
        let idle_opts = SynthGuestOptions {
            spawn_idle_thread: true,
            sim_change_at: Some(2),
            ..Default::default()
        };
        let idle_bundle = record_av_bundle(None, idle_opts);
        let idle_timeline = replay_av_bundle_to_timeline(&idle_bundle, &cfg, idle_opts).unwrap();
        assert_eq!(idle_timeline.fields.len(), AV_SYNTH_POLLS as usize);
        assert_eq!(idle_timeline.verified_digests, idle_bundle.state_digests);

        // B2 regression: a VI retrace crossed inside `run_one_step` must still
        // be captured without dropping a field or compressing the timeline.
        let step_vi_opts = SynthGuestOptions {
            cross_vi_in_step: true,
            ..Default::default()
        };
        let step_vi_bundle = record_av_bundle(None, step_vi_opts);
        let step_vi_timeline =
            replay_av_bundle_to_timeline(&step_vi_bundle, &cfg, step_vi_opts).unwrap();
        assert_eq!(step_vi_timeline.fields.len(), AV_SYNTH_POLLS as usize);
        assert_eq!(
            step_vi_timeline.verified_digests,
            step_vi_bundle.state_digests
        );
    }

    /// An idle thread never leaves the run queue, so a field has to end at the
    /// VI edge, and the replay may skip none of its turns. Without one the host
    /// advances to the edge, and work can still run on the way there.
    #[cfg(feature = "runtime-rom")]
    #[test]
    fn flight_recorder_video_replays_the_fields_of_the_issue_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = OfflineVideoConfig::from_output_path(tmp.path().join("exact.mp4"), TvType::Ntsc)
            .unwrap();
        for (spawn_idle_thread, cross_vi_in_step) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            let opts = SynthGuestOptions {
                spawn_idle_thread,
                issue_clock: true,
                cross_vi_in_step,
                ..Default::default()
            };
            let bundle = record_av_bundle(None, opts);
            assert_eq!(bundle.state_digests.len(), AV_SYNTH_POLLS as usize);
            let timeline = replay_av_bundle_to_timeline(&bundle, &cfg, opts).unwrap();
            assert_eq!(timeline.verified_digests, bundle.state_digests);
            assert_eq!(timeline.audio_segments.len(), AV_SYNTH_POLLS as usize);
        }
    }

    #[test]
    fn flight_recorder_video_exports_reproducible_mp4_and_webm_from_replay() {
        let _forks = crate::hold_test_forks();
        if !host_ffmpeg_available() {
            eprintln!(
                "SKIPPED flight_recorder_video_exports_reproducible_mp4_and_webm_from_replay: \
                 ffmpeg binary is unavailable on PATH"
            );
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let bundle_path = tmp.path().join("av-export-replay.json");
        let boot_save = [0xAAu8, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x10, 0x20];
        let opts = SynthGuestOptions {
            sim_change_at: Some(4),
            ..Default::default()
        };

        let bundle = record_av_bundle(Some(&boot_save), opts);
        bundle.write_json(&bundle_path).unwrap();
        let reloaded = FlightRecorderBundle::read_json(&bundle_path).unwrap();

        // Include a colon in the filename to exercise the `file:` protocol guard.
        for (ext, check_magic) in [("mp4", true), ("webm", false)] {
            let out_a = tmp.path().join(format!("run:a.{ext}"));
            let out_b = tmp.path().join(format!("run:b.{ext}"));
            let cfg_a = OfflineVideoConfig::from_output_path(out_a.clone(), TvType::Ntsc).unwrap();
            let cfg_b = OfflineVideoConfig::from_output_path(out_b.clone(), TvType::Ntsc).unwrap();

            let timeline_a = replay_av_bundle_to_timeline(&reloaded, &cfg_a, opts).unwrap();
            let timeline_b = replay_av_bundle_to_timeline(&reloaded, &cfg_b, opts).unwrap();

            let receipt_a = encode_timeline_with_ffmpeg(&timeline_a, &cfg_a).unwrap();
            let receipt_b = encode_timeline_with_ffmpeg(&timeline_b, &cfg_b).unwrap();

            assert_eq!(receipt_a.frame_count, AV_SYNTH_POLLS as usize);
            assert_eq!(receipt_a.width, FB_W);
            assert_eq!(receipt_a.height, FB_H);
            assert_eq!(
                receipt_a.verified_digest_checkpoints,
                AV_SYNTH_POLLS as usize
            );
            assert_eq!(receipt_a.audio_dma_segments, AV_SYNTH_POLLS as usize);
            assert_eq!(
                receipt_a.video_frames_sha256_hex,
                receipt_b.video_frames_sha256_hex
            );
            assert_eq!(
                receipt_a.audio_pcm_sha256_hex,
                receipt_b.audio_pcm_sha256_hex
            );
            assert_eq!(
                receipt_a.output_file_sha256_hex, receipt_b.output_file_sha256_hex,
                "repeated offline {ext} export must be byte-for-byte reproducible"
            );
            let bytes_a = std::fs::read(&out_a).unwrap();
            let bytes_b = std::fs::read(&out_b).unwrap();
            assert_eq!(bytes_a, bytes_b);
            assert!(bytes_a.len() > 256, "encoded {ext} unexpectedly tiny");

            if check_magic {
                assert_eq!(
                    &bytes_a[4..8],
                    b"ftyp",
                    "MP4 must begin with ISO BMFF ftyp box"
                );
            } else {
                assert_eq!(
                    &bytes_a[0..4],
                    &[0x1A, 0x45, 0xDF, 0xA3],
                    "WebM must begin with EBML header magic"
                );
                assert!(
                    bytes_a.windows(4).any(|w| w == b"webm"),
                    "WebM header must declare webm DocType"
                );
            }

            if host_ffprobe_available() {
                let probe = Command::new("ffprobe")
                    .args([
                        "-v",
                        "error",
                        "-show_entries",
                        "stream=codec_type,codec_name,width,height,nb_frames,sample_rate,channels",
                        "-of",
                        "json",
                    ])
                    .arg(&out_a)
                    .output()
                    .unwrap();
                assert!(
                    probe.status.success(),
                    "ffprobe failed on {ext}: {}",
                    String::from_utf8_lossy(&probe.stderr)
                );
                let parsed: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
                let streams = parsed["streams"].as_array().unwrap();
                assert_eq!(
                    streams.len(),
                    2,
                    "{ext} must contain 1 video + 1 audio stream"
                );
                let video = streams
                    .iter()
                    .find(|s| s["codec_type"] == "video")
                    .expect("video stream");
                let audio = streams
                    .iter()
                    .find(|s| s["codec_type"] == "audio")
                    .expect("audio stream");
                assert_eq!(video["width"].as_u64(), Some(FB_W as u64));
                assert_eq!(video["height"].as_u64(), Some(FB_H as u64));
                if ext == "mp4" {
                    assert_eq!(video["codec_name"].as_str(), Some("h264"));
                    assert_eq!(
                        video["nb_frames"].as_str(),
                        Some(AV_SYNTH_POLLS.to_string().as_str())
                    );
                    assert_eq!(audio["codec_name"].as_str(), Some("aac"));
                } else {
                    assert_eq!(video["codec_name"].as_str(), Some("vp9"));
                    assert_eq!(audio["codec_name"].as_str(), Some("opus"));
                }
                assert_eq!(audio["sample_rate"].as_str(), Some("48000"));
                assert_eq!(audio["channels"].as_u64(), Some(2));
            }
        }
    }

    #[test]
    fn flight_recorder_video_handles_silent_guest_and_mid_dma_retime() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = OfflineVideoConfig::from_output_path(tmp.path().join("silent.mp4"), TvType::Ntsc)
            .unwrap();

        // 1. Silent guest (zero AI DMAs) still emits exact-duration digital silence.
        let silent_opts = SynthGuestOptions {
            silent: true,
            ..Default::default()
        };
        let silent_bundle = record_av_bundle(None, silent_opts);
        let silent_timeline =
            replay_av_bundle_to_timeline(&silent_bundle, &cfg, silent_opts).unwrap();
        assert_eq!(silent_timeline.fields.len(), AV_SYNTH_POLLS as usize);
        assert!(silent_timeline.audio_segments.is_empty());
        let silent_pcm = silent_timeline.render_synchronized_pcm(48_000).unwrap();
        assert!(!silent_pcm.is_empty());
        assert!(silent_pcm.iter().all(|&s| s == 0));

        // 2. Mid-DMA `osAiSetFrequency` retiming matches fabric byte rounding
        //    so a double-buffered queued successor starts contiguously with zero gap.
        let retime_opts = SynthGuestOptions {
            retime_mid_dma: true,
            double_buffer_ai: true,
            ..Default::default()
        };
        let retime_bundle = record_av_bundle(None, retime_opts);
        let t1 = replay_av_bundle_to_timeline(&retime_bundle, &cfg, retime_opts).unwrap();
        let t2 = replay_av_bundle_to_timeline(&retime_bundle, &cfg, retime_opts).unwrap();
        let retimed_idx = t1
            .audio_segments
            .iter()
            .rposition(|s| s.retimed)
            .expect("expected mid-DMA osAiSetFrequency to mark an active segment retimed");
        let next_seg = t1
            .audio_segments
            .get(retimed_idx + 1)
            .expect("double-buffered retime test must have a queued successor DMA");
        assert_eq!(
            next_seg.dma_id.get(),
            t1.audio_segments[retimed_idx].dma_id.get() + 1,
            "successor must be the immediately queued AI DMA"
        );
        assert_eq!(
            t1.audio_segments[retimed_idx].end_cycle(),
            next_seg.started_at.get(),
            "retimed tail end cycle must match DeviceFabric's queued successor start"
        );
        assert_eq!(
            t1.render_synchronized_pcm(48_000).unwrap(),
            t2.render_synchronized_pcm(48_000).unwrap()
        );
    }

    #[test]
    fn flight_recorder_video_normalizes_odd_height_resolution_and_rejects_variable_period() {
        let f0 = CapturedVideoField::from_rgba(
            0,
            EmulatedInstant::new(1_562_500),
            320,
            237, // odd active VI height
            false,
            vec![0x80; 320 * 237 * 4],
        );
        let f1 = CapturedVideoField::from_rgba(
            1,
            EmulatedInstant::new(3_125_000),
            320,
            240,
            false,
            vec![0x40; 320 * 240 * 4],
        );
        let timeline =
            OfflineCaptureTimeline::build(TvType::Ntsc, vec![f0, f1], Vec::new(), Vec::new())
                .unwrap();
        assert_eq!(timeline.output_width, 320);
        assert_eq!(timeline.output_height, 240);
        assert_eq!(timeline.fps, RationalFps::new(60, 1));

        let mut normalized = Vec::new();
        timeline.normalize_field_rgba(&timeline.fields[0], &mut normalized);
        assert_eq!(normalized.len(), 320 * 240 * 4);
        assert_eq!(&normalized[0..4], &[0, 0, 0, 255]);
        let active_start = 320 * 4;
        assert_eq!(&normalized[active_start..active_start + 4], &[0x80; 4]);

        let odd_only = OfflineCaptureTimeline::build(
            TvType::Ntsc,
            vec![timeline.fields[0].clone()],
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(odd_only.output_width, 320);
        assert_eq!(odd_only.output_height, 238);

        // M2 regression: variable VI field period must fail loudly rather than drift A/V.
        let mut f2_shifted = timeline.fields[1].clone();
        f2_shifted.field_index = 2;
        f2_shifted.retrace_at = EmulatedInstant::new(3_125_000 + 1_875_000); // PAL shift
        let err = OfflineCaptureTimeline::build(
            TvType::Ntsc,
            vec![
                timeline.fields[0].clone(),
                timeline.fields[1].clone(),
                f2_shifted,
            ],
            Vec::new(),
            Vec::new(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            OfflineVideoError::VariableFieldPeriod {
                field_index: 2,
                expected_cycles: 1_562_500,
                actual_cycles: 1_875_000,
            }
        ));
    }

    #[test]
    fn flight_recorder_video_rejects_digest_change_budget_and_missing_ffmpeg_loudly() {
        let _forks = crate::hold_test_forks();
        let tmp = tempfile::tempdir().unwrap();
        let silent_opts = SynthGuestOptions {
            silent: true,
            ..Default::default()
        };

        // 1. Unsupported container extensions fail loudly.
        for bad in ["out.avi", "out.mkv", "out"] {
            let err = VideoContainer::from_output_path(Path::new(bad)).unwrap_err();
            assert!(matches!(
                err,
                OfflineVideoError::UnsupportedContainer { .. }
            ));
        }
        assert_eq!(
            VideoContainer::from_output_path(Path::new("CLIP.MP4")).unwrap(),
            VideoContainer::Mp4
        );
        assert_eq!(
            VideoContainer::from_output_path(Path::new("clip.WebM")).unwrap(),
            VideoContainer::Webm
        );

        // 2. Empty timeline fails loudly.
        assert!(matches!(
            OfflineCaptureTimeline::build(TvType::Ntsc, Vec::new(), Vec::new(), Vec::new()),
            Err(OfflineVideoError::NoVideoFrames)
        ));

        // 3. Corrupted state digest fails loudly during replay.
        let mut tampered = record_av_bundle(None, silent_opts);
        tampered.state_digests[2].digest_sha256_hex = "0".repeat(64);
        let cfg =
            OfflineVideoConfig::from_output_path(tmp.path().join("bad.mp4"), TvType::Ntsc).unwrap();
        let err = replay_av_bundle_to_timeline(&tampered, &cfg, silent_opts).unwrap_err();
        assert!(matches!(
            err,
            OfflineVideoError::StateDigestMismatch {
                poll_ordinal: 2,
                ..
            }
        ));

        // 4. Unverified digest checkpoint past the end of replay fails loudly.
        let mut extra_cp = record_av_bundle(None, silent_opts);
        extra_cp.state_digests.push(DigestCheckpoint {
            poll_ordinal: AV_SYNTH_POLLS + 5,
            digest_sha256_hex: "f".repeat(64),
        });
        let err = replay_av_bundle_to_timeline(&extra_cp, &cfg, silent_opts).unwrap_err();
        assert!(matches!(
            err,
            OfflineVideoError::UnverifiedStateDigest { poll_ordinal }
                if poll_ordinal == AV_SYNTH_POLLS + 5
        ));

        // 5. Unapplied simulation change past the end of replay fails loudly (m1).
        let mut extra_change = record_av_bundle(None, silent_opts);
        extra_change
            .simulation_changes
            .push(OrdinalStampedSimulationChange {
                poll_ordinal: AV_SYNTH_POLLS + 9,
                setting_key: "camera".to_owned(),
                value_repr: "widescreen".to_owned(),
            });
        let err = replay_av_bundle_to_timeline(&extra_change, &cfg, silent_opts).unwrap_err();
        assert!(matches!(
            err,
            OfflineVideoError::UnappliedSimulationChange { poll_ordinal, .. }
                if poll_ordinal == AV_SYNTH_POLLS + 9
        ));

        // 6. RGBA memory cap fails loudly rather than growing unbounded (M3).
        let ok_bundle = record_av_bundle(None, silent_opts);
        let mut tiny_budget_cfg = cfg.clone();
        tiny_budget_cfg.max_buffered_rgba_bytes = FB_W * FB_H * 4 * 2; // room for 2 frames only
        let err =
            replay_av_bundle_to_timeline(&ok_bundle, &tiny_budget_cfg, silent_opts).unwrap_err();
        assert!(matches!(
            err,
            OfflineVideoError::FrameBufferMemoryLimitExceeded {
                frames_captured: 2,
                ..
            }
        ));

        // 7. Missing ffmpeg binary fails loudly with FfmpegNotFound.
        let timeline = OfflineCaptureTimeline::build(
            TvType::Ntsc,
            vec![CapturedVideoField::from_rgba(
                0,
                EmulatedInstant::new(1_562_500),
                16,
                16,
                false,
                vec![255; 16 * 16 * 4],
            )],
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let mut missing_cfg =
            OfflineVideoConfig::from_output_path(tmp.path().join("missing.mp4"), TvType::Ntsc)
                .unwrap();
        missing_cfg.ffmpeg_bin = tmp.path().join("definitely-not-a-real-ffmpeg-binary");
        let err = encode_timeline_with_ffmpeg(&timeline, &missing_cfg).unwrap_err();
        assert!(matches!(err, OfflineVideoError::FfmpegNotFound { .. }));
    }

    #[test]
    fn flight_recorder_video_ffmpeg_argv_enforces_bitexact_deterministic_flags() {
        let mp4_args = build_ffmpeg_args(
            VideoContainer::Mp4,
            320,
            240,
            RationalFps::new(60, 1),
            48_000,
            Path::new("/tmp/a:1.wav"),
            Path::new("/tmp/out:1.mp4"),
        );
        assert!(mp4_args.contains(&OsString::from("+bitexact")));
        assert!(mp4_args.contains(&OsString::from("libx264")));
        assert!(mp4_args.contains(&OsString::from("threads=1:deterministic=1")));
        assert!(mp4_args.contains(&OsString::from("aac")));
        assert!(mp4_args.contains(&OsString::from("+faststart")));
        assert!(mp4_args.contains(&OsString::from("file:/tmp/a:1.wav")));
        assert!(mp4_args.contains(&OsString::from("file:/tmp/out:1.mp4")));

        let webm_args = build_ffmpeg_args(
            VideoContainer::Webm,
            320,
            240,
            RationalFps::new(50, 1),
            48_000,
            Path::new("/tmp/a.wav"),
            Path::new("/tmp/out.webm"),
        );
        assert!(webm_args.contains(&OsString::from("+bitexact")));
        assert!(webm_args.contains(&OsString::from("libvpx-vp9")));
        assert!(webm_args.contains(&OsString::from("-row-mt")));
        assert!(webm_args.contains(&OsString::from("libopus")));
    }

    #[test]
    fn flight_recorder_video_validates_manifest_save_snapshot_and_sim_change_parsing() {
        assert_eq!(parse_manifest_tv_type("NTSC").unwrap(), TvType::Ntsc);
        assert_eq!(parse_manifest_tv_type("pal").unwrap(), TvType::Pal);
        assert_eq!(parse_manifest_tv_type("Mpal").unwrap(), TvType::Mpal);
        assert!(matches!(
            parse_manifest_tv_type("secam"),
            Err(OfflineVideoError::UnsupportedTvType(_))
        ));

        let manifest = FlightManifest {
            title_id: "demo".to_owned(),
            normalized_rom_sha256: "a".repeat(64),
            boot_context_sha256: Some("b".repeat(64)),
            save_type: "sram-32k".to_owned(),
            tv_type: "ntsc".to_owned(),
        };
        assert!(validate_bundle_against_linked_title(
            &manifest,
            &"a".repeat(64),
            TvType::Ntsc,
            Some(SaveType::SramBanked),
            Some(&"b".repeat(64)),
        )
        .is_ok());
        assert!(matches!(
            validate_bundle_against_linked_title(
                &manifest,
                &"a".repeat(64),
                TvType::Ntsc,
                Some(SaveType::SramBanked),
                None,
            ),
            Err(OfflineVideoError::BootContextUnavailable { .. })
        ));
        assert!(matches!(
            validate_bundle_against_linked_title(
                &manifest,
                &"a".repeat(64),
                TvType::Ntsc,
                Some(SaveType::Eeprom4k),
                Some(&"b".repeat(64)),
            ),
            Err(OfflineVideoError::SaveTypeMismatch { .. })
        ));

        // Save snapshot length enforcement & isolated in-memory seeding.
        assert!(build_offline_save_storage(None, None).unwrap().is_none());
        assert!(matches!(
            build_offline_save_storage(None, Some(&[1, 2, 3, 4])),
            Err(OfflineVideoError::UnexpectedBootSave { actual: 4 })
        ));
        assert!(matches!(
            build_offline_save_storage(Some(SaveType::Eeprom4k), Some(&[0xAA; 16])),
            Err(OfflineVideoError::BootSaveLengthMismatch {
                expected: 512,
                actual: 16
            })
        ));
        let seed = vec![0x5Au8; SaveType::Eeprom4k.byte_len()];
        let mut storage = build_offline_save_storage(Some(SaveType::Eeprom4k), Some(&seed))
            .unwrap()
            .expect("in-memory save storage");
        let mut readback = vec![0u8; SaveType::Eeprom4k.byte_len()];
        storage.read_into(0, &mut readback);
        assert_eq!(readback, seed);

        // Typed simulation setting change parsing.
        assert_eq!(
            parse_simulation_setting_value("flag", fn64_ui::SettingKind::Bool, "true").unwrap(),
            fn64_ui::SettingValue::Bool(true)
        );
        assert!(matches!(
            parse_simulation_setting_value("flag", fn64_ui::SettingKind::Bool, "maybe"),
            Err(OfflineVideoError::InvalidSimulationChange { .. })
        ));
        let cam_kind = fn64_ui::SettingKind::Enum {
            variants: &[
                ("original", "Original 4:3"),
                ("widescreen", "Widescreen 16:9"),
                ("ultrawide", "Ultrawide 21:9"),
            ],
        };
        assert_eq!(
            parse_simulation_setting_value("camera", cam_kind, "widescreen").unwrap(),
            fn64_ui::SettingValue::Enum("widescreen".to_owned())
        );
        assert!(matches!(
            parse_simulation_setting_value("camera", cam_kind, "4:3-bogus"),
            Err(OfflineVideoError::InvalidSimulationChange { .. })
        ));
        let int_kind = fn64_ui::SettingKind::IntRange {
            min: 0,
            max: 100,
            suffix: "",
        };
        assert_eq!(
            parse_simulation_setting_value("lod", int_kind, "42").unwrap(),
            fn64_ui::SettingValue::Int(42)
        );
        assert!(matches!(
            parse_simulation_setting_value("lod", int_kind, "101"),
            Err(OfflineVideoError::InvalidSimulationChange { .. })
        ));
    }
}
