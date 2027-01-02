//! `fn64-audio`: the audio backend seam, per `docs/DECOUPLING.md`'s crate
//! plan ("**fn64-audio** — the `AudioBackend` trait (consume AI samples →
//! host stream) + a cpal backend + the RSPRecomp'd-ucode path behind it.
//! Symmetric with fn64-render.").
//!
//! ## What this crate is
//!
//! Mirrors `fn64-render`'s split exactly:
//! - `AudioBackend` is the ONE trait boundary the runtime hands AI (Audio
//!   Interface) DMA sample buffers to. No backend-specific type escapes it.
//! - This crate defines the trait plus one real backend (`CpalBackend`,
//!   feeding a live cpal output stream from a ring buffer). No game-derived
//!   code lives here, matching the workspace's "no game content ships in
//!   this repo" rule.
//!
//! ## Two very different halves, on purpose
//!
//! N64 audio is produced by an **RSP microcode program** (the "audio
//! ucode") that the CPU hands a task to; the ucode reads voice/envelope/
//! ADPCM data out of rdram and writes finished PCM samples into an AI DMA
//! buffer, which the VI/AI hardware then streams to the DAC. That is two
//! separable jobs:
//!
//! 1. **Ucode DECODE/EXECUTION** — [`rsp`] is fn64's clean-room,
//!    manual-complete scalar/vector RSP interpreter and is the accuracy
//!    authority for live audio microcode. [`hle`] is the family-neutral
//!    command-list substrate for a separately admitted optimized path.
//!    Family-specific HLE execution remains loud until its RDRAM/DMEM output
//!    matches that LLE authority; no convenient opcode table is guessed from
//!    a task header.
//! 2. **Sample DELIVERY** — once *some* source (a real ucode interpreter
//!    later, a test fixture today) has produced a buffer of finished PCM
//!    samples, getting those samples to the host's actual sound card. This
//!    is ordinary buffer/ring-buffer plumbing with no game-derived logic in
//!    it at all — **this half is real**, implemented against `cpal`
//!    (portable Rust audio I/O, same tier of dependency as this crate's
//!    sibling `fn64-render-rt64` takes on RT64 for its half of the render
//!    seam).
//!
//! `AudioBackend` models half 2. The older [`UcodeExecutor`] callback remains
//! only as a compatibility-shaped loud boundary; it is not the live LLE task
//! path and its immutable-RDRAM/returned-PCM shape is not suitable for HLE.
#![forbid(unsafe_code)]

pub mod audio_pack;
pub mod characterize;
pub mod compact_abi;
pub mod compact_dsp_abi;
pub mod compact_memory_abi;
mod diag_env;
pub mod hle;
// The former ucode-phase commit candidate compared a reduced visible-state
// projection and accepted an independently supplied LLE result. Keep its
// crate-private characterization available to `whole_task`, but expose no
// activation surface until a paired lane seals complete RSP architectural
// state from one snapshot.
#[allow(dead_code)]
pub(crate) mod hle_commit;
pub use hle_commit::{AudioTaskStepTotals, PrepareUcodeCommitError};
pub mod hle_effects;
pub mod hle_executor;
pub mod hle_lle;
pub mod hle_memory;
pub mod hle_outcome;
pub mod hle_rspboot;
pub mod hle_snapshot;
pub mod hle_transaction;
mod rate_control;
pub mod rsp;
pub mod standard_abi;
pub mod task_capture;
mod time_splice;
mod units;
pub mod voice;
pub mod whole_task;

pub use audio_pack::{
    decode_audio_bytes, decode_flac, decode_ogg_vorbis, decode_wav, resample_stereo_to_host,
    AudioFormat, AudioPackConfig, AudioPackEntry, AudioPackError, AudioPackIndex, AudioPackLoader,
    AudioPackManifest, AudioPackTrackMetadata, AudioTrackId, AudioTrackRequest, DecodedAudioTrack,
    PreparedMusicTrack, AUDIO_PACK_MANIFEST_SCHEMA_V1,
};
pub use rate_control::AudioLatencyPreset;
pub use units::{
    ChannelCount, GuestDmaByteCount, GuestPcm16, GuestSampleRateHz, GuestSampleSlotCount,
    HostFrameCount, HostSampleRateHz, HostSampleSlotCount,
};

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Stream, StreamConfig};
use crossbeam_queue::ArrayQueue;
use fn64_runtime::device::AiSamplePeriod;

/// Errors an `AudioBackend` call can surface. Every variant is loud/named
/// (mirroring `fn64_render::RenderError`'s "no silent black frame" rule,
/// applied here as "no silent dropped/garbled audio") — there is no
/// `AudioError::Other(String)` catch-all.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// `queue_samples`/`frames_remaining`/`set_frequency` was called before
    /// `create`, or after the backend's stream died.
    #[error("audio backend not ready: {0}")]
    NotReady(&'static str),
    /// The backend's own internal failure (device open failed, stream
    /// build/play failed, etc). Adapters map their own detailed error into
    /// this with a short static tag, mirroring
    /// `RenderError::Backend { backend, reason }`.
    #[error("{backend} backend error: {reason}")]
    Backend {
        backend: &'static str,
        reason: String,
    },
}

/// Backend configuration for `AudioBackend::create`. Deliberately minimal —
/// mirrors `fn64_render::RenderConfig`'s "only what every backend needs to
/// agree on" stance. `channels` is 2 (stereo) for every real N64 title's AI
/// output per the public libultra manual's documented `osAiSetFrequency`/
/// AI DMA contract; kept explicit here rather than hardcoded so a future
/// mono test fixture backend isn't forced to lie about it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    pub sample_rate_hz: GuestSampleRateHz,
    pub channels: ChannelCount,
}

impl AudioConfig {
    pub fn new(sample_rate_hz: u32, channels: u16) -> Self {
        AudioConfig {
            sample_rate_hz: GuestSampleRateHz::new(sample_rate_hz),
            channels: ChannelCount::new(channels),
        }
    }
}

/// Cumulative host-stream delivery counters. `underrun_sample_slots` counts
/// every interleaved output slot filled with host-inserted silence;
/// `contention_sample_slots` identifies the subset for which the realtime
/// callback could not inspect the producer ring because its lock was busy.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioStreamHealth {
    /// Requested output frames per million nominal frames on the last DMA.
    pub last_correction_ppm: Option<u32>,
    /// Actual time added and removed by producer-side splices.
    pub inserted_ns: u64,
    pub removed_ns: u64,
    pub callbacks: u64,
    pub requested_sample_slots: HostSampleSlotCount,
    pub underrun_sample_slots: HostSampleSlotCount,
    pub contention_sample_slots: HostSampleSlotCount,
    pub dropped_sample_slots: HostSampleSlotCount,
    pub late_callbacks: u64,
    pub max_callback_gap_us: u64,
}

/// Host-side work active when the realtime audio callback began.
///
/// This is diagnostic ownership telemetry, not an N64 device state and never
/// feeds the executor, AI, VI, or any guest-visible clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostExecutionPhase {
    #[default]
    Waiting,
    GuestStep,
    DeviceAdvance,
    ViScanout,
    WindowPresent,
}

impl HostExecutionPhase {
    const fn encode(self) -> u8 {
        match self {
            Self::Waiting => 0,
            Self::GuestStep => 1,
            Self::DeviceAdvance => 2,
            Self::ViScanout => 3,
            Self::WindowPresent => 4,
        }
    }

    fn decode(value: u8) -> Self {
        match value {
            0 => Self::Waiting,
            1 => Self::GuestStep,
            2 => Self::DeviceAdvance,
            3 => Self::ViScanout,
            4 => Self::WindowPresent,
            other => panic!("invalid host execution phase encoding {other}"),
        }
    }
}

/// Why one host callback inserted silence into the output stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioUnderrunReason {
    RingEmpty,
    RingShort,
    ProducerContention,
}

/// One content-free realtime callback observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioUnderrunObservation {
    pub sequence: u64,
    pub callback_at: std::time::Instant,
    pub reason: AudioUnderrunReason,
    pub requested_sample_slots: HostSampleSlotCount,
    pub delivered_sample_slots: HostSampleSlotCount,
    /// `None` means producer contention prevented an honest ring inspection.
    pub ring_sample_slots_before: Option<HostSampleSlotCount>,
    pub phase: HostExecutionPhase,
}

/// Content-free host-buffer evidence used to join producer admission to
/// callback geometry without exposing PCM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioBufferObservation {
    DmaQueued {
        sequence: u64,
        dma_id: fn64_runtime::AiDmaId,
        queued_at: std::time::Instant,
        resampled_sample_slots: HostSampleSlotCount,
        ring_sample_slots_after: HostSampleSlotCount,
        host_sample_rate_hz: HostSampleRateHz,
        channels: ChannelCount,
    },
    CallbackGeometry {
        sequence: u64,
        callback_at: std::time::Instant,
        requested_sample_slots: HostSampleSlotCount,
    },
}

const BUFFER_OBSERVATION_CAPACITY: usize = 256;

#[derive(Debug)]
struct AudioBufferProbeShared {
    next_sequence: AtomicU64,
    lost: AtomicU64,
    last_callback_slots: AtomicU64,
    observations: Mutex<VecDeque<AudioBufferObservation>>,
}

/// Opt-in bounded producer/callback geometry transport. Queue-side producers
/// may take its lock; the realtime callback only tries it and accounts loss.
#[derive(Clone, Debug)]
pub struct AudioBufferProbe(Arc<AudioBufferProbeShared>);

impl Default for AudioBufferProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBufferProbe {
    pub fn new() -> Self {
        Self(Arc::new(AudioBufferProbeShared {
            next_sequence: AtomicU64::new(1),
            lost: AtomicU64::new(0),
            last_callback_slots: AtomicU64::new(u64::MAX),
            observations: Mutex::new(VecDeque::with_capacity(BUFFER_OBSERVATION_CAPACITY)),
        }))
    }

    pub fn drain(&self, output: &mut Vec<AudioBufferObservation>) -> u64 {
        let mut observations = self
            .0
            .observations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        output.extend(observations.drain(..));
        self.0.lost.swap(0, Ordering::AcqRel)
    }

    fn next_sequence(&self) -> u64 {
        let sequence = self.0.next_sequence.fetch_add(1, Ordering::Relaxed);
        assert_ne!(
            sequence,
            u64::MAX,
            "audio buffer observation sequence overflow"
        );
        sequence
    }

    fn record_dma_queued(
        &self,
        dma_id: fn64_runtime::AiDmaId,
        queued_at: std::time::Instant,
        resampled_sample_slots: usize,
        ring_sample_slots_after: usize,
        host_sample_rate_hz: HostSampleRateHz,
        channels: ChannelCount,
    ) {
        let mut observations = self
            .0
            .observations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if observations.len() == BUFFER_OBSERVATION_CAPACITY {
            self.0.lost.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // Interleaving closed: a callback and DMA producer may both be ready
        // to publish, but the one acquiring this queue second must not retain
        // an earlier sequence than the record already appended by the first.
        let sequence = self.next_sequence();
        observations.push_back(AudioBufferObservation::DmaQueued {
            sequence,
            dma_id,
            queued_at,
            resampled_sample_slots: HostSampleSlotCount::new(resampled_sample_slots as u64),
            ring_sample_slots_after: HostSampleSlotCount::new(ring_sample_slots_after as u64),
            host_sample_rate_hz,
            channels,
        });
    }

    fn record_callback_geometry(&self, callback_at: std::time::Instant, requested_slots: usize) {
        let requested_slots = requested_slots as u64;
        if self
            .0
            .last_callback_slots
            .swap(requested_slots, Ordering::Relaxed)
            == requested_slots
        {
            return;
        }
        let retain = |mut observations: MutexGuard<'_, VecDeque<AudioBufferObservation>>| {
            if observations.len() == BUFFER_OBSERVATION_CAPACITY {
                self.0.lost.fetch_add(1, Ordering::Relaxed);
            } else {
                // Sequence allocation stays under the same queue lock as the
                // append; see `record_dma_queued`'s cross-producer invariant.
                let sequence = self.next_sequence();
                observations.push_back(AudioBufferObservation::CallbackGeometry {
                    sequence,
                    callback_at,
                    requested_sample_slots: HostSampleSlotCount::new(requested_slots),
                });
            }
        };
        match self.0.observations.try_lock() {
            Ok(observations) => retain(observations),
            Err(TryLockError::Poisoned(error)) => retain(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                self.0.lost.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

const UNDERRUN_OBSERVATION_CAPACITY: usize = 64;

#[derive(Debug)]
struct HostExecutionProbeShared {
    phase: AtomicU8,
    next_sequence: AtomicU64,
    lost: AtomicU64,
    observations: Mutex<VecDeque<AudioUnderrunObservation>>,
}

/// Shared host-activity and underrun probe for the emulation and audio threads.
///
/// The callback producer never allocates or waits: it uses a bounded,
/// preallocated queue behind `try_lock`. The emulation-side consumer must drain
/// regularly; a busy or full queue increments an explicit loss count instead
/// of blocking the device callback or overwriting an unread observation.
#[derive(Clone, Debug)]
pub struct HostExecutionProbe(Arc<HostExecutionProbeShared>);

impl Default for HostExecutionProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl HostExecutionProbe {
    pub fn new() -> Self {
        Self(Arc::new(HostExecutionProbeShared {
            phase: AtomicU8::new(HostExecutionPhase::Waiting.encode()),
            next_sequence: AtomicU64::new(1),
            lost: AtomicU64::new(0),
            observations: Mutex::new(VecDeque::with_capacity(UNDERRUN_OBSERVATION_CAPACITY)),
        }))
    }

    /// Replace the current host activity and return the prior value so a
    /// higher layer can restore nested phases with a move-only guard.
    pub fn set_phase(&self, phase: HostExecutionPhase) -> HostExecutionPhase {
        HostExecutionPhase::decode(self.0.phase.swap(phase.encode(), Ordering::AcqRel))
    }

    pub fn phase(&self) -> HostExecutionPhase {
        HostExecutionPhase::decode(self.0.phase.load(Ordering::Acquire))
    }

    /// Drain every retained observation and return the number dropped since
    /// the preceding drain. Appending to `output` may allocate on this
    /// consumer thread; the realtime producer remains allocation-free.
    pub fn drain_underrun_observations(&self, output: &mut Vec<AudioUnderrunObservation>) -> u64 {
        let mut observations = self
            .0
            .observations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        output.extend(observations.drain(..));
        self.0.lost.swap(0, Ordering::AcqRel)
    }

    fn record_underrun(
        &self,
        callback_at: std::time::Instant,
        outcome: DrainOutcome,
        phase: HostExecutionPhase,
    ) {
        let Some(reason) = outcome.underrun_reason else {
            return;
        };
        let retain = |mut observations: MutexGuard<'_, VecDeque<AudioUnderrunObservation>>| {
            // Allocate the sequence while holding the publication lock. Two
            // overlapping host callbacks can sample wall time in one order
            // and reach this point in the other; the sequence names retained
            // publication order, while callback_at retains occurrence time.
            let sequence = self.0.next_sequence.fetch_add(1, Ordering::Relaxed);
            assert_ne!(
                sequence,
                u64::MAX,
                "audio underrun observation sequence overflow"
            );
            if observations.len() == UNDERRUN_OBSERVATION_CAPACITY {
                self.0.lost.fetch_add(1, Ordering::Relaxed);
            } else {
                observations.push_back(AudioUnderrunObservation {
                    sequence,
                    callback_at,
                    reason,
                    requested_sample_slots: HostSampleSlotCount::new(
                        outcome.requested_sample_slots as u64,
                    ),
                    delivered_sample_slots: HostSampleSlotCount::new(
                        outcome.delivered_sample_slots as u64,
                    ),
                    ring_sample_slots_before: outcome
                        .ring_sample_slots_before
                        .map(|value| HostSampleSlotCount::new(value as u64)),
                    phase,
                });
            }
        };
        match self.0.observations.try_lock() {
            Ok(observations) => retain(observations),
            Err(TryLockError::Poisoned(error)) => retain(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                // Exact interleaving: the emulation thread may be draining
                // while the realtime callback reports an underrun. The
                // callback never waits behind that consumer; it accounts one
                // explicit telemetry loss and returns to the audio device.
                let sequence = self.0.next_sequence.fetch_add(1, Ordering::Relaxed);
                assert_ne!(
                    sequence,
                    u64::MAX,
                    "audio underrun observation sequence overflow"
                );
                self.0.lost.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Host-stream startup boundaries for the first active hardware AI DMA.
/// These are presentation observations only; none feeds guest device time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioStreamStartLandmark {
    pub dma_id: fn64_runtime::AiDmaId,
    pub payload_queued_at: std::time::Instant,
    pub dma_started_at: fn64_runtime::EmulatedInstant,
    /// Return from the one real host `Stream::play` call. With explicit host
    /// preactivation this may precede both payload queueing and guest DMA
    /// start; it is not the guest-authorized delivery boundary.
    pub play_returned_at: std::time::Instant,
    /// Host time sampled immediately before the Release that permits the
    /// realtime callback to consume guest PCM.
    pub delivery_activated_at: std::time::Instant,
    pub first_callback_at: Option<std::time::Instant>,
}

/// One opt-in PCM landmark observed on both sides of host delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioSyncLandmark {
    pub dma_id: fn64_runtime::AiDmaId,
    pub guest_frame_offset: u64,
    pub dma_started_at: Option<fn64_runtime::Cycles>,
    pub start_dacrate: Option<u32>,
    pub predicted_playback_at: Option<std::time::Instant>,
    /// Host-audio continuity generation at the callback that contained the
    /// selected output sample. A later generation invalidates the cue.
    pub continuity_generation: Option<u64>,
    pub dropped_before_playback: bool,
    pub retimed_after_start: bool,
}

/// A correlation point between the deterministic emulated AI timeline and
/// the host audio device's predicted playback timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPresentationAnchor {
    pub dma_id: fn64_runtime::AiDmaId,
    pub emulated_at: fn64_runtime::EmulatedInstant,
    pub predicted_playback_at: std::time::Instant,
    pub continuity_generation: u64,
}

/// Current validity generation for host-audio presentation timing, together
/// with an anchor only when both the emulated start and host playback marker
/// belong to that generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPresentationState {
    pub continuity_generation: u64,
    pub anchor: Option<AudioPresentationAnchor>,
}

/// A host audio backend: consumes finished PCM sample buffers (the output
/// of an AI DMA / audio-ucode run, already decoded to interleaved i16 by
/// whatever produced them) and delivers them to a real output stream.
///
/// Mirrors `fn64_render::RenderBackend`'s shape one-for-one:
/// `create`/lifecycle, a per-buffer submit method, and a self-report of
/// backend capability. Every method takes exactly the data it needs and
/// returns a plain `Result` — no callback into the runtime.
pub trait AudioBackend {
    /// Initialize the backend (device/stream) for `cfg.sample_rate_hz`
    /// Hz, `cfg.channels` channels. Must be called before `queue_samples`.
    fn create(&mut self, cfg: &AudioConfig) -> Result<(), AudioError>;

    /// Enqueue one buffer of already-decoded interleaved PCM samples (i16,
    /// matching the N64 AI DMA's own sample format) for playback. Mirrors
    /// `RenderBackend::process_task` taking a raw byte slice: this crate
    /// does not interpret *how* `pcm` was produced (live RSP task output,
    /// silence, or a test tone). Live execution is owned by fn64's task
    /// dispatcher and RSP interpreter, not this delivery trait. `GuestPcm16`
    /// proves the buffer contains complete frames and carries its channel
    /// count across the trait-object seam.
    fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError>;

    /// Queue PCM captured for one accepted hardware FIFO entry. Backends that
    /// do not observe device timing retain the ordinary sample-only path.
    fn queue_dma(
        &mut self,
        id: fn64_runtime::AiDmaId,
        pcm: GuestPcm16<'_>,
    ) -> Result<(), AudioError> {
        let _ = id;
        self.queue_samples(pcm)
    }

    /// Deliver `guest_frames` of host-side digital silence covering emulated
    /// time during which the guest's AI hardware FIFO is idle (empty/disabled)
    /// after host playback has started. Keeps the host output stream fed and
    /// synchronized across intentional guest silence (e.g. scene/level loads)
    /// without altering guest AI registers or DMA timing.
    fn queue_idle_silence(&mut self, guest_frames: usize) -> Result<(), AudioError> {
        let _ = guest_frames;
        Ok(())
    }

    /// Observe the exact guest cycle at which an accepted FIFO entry became
    /// the active DAC transfer. Submission and start are deliberately split.
    fn notify_dma_started(&mut self, start: fn64_runtime::AiDmaStart) -> Result<(), AudioError> {
        let _ = start;
        Ok(())
    }

    fn notify_dma_retimed(&mut self, id: fn64_runtime::AiDmaId) {
        let _ = id;
    }

    /// The guest timeline jumped, as a loaded save state makes it: discard PCM
    /// queued from the old one and accept DMA identities from any start. The
    /// caller then queues the DMAs in flight on the new timeline again.
    fn restart_timeline(&mut self) {}

    fn sync_landmark(&self) -> Option<AudioSyncLandmark> {
        None
    }

    /// Current host-presentation continuity state. This never advances AI,
    /// the executor, or any other guest-visible clock. A supported backend
    /// returns `Some` even while its current generation has no complete
    /// anchor, allowing diagnostics to reject an older correlation
    /// immediately.
    fn presentation_state(&self) -> Option<AudioPresentationState> {
        None
    }

    fn stream_start_landmark(&self) -> Option<AudioStreamStartLandmark> {
        None
    }

    /// How many queued sample FRAMES (one frame = one sample per channel,
    /// matching libultra's own "sample" vs "frame" usage in
    /// `osAiSetNextBuffer`'s documented semantics) have not yet been
    /// consumed by the host stream. This is host-delivery telemetry and a
    /// capacity signal; it is not an emulated AI register. Guest-visible
    /// DMA progress comes from
    /// [`current_dma_bytes_remaining`](Self::current_dma_bytes_remaining).
    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError>;

    /// Change the output sample rate at runtime, matching real hardware's
    /// `osAiSetFrequency` being callable mid-game (title music vs SFX often
    /// run the AI at different rates). Infallible by design, mirroring
    /// `RenderBackend::resize`: a backend that cannot honor a rate change
    /// should surface that at the next `queue_samples` call via
    /// `AudioError`, not here.
    fn set_frequency(&mut self, sample_rate_hz: GuestSampleRateHz);

    /// Change the producer rate without discarding the fractional rate
    /// selected by `video_clock / (AI_DACRATE + 1)`. Existing backends retain
    /// their whole-Hz behavior through this compatibility default.
    fn set_sample_period(&mut self, period: AiSamplePeriod) {
        self.set_frequency(GuestSampleRateHz::new(period.floor_hz()));
    }

    /// The host stream's actual rate, when the backend knows it. This is
    /// telemetry for proving guest/device conversion, not an AI-register
    /// input. Default `None` keeps existing/fake backends contract-compatible.
    fn stream_rate_hz(&self) -> Option<HostSampleRateHz> {
        None
    }

    /// Bytes remaining in the N64 AI DMA currently at the head of the
    /// playback queue. This is deliberately distinct from
    /// [`frames_remaining`](Self::frames_remaining): host-side prebuffering
    /// is not visible in the hardware `AI_LEN` register.
    fn current_dma_bytes_remaining(&self) -> Option<GuestDmaByteCount> {
        None
    }

    /// Cumulative realtime delivery health when the backend owns a callback
    /// stream. Fake/headless backends return `None` by default.
    fn stream_health(&self) -> Option<AudioStreamHealth> {
        None
    }

    /// Replace the host activity sampled by an attached realtime diagnostic
    /// probe. Backends without that probe remain explicit through `None`.
    fn set_host_execution_phase(&self, phase: HostExecutionPhase) -> Option<HostExecutionPhase> {
        let _ = phase;
        None
    }

    fn host_execution_probe_enabled(&self) -> bool {
        false
    }

    /// Drain callback observations without making the realtime callback own
    /// an allocator or a blocking output channel. Returns observations lost
    /// because the bounded transport was full or busy with its consumer.
    fn drain_underrun_observations(&self, output: &mut Vec<AudioUnderrunObservation>) -> u64 {
        let _ = output;
        0
    }

    /// Drain opt-in content-free producer/callback buffer observations.
    /// Returns records lost to bounded capacity or callback-side contention.
    fn drain_buffer_observations(&self, output: &mut Vec<AudioBufferObservation>) -> u64 {
        let _ = output;
        0
    }

    /// Clone the attached buffer probe so terminal host teardown can stop the
    /// callback producer before performing its final drain.
    fn buffer_probe(&self) -> Option<AudioBufferProbe> {
        None
    }

    /// Clone the attached diagnostic transport so terminal host teardown can
    /// stop the callback producer before performing its final drain.
    fn host_execution_probe(&self) -> Option<HostExecutionProbe> {
        None
    }
}

/// Legacy callback shape retained as a loud compatibility boundary.
///
/// Fn64's live audio tasks already execute through the clean-room RSP LLE
/// path. This older interface cannot represent that behavior: real tasks
/// mutate RDRAM and persistent RSP state, and the CPU names PCM later at the
/// AI DMA boundary. New execution code must use the typed task/outcome path
/// rather than implementing this immutable-input/returned-PCM callback.
pub trait UcodeExecutor {
    /// Interpret and run one audio-ucode task's RSP program against
    /// `rdram`, starting at `ucode_addr` (rdram-relative, matching
    /// `fn64_render::OsTask::ucode`'s own convention). A real
    /// This method is unsupported because returning PCM cannot represent the
    /// complete task effect.
    fn execute_task(&mut self, rdram: &[u8], ucode_addr: u32) -> Result<Vec<i16>, AudioError>;
}

/// The loud, named implementation for the unsupported legacy callback.
///
/// It never fabricates silence or impersonates the live task path.
#[derive(Default)]
pub struct LoudStubUcodeExecutor;

impl UcodeExecutor for LoudStubUcodeExecutor {
    fn execute_task(&mut self, _rdram: &[u8], ucode_addr: u32) -> Result<Vec<i16>, AudioError> {
        let reason = format!(
            "legacy audio ucode callback cannot represent mutable RDRAM/RSP task effects; \
             use fn64's live-image LLE task path instead of fabricating output for ucode \
             at rdram offset {ucode_addr:#010x}"
        );
        fn64_runtime::record_unsupported_event(
            fn64_runtime::UnsupportedSubsystem::Audio,
            "audio.ucode-executor.unimplemented",
            reason.clone(),
            None,
            fn64_runtime::UnsupportedDisposition::ReturnedError,
        );
        Err(AudioError::Backend {
            backend: "ucode-executor",
            reason,
        })
    }
}

/// Independent mutex-backed oracle retained only for device-free tests of the
/// historical span and drop-oldest semantics. Production uses the split
/// lock-free transport below; keeping this differently shaped oracle lets its
/// tests catch transport transcription mistakes.
#[cfg(test)]
type SampleRing = Arc<Mutex<OutputRing>>;

#[cfg(test)]
#[derive(Debug)]
struct DmaSpan {
    output_samples_total: usize,
    output_samples_remaining: usize,
    guest_bytes_total: GuestDmaByteCount,
    landmarks: [Option<OutputLandmark>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LandmarkKind {
    Presentation,
    Sync,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutputLandmark {
    kind: LandmarkKind,
    dma_id: fn64_runtime::AiDmaId,
    sample_slots_until: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct OutputLandmarks {
    presentation: Option<(fn64_runtime::AiDmaId, usize)>,
    sync: Option<(fn64_runtime::AiDmaId, usize)>,
}

impl OutputLandmarks {
    fn record(&mut self, kind: LandmarkKind, id: fn64_runtime::AiDmaId, offset: usize) {
        match kind {
            LandmarkKind::Presentation => self.presentation = Some((id, offset)),
            LandmarkKind::Sync => self.sync = Some((id, offset)),
        }
    }

    fn shift(&mut self, slots: isize) {
        for (_, offset) in [&mut self.presentation, &mut self.sync].into_iter().flatten() {
            *offset = offset.saturating_add_signed(slots);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RingPushOutcome {
    dropped_sample_slots: usize,
    dropped_presentation: bool,
    dropped_sync_landmark: Option<fn64_runtime::AiDmaId>,
}

#[cfg(test)]
#[derive(Debug)]
struct OutputRing {
    samples: VecDeque<i16>,
    dmas: VecDeque<DmaSpan>,
    sample_cap: usize,
}

#[cfg(test)]
impl OutputRing {
    fn with_capacity(sample_cap: usize) -> Self {
        OutputRing {
            samples: VecDeque::with_capacity(sample_cap),
            // Every retained DMA owns at least one retained sample, so this
            // worst-case metadata bound cannot be exceeded while samples are
            // capped. Preallocating it keeps producer work inside the shared
            // critical section allocation-free as well.
            dmas: VecDeque::with_capacity(sample_cap),
            sample_cap,
        }
    }

    /// Append one DMA without ever growing the realtime sample storage.
    ///
    /// Logically this is the old `extend` followed by `cap_samples`: oldest
    /// queued samples (including an oversized DMA's prefix) are discarded,
    /// and DMA progress advances by the same count. Doing the eviction first
    /// keeps `samples.len() <= sample_cap` throughout, so `extend` cannot
    /// allocate after stream creation.
    fn push_dma(
        &mut self,
        output: &[i16],
        guest_bytes: GuestDmaByteCount,
        landmarks: OutputLandmarks,
    ) -> RingPushOutcome {
        if output.is_empty() {
            return RingPushOutcome::default();
        }
        let dropped = self
            .samples
            .len()
            .saturating_add(output.len())
            .saturating_sub(self.sample_cap);
        let old_dropped = dropped.min(self.samples.len());
        let mut dropped_landmarks = OutputLandmarks::default();
        if old_dropped > 0 {
            self.samples.drain(..old_dropped);
            dropped_landmarks = self.consume_spans(old_dropped);
        }
        let input_dropped = dropped - old_dropped;
        if input_dropped < output.len() {
            let retain = |kind, landmark: Option<(fn64_runtime::AiDmaId, usize)>| {
                landmark.and_then(|(dma_id, offset)| {
                    (offset >= input_dropped).then_some(OutputLandmark {
                        kind,
                        dma_id,
                        sample_slots_until: offset.saturating_sub(input_dropped),
                    })
                })
            };
            if let Some((id, offset)) = landmarks.presentation {
                if offset < input_dropped {
                    dropped_landmarks.presentation = Some((id, offset));
                }
            }
            if let Some((id, offset)) = landmarks.sync {
                if offset < input_dropped {
                    dropped_landmarks.sync = Some((id, offset));
                }
            }
            self.dmas.push_back(DmaSpan {
                output_samples_total: output.len(),
                output_samples_remaining: output.len() - input_dropped,
                guest_bytes_total: guest_bytes,
                landmarks: [
                    retain(LandmarkKind::Presentation, landmarks.presentation),
                    retain(LandmarkKind::Sync, landmarks.sync),
                ],
            });
        } else {
            dropped_landmarks = landmarks;
        }
        self.samples.extend(&output[input_dropped..]);
        RingPushOutcome {
            dropped_sample_slots: dropped,
            dropped_presentation: dropped_landmarks.presentation.is_some(),
            dropped_sync_landmark: dropped_landmarks.sync.map(|entry| entry.0),
        }
    }

    fn consume_spans(&mut self, mut samples: usize) -> OutputLandmarks {
        let mut consumed_total = 0;
        let mut crossed = OutputLandmarks::default();
        while samples > 0 {
            let Some(front) = self.dmas.front_mut() else {
                break;
            };
            let consumed = samples.min(front.output_samples_remaining);
            for landmark in &mut front.landmarks {
                if let Some(value) = landmark.as_mut() {
                    if value.sample_slots_until < consumed {
                        crossed.record(
                            value.kind,
                            value.dma_id,
                            consumed_total + value.sample_slots_until,
                        );
                        *landmark = None;
                    } else {
                        value.sample_slots_until -= consumed;
                    }
                }
            }
            front.output_samples_remaining -= consumed;
            samples -= consumed;
            consumed_total += consumed;
            if front.output_samples_remaining == 0 {
                self.dmas.pop_front();
            }
        }
        crossed
    }

    #[cfg(test)]
    fn drain_into(&mut self, output: &mut [i16]) -> usize {
        let delivered = output.len().min(self.samples.len());
        for slot in &mut output[..delivered] {
            *slot = self
                .samples
                .pop_front()
                .expect("delivered length was bounded");
        }
        output[delivered..].fill(0);
        let _ = self.consume_spans(delivered);
        output.len() - delivered
    }

    fn drain_into_f32(&mut self, output: &mut [f32]) -> (usize, OutputLandmarks) {
        let delivered = output.len().min(self.samples.len());
        {
            let (front, back) = self.samples.as_slices();
            for (slot, sample) in output[..delivered].iter_mut().zip(front.iter().chain(back)) {
                *slot = f32::from(*sample) / 32768.0;
            }
        }
        self.samples.drain(..delivered);
        output[delivered..].fill(0.0);
        let landmark = self.consume_spans(delivered);
        (output.len() - delivered, landmark)
    }

    fn current_dma_bytes_remaining(&self) -> GuestDmaByteCount {
        let Some(front) = self.dmas.front() else {
            return GuestDmaByteCount::ZERO;
        };
        let remaining = u64::from(front.guest_bytes_total.get())
            * front.output_samples_remaining as u64
            / front.output_samples_total as u64;
        GuestDmaByteCount::new(u32::try_from(remaining).unwrap_or(u32::MAX) & !3)
    }

    #[cfg(test)]
    fn has_ai_double_buffer(&self) -> bool {
        self.dmas.len() >= 2
    }
}

/// One sample-slot owned by the bounded host-delivery queue. Carrying the
/// landmark on the exact sample removes the former need to lock a second DMA
/// span deque from the realtime callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RealtimeOutputSample {
    sequence: u64,
    generation: u64,
    sample: i16,
    presentation_dma_id: Option<fn64_runtime::AiDmaId>,
    sync_dma_id: Option<fn64_runtime::AiDmaId>,
}

#[derive(Debug)]
struct RealtimeOutputShared {
    samples: ArrayQueue<RealtimeOutputSample>,
    retired_through: AtomicU64,
    /// Only the producer advances this, before discarding the old timeline.
    generation: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RealtimeDmaSpan {
    start_sequence: u64,
    end_sequence: u64,
    output_samples_total: usize,
    guest_bytes_total: GuestDmaByteCount,
}

/// Emulation-thread ownership of queue admission and the DMA ledger. The
/// realtime callback never locks or mutates this ledger.
#[derive(Debug)]
struct RealtimeOutputProducer {
    shared: Arc<RealtimeOutputShared>,
    next_sequence: u64,
    dmas: VecDeque<RealtimeDmaSpan>,
}

/// Unique callback ownership of normal queue consumption. Producer-side
/// drop-oldest remains the only second pop authority.
#[derive(Debug)]
struct RealtimeOutputConsumer {
    shared: Arc<RealtimeOutputShared>,
    declick: Declick,
    active_generation: u64,
    /// First slot of a restart observed mid-pull, including its landmarks.
    pending: Option<RealtimeOutputSample>,
}

/// Length of the fade into and out of a dropout.
const DECLICK_RAMP_MS: usize = 5;
const _: () = assert!(AudioLatencyPreset::Safe.declick_reprime_ms() == 50);

#[derive(Clone, Copy, Debug, Default)]
struct DeclickLane {
    /// Last sample taken from the ring, held while fading out.
    held: f32,
    /// Gain in `0..=ramp` steps.
    level: usize,
}

/// Callback-owned underrun smoothing. Allocates only at construction.
#[derive(Debug)]
struct Declick {
    lanes: Box<[DeclickLane]>,
    ramp: usize,
    reprime_slots: usize,
    starved: bool,
}

impl Declick {
    fn new(channels: usize, ramp_frames: usize, reprime_slots: usize) -> Self {
        let ramp = ramp_frames.max(1);
        Self {
            lanes: vec![
                DeclickLane {
                    held: 0.0,
                    level: ramp
                };
                channels
            ]
            .into_boxed_slice(),
            ramp,
            reprime_slots,
            starved: false,
        }
    }

    /// How many ring slots this pull may consume: whole frames only, and none
    /// until a dropout has faded out and the runway is rebuilt.
    fn budget(&mut self, available: usize, requested: usize, capacity: usize) -> usize {
        if self.starved {
            let runway = if self.reprime_slots == 0 {
                0
            } else {
                self.reprime_slots.max(requested).min(capacity)
            };
            if available < runway || self.lanes.iter().any(|lane| lane.level != 0) {
                return 0;
            }
            self.starved = false;
        }
        let channels = self.lanes.len();
        available.min(requested) / channels * channels
    }

    /// Shape a sample taken from the ring, fading in after a dropout.
    fn play(&mut self, slot: usize, sample: f32) -> f32 {
        let ramp = self.ramp;
        let lane = &mut self.lanes[slot % self.lanes.len()];
        lane.held = sample;
        lane.level = (lane.level + 1).min(ramp);
        sample * (lane.level as f32 / ramp as f32)
    }

    /// Fill what the ring could not, fading each channel from its own last
    /// sample to silence.
    fn fill_gap(&mut self, output: &mut [f32], delivered: usize) {
        if delivered < output.len() {
            self.starved = true;
        }
        let channels = self.lanes.len();
        for (slot, out) in output.iter_mut().enumerate().skip(delivered) {
            let lane = &mut self.lanes[slot % channels];
            lane.level = lane.level.saturating_sub(1);
            *out = lane.held * (lane.level as f32 / self.ramp as f32);
        }
    }
}

fn realtime_output_transport(
    sample_cap: usize,
) -> (RealtimeOutputProducer, RealtimeOutputConsumer) {
    assert!(
        sample_cap != 0,
        "realtime output ring capacity must be nonzero"
    );
    let shared = Arc::new(RealtimeOutputShared {
        samples: ArrayQueue::new(sample_cap),
        retired_through: AtomicU64::new(0),
        generation: AtomicU64::new(0),
    });
    (
        RealtimeOutputProducer {
            shared: Arc::clone(&shared),
            next_sequence: 0,
            dmas: VecDeque::with_capacity(sample_cap),
        },
        RealtimeOutputConsumer {
            shared,
            declick: Declick::new(1, 1, 0),
            active_generation: 0,
            pending: None,
        },
    )
}

impl RealtimeOutputProducer {
    fn with_capacity(sample_cap: usize) -> Self {
        realtime_output_transport(sample_cap).0
    }

    fn capacity(&self) -> usize {
        self.shared.samples.capacity()
    }

    fn len(&self) -> usize {
        self.shared.samples.len()
    }

    fn prune_retired_spans(&mut self) {
        let retired = self.shared.retired_through.load(Ordering::Acquire);
        while self
            .dmas
            .front()
            .is_some_and(|span| span.end_sequence <= retired)
        {
            self.dmas.pop_front();
        }
    }

    /// Drop everything queued and have the callback fade out and rebuild its
    /// runway before it plays what is pushed next.
    fn restart(&mut self) {
        self.restart_with(|| {});
    }

    fn restart_with(&mut self, mut after_discard: impl FnMut()) {
        let next = self
            .shared
            .generation
            .load(Ordering::Relaxed)
            .checked_add(1)
            .expect("realtime audio timeline generation exhausted");
        // Invalidate old slots before the first discard. An odd number of
        // producer pops between callback pops would reverse the stereo lanes.
        self.shared.generation.store(next, Ordering::Release);
        while self.shared.samples.pop().is_some() {
            after_discard();
        }
        self.shared
            .retired_through
            .fetch_max(self.next_sequence, Ordering::AcqRel);
        self.dmas.clear();
    }

    fn current_dma_bytes_remaining(&self) -> GuestDmaByteCount {
        let retired = self.shared.retired_through.load(Ordering::Acquire);
        let Some(span) = self.dmas.iter().find(|span| span.end_sequence > retired) else {
            return GuestDmaByteCount::ZERO;
        };
        let remaining = span.end_sequence - retired.max(span.start_sequence);
        let bytes = u64::from(span.guest_bytes_total.get()).saturating_mul(remaining)
            / span.output_samples_total as u64;
        GuestDmaByteCount::new(u32::try_from(bytes).unwrap_or(u32::MAX) & !3)
    }

    fn push_dma(
        &mut self,
        output: &[i16],
        guest_bytes: GuestDmaByteCount,
        landmarks: OutputLandmarks,
    ) -> RingPushOutcome {
        if output.is_empty() {
            return RingPushOutcome::default();
        }
        self.prune_retired_spans();
        let start_sequence = self.next_sequence;
        let generation = self.shared.generation.load(Ordering::Relaxed);
        let end_sequence = start_sequence
            .checked_add(u64::try_from(output.len()).expect("audio DMA sample count exceeds u64"))
            .expect("realtime audio sample sequence overflow");

        let mut outcome = RingPushOutcome::default();
        for (index, &sample) in output.iter().enumerate() {
            let landmark_id = |landmark: Option<(fn64_runtime::AiDmaId, usize)>| {
                landmark.and_then(|(id, offset)| (offset == index).then_some(id))
            };
            let slot = RealtimeOutputSample {
                sequence: start_sequence + index as u64,
                generation,
                sample,
                presentation_dma_id: landmark_id(landmarks.presentation),
                sync_dma_id: landmark_id(landmarks.sync),
            };
            if let Some(evicted) = self.shared.samples.force_push(slot) {
                outcome.dropped_sample_slots += 1;
                outcome.dropped_presentation |= evicted.presentation_dma_id.is_some();
                if evicted.sync_dma_id.is_some() {
                    outcome.dropped_sync_landmark = evicted.sync_dma_id;
                }
                self.shared
                    .retired_through
                    .fetch_max(evicted.sequence + 1, Ordering::AcqRel);
            }
        }
        self.next_sequence = end_sequence;
        self.prune_retired_spans();
        self.dmas.push_back(RealtimeDmaSpan {
            start_sequence,
            end_sequence,
            output_samples_total: output.len(),
            guest_bytes_total: guest_bytes,
        });
        outcome
    }
}

impl RealtimeOutputConsumer {
    /// Smooth underruns for an interleaved stream using the Safe baseline
    /// reprime runway. A bare transport passes samples through and zero-fills gaps.
    #[cfg(test)]
    fn with_declick(self, channels: ChannelCount, rate: HostSampleRateHz) -> Self {
        self.with_declick_for_preset(channels, rate, AudioLatencyPreset::Safe)
    }

    /// Smooth underruns with the reprime runway matching `preset`.
    pub(crate) fn with_declick_for_preset(
        mut self,
        channels: ChannelCount,
        rate: HostSampleRateHz,
        preset: AudioLatencyPreset,
    ) -> Self {
        let frames = |ms: usize| rate.get() as usize * ms / 1000;
        self.declick = Declick::new(
            channels.as_usize(),
            frames(DECLICK_RAMP_MS),
            frames(preset.declick_reprime_ms()) * channels.as_usize(),
        );
        self
    }

    pub(crate) fn set_declick_reprime_slots(&mut self, reprime_slots: usize) {
        self.declick.reprime_slots = reprime_slots;
    }

    /// Current runway in the ring, in sample slots — read by the warmup gate before draining.
    fn ring_sample_slots(&self) -> usize {
        self.shared.samples.len() + usize::from(self.pending.is_some())
    }

    fn drain_into_f32(&mut self, output: &mut [f32]) -> DrainOutcome {
        self.drain_with(output, ArrayQueue::pop)
    }

    fn drain_with(
        &mut self,
        output: &mut [f32],
        mut pop: impl FnMut(&ArrayQueue<RealtimeOutputSample>) -> Option<RealtimeOutputSample>,
    ) -> DrainOutcome {
        let generation = self.shared.generation.load(Ordering::Acquire);
        if generation != self.active_generation {
            self.active_generation = generation;
            self.pending = None;
            self.declick.starved = true;
        }
        // A producer overflow can retire past our deferred slot during the fade.
        if self
            .pending
            .is_some_and(|slot| slot.sequence < self.shared.retired_through.load(Ordering::Acquire))
        {
            self.pending = None;
        }
        let ring_sample_slots_before = self.ring_sample_slots();
        let delivery_budget = self.declick.budget(
            ring_sample_slots_before,
            output.len(),
            self.shared.samples.capacity(),
        );
        let mut delivered = 0;
        let mut landmarks = OutputLandmarks::default();
        while delivered < delivery_budget {
            let Some(slot) = self.pending.take().or_else(|| pop(&self.shared.samples)) else {
                break;
            };
            // A restart can begin after budgeting. Reject old slots popped
            // during the drain, but save the first new slot for channel zero
            // after fill_gap has faded the old lanes and the runway is ready.
            let current = self.shared.generation.load(Ordering::Acquire);
            if slot.generation != current || current != self.active_generation {
                self.active_generation = current;
                self.pending = (slot.generation == current).then_some(slot);
                break;
            }
            output[delivered] = self
                .declick
                .play(delivered, f32::from(slot.sample) / 32768.0);
            if let Some(id) = slot.presentation_dma_id {
                landmarks.record(LandmarkKind::Presentation, id, delivered);
            }
            if let Some(id) = slot.sync_dma_id {
                landmarks.record(LandmarkKind::Sync, id, delivered);
            }
            // Interleaving closed: producer overflow eviction and callback
            // delivery may pop adjacent slots concurrently, but the frontier
            // can only advance. Neither publisher can regress host-DMA
            // progress behind a sample retired by the other.
            self.shared
                .retired_through
                .fetch_max(slot.sequence + 1, Ordering::AcqRel);
            delivered += 1;
        }
        self.declick.fill_gap(output, delivered);
        DrainOutcome::inspected(
            output.len(),
            output.len() - delivered,
            ring_sample_slots_before,
            landmarks,
        )
    }
}

#[cfg(test)]
fn drain_ring_into_f32(
    mut ring: MutexGuard<'_, OutputRing>,
    output: &mut [f32],
) -> (usize, OutputLandmarks) {
    ring.drain_into_f32(output)
}

/// Never wait on the emulation thread from cpal's realtime callback. A busy
/// producer is indistinguishable from an empty ring for this one pull: both
/// must become silence and both are included in `underrun_sample_slots`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DrainOutcome {
    requested_sample_slots: usize,
    delivered_sample_slots: usize,
    underrun_sample_slots: usize,
    contention_sample_slots: usize,
    ring_sample_slots_before: Option<usize>,
    underrun_reason: Option<AudioUnderrunReason>,
    landmarks: OutputLandmarks,
}

#[derive(Debug, Default)]
struct AudioSyncProbeShared {
    dma_id: AtomicU64,
    guest_frame_offset: AtomicU64,
    start_cycle_plus_one: AtomicU64,
    start_dacrate: AtomicU64,
    predicted_playback_ns_plus_one: AtomicU64,
    continuity_generation: AtomicU64,
    dropped: AtomicU64,
    retimed: AtomicU64,
}

#[derive(Debug)]
struct AudioSyncProbeProducer {
    threshold: i16,
    quiet_ms: u64,
    quiet_frames: u64,
    selected: bool,
}

impl AudioSyncProbeProducer {
    fn from_env() -> Option<Self> {
        crate::diag_env::diag_env("FN64_AV_SYNC_PROBE")?;
        let threshold = crate::diag_env::diag_env("FN64_AV_SYNC_THRESHOLD")
            .map(|value| {
                value
                    .parse::<i16>()
                    .expect("FN64_AV_SYNC_THRESHOLD must be i16")
            })
            .unwrap_or(512)
            .max(1);
        let quiet_ms = crate::diag_env::diag_env("FN64_AV_SYNC_QUIET_MS")
            .map(|value| {
                value
                    .parse::<u64>()
                    .expect("FN64_AV_SYNC_QUIET_MS must be u64")
            })
            .unwrap_or(750);
        Some(Self {
            threshold,
            quiet_ms,
            quiet_frames: 0,
            selected: false,
        })
    }

    fn inspect(&mut self, pcm: GuestPcm16<'_>, rate: GuestSampleRateHz) -> Option<usize> {
        if self.selected {
            return None;
        }
        let required = u64::from(rate.get())
            .saturating_mul(self.quiet_ms)
            .div_ceil(1_000);
        for (frame_offset, frame) in pcm
            .samples()
            .chunks_exact(pcm.channels().as_usize())
            .enumerate()
        {
            let loud = frame
                .iter()
                .any(|sample| sample.unsigned_abs() >= self.threshold as u16);
            if loud {
                if self.quiet_frames >= required {
                    self.selected = true;
                    return Some(frame_offset);
                }
                self.quiet_frames = 0;
            } else {
                self.quiet_frames = self.quiet_frames.saturating_add(1);
            }
        }
        None
    }
}

#[cfg(test)]
fn try_drain_ring_into_f32(ring: &SampleRing, output: &mut [f32]) -> DrainOutcome {
    match ring.try_lock() {
        Ok(guard) => {
            let ring_sample_slots_before = guard.samples.len();
            let (underrun_sample_slots, landmarks) = drain_ring_into_f32(guard, output);
            DrainOutcome::inspected(
                output.len(),
                underrun_sample_slots,
                ring_sample_slots_before,
                landmarks,
            )
        }
        Err(TryLockError::Poisoned(error)) => {
            let guard = error.into_inner();
            let ring_sample_slots_before = guard.samples.len();
            let (underrun_sample_slots, landmarks) = drain_ring_into_f32(guard, output);
            DrainOutcome::inspected(
                output.len(),
                underrun_sample_slots,
                ring_sample_slots_before,
                landmarks,
            )
        }
        Err(TryLockError::WouldBlock) => {
            output.fill(0.0);
            DrainOutcome {
                requested_sample_slots: output.len(),
                delivered_sample_slots: 0,
                underrun_sample_slots: output.len(),
                contention_sample_slots: output.len(),
                ring_sample_slots_before: None,
                underrun_reason: (!output.is_empty())
                    .then_some(AudioUnderrunReason::ProducerContention),
                landmarks: OutputLandmarks::default(),
            }
        }
    }
}

fn admit_host_pcm_delivery(gate: &HostPcmDeliveryGate, output: &mut [f32]) -> bool {
    if !gate.is_active() {
        output.fill(0.0);
        return false;
    }
    true
}

impl DrainOutcome {
    fn inspected(
        requested_sample_slots: usize,
        underrun_sample_slots: usize,
        ring_sample_slots_before: usize,
        landmarks: OutputLandmarks,
    ) -> Self {
        let delivered_sample_slots = requested_sample_slots
            .checked_sub(underrun_sample_slots)
            .expect("audio drain underrun exceeded callback request");
        let underrun_reason =
            (underrun_sample_slots != 0).then_some(if ring_sample_slots_before == 0 {
                AudioUnderrunReason::RingEmpty
            } else {
                AudioUnderrunReason::RingShort
            });
        Self {
            requested_sample_slots,
            delivered_sample_slots,
            underrun_sample_slots,
            contention_sample_slots: 0,
            ring_sample_slots_before: Some(ring_sample_slots_before),
            underrun_reason,
            landmarks,
        }
    }
}

const PRESENTATION_SLOT_COUNT: usize = 64;
const START_RECORDED: u8 = 0b01;
const PLAYBACK_RECORDED: u8 = 0b10;

#[derive(Debug, Default)]
struct AudioPresentationSlot {
    dma_id: AtomicU64,
    /// Which halves of the anchor are written (`START_RECORDED`, `PLAYBACK_RECORDED`).
    halves: AtomicU8,
    start_cycle_plus_one: AtomicU64,
    predicted_playback_ns_plus_one: AtomicU64,
    continuity_generation: AtomicU64,
}

#[derive(Debug)]
struct AudioPresentationShared {
    slots: [AudioPresentationSlot; PRESENTATION_SLOT_COUNT],
    latest_complete_dma_id: AtomicU64,
    continuity_generation: AtomicU64,
}

impl AudioPresentationShared {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AudioPresentationSlot::default()),
            latest_complete_dma_id: AtomicU64::new(0),
            continuity_generation: AtomicU64::new(1),
        }
    }

    fn slot(&self, id: fn64_runtime::AiDmaId) -> &AudioPresentationSlot {
        &self.slots[id.get() as usize % PRESENTATION_SLOT_COUNT]
    }

    fn queue(&self, id: fn64_runtime::AiDmaId) {
        let slot = self.slot(id);
        slot.dma_id.store(0, Ordering::Release);
        slot.start_cycle_plus_one.store(0, Ordering::Relaxed);
        slot.predicted_playback_ns_plus_one
            .store(0, Ordering::Relaxed);
        slot.continuity_generation.store(0, Ordering::Relaxed);
        slot.halves.store(0, Ordering::Relaxed);
        slot.dma_id.store(id.get(), Ordering::Release);
    }

    fn record_start(&self, start: fn64_runtime::AiDmaStart) {
        // Interleaving closed here and in `record_playback`: after `queue`
        // publishes the slot identity, the emulation-thread AI start and the
        // realtime callback marker may arrive in either order, and exactly the
        // later one must publish `latest_complete_dma_id`.
        //
        // The earlier shape (store own half, then load the other half) is the
        // store-buffering pattern: with Release/Acquire both loads may read 0
        // (a store can sit in the buffer past a later load on x86), so neither
        // side published and `latest` returned None (#303, seen on Windows).
        // `fetch_or` on one word is a read-modify-write: the two calls are totally
        // ordered in that word's modification order, so the second one always sees
        // the first one's bit, and its Acquire pairs with the first's Release to see
        // that half's data. This cannot be forced deterministically with real
        // atomics; `concurrent_start_and_callback_publish_only_complete_anchors`
        // is the stress check.
        let slot = self.slot(start.id);
        assert_eq!(
            slot.dma_id.load(Ordering::Acquire),
            start.id.get(),
            "AI DMA start must follow presentation-marker queue admission"
        );
        let encoded = start
            .started_at
            .get()
            .checked_add(1)
            .expect("AI DMA start cycle cannot be encoded for host presentation");
        slot.start_cycle_plus_one.store(encoded, Ordering::Relaxed);
        if slot.halves.fetch_or(START_RECORDED, Ordering::AcqRel) & PLAYBACK_RECORDED != 0 {
            self.latest_complete_dma_id
                .store(start.id.get(), Ordering::Release);
        }
    }

    fn record_playback(&self, id: fn64_runtime::AiDmaId, encoded_ns: u64) {
        let slot = self.slot(id);
        if slot.dma_id.load(Ordering::Acquire) != id.get() {
            return;
        }
        slot.continuity_generation.store(
            self.continuity_generation.load(Ordering::Acquire),
            Ordering::Relaxed,
        );
        slot.predicted_playback_ns_plus_one
            .store(encoded_ns, Ordering::Relaxed);
        if slot.halves.fetch_or(PLAYBACK_RECORDED, Ordering::AcqRel) & START_RECORDED != 0 {
            self.latest_complete_dma_id
                .store(id.get(), Ordering::Release);
        }
    }

    fn restart(&self) {
        self.latest_complete_dma_id.store(0, Ordering::Release);
        self.invalidate();
    }

    fn invalidate(&self) {
        self.continuity_generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
                generation.checked_add(1)
            })
            .expect("audio presentation continuity generation exhausted");
    }

    fn current_generation(&self) -> u64 {
        self.continuity_generation.load(Ordering::Acquire)
    }

    fn state(&self, epoch: std::time::Instant) -> AudioPresentationState {
        let generation = self.continuity_generation.load(Ordering::Acquire);
        let raw_id = self.latest_complete_dma_id.load(Ordering::Acquire);
        if raw_id == 0 {
            return AudioPresentationState {
                continuity_generation: generation,
                anchor: None,
            };
        }
        let id = fn64_runtime::AiDmaId::new(raw_id);
        let slot = self.slot(id);
        if slot.dma_id.load(Ordering::Acquire) != id.get() {
            return AudioPresentationState {
                continuity_generation: generation,
                anchor: None,
            };
        }
        let slot_generation = slot.continuity_generation.load(Ordering::Acquire);
        if slot_generation == 0 || slot_generation != generation {
            return AudioPresentationState {
                continuity_generation: generation,
                anchor: None,
            };
        }
        let start = slot.start_cycle_plus_one.load(Ordering::Acquire);
        let playback = slot.predicted_playback_ns_plus_one.load(Ordering::Acquire);
        if start == 0
            || playback == 0
            || generation != self.continuity_generation.load(Ordering::Acquire)
        {
            return AudioPresentationState {
                continuity_generation: self.continuity_generation.load(Ordering::Acquire),
                anchor: None,
            };
        }
        AudioPresentationState {
            continuity_generation: generation,
            anchor: Some(AudioPresentationAnchor {
                dma_id: id,
                emulated_at: fn64_runtime::EmulatedInstant::new(start - 1),
                predicted_playback_at: epoch + std::time::Duration::from_nanos(playback - 1),
                continuity_generation: generation,
            }),
        }
    }

    #[cfg(test)]
    fn latest(&self, epoch: std::time::Instant) -> Option<AudioPresentationAnchor> {
        self.state(epoch).anchor
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QueuedStreamStartPayload {
    id: fn64_runtime::AiDmaId,
    queued_at: std::time::Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostStreamStartSource {
    UntrackedPayload,
    ActiveDma {
        payload: QueuedStreamStartPayload,
        started_at: fn64_runtime::EmulatedInstant,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostStreamStartAuthorization(HostStreamStartSource);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HostStreamStartState {
    #[default]
    Waiting,
    Authorized(HostStreamStartSource),
    Playing(HostStreamStartSource),
}

#[derive(Debug, Default)]
struct HostStreamStartGate {
    state: HostStreamStartState,
    queued_before_start: [Option<QueuedStreamStartPayload>; 2],
    last_queued: Option<fn64_runtime::AiDmaId>,
    last_started: Option<fn64_runtime::AiDmaId>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
enum HostPcmDeliveryState {
    #[default]
    Inactive = 0,
    Active = 1,
}

#[derive(Debug, Default)]
struct HostPcmDeliveryGate {
    state: AtomicU8,
    /// Prebuffer latch: false until the ring has FIRST accumulated the warmup floor of runway.
    /// While active-but-not-primed, the callback outputs silence instead of draining a near-empty
    /// ring — this removes the startup underrun (the callback would otherwise pull the instant the
    /// first DMA activates the gate, before the producer has built any runway). Latched ONCE: after
    /// the floor is first reached we play through subsequent dips normally (re-gating on every dip
    /// would stutter). Never re-armed for the life of the stream.
    primed: AtomicBool,
}

impl HostPcmDeliveryGate {
    #[cfg(test)]
    fn warmup_floor_slots(
        rate: HostSampleRateHz,
        channels: ChannelCount,
        capacity: usize,
    ) -> usize {
        Self::warmup_floor_slots_for_ms(
            rate,
            channels,
            capacity,
            AudioLatencyPreset::Safe.warmup_floor_ms(),
        )
    }

    fn warmup_floor_slots_for_ms(
        rate: HostSampleRateHz,
        channels: ChannelCount,
        capacity: usize,
        warmup_floor_ms: usize,
    ) -> usize {
        // Safe baseline uses 75 ms (measured 67.38 ms producer gap crossed seven
        // 512-frame pulls at 48 kHz = 74.67 ms); Low preset uses 35 ms.
        (rate.get() as usize * warmup_floor_ms / 1000 * channels.as_usize()).min(capacity / 2)
    }

    fn activate(&self) {
        self.state
            .compare_exchange(
                HostPcmDeliveryState::Inactive as u8,
                HostPcmDeliveryState::Active as u8,
                Ordering::Release,
                Ordering::Acquire,
            )
            .unwrap_or_else(|state| {
                panic!("host PCM delivery gate activated from invalid state {state}")
            });
    }

    /// Whether the callback is draining the ring.
    fn is_draining(&self) -> bool {
        self.is_active() && self.primed.load(Ordering::Acquire)
    }

    fn is_active(&self) -> bool {
        match self.state.load(Ordering::Acquire) {
            state if state == HostPcmDeliveryState::Inactive as u8 => false,
            state if state == HostPcmDeliveryState::Active as u8 => true,
            state => panic!("invalid host PCM delivery state {state}"),
        }
    }

    /// Preserve the warmup runway after the first device pull. A large device callback
    /// can consume the entire ring, so priming must always be reachable at capacity.
    fn ready_to_play(
        &self,
        ring_sample_slots: usize,
        floor_slots: usize,
        callback_slots: usize,
        capacity: usize,
    ) -> bool {
        if self.primed.load(Ordering::Acquire) {
            return true;
        }
        if floor_slots == 0
            || ring_sample_slots >= floor_slots.saturating_add(callback_slots).min(capacity)
        {
            self.primed.store(true, Ordering::Release);
            return true;
        }
        false
    }
}

impl HostStreamStartGate {
    /// Accept DMA identities from any start; a playing stream keeps playing.
    fn restart(&mut self) {
        self.queued_before_start = [None; 2];
        self.last_queued = None;
        self.last_started = None;
    }

    fn queue_dma(
        &mut self,
        id: fn64_runtime::AiDmaId,
        queued_at: std::time::Instant,
    ) -> Option<HostStreamStartAuthorization> {
        assert!(
            self.last_queued.is_none_or(|prior| id > prior),
            "host audio payload notifications must have unique monotonic DMA identities"
        );
        self.last_queued = Some(id);
        match self.state {
            HostStreamStartState::Waiting => {
                let slot = self
                    .queued_before_start
                    .iter_mut()
                    .find(|slot| slot.is_none())
                    .expect("host audio startup cannot queue more than the hardware AI FIFO");
                *slot = Some(QueuedStreamStartPayload { id, queued_at });
                None
            }
            HostStreamStartState::Authorized(_) => {
                panic!("host audio payload arrived while stream start was being redeemed")
            }
            HostStreamStartState::Playing(_) => None,
        }
    }

    fn queue_untracked(&mut self) -> Option<HostStreamStartAuthorization> {
        match self.state {
            HostStreamStartState::Waiting => {
                assert!(
                    self.queued_before_start.iter().all(Option::is_none),
                    "untracked host audio cannot bypass queued hardware DMA startup"
                );
                Some(self.authorize(HostStreamStartSource::UntrackedPayload))
            }
            HostStreamStartState::Authorized(_) => {
                panic!("host audio payload arrived while stream start was being redeemed")
            }
            HostStreamStartState::Playing(_) => None,
        }
    }

    fn notify_dma_started(
        &mut self,
        start: fn64_runtime::AiDmaStart,
    ) -> Option<HostStreamStartAuthorization> {
        // Interleaving closed here: one or two payloads may be queued while AI
        // CONTROL is disabled, but neither admission may start the host stream.
        // Only the unique AiDmaStarted identity that matches a queued payload
        // creates play authority; later FIFO promotion cannot redeem it again.
        assert!(
            self.last_started.is_none_or(|prior| start.id > prior),
            "host audio start notifications must have unique monotonic DMA identities"
        );
        self.last_started = Some(start.id);
        match self.state {
            HostStreamStartState::Waiting => {
                let payload = self
                    .queued_before_start
                    .iter()
                    .flatten()
                    .find(|payload| payload.id == start.id)
                    .copied()
                    .unwrap_or_else(|| {
                        panic!(
                            "active AI DMA {} has no queued host payload",
                            start.id.get()
                        )
                    });
                Some(self.authorize(HostStreamStartSource::ActiveDma {
                    payload,
                    started_at: start.started_at,
                }))
            }
            HostStreamStartState::Authorized(_) => {
                panic!("AI DMA started while host stream start was being redeemed")
            }
            HostStreamStartState::Playing(_) => None,
        }
    }

    fn authorize(&mut self, source: HostStreamStartSource) -> HostStreamStartAuthorization {
        assert_eq!(self.state, HostStreamStartState::Waiting);
        self.state = HostStreamStartState::Authorized(source);
        HostStreamStartAuthorization(source)
    }

    fn redeem(
        &mut self,
        authorization: HostStreamStartAuthorization,
        play: impl FnOnce() -> Result<(), AudioError>,
    ) -> Result<HostStreamStartSource, AudioError> {
        assert_eq!(
            self.state,
            HostStreamStartState::Authorized(authorization.0),
            "host audio stream-start authority must be redeemed exactly once"
        );
        play()?;
        self.state = HostStreamStartState::Playing(authorization.0);
        Ok(authorization.0)
    }
}

/// Minimum spacing between attempts to rebind a lost host output stream, so
/// an unplugged device with no replacement cannot spin-hammer CoreAudio.
pub const DEVICE_RECOVERY_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(250);

/// Host output device-loss recovery, owned by [`CpalBackend`] and polled only
/// on the emulation thread. The cpal error callback merely raises the flag of
/// the stream that failed; recreation never runs inside that callback.
#[derive(Debug)]
struct DeviceLossRecovery {
    last_config: Option<AudioConfig>,
    /// Belongs to exactly one created stream. Interleaving closed: a retiring
    /// stream's error callback can fire after its replacement was created;
    /// because every successful `create` installs a fresh `Arc`, that late
    /// store lands on a flag nothing polls and cannot re-trigger recovery.
    stream_error_flag: Arc<AtomicBool>,
    last_reconnect_attempt: Option<std::time::Instant>,
    cooldown: std::time::Duration,
}

impl DeviceLossRecovery {
    fn new(cooldown: std::time::Duration) -> Self {
        Self {
            last_config: None,
            stream_error_flag: Arc::new(AtomicBool::new(false)),
            last_reconnect_attempt: None,
            cooldown,
        }
    }

    /// Bind recovery to a stream `create` has just installed.
    fn install_stream(&mut self, config: AudioConfig, stream_error_flag: Arc<AtomicBool>) {
        self.last_config = Some(config);
        self.stream_error_flag = stream_error_flag;
    }

    fn stream_error_armed(&self) -> bool {
        self.stream_error_flag.load(Ordering::Acquire)
    }

    /// The configuration to recreate with, when the current stream has failed
    /// and the cooldown since the previous attempt has elapsed. Records the
    /// attempt. A failed attempt leaves the flag armed, so the next due poll
    /// retries; a successful one replaces the flag via [`Self::install_stream`].
    fn begin_attempt(&mut self, now: std::time::Instant) -> Option<AudioConfig> {
        if !self.stream_error_armed() {
            return None;
        }
        let config = self.last_config?;
        if self
            .last_reconnect_attempt
            .is_some_and(|previous| now.saturating_duration_since(previous) < self.cooldown)
        {
            return None;
        }
        self.last_reconnect_attempt = Some(now);
        Some(config)
    }

    /// A failed attempt restarts the cooldown from when it finished, so a slow
    /// failing device open cannot be retried back to back.
    fn attempt_failed(&mut self, finished_at: std::time::Instant) {
        self.last_reconnect_attempt = Some(
            self.last_reconnect_attempt
                .map_or(finished_at, |started| started.max(finished_at)),
        );
    }
}

/// The live host output stream. Tests substitute a scripted stream so the
/// recovery protocol runs without an output device.
enum HostStream {
    Cpal(Stream),
    #[cfg(test)]
    Scripted(ScriptedHostStream),
}

impl HostStream {
    fn play(&self) -> Result<(), String> {
        match self {
            Self::Cpal(stream) => stream.play().map_err(|error| error.to_string()),
            #[cfg(test)]
            Self::Scripted(stream) => stream.play(),
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug, Default)]
struct ScriptedHostStream {
    fail_play: bool,
    plays: Arc<AtomicU64>,
}

#[cfg(test)]
impl ScriptedHostStream {
    fn play(&self) -> Result<(), String> {
        self.plays.fetch_add(1, Ordering::Relaxed);
        if self.fail_play {
            Err("scripted play failure".to_owned())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
type ScriptedStreamFactory = Box<
    dyn FnMut(&AudioConfig) -> Result<(ScriptedHostStream, HostSampleRateHz), AudioError> + Send,
>;

/// Callback-shared state a new stream must own exclusively: a retiring
/// stream may still hold its predecessors until the replacement is committed.
struct HostStreamWiring {
    pcm_delivery_gate: Arc<HostPcmDeliveryGate>,
    first_callback_ns_plus_one: Arc<AtomicU64>,
}

impl HostStreamWiring {
    fn fresh() -> Self {
        Self {
            pcm_delivery_gate: Arc::new(HostPcmDeliveryGate::default()),
            first_callback_ns_plus_one: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// A stream that exists but is not yet the backend's: building one changes no
/// backend state, so a failed build or play leaves the current stream intact.
struct BuiltHostStream {
    stream: HostStream,
    ring: RealtimeOutputProducer,
    stream_rate_hz: HostSampleRateHz,
    error_flag: Arc<AtomicBool>,
}

/// Lock-free host-presentation audio controls applied strictly at the final
/// cpal `f32` output boundary (zero guest AI timing or ring-buffer impact).
///
/// Shared between the UI/window/loader threads (which adjust master/music/SFX
/// volume, mute, focus-mute, limiter, and Presentation-only custom music track
/// overrides) and the realtime host audio callback (which reads atomics and a
/// lock-free command queue without blocking locks or allocations).
#[derive(Clone, Debug)]
pub struct AudioPresentationControls {
    inner: Arc<AudioPresentationControlsInner>,
}

const MUSIC_COMMAND_QUEUE_CAPACITY: usize = 16;

#[derive(Debug)]
enum MusicPlaybackCommand {
    Play {
        track: Arc<audio_pack::PreparedMusicTrack>,
        generation: u64,
    },
    Stop,
}

#[derive(Debug)]
struct FadingOutTrack {
    track: Arc<audio_pack::PreparedMusicTrack>,
    cursor_frame: usize,
    start_gain: f32,
}

#[derive(Debug)]
struct MusicMixerState {
    active_track: Option<Arc<audio_pack::PreparedMusicTrack>>,
    active_generation: u64,
    cursor_frame: usize,
    /// Outgoing track linearly faded from `start_gain` to `0.0` over one
    /// callback buffer on `Stop`, track switch, or rate-change retirement so
    /// transitions never step-discontinuity click.
    fading_out: Option<FadingOutTrack>,
    last_master_gain: f32,
    last_guest_gain: f32,
    last_music_gain: f32,
}

impl Default for MusicMixerState {
    fn default() -> Self {
        Self {
            active_track: None,
            active_generation: 0,
            cursor_frame: 0,
            fading_out: None,
            last_master_gain: 1.0,
            last_guest_gain: 1.0,
            last_music_gain: 0.0,
        }
    }
}

/// Optional observer of the final host mix. Implementations must never wait or allocate.
pub trait OutputTap: Send + std::fmt::Debug {
    fn submit(&mut self, at: std::time::Instant, rate: HostSampleRateHz, stereo: &[f32]);
}

#[derive(Debug)]
struct AudioPresentationControlsInner {
    tapping: AtomicBool,
    tap: Mutex<Option<Box<dyn OutputTap>>>,
    volume_bits: std::sync::atomic::AtomicU32,
    stall_gain_bits: std::sync::atomic::AtomicU32,
    music_volume_bits: std::sync::atomic::AtomicU32,
    sfx_volume_bits: std::sync::atomic::AtomicU32,
    muted: AtomicBool,
    unfocused_muted: AtomicBool,
    limiter_enabled: AtomicBool,
    custom_audio_pack_enabled: AtomicBool,
    latency_preset: AtomicU8,
    underrun_events: AtomicU64,
    underrun_sample_slots: AtomicU64,
    audio_pack_tracks_indexed: std::sync::atomic::AtomicUsize,
    device_recovery_count: AtomicU64,
    host_sample_rate_hz: std::sync::atomic::AtomicU32,
    music_frames_mixed: AtomicU64,
    /// Monotonic generation stamped on each `Play` command so EOF or rate-
    /// mismatch retirement of an older track can never clear a newer track's
    /// UI label if the callback finishes the old track concurrently.
    play_generation: AtomicU64,
    /// Generation of the most recently retired track (non-looping EOF or host
    /// sample-rate mismatch), written by the realtime callback without locking
    /// `ui_active_track`.
    ended_generation: AtomicU64,
    /// Set by the realtime callback when `active_track.sample_rate_hz()` no
    /// longer matches `host_sample_rate_hz` (e.g. after audio device recovery
    /// negotiates a different rate), signaling the shell driver to reload.
    rate_mismatch_flag: AtomicBool,
    /// UI/control-side `(play_generation, track_id)`; NEVER locked by the
    /// realtime callback.
    ui_active_track: Mutex<Option<(u64, String)>>,
    /// Lock-free command queue from loader/control threads -> realtime callback.
    music_commands: ArrayQueue<MusicPlaybackCommand>,
    /// Bounded lock-free reclaim queue from realtime callback -> control/loader
    /// threads so retired `PreparedMusicTrack` PCM buffers are normally freed
    /// off the realtime audio thread (drained on every control/VI tick).
    reclaim_tracks: ArrayQueue<Arc<audio_pack::PreparedMusicTrack>>,
    /// Realtime-callback-exclusive mixer cursor and gain ramp state; ONLY
    /// touched via `try_lock()` inside `process_buffer_in_place`.
    mixer: Mutex<MusicMixerState>,
}

impl Default for AudioPresentationControls {
    fn default() -> Self {
        Self::new()
    }
}

/// Soft-knee dynamic limiter threshold: samples at or below `0.85` pass
/// untouched; louder peaks smoothly compress toward `1.0` via `tanh` instead
/// of hard-clipping.
pub const AUDIO_LIMITER_KNEE: f32 = 0.85;

/// Apply master volume, mute, and optional soft-knee dynamic limiting to one
/// normalized host `f32` sample. Pure and deterministic.
#[inline]
pub fn apply_presentation_sample(
    sample: f32,
    volume: f32,
    effectively_muted: bool,
    limiter_enabled: bool,
) -> f32 {
    if effectively_muted || !sample.is_finite() {
        return 0.0;
    }
    let scaled = sample * volume.clamp(0.0, 1.0);
    if !limiter_enabled {
        return scaled.clamp(-1.0, 1.0);
    }
    let abs = scaled.abs();
    if abs <= AUDIO_LIMITER_KNEE {
        return scaled;
    }
    let headroom = 1.0 - AUDIO_LIMITER_KNEE;
    let limited = AUDIO_LIMITER_KNEE + headroom * ((abs - AUDIO_LIMITER_KNEE) / headroom).tanh();
    limited.copysign(scaled).clamp(-1.0, 1.0)
}

impl AudioPresentationControls {
    pub fn set_output_tap(&self, tap: Option<Box<dyn OutputTap>>) {
        let enabled = tap.is_some();
        *self.inner.tap.lock().unwrap_or_else(|e| e.into_inner()) = tap;
        self.inner.tapping.store(enabled, Ordering::Release);
    }

    fn observe_output(&self, at: std::time::Instant, rate: HostSampleRateHz, stereo: &[f32]) {
        if !self.inner.tapping.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut slot) = self.inner.tap.try_lock() {
            if let Some(tap) = slot.as_mut() {
                tap.submit(at, rate, stereo);
            }
        }
    }

    pub fn new() -> Self {
        Self {
            inner: Arc::new(AudioPresentationControlsInner {
                tapping: AtomicBool::new(false),
                tap: Mutex::new(None),
                volume_bits: std::sync::atomic::AtomicU32::new(1.0_f32.to_bits()),
                stall_gain_bits: std::sync::atomic::AtomicU32::new(1.0_f32.to_bits()),
                music_volume_bits: std::sync::atomic::AtomicU32::new(1.0_f32.to_bits()),
                sfx_volume_bits: std::sync::atomic::AtomicU32::new(1.0_f32.to_bits()),
                muted: AtomicBool::new(false),
                unfocused_muted: AtomicBool::new(false),
                limiter_enabled: AtomicBool::new(false),
                custom_audio_pack_enabled: AtomicBool::new(true),
                latency_preset: AtomicU8::new(AudioLatencyPreset::Safe.encode()),
                underrun_events: AtomicU64::new(0),
                underrun_sample_slots: AtomicU64::new(0),
                audio_pack_tracks_indexed: std::sync::atomic::AtomicUsize::new(0),
                device_recovery_count: AtomicU64::new(0),
                host_sample_rate_hz: std::sync::atomic::AtomicU32::new(48_000),
                music_frames_mixed: AtomicU64::new(0),
                play_generation: AtomicU64::new(0),
                ended_generation: AtomicU64::new(0),
                rate_mismatch_flag: AtomicBool::new(false),
                ui_active_track: Mutex::new(None),
                music_commands: ArrayQueue::new(MUSIC_COMMAND_QUEUE_CAPACITY),
                reclaim_tracks: ArrayQueue::new(MUSIC_COMMAND_QUEUE_CAPACITY),
                mixer: Mutex::new(MusicMixerState::default()),
            }),
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.inner.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn set_volume(&self, volume: f32) {
        if !volume.is_finite() {
            eprintln!("[fn64-audio] ignoring non-finite presentation volume {volume:?}");
            return;
        }
        let clamped = volume.clamp(0.0, 1.0);
        self.inner
            .volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Extra gain (`0.0..=1.0`) while a netplay game waits for a remote player.
    /// Separate from the volume, which the player's settings own.
    pub fn stall_gain(&self) -> f32 {
        f32::from_bits(self.inner.stall_gain_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn set_stall_gain(&self, gain: f32) {
        self.inner
            .stall_gain_bits
            .store(gain.to_bits(), Ordering::Relaxed);
    }

    /// Host-presentation volume (`0.0..=1.0`) for active custom audio pack
    /// soundtrack tracks.
    pub fn music_volume(&self) -> f32 {
        f32::from_bits(self.inner.music_volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn set_music_volume(&self, volume: f32) {
        if !volume.is_finite() {
            eprintln!("[fn64-audio] ignoring non-finite presentation music volume {volume:?}");
            return;
        }
        let clamped = volume.clamp(0.0, 1.0);
        self.inner
            .music_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Host-presentation volume (`0.0..=1.0`) for guest SFX / AI DMA audio.
    pub fn sfx_volume(&self) -> f32 {
        f32::from_bits(self.inner.sfx_volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn set_sfx_volume(&self, volume: f32) {
        if !volume.is_finite() {
            eprintln!("[fn64-audio] ignoring non-finite presentation sfx volume {volume:?}");
            return;
        }
        let clamped = volume.clamp(0.0, 1.0);
        self.inner
            .sfx_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.inner.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.inner.muted.store(muted, Ordering::Relaxed);
    }

    pub fn unfocused_muted(&self) -> bool {
        self.inner.unfocused_muted.load(Ordering::Relaxed)
    }

    pub fn set_unfocused_muted(&self, muted: bool) {
        self.inner.unfocused_muted.store(muted, Ordering::Relaxed);
    }

    pub fn limiter_enabled(&self) -> bool {
        self.inner.limiter_enabled.load(Ordering::Relaxed)
    }

    pub fn set_limiter_enabled(&self, enabled: bool) {
        self.inner.limiter_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn custom_audio_pack_enabled(&self) -> bool {
        self.inner.custom_audio_pack_enabled.load(Ordering::Relaxed)
    }

    pub fn set_custom_audio_pack_enabled(&self, enabled: bool) {
        self.inner
            .custom_audio_pack_enabled
            .store(enabled, Ordering::Relaxed);
    }

    pub fn latency_preset(&self) -> AudioLatencyPreset {
        AudioLatencyPreset::decode(self.inner.latency_preset.load(Ordering::Acquire))
    }

    pub fn set_latency_preset(&self, preset: AudioLatencyPreset) {
        self.inner
            .latency_preset
            .store(preset.encode(), Ordering::Release);
    }

    /// Cumulative realtime callbacks that inserted host silence due to underrun.
    pub fn underrun_events(&self) -> u64 {
        self.inner.underrun_events.load(Ordering::Relaxed)
    }

    /// Cumulative host output sample slots filled with silence due to underrun.
    pub fn underrun_sample_slots(&self) -> u64 {
        self.inner.underrun_sample_slots.load(Ordering::Relaxed)
    }

    pub(crate) fn record_underrun(&self, sample_slots: u64) {
        if sample_slots != 0 {
            self.inner.underrun_events.fetch_add(1, Ordering::Relaxed);
            self.inner
                .underrun_sample_slots
                .fetch_add(sample_slots, Ordering::Relaxed);
        }
    }

    pub fn audio_pack_tracks_indexed(&self) -> usize {
        self.inner.audio_pack_tracks_indexed.load(Ordering::Relaxed)
    }

    pub fn set_audio_pack_tracks_indexed(&self, count: usize) {
        self.inner
            .audio_pack_tracks_indexed
            .store(count, Ordering::Relaxed);
    }

    /// Total stereo frames mixed from Presentation-only custom audio pack tracks.
    pub fn music_frames_mixed(&self) -> u64 {
        self.inner.music_frames_mixed.load(Ordering::Relaxed)
    }

    /// Currently active custom soundtrack track ID, if any (UI/control side only).
    pub fn active_music_track(&self) -> Option<String> {
        let mut guard = self
            .inner
            .ui_active_track
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((gen_id, _)) = guard.as_ref() {
            if self.inner.ended_generation.load(Ordering::Acquire) == *gen_id {
                *guard = None;
            }
        }
        guard.as_ref().map(|(_, id)| id.clone())
    }

    /// Drain reclaimed old `PreparedMusicTrack` buffers on a non-realtime thread.
    pub fn reclaim_retired_tracks(&self) {
        while self.inner.reclaim_tracks.pop().is_some() {}
    }

    /// Queue a host-rate resampled custom music track for lock-free playback in
    /// the realtime audio callback. Presentation-only. Fails loudly if the
    /// prepared track's sample rate does not match `self.host_sample_rate_hz()`.
    pub fn try_play_prepared_music_track(
        &self,
        track: Arc<audio_pack::PreparedMusicTrack>,
    ) -> Result<(), audio_pack::AudioPackError> {
        let host_rate = self.host_sample_rate_hz();
        if track.sample_rate_hz() != host_rate {
            return Err(audio_pack::AudioPackError::SampleRateMismatch {
                track_rate_hz: track.sample_rate_hz().get(),
                host_rate_hz: host_rate.get(),
            });
        }
        self.reclaim_retired_tracks();
        let generation = {
            let mut guard = self
                .inner
                .ui_active_track
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let next_gen = self
                .inner
                .play_generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            let generation = if next_gen == 0 {
                self.inner
                    .play_generation
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1)
            } else {
                next_gen
            };
            *guard = Some((generation, track.track_id().as_str().to_owned()));
            self.inner
                .rate_mismatch_flag
                .store(false, Ordering::Release);
            generation
        };
        self.push_music_command(MusicPlaybackCommand::Play { track, generation });
        Ok(())
    }

    /// Convenience wrapper around [`Self::try_play_prepared_music_track`] that
    /// panics loudly on host sample-rate mismatch.
    pub fn play_prepared_music_track(&self, track: Arc<audio_pack::PreparedMusicTrack>) {
        self.try_play_prepared_music_track(track)
            .unwrap_or_else(|err| panic!("play_prepared_music_track: {err}"));
    }

    /// Returns `true` (and clears the latch) if the realtime mixer retired a
    /// playing custom track because the host output sample rate changed.
    pub fn take_rate_mismatch(&self) -> bool {
        self.inner.rate_mismatch_flag.swap(false, Ordering::AcqRel)
    }

    /// Stop custom soundtrack playback cleanly on the next audio callback.
    pub fn stop_music_track(&self) {
        self.reclaim_retired_tracks();
        {
            let mut guard = self
                .inner
                .ui_active_track
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _ = self.inner.play_generation.fetch_add(1, Ordering::AcqRel);
            *guard = None;
        }
        self.push_music_command(MusicPlaybackCommand::Stop);
    }

    fn push_music_command(&self, mut cmd: MusicPlaybackCommand) {
        // Bounded latest-wins push: if the callback has not drained yet, drop
        // the oldest stale command on this non-realtime thread so the latest
        // track selection always reaches the mixer.
        for _ in 0..=MUSIC_COMMAND_QUEUE_CAPACITY {
            match self.inner.music_commands.push(cmd) {
                Ok(()) => return,
                Err(returned) => {
                    let _ = self.inner.music_commands.pop();
                    cmd = returned;
                }
            }
        }
    }

    pub fn device_recovery_count(&self) -> u64 {
        self.inner.device_recovery_count.load(Ordering::Relaxed)
    }

    pub fn host_sample_rate_hz(&self) -> HostSampleRateHz {
        HostSampleRateHz::new(self.inner.host_sample_rate_hz.load(Ordering::Acquire))
    }

    pub fn set_host_sample_rate_hz(&self, rate: HostSampleRateHz) {
        self.inner
            .host_sample_rate_hz
            .store(rate.get(), Ordering::Release);
    }

    pub(crate) fn record_device_recovery(&self) {
        self.inner
            .device_recovery_count
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Transform one host output callback buffer in place. Zero allocations,
    /// zero blocking locks, safe on realtime audio threads. Applies smooth
    /// per-frame linear gain ramps across master volume, SFX volume, custom
    /// music track volume, and mute transitions so slider drags and track
    /// changes never zipper or click.
    pub fn process_buffer_in_place(&self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        let effectively_muted = self.muted() || self.unfocused_muted();
        let target_master = if effectively_muted {
            0.0
        } else {
            self.volume() * self.stall_gain()
        };
        let target_sfx = self.sfx_volume();
        let target_music_vol = self.music_volume();
        let pack_enabled = self.custom_audio_pack_enabled();
        let limiter_enabled = self.limiter_enabled();

        let Ok(mut mixer_guard) = self.inner.mixer.try_lock() else {
            // Unreachable under single-callback ownership; fail-safe without blocking.
            let combined = target_master * target_sfx;
            for sample in samples.iter_mut() {
                *sample = apply_presentation_sample(*sample, combined, false, limiter_enabled);
            }
            return;
        };
        let mixer = &mut *mixer_guard;

        // Drain lock-free track commands. When an audible track is stopped or
        // replaced, keep it in `fading_out` for this callback buffer so it
        // ramps smoothly to 0.0 (crossfading with any incoming track) rather
        // than cutting with a step discontinuity.
        while let Some(cmd) = self.inner.music_commands.pop() {
            match cmd {
                MusicPlaybackCommand::Play { track, generation } => {
                    if let Some(prev) = mixer.active_track.replace(track) {
                        if mixer.last_music_gain > 1e-6 {
                            if let Some(old_fade) = mixer.fading_out.replace(FadingOutTrack {
                                track: prev,
                                cursor_frame: mixer.cursor_frame,
                                start_gain: mixer.last_music_gain,
                            }) {
                                let _ = self.inner.reclaim_tracks.push(old_fade.track);
                            }
                        } else {
                            let _ = self.inner.reclaim_tracks.push(prev);
                        }
                    }
                    mixer.active_generation = generation;
                    mixer.cursor_frame = 0;
                    // Incoming track ramps in from 0.0 while outgoing track fades out.
                    mixer.last_music_gain = 0.0;
                }
                MusicPlaybackCommand::Stop => {
                    if let Some(prev) = mixer.active_track.take() {
                        if mixer.last_music_gain > 1e-6 {
                            if let Some(old_fade) = mixer.fading_out.replace(FadingOutTrack {
                                track: prev,
                                cursor_frame: mixer.cursor_frame,
                                start_gain: mixer.last_music_gain,
                            }) {
                                let _ = self.inner.reclaim_tracks.push(old_fade.track);
                            }
                        } else {
                            let _ = self.inner.reclaim_tracks.push(prev);
                        }
                    }
                    mixer.active_generation = 0;
                    mixer.cursor_frame = 0;
                    mixer.last_music_gain = 0.0;
                }
            }
        }

        // Guard against a host sample-rate change (e.g. device-loss recovery
        // opening a 44.1 kHz stream while a 48 kHz track was playing): fade
        // out and retire the mismatched track instead of playing off-pitch.
        let live_host_rate = self.host_sample_rate_hz();
        if let Some(ref track) = mixer.active_track {
            if track.sample_rate_hz() != live_host_rate {
                if let Some(prev) = mixer.active_track.take() {
                    if mixer.last_music_gain > 1e-6 {
                        if let Some(old_fade) = mixer.fading_out.replace(FadingOutTrack {
                            track: prev,
                            cursor_frame: mixer.cursor_frame,
                            start_gain: mixer.last_music_gain,
                        }) {
                            let _ = self.inner.reclaim_tracks.push(old_fade.track);
                        }
                    } else {
                        let _ = self.inner.reclaim_tracks.push(prev);
                    }
                }
                let retired_gen = mixer.active_generation;
                mixer.active_generation = 0;
                mixer.cursor_frame = 0;
                mixer.last_music_gain = 0.0;
                if retired_gen != 0 {
                    self.inner
                        .ended_generation
                        .store(retired_gen, Ordering::Release);
                }
                self.inner.rate_mismatch_flag.store(true, Ordering::Release);
            }
        }

        let has_track = mixer.active_track.is_some();
        let has_fading = mixer.fading_out.is_some();
        let active_guest_duck = if pack_enabled {
            mixer
                .active_track
                .as_ref()
                .map_or(1.0, |t| t.guest_duck_gain())
        } else {
            1.0
        };
        let active_track_gain = if pack_enabled {
            mixer.active_track.as_ref().map_or(0.0, |t| t.track_gain())
        } else {
            0.0
        };

        let target_guest = target_sfx * active_guest_duck;
        let target_music = if pack_enabled && has_track {
            target_music_vol * active_track_gain
        } else {
            0.0
        };

        let prev_master = mixer.last_master_gain;
        let prev_guest = mixer.last_guest_gain;
        let prev_music = mixer.last_music_gain;

        let master_ramping = (target_master - prev_master).abs() > 1e-6;
        let guest_ramping = (target_guest - prev_guest).abs() > 1e-6;
        let music_ramping = (target_music - prev_music).abs() > 1e-6;
        let any_ramping = master_ramping || guest_ramping || music_ramping;

        // Fast path: no active or fading custom music track and no ramping.
        if !has_track && !has_fading && !any_ramping {
            if target_master == 0.0 || target_guest == 0.0 {
                samples.fill(0.0);
                return;
            }
            let combined = target_master * target_guest;
            if (combined - 1.0).abs() <= f32::EPSILON && !limiter_enabled {
                return;
            }
            for sample in samples.iter_mut() {
                *sample = apply_presentation_sample(*sample, combined, false, limiter_enabled);
            }
            return;
        }

        let stereo_frames = samples.len() / 2;
        let has_odd_tail = (samples.len() & 1) == 1;
        let steps = (stereo_frames + usize::from(has_odd_tail)).max(1) as f32;
        let mut mixed_music_frames = 0u64;
        let mut finished_track = false;

        let sample_track_frame =
            |track: &audio_pack::PreparedMusicTrack, cursor: &mut usize| -> (f32, f32, bool) {
                let end_limit = if track.loop_track() {
                    track.loop_end_frame()
                } else {
                    track.frame_count()
                };
                let cur = *cursor;
                if cur < end_limit {
                    let pcm = track.stereo_samples();
                    let off = cur * 2;
                    let pair = (pcm[off], pcm[off + 1]);
                    let next_cur = cur + 1;
                    if next_cur >= end_limit {
                        if track.loop_track() {
                            *cursor = track.loop_start_frame();
                            (pair.0, pair.1, false)
                        } else {
                            *cursor = next_cur;
                            (pair.0, pair.1, true)
                        }
                    } else {
                        *cursor = next_cur;
                        (pair.0, pair.1, false)
                    }
                } else {
                    (0.0, 0.0, true)
                }
            };

        for frame_idx in 0..stereo_frames {
            let t = (frame_idx + 1) as f32 / steps;
            let master_g = if master_ramping {
                prev_master + (target_master - prev_master) * t
            } else {
                target_master
            };
            let guest_g = if guest_ramping {
                prev_guest + (target_guest - prev_guest) * t
            } else {
                target_guest
            };
            let music_g = if music_ramping {
                prev_music + (target_music - prev_music) * t
            } else {
                target_music
            };

            let (mut ml, mut mr) = if let Some(track) = mixer.active_track.as_ref() {
                let (l, r, ended) = sample_track_frame(track, &mut mixer.cursor_frame);
                finished_track = ended;
                if music_g > 0.0 {
                    mixed_music_frames += 1;
                }
                (l * music_g, r * music_g)
            } else {
                (0.0, 0.0)
            };

            if let Some(fading) = mixer.fading_out.as_mut() {
                let fade_g = fading.start_gain * (1.0 - t);
                let (fl, fr, _ended) = sample_track_frame(&fading.track, &mut fading.cursor_frame);
                ml += fl * fade_g;
                mr += fr * fade_g;
            }

            if finished_track {
                if let Some(prev) = mixer.active_track.take() {
                    let _ = self.inner.reclaim_tracks.push(prev);
                }
                let retired_gen = mixer.active_generation;
                mixer.active_generation = 0;
                mixer.cursor_frame = 0;
                if retired_gen != 0 {
                    self.inner
                        .ended_generation
                        .store(retired_gen, Ordering::Release);
                }
                finished_track = false;
            }

            let base = frame_idx * 2;
            let gl = samples[base];
            let gr = samples[base + 1];
            let mix_l = if gl.is_finite() { gl * guest_g } else { 0.0 } + ml;
            let mix_r = if gr.is_finite() { gr * guest_g } else { 0.0 } + mr;
            samples[base] = apply_presentation_sample(mix_l, master_g, false, limiter_enabled);
            samples[base + 1] = apply_presentation_sample(mix_r, master_g, false, limiter_enabled);
        }

        if let Some(done_fade) = mixer.fading_out.take() {
            let _ = self.inner.reclaim_tracks.push(done_fade.track);
        }

        if has_odd_tail {
            let last_idx = samples.len() - 1;
            let g = samples[last_idx];
            let mixed = if g.is_finite() { g * target_guest } else { 0.0 };
            samples[last_idx] =
                apply_presentation_sample(mixed, target_master, false, limiter_enabled);
        }

        if mixed_music_frames > 0 {
            self.inner
                .music_frames_mixed
                .fetch_add(mixed_music_frames, Ordering::Relaxed);
        }

        mixer.last_master_gain = target_master;
        mixer.last_guest_gain = target_guest;
        mixer.last_music_gain = if mixer.active_track.is_some() {
            target_music
        } else {
            0.0
        };
    }
}

/// A real `AudioBackend` backed by a live `cpal` output stream. Consumes
/// interleaved i16 PCM (see `AudioBackend::queue_samples`) into a shared
/// ring buffer; cpal's own audio callback (running on its own realtime
/// thread once the host stream is preactivated) drains that ring buffer into
/// the actual host output stream only after the first authoritative AI DMA
/// start, underrunning with silence rather than blocking if the ring runs dry.
pub struct CpalBackend {
    ring: RealtimeOutputProducer,
    channels: ChannelCount,
    stream: Option<HostStream>,
    host_stream_played_at: Option<std::time::Instant>,
    pcm_delivery_gate: Arc<HostPcmDeliveryGate>,
    stream_start_gate: HostStreamStartGate,
    stream_start: Option<AudioStreamStartLandmark>,
    first_callback_ns_plus_one: Arc<AtomicU64>,
    /// The rate the host stream actually runs at, negotiated in [`create`]:
    /// the requested guest rate when the device accepts it, else the
    /// device's default output rate (macOS commonly rejects the N64's
    /// 32 kHz). Playing guest-rate samples on a faster stream without
    /// conversion starves the ring ~proportionally and the callback's
    /// zero-fill turns that into loud static -- hence [`BandlimitedResampler`].
    /// The host callback itself writes `f32`, CoreAudio's native path on macOS;
    /// the emulated AI/ring stays i16 until that final device boundary.
    stream_rate_hz: Option<HostSampleRateHz>,
    /// The guest-side production rate the queued samples arrive at. Seeded
    /// from the `create` config, updated live by `set_frequency`
    /// (`osAiSetFrequency`).
    guest_rate_hz: Option<GuestSampleRateHz>,
    /// Exact guest DAC rate used by producer-side resampling. The whole-Hz
    /// field remains for compatibility telemetry and sync-probe frequency
    /// analysis, never as the exact conversion authority.
    guest_sample_period: Option<AiSamplePeriod>,
    resampler: BandlimitedResampler,
    depth_control: rate_control::RingDepthControl,
    /// Reused producer-side conversion storage. Its capacity is reserved from
    /// the exact rate ratio before resampling, avoiding a guaranteed growth
    /// allocation for common 28.8/32 kHz -> 48 kHz conversion.
    resample_output: Vec<i16>,
    /// One-shot flag so ring-overflow drops are reported loudly exactly once
    /// per stream, not once per queue call.
    warned_overflow: bool,
    callback_count: Arc<AtomicU64>,
    requested_sample_slots: Arc<AtomicU64>,
    underrun_sample_slots: Arc<AtomicU64>,
    contention_sample_slots: Arc<AtomicU64>,
    dropped_sample_slots: u64,
    late_callbacks: Arc<AtomicU64>,
    max_callback_gap_us: Arc<AtomicU64>,
    output_dump: Option<PcmStreamDump>,
    output_dump_checked: bool,
    sync_probe: Option<AudioSyncProbeProducer>,
    sync_probe_shared: Arc<AudioSyncProbeShared>,
    sync_probe_epoch: std::time::Instant,
    presentation_shared: Arc<AudioPresentationShared>,
    pending_queue_dma_id: Option<fn64_runtime::AiDmaId>,
    host_execution_probe: Option<HostExecutionProbe>,
    buffer_probe: Option<AudioBufferProbe>,
    device_recovery: DeviceLossRecovery,
    output_controls: AudioPresentationControls,
    #[cfg(test)]
    scripted_streams: Option<ScriptedStreamFactory>,
}

impl Default for CpalBackend {
    fn default() -> Self {
        CpalBackend::new()
    }
}

impl CpalBackend {
    pub fn new() -> Self {
        CpalBackend {
            // Replaced by the fully sized ring before a stream can start.
            ring: RealtimeOutputProducer::with_capacity(1),
            channels: ChannelCount::STEREO,
            stream: None,
            host_stream_played_at: None,
            pcm_delivery_gate: Arc::new(HostPcmDeliveryGate::default()),
            stream_start_gate: HostStreamStartGate::default(),
            stream_start: None,
            first_callback_ns_plus_one: Arc::new(AtomicU64::new(0)),
            stream_rate_hz: None,
            guest_rate_hz: None,
            guest_sample_period: None,
            resampler: BandlimitedResampler::new(),
            depth_control: rate_control::RingDepthControl::default(),
            resample_output: Vec::new(),
            warned_overflow: false,
            callback_count: Arc::new(AtomicU64::new(0)),
            requested_sample_slots: Arc::new(AtomicU64::new(0)),
            underrun_sample_slots: Arc::new(AtomicU64::new(0)),
            contention_sample_slots: Arc::new(AtomicU64::new(0)),
            dropped_sample_slots: 0,
            late_callbacks: Arc::new(AtomicU64::new(0)),
            max_callback_gap_us: Arc::new(AtomicU64::new(0)),
            output_dump: None,
            output_dump_checked: false,
            sync_probe: None,
            sync_probe_shared: Arc::new(AudioSyncProbeShared::default()),
            sync_probe_epoch: std::time::Instant::now(),
            presentation_shared: Arc::new(AudioPresentationShared::new()),
            pending_queue_dma_id: None,
            host_execution_probe: None,
            buffer_probe: None,
            device_recovery: DeviceLossRecovery::new(DEVICE_RECOVERY_COOLDOWN),
            output_controls: AudioPresentationControls::new(),
            #[cfg(test)]
            scripted_streams: None,
        }
    }

    /// Clone a handle to this backend's lock-free host presentation controls
    /// (master volume, mute, mute-on-unfocus, dynamic limiter, and recovery count).
    pub fn presentation_controls(&self) -> AudioPresentationControls {
        self.output_controls.clone()
    }

    /// Rebind a failed host stream to the current default output device once
    /// its cooldown allows. Runs on the emulation thread from the delivery
    /// entry points, never from the cpal error callback.
    fn poll_device_recovery(&mut self) {
        self.poll_device_recovery_at(std::time::Instant::now());
    }

    fn poll_device_recovery_at(&mut self, now: std::time::Instant) {
        let Some(config) = self.device_recovery.begin_attempt(now) else {
            return;
        };
        match self.recover_stream(&config) {
            Ok(()) => {
                self.output_controls.record_device_recovery();
                eprintln!(
                    "fn64-audio: host output stream RECOVERED on the current default device \
                     ({} Hz stream; queued host audio was lost with the old device)",
                    self.stream_rate_hz.map_or(0, HostSampleRateHz::get)
                );
            }
            Err(error) => {
                self.device_recovery
                    .attempt_failed(std::time::Instant::now().max(now));
                eprintln!(
                    "fn64-audio: host output stream recovery FAILED ({error}); retrying after {} ms",
                    self.device_recovery.cooldown.as_millis()
                );
            }
        }
    }

    /// Replace the failed stream. Nothing is committed until the replacement
    /// exists and, if its predecessor had been started, plays; on failure the
    /// dead stream and its armed error flag stay installed so the next due
    /// poll retries.
    ///
    /// Guest-facing ledgers survive: the presentation ledger and the
    /// stream-start gate still hold admissions for DMAs queued on the dead
    /// stream (in the AI FIFO or not yet promoted), whose later starts must
    /// find them; the exact guest DAC period is live `osAiSetFrequency` state,
    /// not a property of the host device.
    fn recover_stream(&mut self, cfg: &AudioConfig) -> Result<(), AudioError> {
        let wiring = HostStreamWiring::fresh();
        let built = self.build_host_stream(cfg, &wiring)?;
        let was_played = self.host_stream_played_at.is_some();
        if was_played {
            built.stream.play().map_err(|error| AudioError::Backend {
                backend: "cpal",
                reason: format!("stream.play failed after device recovery: {error}"),
            })?;
        }
        self.pcm_delivery_gate = wiring.pcm_delivery_gate;
        self.first_callback_ns_plus_one = wiring.first_callback_ns_plus_one;
        self.ring = built.ring;
        self.stream_rate_hz = Some(built.stream_rate_hz);
        self.output_controls
            .set_host_sample_rate_hz(built.stream_rate_hz);
        self.reset_resampler();
        self.stream = Some(built.stream);
        self.device_recovery.install_stream(*cfg, built.error_flag);
        // After the retiring stream dropped (cpal stops its callbacks on
        // drop): anchors measured on the lost device must not share the live
        // continuity generation.
        self.presentation_shared.invalidate();
        if was_played {
            self.host_stream_played_at = Some(std::time::Instant::now());
        }
        if matches!(
            self.stream_start_gate.state,
            HostStreamStartState::Playing(_)
        ) {
            self.pcm_delivery_gate.activate();
        }
        Ok(())
    }

    fn reset_resampler(&mut self) {
        self.resampler = BandlimitedResampler::new();
        self.depth_control = rate_control::RingDepthControl::default();
    }

    /// Attach host-only callback attribution before [`AudioBackend::create`].
    /// The caller may retain another clone to set phases and drain events.
    pub fn install_host_execution_probe(&mut self, probe: HostExecutionProbe) {
        assert!(
            self.stream.is_none(),
            "host execution probe must be installed before audio stream creation"
        );
        self.host_execution_probe = Some(probe);
    }

    /// Attach content-free queue/callback calibration before stream creation.
    pub fn install_buffer_probe(&mut self, probe: AudioBufferProbe) {
        assert!(
            self.stream.is_none(),
            "audio buffer probe must be installed before audio stream creation"
        );
        self.buffer_probe = Some(probe);
    }

    /// The negotiated host stream rate, once `create` has succeeded.
    pub fn stream_rate_hz(&self) -> Option<HostSampleRateHz> {
        self.stream.as_ref()?;
        self.stream_rate_hz
    }

    /// Start the host device stream while guest PCM delivery remains gated.
    ///
    /// A shell should call this after [`AudioBackend::create`] and before it
    /// establishes the emulation wall epoch. Until the first authoritative AI
    /// DMA start, realtime callbacks emit content-neutral silence without
    /// inspecting the PCM ring or advancing delivery health/continuity.
    pub fn preactivate_host_stream(&mut self) -> Result<(), AudioError> {
        if self.host_stream_played_at.is_some() {
            return Err(AudioError::Backend {
                backend: "cpal",
                reason: "host stream was preactivated more than once".to_owned(),
            });
        }
        let stream = self
            .stream
            .as_ref()
            .ok_or(AudioError::NotReady("create() not called"))?;
        stream.play().map_err(|error| AudioError::Backend {
            backend: "cpal",
            reason: format!("stream.play failed during host preactivation: {error}"),
        })?;
        self.host_stream_played_at = Some(std::time::Instant::now());
        Ok(())
    }

    fn redeem_stream_start(
        &mut self,
        authorization: Option<HostStreamStartAuthorization>,
    ) -> Result<(), AudioError> {
        let Some(authorization) = authorization else {
            return Ok(());
        };
        let stream = self
            .stream
            .as_ref()
            .expect("stream-start authority requires a created stream");
        let play_returned_at = match self.host_stream_played_at {
            Some(played_at) => played_at,
            None => {
                stream.play().map_err(|error| AudioError::Backend {
                    backend: "cpal",
                    reason: format!("stream.play failed for first active AI DMA: {error}"),
                })?;
                let played_at = std::time::Instant::now();
                self.host_stream_played_at = Some(played_at);
                played_at
            }
        };
        let source = authorization.0;
        if let HostStreamStartSource::ActiveDma {
            payload,
            started_at,
        } = source
        {
            self.stream_start = Some(AudioStreamStartLandmark {
                dma_id: payload.id,
                payload_queued_at: payload.queued_at,
                dma_started_at: started_at,
                play_returned_at,
                delivery_activated_at: std::time::Instant::now(),
                first_callback_at: None,
            });
        }
        let pcm_delivery_gate = Arc::clone(&self.pcm_delivery_gate);
        self.stream_start_gate.redeem(authorization, move || {
            // Exact interleaving closed: the realtime callback may race the
            // first active-DMA notification after its PCM was queued. If its
            // Acquire observes Inactive it emits silence without draining;
            // after this Release every guest start/landmark write above is
            // visible before it can
            // drain that DMA. The callback can therefore neither consume PCM
            // before AI start authority nor publish playback against missing
            // guest-start metadata.
            pcm_delivery_gate.activate();
            Ok(())
        })?;
        Ok(())
    }
}

const OUTPUT_STREAM_DUMP_SECONDS: u64 = 12;

/// Dump length cap in seconds: `FN64_DUMP_AUDIO_OUTPUT_STREAM_SECONDS`
/// overrides the 12 s default (diagnostic sessions hunting a defect deep in
/// an attract sequence need minutes, not seconds).
fn output_stream_dump_seconds() -> u64 {
    static SECONDS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SECONDS.get_or_init(|| {
        crate::diag_env::diag_env("FN64_DUMP_AUDIO_OUTPUT_STREAM_SECONDS")
            .and_then(|value| value.parse().ok())
            .unwrap_or(OUTPUT_STREAM_DUMP_SECONDS)
    })
}

struct PcmStreamDump {
    file: std::fs::File,
    path: std::path::PathBuf,
    sample_rate_hz: HostSampleRateHz,
    channels: ChannelCount,
    samples_written: u64,
    buffers_written: u64,
}

impl PcmStreamDump {
    fn maybe_create_from_env(
        sample_rate_hz: HostSampleRateHz,
        channels: ChannelCount,
    ) -> Option<Self> {
        let path = crate::diag_env::diag_env("FN64_DUMP_AUDIO_OUTPUT_STREAM_PCM")?;
        let path = std::path::PathBuf::from(path);
        match std::fs::File::create(&path) {
            Ok(file) => {
                eprintln!(
                    "fn64-audio: capturing up to {}s of post-resample {channels}-channel PCM at {sample_rate_hz} Hz to {path:?}",
                    output_stream_dump_seconds()
                );
                Some(PcmStreamDump {
                    file,
                    path,
                    sample_rate_hz,
                    channels,
                    samples_written: 0,
                    buffers_written: 0,
                })
            }
            Err(error) => {
                eprintln!("fn64-audio: failed to create post-resample PCM dump: {error}");
                None
            }
        }
    }

    fn write_samples(&mut self, samples: &[i16]) {
        use std::io::Write as _;

        let max_samples = u64::from(self.sample_rate_hz.get())
            .saturating_mul(u64::from(self.channels.get()))
            .saturating_mul(output_stream_dump_seconds());
        let remaining = max_samples.saturating_sub(self.samples_written);
        let take = usize::try_from(remaining.min(samples.len() as u64)).unwrap_or(samples.len());
        if take == 0 {
            return;
        }
        let bytes: Vec<u8> = samples[..take]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        if let Err(error) = self.file.write_all(&bytes) {
            eprintln!("fn64-audio: failed to append post-resample PCM dump: {error}");
            return;
        }
        self.samples_written += take as u64;
        self.buffers_written += 1;
        let meta = format!(
            "format=s16le\nchannels={}\nsample_rate_hz={}\nsample_slots={}\nframes={}\nbuffers={}\nseconds={:.6}\n",
            self.channels,
            self.sample_rate_hz,
            self.samples_written,
            self.samples_written / u64::from(self.channels.get()),
            self.buffers_written,
            self.samples_written as f64
                / f64::from(self.channels.get())
                / f64::from(self.sample_rate_hz.get()),
        );
        if let Err(error) = std::fs::write(self.path.with_extension("meta"), meta) {
            eprintln!("fn64-audio: failed to update post-resample PCM metadata: {error}");
        }
        if self.samples_written == max_samples {
            eprintln!(
                "fn64-audio: completed {OUTPUT_STREAM_DUMP_SECONDS}s post-resample PCM capture at {:?}",
                self.path
            );
        }
    }
}

fn output_stream_dump_arm_on_nonzero() -> bool {
    static ARM_ON_NONZERO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ARM_ON_NONZERO
        .get_or_init(|| crate::diag_env::diag_env_present("FN64_DUMP_AUDIO_STREAM_ARM_ON_NONZERO"))
}

/// Stateful band-limited resampler over interleaved `i16` frames. It keeps
/// enough past and future input frames for a windowed-sinc interpolation
/// kernel, so chunked `queue_samples` input is sample-identical to one large
/// call while avoiding the high-frequency images produced by linear
/// interpolation.
struct BandlimitedResampler {
    frames: Vec<i16>,
    channels: Option<ChannelCount>,
    in_period: Option<AiSamplePeriod>,
    out_hz: Option<HostSampleRateHz>,
    correction: rate_control::RateCorrection,
    /// Fractional read position in input-frame coordinates. Keeping the phase
    /// as an integer rational prevents long-running chunk boundaries from
    /// accumulating floating-point step error.
    phase_numerator: u128,
    phase_denominator: u128,
    pending_landmarks: VecDeque<(LandmarkKind, fn64_runtime::AiDmaId, f64)>,
}

impl BandlimitedResampler {
    const RADIUS: isize = 16;

    fn new() -> Self {
        BandlimitedResampler {
            frames: Vec::new(),
            channels: None,
            in_period: None,
            out_hz: None,
            correction: rate_control::RateCorrection::UNITY,
            phase_numerator: 0,
            phase_denominator: 1,
            pending_landmarks: VecDeque::new(),
        }
    }

    /// Convert `input` (interleaved, `channels` per frame, produced at
    /// `in_hz`) to `out_hz`, appending to `out`. Equal rates land every read on
    /// an input frame, where the kernel returns that frame exactly.
    #[cfg(test)]
    fn process(
        &mut self,
        input: GuestPcm16<'_>,
        in_hz: GuestSampleRateHz,
        out_hz: HostSampleRateHz,
        out: &mut Vec<i16>,
    ) {
        let _ = self.process_tagged(
            input,
            AiSamplePeriod::new(in_hz.get(), 1),
            out_hz,
            rate_control::RateCorrection::UNITY,
            OutputLandmarks::default(),
            out,
        );
    }

    fn process_tagged(
        &mut self,
        input: GuestPcm16<'_>,
        in_period: AiSamplePeriod,
        out_hz: HostSampleRateHz,
        correction: rate_control::RateCorrection,
        landmarks: OutputLandmarks,
        out: &mut Vec<i16>,
    ) -> OutputLandmarks {
        let channels = input.channels();
        let channel_slots = channels.as_usize();
        if self.channels != Some(channels) || self.out_hz != Some(out_hz) {
            self.reset();
            self.channels = Some(channels);
            self.out_hz = Some(out_hz);
        }
        if self.in_period != Some(in_period) || self.correction != correction {
            self.in_period = Some(in_period);
            self.correction = correction;
            self.retune(
                u128::from(in_period.dacrate_plus_one())
                    * u128::from(out_hz.get())
                    * u128::from(correction.parts()),
            );
        }

        let in_frames = input.samples().len() / channel_slots;
        let buffered_frames = self.frames.len() / channel_slots;
        if let Some((id, frame)) = landmarks.presentation {
            self.pending_landmarks.push_back((
                LandmarkKind::Presentation,
                id,
                (buffered_frames + frame) as f64,
            ));
        }
        if let Some((id, frame)) = landmarks.sync {
            self.pending_landmarks.push_back((
                LandmarkKind::Sync,
                id,
                (buffered_frames + frame) as f64,
            ));
        }
        self.frames
            .extend_from_slice(&input.samples()[..in_frames * channel_slots]);
        let total_frames = self.frames.len() / channel_slots;
        if total_frames == 0 {
            return OutputLandmarks::default();
        }

        let step_numerator = u128::from(in_period.video_clock_hz())
            * u128::from(rate_control::RateCorrection::PARTS);
        let mut crossed = OutputLandmarks::default();
        let mut surround_sums = if channel_slots > 2 {
            vec![0.0; channel_slots]
        } else {
            Vec::new()
        };
        while self.phase_numerator
            + u128::try_from(Self::RADIUS).expect("positive resampler radius")
                * self.phase_denominator
            < total_frames as u128 * self.phase_denominator
        {
            let phase = self.phase_numerator as f64 / self.phase_denominator as f64;
            while self
                .pending_landmarks
                .front()
                .is_some_and(|entry| phase >= entry.2)
            {
                let (kind, id, _) = self
                    .pending_landmarks
                    .pop_front()
                    .expect("front was observed");
                crossed.record(kind, id, out.len());
            }
            match channel_slots {
                1 => self.append_frame(phase, &mut [0.0], out),
                2 => self.append_frame(phase, &mut [0.0; 2], out),
                _ => self.append_frame(phase, &mut surround_sums, out),
            }
            self.phase_numerator += step_numerator;
        }

        let phase_floor = self.phase_numerator / self.phase_denominator;
        let keep_from =
            usize::try_from(phase_floor.saturating_sub(u128::try_from(Self::RADIUS).unwrap()))
                .unwrap_or(usize::MAX);
        if keep_from > 0 {
            self.frames.drain(..keep_from * channel_slots);
            self.phase_numerator -= keep_from as u128 * self.phase_denominator;
            for (_, _, position) in &mut self.pending_landmarks {
                *position -= keep_from as f64;
            }
        }
        crossed
    }

    /// Change the step size and keep the read position and filter history, so a
    /// new ratio starts at the exact frame the old one stopped at.
    fn retune(&mut self, denominator: u128) {
        self.phase_numerator =
            (self.phase_numerator * denominator + self.phase_denominator / 2)
                / self.phase_denominator;
        self.phase_denominator = denominator;
    }

    fn reset(&mut self) {
        self.frames.clear();
        self.channels = None;
        self.in_period = None;
        self.out_hz = None;
        self.phase_numerator = 0;
        self.phase_denominator = 1;
        self.pending_landmarks.clear();
    }

    #[cfg(test)]
    fn output_samples_hint(
        input: GuestPcm16<'_>,
        in_hz: GuestSampleRateHz,
        out_hz: HostSampleRateHz,
    ) -> usize {
        Self::output_samples_hint_for_period(
            input,
            AiSamplePeriod::new(in_hz.get(), 1),
            out_hz,
            rate_control::RateCorrection::UNITY,
        )
    }

    fn output_samples_hint_for_period(
        input: GuestPcm16<'_>,
        in_period: AiSamplePeriod,
        out_hz: HostSampleRateHz,
        correction: rate_control::RateCorrection,
    ) -> usize {
        let channels = input.channels().as_usize();
        let input_frames = input.samples().len() / channels;
        let output_frames =
            resampled_output_frames_ceil(input_frames as u128, in_period, out_hz)
                .saturating_mul(u128::from(correction.parts()))
                .div_ceil(u128::from(rate_control::RateCorrection::PARTS))
                .saturating_add(1);
        usize::try_from(output_frames.saturating_mul(channels as u128)).unwrap_or(usize::MAX)
    }

    #[inline]
    fn append_frame(&self, pos: f64, sums: &mut [f64], out: &mut Vec<i16>) {
        let channels = sums.len();
        let frame_count = self.frames.len() / channels;
        let center = pos.floor() as isize;
        let weights = Self::kernel(pos - center as f64);
        sums.fill(0.0);
        for (index, weight) in (center - Self::RADIUS + 1..).zip(weights) {
            let clamped = index.clamp(0, frame_count.saturating_sub(1) as isize) as usize;
            let start = clamped * channels;
            for (sum, sample) in sums.iter_mut().zip(&self.frames[start..start + channels]) {
                *sum += f64::from(*sample) * weight;
            }
        }
        for &sum in sums.iter() {
            out.push(sum.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
        }
    }

    /// Blackman-windowed sinc weights, normalized to unit DC gain, for the
    /// `2 * RADIUS` frames around a read `fraction` past the center frame.
    /// Tap `k` is `fraction - k` away, so its sine and window cosine follow
    /// from one evaluation of each by the angle-difference identities.
    fn kernel(fraction: f64) -> [f64; 2 * Self::RADIUS as usize] {
        use std::f64::consts::PI;
        const TAPS: usize = 2 * BandlimitedResampler::RADIUS as usize;
        static TAP_ANGLES: std::sync::OnceLock<[(f64, f64); TAPS]> = std::sync::OnceLock::new();
        let first = 1 - Self::RADIUS;
        let angles = TAP_ANGLES.get_or_init(|| {
            std::array::from_fn(|tap| {
                (PI * (first + tap as isize) as f64 / Self::RADIUS as f64).sin_cos()
            })
        });
        let sine = (PI * fraction).sin();
        let (window_sin, window_cos) = (PI * fraction / Self::RADIUS as f64).sin_cos();
        let mut total = 0.0;
        let mut weights = std::array::from_fn(|tap| {
            let offset = first + tap as isize;
            let distance = fraction - offset as f64;
            let sinc = if distance.abs() < f64::EPSILON {
                1.0
            } else {
                (if offset % 2 == 0 { sine } else { -sine }) / (PI * distance)
            };
            let (tap_sin, tap_cos) = angles[tap];
            let cos = window_cos * tap_cos + window_sin * tap_sin;
            let weight = sinc * (0.42 + 0.5 * cos + 0.08 * (2.0 * cos * cos - 1.0));
            total += weight;
            weight
        });
        for weight in &mut weights {
            *weight /= total;
        }
        weights
    }
}

fn resampled_output_frames_ceil(
    input_frames: u128,
    in_period: AiSamplePeriod,
    out_hz: HostSampleRateHz,
) -> u128 {
    input_frames
        .saturating_mul(u128::from(in_period.dacrate_plus_one()))
        .saturating_mul(u128::from(out_hz.get()))
        .div_ceil(u128::from(in_period.video_clock_hz()))
}

#[cfg(test)]
fn tone(frames: usize, hz: f64, sample_rate: f64, amplitude: f64) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * 2);
    for n in 0..frames {
        let s = (amplitude * (2.0 * std::f64::consts::PI * hz * n as f64 / sample_rate).sin())
            .round() as i16;
        out.push(s);
        out.push(s);
    }
    out
}

#[cfg(test)]
fn goertzel_power_mono(samples: &[i16], channels: usize, sample_rate: f64, target_hz: f64) -> f64 {
    let frames = samples.len() / channels;
    let omega = 2.0 * std::f64::consts::PI * target_hz / sample_rate;
    let coeff = 2.0 * omega.cos();
    let mut s_prev = 0.0;
    let mut s_prev2 = 0.0;
    for frame in samples.chunks_exact(channels) {
        let s = frame[0] as f64 + coeff * s_prev - s_prev2;
        s_prev2 = s_prev;
        s_prev = s;
    }
    let power = s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2;
    power / frames.max(1) as f64
}

#[cfg(test)]
fn linear_resample_for_quality_test(
    input: &[i16],
    channels: usize,
    in_hz: u32,
    out_hz: u32,
) -> Vec<i16> {
    let in_frames = input.len() / channels;
    let mut out = Vec::new();
    let step = in_hz as f64 / out_hz as f64;
    let mut pos = 0.0;
    while pos < in_frames.saturating_sub(1) as f64 {
        let i = pos as usize;
        let frac = pos - i as f64;
        for ch in 0..channels {
            let a = input[i * channels + ch] as f64;
            let b = input[(i + 1) * channels + ch] as f64;
            out.push((a + (b - a) * frac).round() as i16);
        }
        pos += step;
    }
    out
}

impl CpalBackend {
    /// Open an output stream for `cfg` on the current default device, wired
    /// to the backend's shared ledgers and to `wiring`. Changes no backend
    /// state; the caller commits the result.
    fn build_host_stream(
        &mut self,
        cfg: &AudioConfig,
        wiring: &HostStreamWiring,
    ) -> Result<BuiltHostStream, AudioError> {
        let stream_error_flag = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        if let Some(factory) = self.scripted_streams.as_mut() {
            let (stream, stream_rate_hz) = factory(cfg)?;
            let ring_capacity =
                (stream_rate_hz.get() as usize / 4).max(1) * cfg.channels.as_usize();
            let (ring, _callback_ring) = realtime_output_transport(ring_capacity);
            return Ok(BuiltHostStream {
                stream: HostStream::Scripted(stream),
                ring,
                stream_rate_hz,
                error_flag: stream_error_flag,
            });
        }
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(AudioError::Backend {
            backend: "cpal",
            reason: "no default output device".to_string(),
        })?;

        let build = |rate_hz: HostSampleRateHz| {
            let stream_config = StreamConfig {
                channels: cfg.channels.get(),
                sample_rate: rate_hz.get(),
                buffer_size: cpal::BufferSize::Default,
            };
            // Allocate the complete 250 ms latency bound before cpal can run
            // its callback. `OutputRing::push_dma` evicts before appending, so
            // neither sample nor DMA-span storage grows on either thread.
            let ring_capacity = (rate_hz.get() as usize / 4).max(1) * cfg.channels.as_usize();
            let initial_preset = self.output_controls.latency_preset();
            let (ring, callback_ring) = realtime_output_transport(ring_capacity);
            let mut callback_ring =
                callback_ring.with_declick_for_preset(cfg.channels, rate_hz, initial_preset);
            let stream_channels = cfg.channels;
            let pcm_delivery_gate = Arc::clone(&wiring.pcm_delivery_gate);
            let callback_count = Arc::clone(&self.callback_count);
            let requested_sample_slots = Arc::clone(&self.requested_sample_slots);
            let underrun_sample_slots = Arc::clone(&self.underrun_sample_slots);
            let contention_sample_slots = Arc::clone(&self.contention_sample_slots);
            let late_callbacks = Arc::clone(&self.late_callbacks);
            let max_callback_gap_us = Arc::clone(&self.max_callback_gap_us);
            let sync_probe_shared = Arc::clone(&self.sync_probe_shared);
            let sync_probe_epoch = self.sync_probe_epoch;
            let first_callback_ns_plus_one = Arc::clone(&wiring.first_callback_ns_plus_one);
            let presentation_shared = Arc::clone(&self.presentation_shared);
            let error_presentation_shared = Arc::clone(&self.presentation_shared);
            let error_flag = Arc::clone(&stream_error_flag);
            let host_execution_probe = self.host_execution_probe.clone();
            let buffer_probe = self.buffer_probe.clone();
            let output_controls = self.output_controls.clone();
            let mut last_pull = None;
            device
                .build_output_stream(
                    stream_config,
                    move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                        let now = std::time::Instant::now();
                        if let Some(probe) = buffer_probe.as_ref() {
                            probe.record_callback_geometry(now, data.len());
                        }
                        if !admit_host_pcm_delivery(&pcm_delivery_gate, data) {
                            return;
                        }
                        let active_preset = output_controls.latency_preset();
                        let warmup_floor_slots = HostPcmDeliveryGate::warmup_floor_slots_for_ms(
                            rate_hz,
                            stream_channels,
                            ring_capacity,
                            active_preset.warmup_floor_ms(),
                        );
                        callback_ring.set_declick_reprime_slots(
                            rate_hz.get() as usize
                                * active_preset.declick_reprime_ms()
                                / 1000
                                * stream_channels.as_usize(),
                        );
                        // Warmup floor: even once the first DMA has activated the gate, hold playback
                        // (output silence) until the ring has FIRST built the warmup runway. This
                        // removes the startup underrun without masking any later dip — it latches once.
                        if !pcm_delivery_gate.ready_to_play(
                            callback_ring.ring_sample_slots(),
                            warmup_floor_slots,
                            data.len(),
                            ring_capacity,
                        ) {
                            data.fill(0.0);
                            return;
                        }
                        let host_phase = host_execution_probe
                            .as_ref()
                            .map_or(HostExecutionPhase::Waiting, HostExecutionProbe::phase);
                        let encoded_callback_ns =
                            u64::try_from(now.duration_since(sync_probe_epoch).as_nanos())
                                .unwrap_or(u64::MAX - 1)
                                .saturating_add(1);
                        let _ = first_callback_ns_plus_one.compare_exchange(
                            0,
                            encoded_callback_ns,
                            Ordering::Release,
                            Ordering::Relaxed,
                        );
                        if let Some(last) = last_pull.replace(now) {
                            let gap = now.saturating_duration_since(last);
                            let expected = std::time::Duration::from_secs_f64(
                                data.len() as f64
                                    / f64::from(stream_config.channels)
                                    / f64::from(stream_config.sample_rate),
                            );
                            if gap > expected.mul_f64(1.5) {
                                late_callbacks.fetch_add(1, Ordering::Relaxed);
                            }
                            max_callback_gap_us.fetch_max(
                                u64::try_from(gap.as_micros()).unwrap_or(u64::MAX),
                                Ordering::Relaxed,
                            );
                        }
                        callback_count.fetch_add(1, Ordering::Relaxed);
                        requested_sample_slots.fetch_add(data.len() as u64, Ordering::Relaxed);
                        // Interleaving closed: a producer push racing this
                        // callback publishes whole sample slots atomically;
                        // neither side owns a mutex whose transient contention
                        // could be rendered as a full callback of silence.
                        let outcome = callback_ring.drain_into_f32(data);
                        output_controls.process_buffer_in_place(data);
                        if let Some(probe) = host_execution_probe.as_ref() {
                            probe.record_underrun(now, outcome, host_phase);
                        }
                        let predicted_for = |sample_slot: usize| {
                            let callback_to_playback =
                                info.timestamp().playback - info.timestamp().callback;
                            let frame_offset = sample_slot / usize::from(stream_config.channels);
                            let intra_callback = std::time::Duration::from_secs_f64(
                                frame_offset as f64 / f64::from(stream_config.sample_rate),
                            );
                            now + callback_to_playback + intra_callback
                        };
                        if stream_config.channels == 2 {
                            output_controls.observe_output(now, rate_hz, data);
                        }
                        if let Some((dma_id, sample_slot)) = outcome.landmarks.presentation {
                            let predicted = predicted_for(sample_slot);
                            let encoded_ns = u64::try_from(
                                predicted.duration_since(sync_probe_epoch).as_nanos(),
                            )
                            .unwrap_or(u64::MAX - 1)
                            .saturating_add(1);
                            presentation_shared.record_playback(dma_id, encoded_ns);
                        }
                        if let Some((dma_id, sample_slot)) = outcome.landmarks.sync {
                            let candidate = sync_probe_shared.dma_id.load(Ordering::Acquire);
                            if candidate == dma_id.get() {
                                let predicted = predicted_for(sample_slot);
                                let ns = u64::try_from(
                                    predicted.duration_since(sync_probe_epoch).as_nanos(),
                                )
                                .unwrap_or(u64::MAX - 1)
                                .saturating_add(1);
                                // Publish the generation before the playback
                                // marker's Release. The emulation thread reads
                                // the marker with Acquire before accepting this
                                // generation, while any concurrent invalidation
                                // either precedes this sample or makes the
                                // later live-generation comparison reject it.
                                sync_probe_shared.continuity_generation.store(
                                    presentation_shared.current_generation(),
                                    Ordering::Relaxed,
                                );
                                sync_probe_shared
                                    .predicted_playback_ns_plus_one
                                    .store(ns, Ordering::Release);
                            }
                        }
                        if outcome.underrun_sample_slots != 0
                            || outcome.contention_sample_slots != 0
                        {
                            presentation_shared.invalidate();
                        }
                        if outcome.underrun_sample_slots != 0 {
                            output_controls.record_underrun(outcome.underrun_sample_slots as u64);
                        }
                        underrun_sample_slots
                            .fetch_add(outcome.underrun_sample_slots as u64, Ordering::Relaxed);
                        contention_sample_slots
                            .fetch_add(outcome.contention_sample_slots as u64, Ordering::Relaxed);
                    },
                    move |err| {
                        // Surfaced for the emulation thread to poll (matches
                        // `RenderError`'s stance), never acted on here:
                        // recreating a stream inside its own error callback
                        // would re-enter the host audio API.
                        error_presentation_shared.invalidate();
                        error_flag.store(true, Ordering::Release);
                        eprintln!(
                            "fn64-audio: cpal stream error: {err} (device-loss recovery armed)"
                        );
                    },
                    None,
                )
                .map(|stream| (stream, ring))
        };

        // Prefer a stream at the guest's own rate (no conversion). Devices
        // are allowed to refuse it (macOS CoreAudio commonly rejects the
        // N64's 32 kHz); then run at the device's default rate and let
        // `queue_samples` resample. Never play guest-rate samples on a
        // different-rate stream: the rate mismatch chronically starves or
        // floods the ring and the callback's zero-fill renders that as
        // loud static.
        let requested_host_rate = HostSampleRateHz::new(cfg.sample_rate_hz.get());
        let (stream, ring, stream_rate_hz) = match build(requested_host_rate) {
            Ok((stream, ring)) => (stream, ring, requested_host_rate),
            Err(requested_err) => {
                let default_cfg =
                    device
                        .default_output_config()
                        .map_err(|e| AudioError::Backend {
                            backend: "cpal",
                            reason: format!(
                                "build_output_stream failed at {} Hz ({requested_err}) and \
                                 default_output_config failed: {e}",
                                cfg.sample_rate_hz
                            ),
                        })?;
                let fallback_hz = default_cfg.sample_rate();
                eprintln!(
                    "fn64-audio: device rejected {} Hz ({requested_err}); opening at \
                     device-default {fallback_hz} Hz with band-limited resampling",
                    cfg.sample_rate_hz
                );
                let fallback_rate = HostSampleRateHz::new(fallback_hz);
                let (stream, ring) = build(fallback_rate).map_err(|e| AudioError::Backend {
                    backend: "cpal",
                    reason: format!(
                        "build_output_stream failed at requested {} Hz and at \
                         device-default {fallback_hz} Hz: {e}",
                        cfg.sample_rate_hz
                    ),
                })?;
                (stream, ring, fallback_rate)
            }
        };

        Ok(BuiltHostStream {
            stream: HostStream::Cpal(stream),
            ring,
            stream_rate_hz,
            error_flag: stream_error_flag,
        })
    }

    /// Deliver guest PCM after recovery was polled and any DMA admission was
    /// recorded against the stream that will carry it.
    fn queue_admitted_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        let dma_id = self.pending_queue_dma_id.take();
        if self.stream.is_none() {
            return Err(AudioError::NotReady("create() not called"));
        }
        if pcm.channels() != self.channels {
            return Err(AudioError::Backend {
                backend: "cpal",
                reason: format!(
                    "queued PCM has {} channels but stream was created with {}",
                    pcm.channels(),
                    self.channels
                ),
            });
        }
        let guest_rate_hz = self
            .guest_rate_hz
            .expect("created stream must retain its guest sample rate");
        let guest_sample_period = self
            .guest_sample_period
            .expect("created stream must retain its exact guest sample period");
        let stream_rate_hz = self
            .stream_rate_hz
            .expect("created stream must retain its host sample rate");
        let reserve = BandlimitedResampler::output_samples_hint_for_period(
            pcm,
            guest_sample_period,
            stream_rate_hz,
            self.depth_control.correction(),
        );
        self.resample_output.clear();
        if self.resample_output.capacity() < reserve {
            self.resample_output.reserve(reserve);
        }
        let guest_landmark = dma_id.and_then(|id| {
            self.sync_probe
                .as_mut()
                .and_then(|probe| probe.inspect(pcm, guest_rate_hz))
                .map(|frame_offset| (id, frame_offset))
        });
        if let Some((id, frame_offset)) = guest_landmark {
            self.sync_probe_shared
                .guest_frame_offset
                .store(frame_offset as u64, Ordering::Relaxed);
            self.sync_probe_shared
                .dma_id
                .store(id.get(), Ordering::Release);
        }
        let mut output_landmarks = self.resampler.process_tagged(
            pcm,
            guest_sample_period,
            stream_rate_hz,
            self.depth_control.correction(),
            OutputLandmarks {
                presentation: dma_id.map(|id| (id, 0)),
                sync: guest_landmark,
            },
            &mut self.resample_output,
        );
        let depth = self
            .pcm_delivery_gate
            .is_draining()
            .then(|| self.ring.len() / self.channels.as_usize());
        self.depth_control
            .set_preset(self.output_controls.latency_preset());
        output_landmarks.shift(self.depth_control.steer(
            &mut self.resample_output,
            depth,
            self.channels,
            stream_rate_hz,
            Some(std::time::Instant::now()),
        ));
        if !self.output_dump_checked
            && (!output_stream_dump_arm_on_nonzero()
                || self.resample_output.iter().any(|&sample| sample != 0))
        {
            self.output_dump_checked = true;
            self.output_dump = PcmStreamDump::maybe_create_from_env(stream_rate_hz, self.channels);
            if self.output_dump.is_some() {
                eprintln!("fn64-audio: output PCM dump armed (first nonzero output)");
            }
        }
        if let Some(dump) = self.output_dump.as_mut() {
            dump.write_samples(&self.resample_output);
        }
        let resampled_sample_slots = self.resample_output.len();
        let dropped = self
            .ring
            .push_dma(&self.resample_output, pcm.dma_bytes(), output_landmarks);
        let queued_at = std::time::Instant::now();
        let ring_sample_slots_after = self.ring.len();
        let start_authorization = match dma_id {
            Some(id) => self.stream_start_gate.queue_dma(id, queued_at),
            None => self.stream_start_gate.queue_untracked(),
        };
        let ring_cap = self.ring.capacity();
        if let (Some(probe), Some(id)) = (self.buffer_probe.as_ref(), dma_id) {
            probe.record_dma_queued(
                id,
                queued_at,
                resampled_sample_slots,
                ring_sample_slots_after,
                stream_rate_hz,
                self.channels,
            );
        }
        if dropped.dropped_sync_landmark.is_some() {
            self.sync_probe_shared.dropped.store(1, Ordering::Release);
        }
        if dropped.dropped_presentation {
            self.presentation_shared.invalidate();
        }
        let dropped = dropped.dropped_sample_slots;
        if dropped > 0 && !self.warned_overflow {
            self.warned_overflow = true;
            eprintln!(
                "fn64-audio: output ring exceeded {ring_cap} samples; dropped {dropped} oldest \
                 (producer outrunning the drain -- reported once)"
            );
        }
        self.dropped_sample_slots = self
            .dropped_sample_slots
            .saturating_add(u64::try_from(dropped).unwrap_or(u64::MAX));
        self.redeem_stream_start(start_authorization)
    }
}

impl AudioBackend for CpalBackend {
    fn create(&mut self, cfg: &AudioConfig) -> Result<(), AudioError> {
        self.sync_probe = AudioSyncProbeProducer::from_env();
        self.sync_probe_shared = Arc::new(AudioSyncProbeShared::default());
        self.sync_probe_epoch = std::time::Instant::now();
        self.presentation_shared = Arc::new(AudioPresentationShared::new());
        self.host_stream_played_at = None;
        self.stream_start_gate = HostStreamStartGate::default();
        self.stream_start = None;
        // A retiring stream may still own its callback Arcs until replacement
        // at the end of create: its gate must not observe the new stream's
        // first-DMA activation, nor its callback publish itself as the new
        // stream's first callback.
        let wiring = HostStreamWiring::fresh();
        self.pcm_delivery_gate = Arc::clone(&wiring.pcm_delivery_gate);
        self.first_callback_ns_plus_one = Arc::clone(&wiring.first_callback_ns_plus_one);
        let built = self.build_host_stream(cfg, &wiring)?;
        self.ring = built.ring;
        self.channels = cfg.channels;
        self.stream_rate_hz = Some(built.stream_rate_hz);
        self.output_controls
            .set_host_sample_rate_hz(built.stream_rate_hz);
        self.guest_rate_hz = Some(cfg.sample_rate_hz);
        self.guest_sample_period = Some(AiSamplePeriod::new(cfg.sample_rate_hz.get(), 1));
        self.reset_resampler();
        self.output_dump = None;
        self.output_dump_checked = false;
        self.stream = Some(built.stream);
        self.device_recovery.install_stream(*cfg, built.error_flag);
        Ok(())
    }

    fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        self.poll_device_recovery();
        self.queue_admitted_samples(pcm)
    }

    fn queue_dma(
        &mut self,
        id: fn64_runtime::AiDmaId,
        pcm: GuestPcm16<'_>,
    ) -> Result<(), AudioError> {
        // Before admission, so this DMA's admission and its PCM both belong
        // to the stream that will play it.
        self.poll_device_recovery();
        self.presentation_shared.queue(id);
        assert!(self.pending_queue_dma_id.replace(id).is_none());
        self.queue_admitted_samples(pcm)
    }

    fn queue_idle_silence(&mut self, guest_frames: usize) -> Result<(), AudioError> {
        if guest_frames == 0 {
            return Ok(());
        }
        self.poll_device_recovery();
        // Never leak silence into the ring before the first authoritative AI
        // DMA activates host playback (preserves content-neutral startup gate).
        if self.stream.is_none() || !self.pcm_delivery_gate.is_active() {
            return Ok(());
        }
        let guest_sample_period = self
            .guest_sample_period
            .expect("created stream must retain its exact guest sample period");
        let stream_rate_hz = self
            .stream_rate_hz
            .expect("created stream must retain its host sample rate");
        let channels = self.channels;
        let slots_per_frame = channels.as_usize();
        const MAX_CHUNK_FRAMES: usize = 1024;
        let mut zero_chunk = Vec::new();
        let mut remaining = guest_frames;
        while remaining > 0 {
            let free_slots = (self.ring.capacity().saturating_sub(self.ring.len())
                / slots_per_frame)
                * slots_per_frame;
            if free_slots == 0 {
                break;
            }
            let chunk_frames = remaining.min(MAX_CHUNK_FRAMES);
            remaining -= chunk_frames;
            let chunk_slots = chunk_frames * slots_per_frame;
            if zero_chunk.len() != chunk_slots {
                zero_chunk.resize(chunk_slots, 0i16);
            }
            let pcm = GuestPcm16::new(&zero_chunk, channels);
            let reserve = BandlimitedResampler::output_samples_hint_for_period(
                pcm,
                guest_sample_period,
                stream_rate_hz,
                self.depth_control.correction(),
            );
            self.resample_output.clear();
            if self.resample_output.capacity() < reserve {
                self.resample_output.reserve(reserve);
            }
            let mut output_landmarks = self.resampler.process_tagged(
                pcm,
                guest_sample_period,
                stream_rate_hz,
                self.depth_control.correction(),
                OutputLandmarks::default(),
                &mut self.resample_output,
            );
            let depth = self
                .pcm_delivery_gate
                .is_draining()
                .then(|| self.ring.len() / slots_per_frame);
            self.depth_control
                .set_preset(self.output_controls.latency_preset());
            output_landmarks.shift(self.depth_control.steer(
                &mut self.resample_output,
                depth,
                channels,
                stream_rate_hz,
                None,
            ));
            // Idle silence must never evict buffered real audio or silently
            // drop A/V presentation/sync landmarks (for example during unpaced
            // runs). Preserve landmarks emitted from earlier DMA sinc support,
            // and account explicitly for any landmark that falls into a
            // pre-push truncated tail.
            let allowed_slots = ((self.ring.capacity().saturating_sub(self.ring.len())
                / slots_per_frame)
                * slots_per_frame)
                .min(self.resample_output.len());
            if allowed_slots < self.resample_output.len() {
                if let Some((_, offset)) = output_landmarks.sync {
                    if offset >= allowed_slots {
                        self.sync_probe_shared.dropped.store(1, Ordering::Release);
                        output_landmarks.sync = None;
                    }
                }
                if let Some((_, offset)) = output_landmarks.presentation {
                    if offset >= allowed_slots {
                        self.presentation_shared.invalidate();
                        output_landmarks.presentation = None;
                    }
                }
            }
            if allowed_slots == 0 {
                break;
            }
            let slice = &self.resample_output[..allowed_slots];
            if let Some(dump) = self.output_dump.as_mut() {
                dump.write_samples(slice);
            }
            let dropped = self.ring.push_dma(
                slice,
                GuestDmaByteCount::ZERO,
                output_landmarks,
            );
            if dropped.dropped_sync_landmark.is_some() {
                self.sync_probe_shared.dropped.store(1, Ordering::Release);
            }
            if dropped.dropped_presentation {
                self.presentation_shared.invalidate();
            }
            self.dropped_sample_slots = self
                .dropped_sample_slots
                .saturating_add(u64::try_from(dropped.dropped_sample_slots).unwrap_or(u64::MAX));
        }
        Ok(())
    }

    fn notify_dma_started(&mut self, start: fn64_runtime::AiDmaStart) -> Result<(), AudioError> {
        self.poll_device_recovery();
        let start_authorization = self.stream_start_gate.notify_dma_started(start);
        self.presentation_shared.record_start(start);
        if self.sync_probe_shared.dma_id.load(Ordering::Acquire) == start.id.get() {
            self.sync_probe_shared
                .start_dacrate
                .store(u64::from(start.dacrate), Ordering::Relaxed);
            self.sync_probe_shared
                .start_cycle_plus_one
                .store(start.started_at.get().saturating_add(1), Ordering::Release);
        }
        self.redeem_stream_start(start_authorization)
    }

    fn restart_timeline(&mut self) {
        self.ring.restart();
        self.reset_resampler();
        self.stream_start_gate.restart();
        self.presentation_shared.restart();
    }

    fn notify_dma_retimed(&mut self, id: fn64_runtime::AiDmaId) {
        self.presentation_shared.invalidate();
        if self.sync_probe_shared.dma_id.load(Ordering::Acquire) == id.get() {
            self.sync_probe_shared.retimed.store(1, Ordering::Release);
        }
    }

    fn sync_landmark(&self) -> Option<AudioSyncLandmark> {
        let raw_id = self.sync_probe_shared.dma_id.load(Ordering::Acquire);
        if raw_id == 0 {
            return None;
        }
        let start_cycle = self
            .sync_probe_shared
            .start_cycle_plus_one
            .load(Ordering::Acquire);
        let playback_ns = self
            .sync_probe_shared
            .predicted_playback_ns_plus_one
            .load(Ordering::Acquire);
        let continuity_generation = self
            .sync_probe_shared
            .continuity_generation
            .load(Ordering::Relaxed);
        Some(AudioSyncLandmark {
            dma_id: fn64_runtime::AiDmaId::new(raw_id),
            guest_frame_offset: self
                .sync_probe_shared
                .guest_frame_offset
                .load(Ordering::Relaxed),
            dma_started_at: (start_cycle != 0).then(|| fn64_runtime::Cycles::new(start_cycle - 1)),
            start_dacrate: (start_cycle != 0).then(|| {
                u32::try_from(self.sync_probe_shared.start_dacrate.load(Ordering::Relaxed))
                    .unwrap_or(u32::MAX)
            }),
            predicted_playback_at: (playback_ns != 0)
                .then(|| self.sync_probe_epoch + std::time::Duration::from_nanos(playback_ns - 1)),
            continuity_generation: (playback_ns != 0).then_some(continuity_generation),
            dropped_before_playback: self.sync_probe_shared.dropped.load(Ordering::Acquire) != 0,
            retimed_after_start: self.sync_probe_shared.retimed.load(Ordering::Acquire) != 0,
        })
    }

    fn presentation_state(&self) -> Option<AudioPresentationState> {
        Some(self.presentation_shared.state(self.sync_probe_epoch))
    }

    fn stream_start_landmark(&self) -> Option<AudioStreamStartLandmark> {
        let mut landmark = self.stream_start?;
        let encoded_callback_ns = self.first_callback_ns_plus_one.load(Ordering::Acquire);
        landmark.first_callback_at = (encoded_callback_ns != 0).then(|| {
            self.sync_probe_epoch + std::time::Duration::from_nanos(encoded_callback_ns - 1)
        });
        Some(landmark)
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        if self.stream.is_none() {
            return Err(AudioError::NotReady("create() not called"));
        }
        Ok(HostFrameCount::new(
            u64::try_from(self.ring.len() / self.channels.as_usize())
                .expect("host ring frame count must fit u64"),
        ))
    }

    fn set_frequency(&mut self, sample_rate_hz: GuestSampleRateHz) {
        // Real hardware allows `osAiSetFrequency` mid-game. The live cpal
        // stream keeps its negotiated rate; only the producer-side resample
        // ratio changes, so this is cheap and infallible (matching
        // `RenderBackend::resize`'s contract). A zero rate is a caller bug
        // upstream (`osAiSetFrequency` returns -1 before reaching us) and
        // cannot cross this typed boundary.
        self.guest_rate_hz = Some(sample_rate_hz);
        self.guest_sample_period = Some(AiSamplePeriod::new(sample_rate_hz.get(), 1));
    }

    fn set_sample_period(&mut self, period: AiSamplePeriod) {
        self.guest_rate_hz = Some(GuestSampleRateHz::new(period.floor_hz()));
        self.guest_sample_period = Some(period);
    }

    fn stream_rate_hz(&self) -> Option<HostSampleRateHz> {
        CpalBackend::stream_rate_hz(self)
    }

    fn current_dma_bytes_remaining(&self) -> Option<GuestDmaByteCount> {
        self.stream.as_ref()?;
        Some(self.ring.current_dma_bytes_remaining())
    }

    fn stream_health(&self) -> Option<AudioStreamHealth> {
        self.stream.as_ref()?;
        Some(AudioStreamHealth {
            last_correction_ppm: self.depth_control.last_correction_ppm,
            inserted_ns: self.depth_control.inserted_ns,
            removed_ns: self.depth_control.removed_ns,
            callbacks: self.callback_count.load(Ordering::Relaxed),
            requested_sample_slots: HostSampleSlotCount::new(
                self.requested_sample_slots.load(Ordering::Relaxed),
            ),
            underrun_sample_slots: HostSampleSlotCount::new(
                self.underrun_sample_slots.load(Ordering::Relaxed),
            ),
            contention_sample_slots: HostSampleSlotCount::new(
                self.contention_sample_slots.load(Ordering::Relaxed),
            ),
            dropped_sample_slots: HostSampleSlotCount::new(self.dropped_sample_slots),
            late_callbacks: self.late_callbacks.load(Ordering::Relaxed),
            max_callback_gap_us: self.max_callback_gap_us.load(Ordering::Relaxed),
        })
    }

    fn set_host_execution_phase(&self, phase: HostExecutionPhase) -> Option<HostExecutionPhase> {
        self.host_execution_probe
            .as_ref()
            .map(|probe| probe.set_phase(phase))
    }

    fn host_execution_probe_enabled(&self) -> bool {
        self.host_execution_probe.is_some()
    }

    fn drain_underrun_observations(&self, output: &mut Vec<AudioUnderrunObservation>) -> u64 {
        self.host_execution_probe
            .as_ref()
            .map_or(0, |probe| probe.drain_underrun_observations(output))
    }

    fn drain_buffer_observations(&self, output: &mut Vec<AudioBufferObservation>) -> u64 {
        self.buffer_probe
            .as_ref()
            .map_or(0, |probe| probe.drain(output))
    }

    fn buffer_probe(&self) -> Option<AudioBufferProbe> {
        self.buffer_probe.clone()
    }

    fn host_execution_probe(&self) -> Option<HostExecutionProbe> {
        self.host_execution_probe.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cpal-less fake backend -- proves the `AudioBackend` trait object
    /// contract (create-before-use, sample accounting) without needing a
    /// real output device, which CI/sandboxed test runs may not have.
    /// Mirrors `fn64-render`'s in-crate `FakeBackend`.
    #[derive(Default)]
    struct FakeBackend {
        ready: bool,
        channels: Option<ChannelCount>,
        queued_frames: HostFrameCount,
    }

    impl AudioBackend for FakeBackend {
        fn create(&mut self, cfg: &AudioConfig) -> Result<(), AudioError> {
            self.ready = true;
            self.channels = Some(cfg.channels);
            Ok(())
        }

        fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
            if !self.ready {
                return Err(AudioError::NotReady("create() not called"));
            }
            let channels = self.channels.expect("ready fake must retain channels");
            assert_eq!(pcm.channels(), channels);
            let added = u64::try_from(pcm.samples().len() / channels.as_usize()).unwrap();
            self.queued_frames = HostFrameCount::new(self.queued_frames.get() + added);
            Ok(())
        }

        fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
            if !self.ready {
                return Err(AudioError::NotReady("create() not called"));
            }
            Ok(self.queued_frames)
        }

        fn set_frequency(&mut self, _sample_rate_hz: GuestSampleRateHz) {}
    }

    fn stereo(samples: &[i16]) -> GuestPcm16<'_> {
        GuestPcm16::new(samples, ChannelCount::STEREO)
    }

    fn guest_rate(rate: u32) -> GuestSampleRateHz {
        GuestSampleRateHz::new(rate)
    }

    fn host_rate(rate: u32) -> HostSampleRateHz {
        HostSampleRateHz::new(rate)
    }

    fn dma_start(id: fn64_runtime::AiDmaId, cycle: u64) -> fn64_runtime::AiDmaStart {
        fn64_runtime::AiDmaStart {
            id,
            request: fn64_runtime::AiDmaRequest {
                dram_addr: fn64_runtime::RdramAddr::from_offset(0x1000),
                len: 4,
                sample_rate_hz: 32_000,
            },
            started_at: fn64_runtime::EmulatedInstant::new(cycle),
            dacrate: 1_519,
        }
    }

    fn dma_bytes(bytes: u32) -> GuestDmaByteCount {
        GuestDmaByteCount::new(bytes)
    }

    #[test]
    fn presentation_anchor_is_complete_in_both_start_callback_orders() {
        let epoch = std::time::Instant::now();
        for callback_first in [false, true] {
            let shared = AudioPresentationShared::new();
            let id = fn64_runtime::AiDmaId::new(7);
            shared.queue(id);
            if callback_first {
                shared.record_playback(id, 501);
                assert_eq!(shared.latest(epoch), None);
                shared.record_start(dma_start(id, 100));
            } else {
                shared.record_start(dma_start(id, 100));
                assert_eq!(shared.latest(epoch), None);
                shared.record_playback(id, 501);
            }
            assert_eq!(
                shared.latest(epoch),
                Some(AudioPresentationAnchor {
                    dma_id: id,
                    emulated_at: fn64_runtime::EmulatedInstant::new(100),
                    predicted_playback_at: epoch + std::time::Duration::from_nanos(500),
                    continuity_generation: 1,
                })
            );
        }
    }

    #[test]
    fn host_stream_starts_on_the_first_active_dma_not_a_dormant_second_payload() {
        let now = std::time::Instant::now();
        let first = fn64_runtime::AiDmaId::new(1);
        let second = fn64_runtime::AiDmaId::new(2);
        let mut gate = HostStreamStartGate::default();
        assert_eq!(gate.queue_dma(first, now), None);
        assert_eq!(
            gate.queue_dma(second, now + std::time::Duration::from_nanos(1)),
            None,
            "two queued-but-dormant FIFO payloads are not play authority"
        );
        let authorization = gate
            .notify_dma_started(dma_start(first, 100))
            .expect("the first active DMA authorizes playback");
        assert_eq!(
            gate.redeem(authorization, || Ok(())).unwrap(),
            HostStreamStartSource::ActiveDma {
                payload: QueuedStreamStartPayload {
                    id: first,
                    queued_at: now,
                },
                started_at: fn64_runtime::EmulatedInstant::new(100),
            }
        );
        assert_eq!(gate.notify_dma_started(dma_start(second, 200)), None);
    }

    #[test]
    fn preactivated_callback_is_content_neutral_until_first_dma_authority() {
        let gate = HostPcmDeliveryGate::default();
        let mut output_ring = OutputRing::with_capacity(8);
        output_ring.push_dma(&[10, 20, 30, 40], dma_bytes(8), OutputLandmarks::default());
        let ring = Arc::new(Mutex::new(output_ring));
        let mut output = [99.0; 4];
        assert!(!admit_host_pcm_delivery(&gate, &mut output));
        assert_eq!(output, [0.0; 4]);
        assert_eq!(
            ring.lock().unwrap().samples.len(),
            4,
            "inactive callbacks must not inspect or drain queued guest PCM"
        );

        gate.activate();
        assert!(admit_host_pcm_delivery(&gate, &mut output));
        let outcome = try_drain_ring_into_f32(&ring, &mut output);
        assert_eq!(outcome.delivered_sample_slots, 4);
        assert_eq!(outcome.underrun_sample_slots, 0);
        assert_eq!(
            output,
            [
                10.0 / 32768.0,
                20.0 / 32768.0,
                30.0 / 32768.0,
                40.0 / 32768.0
            ]
        );
    }

    #[test]
    fn delivery_activation_release_publishes_first_dma_metadata() {
        for raw_id in 1..=64 {
            let gate = Arc::new(HostPcmDeliveryGate::default());
            let published_dma_id = Arc::new(AtomicU64::new(0));
            let callback_gate = Arc::clone(&gate);
            let callback_dma_id = Arc::clone(&published_dma_id);
            let callback = std::thread::spawn(move || {
                while !callback_gate.is_active() {
                    std::thread::yield_now();
                }
                callback_dma_id.load(Ordering::Relaxed)
            });

            published_dma_id.store(raw_id, Ordering::Relaxed);
            gate.activate();
            assert_eq!(callback.join().unwrap(), raw_id);
        }
    }

    #[test]
    #[should_panic(expected = "activated from invalid state")]
    fn delivery_activation_cannot_be_redeemed_twice() {
        let gate = HostPcmDeliveryGate::default();
        gate.activate();
        gate.activate();
    }

    #[test]
    fn host_stream_start_authority_is_not_consumed_when_play_fails() {
        let id = fn64_runtime::AiDmaId::new(1);
        let mut gate = HostStreamStartGate::default();
        gate.queue_dma(id, std::time::Instant::now());
        let authorization = gate.notify_dma_started(dma_start(id, 100)).unwrap();
        let error = gate
            .redeem(authorization, || {
                Err(AudioError::Backend {
                    backend: "test",
                    reason: "play failed".to_owned(),
                })
            })
            .unwrap_err();
        assert!(error.to_string().contains("play failed"));
        assert!(matches!(gate.state, HostStreamStartState::Authorized(_)));
    }

    #[test]
    #[should_panic(expected = "unique monotonic DMA identities")]
    fn duplicate_host_stream_start_notification_is_a_loud_invariant_failure() {
        let id = fn64_runtime::AiDmaId::new(1);
        let mut gate = HostStreamStartGate::default();
        gate.queue_dma(id, std::time::Instant::now());
        let authorization = gate.notify_dma_started(dma_start(id, 100)).unwrap();
        gate.redeem(authorization, || Ok(())).unwrap();
        gate.notify_dma_started(dma_start(id, 100));
    }

    #[test]
    #[should_panic(expected = "has no queued host payload")]
    fn active_dma_without_a_host_payload_is_a_loud_invariant_failure() {
        let mut gate = HostStreamStartGate::default();
        gate.notify_dma_started(dma_start(fn64_runtime::AiDmaId::new(1), 100));
    }

    #[test]
    fn recreated_host_stream_requires_fresh_payload_and_active_dma_authority() {
        let id = fn64_runtime::AiDmaId::new(1);
        let mut gate = HostStreamStartGate::default();
        gate.queue_dma(id, std::time::Instant::now());
        let authorization = gate.notify_dma_started(dma_start(id, 100)).unwrap();
        gate.redeem(authorization, || Ok(())).unwrap();

        gate = HostStreamStartGate::default();
        assert_eq!(gate.state, HostStreamStartState::Waiting);
        assert_eq!(gate.queue_dma(id, std::time::Instant::now()), None);
    }

    #[test]
    fn concurrent_start_and_callback_publish_only_complete_anchors() {
        // Stress: the closed interleaving cannot be forced, so many fresh handshakes.
        for raw_id in 1..=4096 {
            let shared = Arc::new(AudioPresentationShared::new());
            let id = fn64_runtime::AiDmaId::new(raw_id);
            shared.queue(id);
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let start_shared = Arc::clone(&shared);
            let start_barrier = Arc::clone(&barrier);
            let start_thread = std::thread::spawn(move || {
                start_barrier.wait();
                start_shared.record_start(dma_start(id, 100 + raw_id));
            });
            let callback_shared = Arc::clone(&shared);
            let callback_barrier = Arc::clone(&barrier);
            let callback_thread = std::thread::spawn(move || {
                callback_barrier.wait();
                callback_shared.record_playback(id, 501 + raw_id);
            });
            barrier.wait();
            start_thread.join().unwrap();
            callback_thread.join().unwrap();

            let anchor = shared
                .latest(std::time::Instant::now())
                .expect("both publishers completed");
            assert_eq!(anchor.dma_id, id);
            assert_eq!(anchor.emulated_at.get(), 100 + raw_id);
        }
    }

    #[test]
    fn an_anchor_publishes_only_once_both_halves_exist_in_either_arrival_order() {
        let epoch = std::time::Instant::now();
        let start_first = fn64_runtime::AiDmaId::new(1);
        let playback_first = fn64_runtime::AiDmaId::new(2);
        let shared = AudioPresentationShared::new();
        shared.queue(start_first);
        shared.record_start(dma_start(start_first, 100));
        assert!(
            shared.latest(epoch).is_none(),
            "a start alone is not an anchor"
        );
        shared.record_playback(start_first, 501);
        assert_eq!(shared.latest(epoch).unwrap().dma_id, start_first);

        shared.queue(playback_first);
        shared.record_playback(playback_first, 777);
        assert_eq!(
            shared.latest(epoch).unwrap().dma_id,
            start_first,
            "a playback alone must not replace the last complete anchor"
        );
        shared.record_start(dma_start(playback_first, 200));
        let anchor = shared.latest(epoch).unwrap();
        assert_eq!(
            (anchor.dma_id, anchor.emulated_at.get()),
            (playback_first, 200)
        );
    }

    #[test]
    fn presentation_discontinuity_rejects_stale_anchor_until_a_new_dma_crosses() {
        let shared = AudioPresentationShared::new();
        let epoch = std::time::Instant::now();
        let first = fn64_runtime::AiDmaId::new(1);
        shared.queue(first);
        shared.record_start(dma_start(first, 100));
        shared.record_playback(first, 501);
        assert!(shared.latest(epoch).is_some());

        shared.invalidate();
        assert_eq!(shared.latest(epoch), None);
        assert_eq!(
            shared.state(epoch),
            AudioPresentationState {
                continuity_generation: 2,
                anchor: None,
            },
            "invalidation must remain observable while no replacement anchor is complete"
        );

        let second = fn64_runtime::AiDmaId::new(2);
        shared.queue(second);
        shared.record_start(dma_start(second, 200));
        shared.record_playback(second, 901);
        assert_eq!(
            shared
                .latest(epoch)
                .expect("new marker restores the mapping")
                .continuity_generation,
            2
        );
    }

    #[test]
    fn is_dyn_safe_and_usable_through_a_trait_object() {
        let mut backend: Box<dyn AudioBackend> = Box::<FakeBackend>::default();
        backend.create(&AudioConfig::new(32000, 2)).unwrap();
        let samples = [0i16; 8]; // 4 stereo frames
        backend.queue_samples(stereo(&samples)).unwrap();
        assert_eq!(backend.frames_remaining().unwrap(), HostFrameCount::new(4));
    }

    #[test]
    fn queue_samples_before_create_is_not_ready() {
        let mut backend = FakeBackend::default();
        let err = backend.queue_samples(stereo(&[0i16; 4])).unwrap_err();
        assert!(matches!(err, AudioError::NotReady(_)));
    }

    #[test]
    fn frames_remaining_before_create_is_not_ready() {
        let backend = FakeBackend::default();
        let err = backend.frames_remaining().unwrap_err();
        assert!(matches!(err, AudioError::NotReady(_)));
    }

    #[test]
    fn frames_remaining_accounts_for_channel_count() {
        let mut backend = FakeBackend::default();
        backend.create(&AudioConfig::new(48000, 2)).unwrap();
        backend.queue_samples(stereo(&[1, 2, 3, 4, 5, 6])).unwrap(); // 3 stereo frames
        assert_eq!(backend.frames_remaining().unwrap(), HostFrameCount::new(3));
    }

    #[test]
    fn audio_error_display_is_informative() {
        let e = AudioError::Backend {
            backend: "cpal",
            reason: "device busy".to_string(),
        };
        let s = format!("{e}");
        assert!(s.contains("cpal"));
        assert!(s.contains("device busy"));
    }

    #[test]
    fn unsupported_loud_stub_ucode_executor_traps_by_name_not_silently() {
        fn64_runtime::arm_unsupported_events(None).unwrap();
        let mut executor = LoudStubUcodeExecutor;
        let rdram = vec![0u8; 16];
        let err = executor.execute_task(&rdram, 0x8001_2340).unwrap_err();
        match err {
            AudioError::Backend { backend, reason } => {
                assert_eq!(backend, "ucode-executor");
                assert!(reason.contains("cannot represent mutable RDRAM/RSP task effects"));
                assert!(reason.contains("80012340"));
            }
            other => panic!("expected AudioError::Backend, got {other:?}"),
        }
        let events = fn64_runtime::copy_unsupported_events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].operation,
            concat!("audio.ucode-executor.", "unimplemented")
        );
        assert_eq!(
            events[0].disposition,
            fn64_runtime::UnsupportedDisposition::ReturnedError
        );
    }

    #[test]
    fn cpal_backend_reports_not_ready_before_create() {
        let mut backend = CpalBackend::new();
        let err = backend.preactivate_host_stream().unwrap_err();
        assert!(matches!(err, AudioError::NotReady(_)));
        let err = backend.queue_samples(stereo(&[0i16; 2])).unwrap_err();
        assert!(matches!(err, AudioError::NotReady(_)));
        let err = backend.frames_remaining().unwrap_err();
        assert!(matches!(err, AudioError::NotReady(_)));
    }

    #[test]
    fn cpal_backend_is_dyn_compatible() {
        // Compile-time proof only (mirrors fn64-render's dyn-safety test
        // shape) -- does NOT call `create`, since a real cpal device may
        // not exist in a headless CI/sandbox environment.
        let backend: Box<dyn AudioBackend> = Box::new(CpalBackend::new());
        drop(backend);
    }

    // --- BandlimitedResampler (the rate-conversion core; device-less, pure)

    #[test]
    fn exact_ai_period_bounds_six_hour_host_frame_rounding_below_one_frame() {
        let period = AiSamplePeriod::new(48_681_812, 1_520);
        let output_rate = host_rate(48_000);
        let input_frames = u128::from(period.floor_hz()) * 6 * 60 * 60;
        let exact = resampled_output_frames_ceil(input_frames, period, output_rate);
        let exact_numerator =
            input_frames * u128::from(period.dacrate_plus_one()) * u128::from(output_rate.get());
        let rounding_remainder = exact * u128::from(period.video_clock_hz()) - exact_numerator;
        assert!(rounding_remainder < u128::from(period.video_clock_hz()));

        let truncated = resampled_output_frames_ceil(
            input_frames,
            AiSamplePeriod::new(period.floor_hz(), 1),
            output_rate,
        );
        assert!(
            exact.abs_diff(truncated) > 10_000,
            "whole-Hz conversion must not masquerade as a bounded long-horizon error"
        );
    }

    #[test]
    fn chunked_resampler_uses_exact_ai_period_instead_of_floor_hz() {
        let period = AiSamplePeriod::new(48_681_812, 1_520);
        let output_rate = host_rate(48_000);
        let input_frames = 500_000usize;
        let input = vec![0; input_frames * ChannelCount::STEREO.as_usize()];
        let mut output = Vec::new();
        let mut resampler = BandlimitedResampler::new();
        for chunk in input.chunks(2_000) {
            resampler.process_tagged(
                stereo(chunk),
                period,
                output_rate,
                rate_control::RateCorrection::UNITY,
                OutputLandmarks::default(),
                &mut output,
            );
        }

        let produced = (output.len() / ChannelCount::STEREO.as_usize()) as u128;
        let exact = resampled_output_frames_ceil(input_frames as u128, period, output_rate);
        let truncated = resampled_output_frames_ceil(
            input_frames as u128,
            AiSamplePeriod::new(period.floor_hz(), 1),
            output_rate,
        );
        assert!(
            produced.abs_diff(exact) <= 32,
            "sinc tail is the only bound"
        );
        assert!(produced.abs_diff(exact) < produced.abs_diff(truncated));
    }

    #[test]
    fn resampler_28805_to_48000_step_response_rings_within_gibbs_bounds() {
        // Transient-response check the sine test cannot provide: the intro crackle clusters at
        // musical ONSETS (sharp transients), and its morphology (6-10-sample HF oscillation) is
        // what defective sinc ringing looks like. A correct windowed-sinc overshoots a step by
        // roughly the Gibbs bound (~9-15% depending on window). Feed a hard step 0 -> 16000 at the
        // live ratio/cadence and assert the ringing stays within a generous 25% of the step —
        // violent oscillation here convicts the resampler's transient path.
        let mut rs = BandlimitedResampler::new();
        let period = AiSamplePeriod::new(28_805, 1);
        let out_rate = host_rate(48_000);
        let step_at = 5_000usize; // frames of silence, then the step
        let total_frames = 20_000usize;
        let mut input = Vec::with_capacity(total_frames * 2);
        for n in 0..total_frames {
            let v: i16 = if n < step_at { 0 } else { 16_000 };
            input.push(v);
            input.push(v);
        }
        let mut output = Vec::new();
        for chunk in input.chunks(1_104) {
            rs.process_tagged(
                stereo(chunk),
                period,
                out_rate,
                rate_control::RateCorrection::UNITY,
                OutputLandmarks::default(),
                &mut output,
            );
        }
        let left: Vec<i16> = output.iter().step_by(2).copied().collect();
        let peak = left.iter().map(|&v| i32::from(v)).max().unwrap_or(0);
        let trough_after_step = left
            .iter()
            .skip(left.len() / 2)
            .map(|&v| i32::from(v))
            .min()
            .unwrap_or(0);
        // Overshoot above the 16000 plateau, and undershoot below it after settling.
        let overshoot = peak - 16_000;
        assert!(
            overshoot <= 4_000,
            "resampler step overshoot {overshoot} exceeds 25% of the step — transient ringing \
             defect (peak {peak})"
        );
        assert!(
            trough_after_step >= 12_000,
            "resampler rings below the settled plateau after the step (trough {trough_after_step}) \
             — transient ringing defect"
        );
    }

    #[test]
    fn resampler_28805_to_48000_injects_no_crackle_on_a_pure_sine() {
        // Isolation split for the WM2000 intro "crackly distortion": the live path resamples
        // guest 28805 Hz -> host 48000 Hz in per-DMA chunks (2208 bytes = 552 stereo frames),
        // via set_frequency's whole-Hz AiSamplePeriod. A pure 1 kHz sine through the exact same
        // configuration must come out crackle-free: its max adjacent-sample delta is bounded by
        // A*2*pi*f/rate ~= 0.131*A (~2100 at A=16000). Any delta far above that is a
        // resampler-injected discontinuity — the crackle signature measured in the intro dump
        // (bursts of |delta|>8000 riding quiet music). If this test passes, the resampler is
        // exonerated and the crackle source is upstream (guest RSP mix).
        let mut rs = BandlimitedResampler::new();
        let period = AiSamplePeriod::new(28_805, 1); // exactly what set_frequency(28805) builds
        let out_rate = host_rate(48_000);
        let amplitude = 16_000.0f64;
        let freq = 1_000.0f64;
        let total_frames = 28_805 * 2; // 2 seconds
        let mut input = Vec::with_capacity(total_frames * 2);
        for n in 0..total_frames {
            let s = (amplitude * (2.0 * std::f64::consts::PI * freq * n as f64 / 28_805.0).sin())
                as i16;
            input.push(s); // L
            input.push(s); // R
        }
        let mut output = Vec::new();
        // Live DMA cadence: 552 stereo frames (1104 samples) per push.
        for chunk in input.chunks(1_104) {
            rs.process_tagged(
                stereo(chunk),
                period,
                out_rate,
                rate_control::RateCorrection::UNITY,
                OutputLandmarks::default(),
                &mut output,
            );
        }
        assert!(
            output.len() > 48_000,
            "resampler produced too little output"
        );
        // Scan the left channel for crackle: adjacent deltas far above the sine's bound.
        let left: Vec<i16> = output.iter().step_by(2).copied().collect();
        let sine_delta_bound = 2_100i32; // A*2*pi*1000/48000 at A=16000
        let crackle_threshold = 2 * sine_delta_bound; // generous: 2x the legit bound
        let mut crackles = 0usize;
        let mut worst = 0i32;
        for w in left.windows(2) {
            let d = (i32::from(w[1]) - i32::from(w[0])).abs();
            worst = worst.max(d);
            if d > crackle_threshold {
                crackles += 1;
            }
        }
        assert_eq!(
            crackles, 0,
            "resampler injected {crackles} discontinuities (worst adjacent delta {worst}, \
             legit sine bound ~{sine_delta_bound}) — crackle originates in the resampler"
        );
    }

    #[test]
    fn resampler_equal_rates_pass_through_unchanged() {
        let mut rs = BandlimitedResampler::new();
        let input: Vec<i16> = (0..64).collect();
        let mut out = Vec::new();
        rs.process(
            stereo(&input),
            guest_rate(32000),
            host_rate(32000),
            &mut out,
        );
        let settled = input.len() - 2 * BandlimitedResampler::RADIUS as usize;
        assert_eq!(out, input[..settled], "only the kernel's lookahead is withheld");
    }

    /// Every adjustment the live path makes between two DMAs: buffer length,
    /// rate correction, and the guest retuning its DAC. A sampled sine obeys
    /// `x[n+1] + x[n-1] = 2 cos(w) x[n]`; lost history, a phase jump or a
    /// repeated frame breaks it by thousands.
    #[test]
    fn a_sine_stays_continuous_across_dmas_corrections_and_dac_changes() {
        const HZ: f64 = 440.0;
        const AMPLITUDE: f64 = 20_000.0;
        const HOST: u32 = 44_100;
        let mut resampler = BandlimitedResampler::new();
        let mut out = Vec::new();
        let mut seconds = 0.0;
        for dma in 0..600usize {
            // 28806 and 32006 Hz, as `osAiSetFrequency` derives them (NTSC).
            let period = AiSamplePeriod::new(48_681_812, if dma / 100 % 2 == 0 { 1690 } else { 1521 });
            let rate = 48_681_812.0 / f64::from(period.dacrate_plus_one());
            let input: Vec<i16> = (0..[368, 552, 736][dma % 3])
                .flat_map(|_| {
                    let sample = AMPLITUDE * (std::f64::consts::TAU * HZ * seconds).sin();
                    seconds += 1.0 / rate;
                    [sample.round() as i16; 2]
                })
                .collect();
            let correction = rate_control::RateCorrection::from_ratio(
                1.0 + 0.01 * (dma as f64 / 7.0).sin(),
            );
            resampler.process_tagged(
                stereo(&input),
                period,
                host_rate(HOST),
                correction,
                OutputLandmarks::default(),
                &mut out,
            );
        }
        let recurrence = 2.0 * (std::f64::consts::TAU * HZ / f64::from(HOST)).cos();
        let left: Vec<f64> = out.iter().step_by(2).map(|&s| f64::from(s)).collect();
        let worst = left
            .windows(3)
            .skip(64)
            .map(|x| (x[2] + x[0] - recurrence * x[1]).abs())
            .fold(0.0, f64::max);
        // A DAC change bends the slope of a 440 Hz sine by 11%, or 140 here.
        assert!(worst < 160.0, "worst discontinuity {worst}");
    }

    #[test]
    fn resampler_32k_to_48k_produces_three_frames_per_two() {
        // 32000 -> 48000 is exactly 2:3. The windowed-sinc kernel withholds a
        // fixed tail for future taps, so a long input should still converge on
        // the correct ratio.
        let mut rs = BandlimitedResampler::new();
        let input: Vec<i16> = (0..4000).collect(); // 2000 stereo frames
        let mut out = Vec::new();
        rs.process(
            stereo(&input),
            guest_rate(32000),
            host_rate(48000),
            &mut out,
        );
        let frames_out = out.len() / 2;
        let expected = 2000 * 3 / 2;
        assert!(
            frames_out.abs_diff(expected) <= 32,
            "expected ~{expected}, got {frames_out}"
        );
    }

    #[test]
    fn resampler_output_hint_covers_upsampling_without_growth() {
        let mut resampler = BandlimitedResampler::new();
        let mut output = Vec::new();
        for sample_count in [2, 30, 106, 2096, 14, 512] {
            let input: Vec<i16> = (0..sample_count).collect();
            let hint = BandlimitedResampler::output_samples_hint(
                stereo(&input),
                guest_rate(28_800),
                host_rate(48_000),
            );
            output.clear();
            if output.capacity() < hint {
                output.reserve(hint);
            }
            let allocated = output.capacity();

            resampler.process(
                stereo(&input),
                guest_rate(28_800),
                host_rate(48_000),
                &mut output,
            );

            assert!(output.len() <= hint, "{sample_count} input samples");
            assert_eq!(output.capacity(), allocated, "{sample_count} input samples");
        }
    }

    #[test]
    fn resampler_preserves_stereo_channel_identity() {
        // L = constant 1000, R = constant -2000: linear interpolation of
        // constants is the constant, so ANY cross-channel mixup (the L/R
        // interleave bug class) shows up as a wrong value immediately.
        let mut rs = BandlimitedResampler::new();
        let mut input = Vec::new();
        for _ in 0..100 {
            input.push(1000i16);
            input.push(-2000i16);
        }
        let mut out = Vec::new();
        rs.process(
            stereo(&input),
            guest_rate(32000),
            host_rate(48000),
            &mut out,
        );
        assert!(!out.is_empty());
        for frame in out.chunks_exact(2) {
            assert_eq!(frame, [1000, -2000]);
        }
    }

    #[test]
    fn multichannel_resampling_matches_each_independent_mono_stream() {
        for channels in [ChannelCount::STEREO, ChannelCount::new(6)] {
            let lanes = channels.as_usize();
            let input: Vec<_> = (0..743 * lanes)
                .map(|i| (i as u32).wrapping_mul(2_654_435_761) as i16)
                .collect();
            let mut converted = Vec::new();
            BandlimitedResampler::new().process(
                GuestPcm16::new(&input, channels),
                guest_rate(28_805),
                host_rate(48_000),
                &mut converted,
            );
            for lane in 0..lanes {
                let mono: Vec<_> = input.iter().skip(lane).step_by(lanes).copied().collect();
                let mut expected = Vec::new();
                BandlimitedResampler::new().process(
                    GuestPcm16::new(&mono, ChannelCount::MONO),
                    guest_rate(28_805),
                    host_rate(48_000),
                    &mut expected,
                );
                assert!(converted
                    .iter()
                    .skip(lane)
                    .step_by(lanes)
                    .copied()
                    .eq(expected));
            }
        }
    }

    #[test]
    fn resampler_chunked_input_equals_single_call() {
        // Continuity across queue_samples boundaries: splitting the same
        // input into arbitrary chunks must produce the identical output
        // stream (a per-chunk phase/carry reset = an audible seam pop).
        let input: Vec<i16> = (0..600).map(|i| ((i * 37) % 5000) as i16).collect();

        let mut whole = Vec::new();
        BandlimitedResampler::new().process(
            stereo(&input),
            guest_rate(32000),
            host_rate(48000),
            &mut whole,
        );

        let mut chunked = Vec::new();
        let mut rs = BandlimitedResampler::new();
        for chunk in [&input[..106], &input[106..340], &input[340..]] {
            rs.process(
                stereo(chunk),
                guest_rate(32000),
                host_rate(48000),
                &mut chunked,
            );
        }
        assert_eq!(whole, chunked);
    }

    #[test]
    fn preallocated_ring_drops_oldest_keeps_newest_without_growing() {
        let mut ring = OutputRing::with_capacity(40);
        let allocated = ring.samples.capacity();
        let allocated_dmas = ring.dmas.capacity();
        let input: Vec<i16> = (0..100).collect();
        assert_eq!(
            ring.push_dma(&input, dma_bytes(200), OutputLandmarks::default())
                .dropped_sample_slots,
            60
        );
        assert_eq!(ring.samples.len(), 40);
        assert_eq!(
            *ring.samples.front().unwrap(),
            60,
            "oldest dropped, newest kept"
        );
        assert_eq!(*ring.samples.back().unwrap(), 99);
        assert_eq!(ring.samples.capacity(), allocated);
        assert_eq!(ring.dmas.capacity(), allocated_dmas);
        assert_eq!(ring.current_dma_bytes_remaining(), dma_bytes(80));
    }

    #[test]
    fn legacy_mutex_oracle_exposes_the_contention_silence_removed_from_production() {
        let mut output_ring = OutputRing::with_capacity(8);
        output_ring.push_dma(&[10, 20, 30], dma_bytes(6), OutputLandmarks::default());
        let ring = Arc::new(Mutex::new(output_ring));
        let producer_guard = ring.lock().unwrap();
        let mut output = [99.0; 5];

        assert_eq!(
            try_drain_ring_into_f32(&ring, &mut output),
            DrainOutcome {
                requested_sample_slots: 5,
                delivered_sample_slots: 0,
                underrun_sample_slots: 5,
                contention_sample_slots: 5,
                ring_sample_slots_before: None,
                underrun_reason: Some(AudioUnderrunReason::ProducerContention),
                landmarks: OutputLandmarks::default(),
            }
        );
        assert_eq!(output, [0.0; 5]);
        assert_eq!(
            producer_guard.samples.len(),
            3,
            "contention consumes nothing"
        );
    }

    #[test]
    fn realtime_queue_preserves_drop_oldest_without_a_producer_mutex() {
        let (mut producer, mut consumer) = realtime_output_transport(4);
        let first = fn64_runtime::AiDmaId::new(1);
        assert_eq!(
            producer.push_dma(
                &[1, 2, 3],
                dma_bytes(6),
                OutputLandmarks {
                    presentation: Some((first, 0)),
                    sync: None,
                },
            ),
            RingPushOutcome::default()
        );
        let second = fn64_runtime::AiDmaId::new(2);
        assert_eq!(
            producer.push_dma(
                &[4, 5, 6],
                dma_bytes(6),
                OutputLandmarks {
                    presentation: None,
                    sync: Some((second, 1)),
                },
            ),
            RingPushOutcome {
                dropped_sample_slots: 2,
                dropped_presentation: true,
                dropped_sync_landmark: None,
            }
        );

        let mut output = [99.0; 4];
        let outcome = consumer.drain_into_f32(&mut output);
        assert_eq!(outcome.delivered_sample_slots, 4);
        assert_eq!(outcome.underrun_sample_slots, 0);
        assert_eq!(outcome.contention_sample_slots, 0);
        assert_eq!(
            outcome.landmarks,
            OutputLandmarks {
                presentation: None,
                sync: Some((second, 2)),
            }
        );
        assert_eq!(
            output,
            [3.0 / 32768.0, 4.0 / 32768.0, 5.0 / 32768.0, 6.0 / 32768.0,]
        );
    }

    #[test]
    fn producer_callback_race_cannot_become_contention_silence() {
        for _ in 0..64 {
            let (mut producer_ring, mut callback_ring) = realtime_output_transport(32_768);
            producer_ring.push_dma(&[1; 16_384], dma_bytes(32_768), OutputLandmarks::default());
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let producer_barrier = Arc::clone(&barrier);
            let producer = std::thread::spawn(move || {
                producer_barrier.wait();
                producer_ring.push_dma(&[2; 8_192], dma_bytes(16_384), OutputLandmarks::default())
            });
            let callback_barrier = Arc::clone(&barrier);
            let callback = std::thread::spawn(move || {
                callback_barrier.wait();
                let mut output = [0.0; 8_192];
                let outcome = callback_ring.drain_into_f32(&mut output);
                (outcome, output)
            });
            barrier.wait();
            let _ = producer.join().unwrap();
            let (outcome, output) = callback.join().unwrap();
            assert_eq!(outcome.delivered_sample_slots, output.len());
            assert_eq!(outcome.underrun_sample_slots, 0);
            assert_eq!(outcome.contention_sample_slots, 0);
            assert!(output.iter().all(|&sample| sample != 0.0));
        }
    }

    #[test]
    fn realtime_dma_ledger_promotes_the_second_dma_at_the_exact_boundary() {
        let (mut producer, mut consumer) = realtime_output_transport(32);
        producer.push_dma(&[1; 8], dma_bytes(16), OutputLandmarks::default());
        producer.push_dma(&[2; 8], dma_bytes(16), OutputLandmarks::default());
        assert_eq!(producer.current_dma_bytes_remaining(), dma_bytes(16));

        let mut first_prefix = [0.0; 6];
        assert_eq!(
            consumer
                .drain_into_f32(&mut first_prefix)
                .underrun_sample_slots,
            0
        );
        assert_eq!(producer.current_dma_bytes_remaining(), dma_bytes(4));

        let mut first_tail = [0.0; 2];
        assert_eq!(
            consumer
                .drain_into_f32(&mut first_tail)
                .underrun_sample_slots,
            0
        );
        assert_eq!(
            producer.current_dma_bytes_remaining(),
            dma_bytes(16),
            "retiring DMA one must expose DMA two rather than a transient zero"
        );
    }

    #[test]
    fn realtime_transport_matches_the_independent_span_oracle() {
        let mut oracle = OutputRing::with_capacity(37);
        let (mut producer, mut consumer) = realtime_output_transport(37);
        let mut state = 0x6a09_e667_f3bc_c909u64;
        let mut next_dma_id = 1u64;

        for _ in 0..512 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            if state & 3 != 0 {
                let len = usize::try_from((state >> 8) % 23 + 1).unwrap();
                let samples = (0..len)
                    .map(|index| (state as i16).wrapping_add(index as i16))
                    .collect::<Vec<_>>();
                let id = fn64_runtime::AiDmaId::new(next_dma_id);
                next_dma_id += 1;
                let landmarks = OutputLandmarks {
                    presentation: (state & 4 != 0).then_some((id, len / 3)),
                    sync: (state & 8 != 0).then_some((id, len * 2 / 3)),
                };
                let guest_bytes = dma_bytes(u32::try_from(len * 2).unwrap());
                assert_eq!(
                    producer.push_dma(&samples, guest_bytes, landmarks),
                    oracle.push_dma(&samples, guest_bytes, landmarks)
                );
            } else {
                let len = usize::try_from((state >> 16) % 19 + 1).unwrap();
                let mut expected = vec![99.0; len];
                let (expected_underrun, expected_landmarks) = oracle.drain_into_f32(&mut expected);
                let mut actual = vec![99.0; len];
                let actual_outcome = consumer.drain_into_f32(&mut actual);
                assert_eq!(actual, expected);
                assert_eq!(actual_outcome.underrun_sample_slots, expected_underrun);
                assert_eq!(actual_outcome.landmarks, expected_landmarks);
            }
            assert_eq!(producer.len(), oracle.samples.len());
            assert_eq!(
                producer.current_dma_bytes_remaining(),
                oracle.current_dma_bytes_remaining()
            );
        }
    }

    #[test]
    fn concurrent_delivery_and_overflow_conserve_every_sample_once() {
        for _ in 0..64 {
            let (mut producer, mut consumer) = realtime_output_transport(1_024);
            producer.push_dma(&[1; 1_024], dma_bytes(2_048), OutputLandmarks::default());
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let producer_barrier = Arc::clone(&barrier);
            let producing = std::thread::spawn(move || {
                producer_barrier.wait();
                let dropped =
                    producer.push_dma(&[2; 1_024], dma_bytes(2_048), OutputLandmarks::default());
                (producer, dropped.dropped_sample_slots)
            });
            let consumer_barrier = Arc::clone(&barrier);
            let consuming = std::thread::spawn(move || {
                consumer_barrier.wait();
                let mut output = [0.0; 512];
                let outcome = consumer.drain_into_f32(&mut output);
                (consumer, outcome.delivered_sample_slots)
            });
            barrier.wait();
            let (producer, dropped) = producing.join().unwrap();
            let (mut consumer, delivered) = consuming.join().unwrap();
            let retained = producer.len();
            assert_eq!(delivered + dropped + retained, 2_048);

            let mut tail = vec![0.0; retained];
            let outcome = consumer.drain_into_f32(&mut tail);
            assert_eq!(outcome.delivered_sample_slots, retained);
            assert_eq!(outcome.underrun_sample_slots, 0);
            assert!(tail
                .iter()
                .all(|&sample| sample == 1.0 / 32768.0 || sample == 2.0 / 32768.0));
        }
    }

    #[test]
    fn realtime_callback_distinguishes_empty_short_and_complete_ring_pulls() {
        let empty = Arc::new(Mutex::new(OutputRing::with_capacity(8)));
        let mut empty_output = [99.0; 5];
        let empty_outcome = try_drain_ring_into_f32(&empty, &mut empty_output);
        assert_eq!(empty_outcome.requested_sample_slots, 5);
        assert_eq!(empty_outcome.delivered_sample_slots, 0);
        assert_eq!(empty_outcome.underrun_sample_slots, 5);
        assert_eq!(empty_outcome.contention_sample_slots, 0);
        assert_eq!(empty_outcome.ring_sample_slots_before, Some(0));
        assert_eq!(
            empty_outcome.underrun_reason,
            Some(AudioUnderrunReason::RingEmpty)
        );

        let mut short_ring = OutputRing::with_capacity(8);
        short_ring.push_dma(&[10, 20, 30], dma_bytes(6), OutputLandmarks::default());
        let short = Arc::new(Mutex::new(short_ring));
        let mut short_output = [99.0; 5];
        let short_outcome = try_drain_ring_into_f32(&short, &mut short_output);
        assert_eq!(short_outcome.requested_sample_slots, 5);
        assert_eq!(short_outcome.delivered_sample_slots, 3);
        assert_eq!(short_outcome.underrun_sample_slots, 2);
        assert_eq!(short_outcome.ring_sample_slots_before, Some(3));
        assert_eq!(
            short_outcome.underrun_reason,
            Some(AudioUnderrunReason::RingShort)
        );

        let mut complete_ring = OutputRing::with_capacity(8);
        complete_ring.push_dma(&[1, 2, 3, 4, 5], dma_bytes(10), OutputLandmarks::default());
        let complete = Arc::new(Mutex::new(complete_ring));
        let mut complete_output = [99.0; 5];
        let complete_outcome = try_drain_ring_into_f32(&complete, &mut complete_output);
        assert_eq!(complete_outcome.delivered_sample_slots, 5);
        assert_eq!(complete_outcome.underrun_sample_slots, 0);
        assert_eq!(complete_outcome.ring_sample_slots_before, Some(5));
        assert_eq!(complete_outcome.underrun_reason, None);
    }

    #[test]
    fn audio_buffer_probe_retains_exact_queue_and_changed_callback_geometry() {
        let probe = AudioBufferProbe::new();
        let queued_at = std::time::Instant::now();
        let callback_at = queued_at + std::time::Duration::from_nanos(1);
        let id = fn64_runtime::AiDmaId::new(7);
        probe.record_dma_queued(
            id,
            queued_at,
            1_536,
            2_048,
            HostSampleRateHz::new(48_000),
            ChannelCount::STEREO,
        );
        probe.record_callback_geometry(callback_at, 1_024);
        probe.record_callback_geometry(callback_at + std::time::Duration::from_nanos(1), 1_024);
        probe.record_callback_geometry(callback_at + std::time::Duration::from_nanos(2), 512);

        let mut observations = Vec::new();
        assert_eq!(probe.drain(&mut observations), 0);
        assert_eq!(
            observations,
            vec![
                AudioBufferObservation::DmaQueued {
                    sequence: 1,
                    dma_id: id,
                    queued_at,
                    resampled_sample_slots: HostSampleSlotCount::new(1_536),
                    ring_sample_slots_after: HostSampleSlotCount::new(2_048),
                    host_sample_rate_hz: HostSampleRateHz::new(48_000),
                    channels: ChannelCount::STEREO,
                },
                AudioBufferObservation::CallbackGeometry {
                    sequence: 2,
                    callback_at,
                    requested_sample_slots: HostSampleSlotCount::new(1_024),
                },
                AudioBufferObservation::CallbackGeometry {
                    sequence: 3,
                    callback_at: callback_at + std::time::Duration::from_nanos(2),
                    requested_sample_slots: HostSampleSlotCount::new(512),
                },
            ]
        );
    }

    #[test]
    fn audio_buffer_probe_bounds_storage_and_reports_queue_loss() {
        let probe = AudioBufferProbe::new();
        let allocated = probe.0.observations.lock().unwrap().capacity();
        let queued_at = std::time::Instant::now();
        for raw_id in 1..=BUFFER_OBSERVATION_CAPACITY as u64 + 3 {
            probe.record_dma_queued(
                fn64_runtime::AiDmaId::new(raw_id),
                queued_at,
                raw_id as usize,
                raw_id as usize,
                HostSampleRateHz::new(48_000),
                ChannelCount::STEREO,
            );
        }
        assert_eq!(probe.0.observations.lock().unwrap().capacity(), allocated);
        let mut observations = Vec::new();
        assert_eq!(probe.drain(&mut observations), 3);
        assert_eq!(observations.len(), BUFFER_OBSERVATION_CAPACITY);
        assert_eq!(probe.drain(&mut observations), 0);
    }

    #[test]
    fn output_tap_is_opt_in_and_skips_a_contended_callback() {
        #[derive(Debug)]
        struct Counter(Arc<AtomicU64>);
        impl OutputTap for Counter {
            fn submit(&mut self, _: std::time::Instant, _: HostSampleRateHz, stereo: &[f32]) {
                self.0.fetch_add(stereo.len() as u64, Ordering::Relaxed);
            }
        }
        let controls = AudioPresentationControls::new();
        let count = Arc::new(AtomicU64::new(0));
        let observe = || {
            controls.observe_output(
                std::time::Instant::now(),
                HostSampleRateHz::new(48_000),
                &[0.5, -0.5],
            );
        };
        assert!(!controls.inner.tapping.load(Ordering::Acquire));
        assert!(controls.inner.tap.lock().unwrap().is_none());
        observe();
        controls.set_output_tap(Some(Box::new(Counter(count.clone()))));
        let guard = controls.inner.tap.lock().unwrap();
        observe();
        drop(guard);
        assert_eq!(count.load(Ordering::Relaxed), 0);
        observe();
        controls.set_output_tap(None);
        observe();
        assert_eq!(count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn audio_buffer_callback_reports_loss_instead_of_waiting_for_consumer() {
        let probe = AudioBufferProbe::new();
        let consumer = probe.0.observations.lock().unwrap();
        probe.record_callback_geometry(std::time::Instant::now(), 1_024);
        assert!(consumer.is_empty());
        drop(consumer);

        let mut observations = Vec::new();
        assert_eq!(probe.drain(&mut observations), 1);
        assert!(observations.is_empty());
    }

    #[test]
    fn concurrent_audio_buffer_publishers_sequence_in_retained_queue_order() {
        let probe = AudioBufferProbe::new();
        let producer_probe = probe.clone();
        let callback_probe = probe.clone();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let producer_barrier = Arc::clone(&barrier);
        let producer = std::thread::spawn(move || {
            producer_barrier.wait();
            for raw_id in 1..=100 {
                producer_probe.record_dma_queued(
                    fn64_runtime::AiDmaId::new(raw_id),
                    std::time::Instant::now(),
                    1_536,
                    2_048,
                    HostSampleRateHz::new(48_000),
                    ChannelCount::STEREO,
                );
            }
        });
        let callback_barrier = Arc::clone(&barrier);
        let callback = std::thread::spawn(move || {
            callback_barrier.wait();
            for index in 0..100 {
                callback_probe.record_callback_geometry(std::time::Instant::now(), 512 + index % 2);
            }
        });
        barrier.wait();
        producer.join().unwrap();
        callback.join().unwrap();

        let mut observations = Vec::new();
        let _lost = probe.drain(&mut observations);
        assert!(observations.len() >= 100);
        for (index, observation) in observations.iter().enumerate() {
            let sequence = match observation {
                AudioBufferObservation::DmaQueued { sequence, .. }
                | AudioBufferObservation::CallbackGeometry { sequence, .. } => *sequence,
            };
            assert_eq!(sequence, index as u64 + 1);
        }
    }

    #[test]
    fn host_execution_probe_retains_phase_timestamp_depth_and_reason() {
        let probe = HostExecutionProbe::new();
        assert_eq!(probe.phase(), HostExecutionPhase::Waiting);
        assert_eq!(
            probe.set_phase(HostExecutionPhase::ViScanout),
            HostExecutionPhase::Waiting
        );
        let callback_at = std::time::Instant::now();
        probe.record_underrun(
            callback_at,
            DrainOutcome::inspected(8, 3, 5, OutputLandmarks::default()),
            probe.phase(),
        );
        let mut observations = Vec::new();
        assert_eq!(probe.drain_underrun_observations(&mut observations), 0);
        assert_eq!(
            observations,
            vec![AudioUnderrunObservation {
                sequence: 1,
                callback_at,
                reason: AudioUnderrunReason::RingShort,
                requested_sample_slots: HostSampleSlotCount::new(8),
                delivered_sample_slots: HostSampleSlotCount::new(5),
                ring_sample_slots_before: Some(HostSampleSlotCount::new(5)),
                phase: HostExecutionPhase::ViScanout,
            }]
        );
        assert_eq!(probe.drain_underrun_observations(&mut observations), 0);
        assert_eq!(
            observations.len(),
            1,
            "a drained event is not published twice"
        );
    }

    #[test]
    fn host_execution_probe_bounds_storage_and_reports_every_loss() {
        let probe = HostExecutionProbe::new();
        let callback_at = std::time::Instant::now();
        let empty = DrainOutcome::inspected(4, 4, 0, OutputLandmarks::default());
        let allocated = probe.0.observations.lock().unwrap().capacity();
        for _ in 0..UNDERRUN_OBSERVATION_CAPACITY + 3 {
            probe.record_underrun(callback_at, empty, HostExecutionPhase::GuestStep);
        }
        assert_eq!(probe.0.observations.lock().unwrap().capacity(), allocated);
        let mut observations = Vec::new();
        assert_eq!(probe.drain_underrun_observations(&mut observations), 3);
        assert_eq!(observations.len(), UNDERRUN_OBSERVATION_CAPACITY);
        assert_eq!(observations.first().unwrap().sequence, 1);
        assert_eq!(
            observations.last().unwrap().sequence,
            UNDERRUN_OBSERVATION_CAPACITY as u64
        );
        assert_eq!(probe.drain_underrun_observations(&mut observations), 0);

        probe.record_underrun(callback_at, empty, HostExecutionPhase::WindowPresent);
        let mut later = Vec::new();
        assert_eq!(probe.drain_underrun_observations(&mut later), 0);
        assert_eq!(later[0].sequence, UNDERRUN_OBSERVATION_CAPACITY as u64 + 4);
    }

    #[test]
    fn host_execution_probe_never_waits_behind_a_concurrent_drain() {
        let probe = HostExecutionProbe::new();
        let consumer = probe.0.observations.lock().unwrap();
        probe.record_underrun(
            std::time::Instant::now(),
            DrainOutcome::inspected(4, 4, 0, OutputLandmarks::default()),
            HostExecutionPhase::DeviceAdvance,
        );
        drop(consumer);
        let mut observations = Vec::new();
        assert_eq!(probe.drain_underrun_observations(&mut observations), 1);
        assert!(observations.is_empty());
    }

    #[test]
    fn concurrent_underrun_publication_sequences_stay_ordered_while_occurrence_time_may_regress() {
        const PUBLISHERS: usize = 32;
        let probe = HostExecutionProbe::new();
        let release = Arc::new(std::sync::Barrier::new(PUBLISHERS + 1));
        let callback_base = std::time::Instant::now();
        let empty = DrainOutcome::inspected(4, 4, 0, OutputLandmarks::default());
        let mut publishers = Vec::with_capacity(PUBLISHERS);
        for index in 0..PUBLISHERS {
            let publisher_probe = probe.clone();
            let publisher_release = Arc::clone(&release);
            publishers.push(std::thread::spawn(move || {
                let callback_at =
                    callback_base + std::time::Duration::from_nanos((PUBLISHERS - index) as u64);
                publisher_release.wait();
                publisher_probe.record_underrun(callback_at, empty, HostExecutionPhase::Waiting);
            }));
        }
        release.wait();
        for publisher in publishers {
            publisher.join().unwrap();
        }

        let mut observations = Vec::new();
        let lost = probe.drain_underrun_observations(&mut observations);
        assert_eq!(observations.len() as u64 + lost, PUBLISHERS as u64);
        assert!(observations
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence));

        let ordered = HostExecutionProbe::new();
        ordered.record_underrun(
            callback_base + std::time::Duration::from_nanos(2),
            empty,
            HostExecutionPhase::Waiting,
        );
        ordered.record_underrun(
            callback_base + std::time::Duration::from_nanos(1),
            empty,
            HostExecutionPhase::Waiting,
        );
        let mut reversed_occurrence = Vec::new();
        assert_eq!(
            ordered.drain_underrun_observations(&mut reversed_occurrence),
            0
        );
        assert_eq!(reversed_occurrence[0].sequence, 1);
        assert_eq!(reversed_occurrence[1].sequence, 2);
        assert!(reversed_occurrence[0].callback_at > reversed_occurrence[1].callback_at);
    }

    #[test]
    fn content_free_vi_and_window_stalls_attribute_callback_underruns() {
        let probe = HostExecutionProbe::new();
        let callback_at = std::time::Instant::now();
        for phase in [
            HostExecutionPhase::ViScanout,
            HostExecutionPhase::WindowPresent,
        ] {
            let entered = Arc::new(std::sync::Barrier::new(2));
            let release = Arc::new(std::sync::Barrier::new(2));
            let callback_probe = probe.clone();
            let callback_entered = Arc::clone(&entered);
            let callback_release = Arc::clone(&release);
            let callback = std::thread::spawn(move || {
                callback_entered.wait();
                callback_probe.record_underrun(
                    callback_at,
                    DrainOutcome::inspected(8, 8, 0, OutputLandmarks::default()),
                    callback_probe.phase(),
                );
                callback_release.wait();
            });
            let prior = probe.set_phase(phase);
            entered.wait();
            release.wait();
            probe.set_phase(prior);
            callback.join().unwrap();
        }
        let mut observations = Vec::new();
        assert_eq!(probe.drain_underrun_observations(&mut observations), 0);
        assert_eq!(observations.len(), 2);
        assert_eq!(observations[0].sequence, 1);
        assert_eq!(observations[0].phase, HostExecutionPhase::ViScanout);
        assert_eq!(observations[1].sequence, 2);
        assert_eq!(observations[1].phase, HostExecutionPhase::WindowPresent);
        assert!(observations
            .iter()
            .all(|entry| entry.reason == AudioUnderrunReason::RingEmpty));
    }

    #[test]
    fn cpal_backend_exposes_attached_probe_through_the_backend_trait() {
        let probe = HostExecutionProbe::new();
        let mut backend = CpalBackend::new();
        backend.install_host_execution_probe(probe.clone());
        assert_eq!(
            backend.set_host_execution_phase(HostExecutionPhase::WindowPresent),
            Some(HostExecutionPhase::Waiting)
        );
        assert_eq!(probe.phase(), HostExecutionPhase::WindowPresent);
        let mut observations = Vec::new();
        assert_eq!(backend.drain_underrun_observations(&mut observations), 0);
        assert!(observations.is_empty());
    }

    #[test]
    fn ai_length_tracks_only_the_head_dma_not_host_prebuffer() {
        let mut ring = OutputRing::with_capacity(32);
        ring.push_dma(&[1; 8], dma_bytes(16), OutputLandmarks::default());
        ring.push_dma(&[2; 8], dma_bytes(16), OutputLandmarks::default());
        assert!(ring.has_ai_double_buffer());
        assert_eq!(ring.current_dma_bytes_remaining(), dma_bytes(16));

        let mut output = [0; 6];
        assert_eq!(ring.drain_into(&mut output), 0);
        assert_eq!(ring.current_dma_bytes_remaining(), dma_bytes(4));

        let mut output = [0; 2];
        assert_eq!(ring.drain_into(&mut output), 0);
        assert_eq!(
            ring.current_dma_bytes_remaining(),
            dma_bytes(16),
            "the second queued DMA becomes current only after the first drains"
        );
    }

    #[test]
    fn overflow_advances_head_dma_before_retaining_newest_dma() {
        let mut ring = OutputRing::with_capacity(10);
        ring.push_dma(&[1; 8], dma_bytes(16), OutputLandmarks::default());
        assert_eq!(
            ring.push_dma(&[2; 8], dma_bytes(16), OutputLandmarks::default())
                .dropped_sample_slots,
            6
        );
        assert_eq!(ring.current_dma_bytes_remaining(), dma_bytes(4));
        assert_eq!(
            ring.samples.iter().copied().collect::<Vec<_>>(),
            [1, 1, 2, 2, 2, 2, 2, 2, 2, 2]
        );

        let mut head_tail = [0; 2];
        assert_eq!(ring.drain_into(&mut head_tail), 0);
        assert_eq!(head_tail, [1, 1]);
        assert_eq!(ring.current_dma_bytes_remaining(), dma_bytes(16));
    }

    #[test]
    fn f32_drain_converts_i16_samples_at_the_host_boundary() {
        let mut ring = OutputRing::with_capacity(8);
        ring.push_dma(
            &[i16::MIN, -16384, 0, 16384],
            dma_bytes(8),
            OutputLandmarks::default(),
        );
        let mut output = [99.0; 6];

        assert_eq!(
            ring.drain_into_f32(&mut output),
            (2, OutputLandmarks::default())
        );
        assert_eq!(output, [-1.0, -0.5, 0.0, 0.5, 0.0, 0.0]);
        assert_eq!(ring.current_dma_bytes_remaining(), GuestDmaByteCount::ZERO);
    }

    /// 1 kHz stereo: a 5-frame ramp and a 50-frame (100-slot) re-prime.
    fn declicked_stereo() -> (RealtimeOutputProducer, RealtimeOutputConsumer) {
        let (producer, consumer) = realtime_output_transport(400);
        let consumer = consumer.with_declick(ChannelCount::STEREO, HostSampleRateHz::new(1_000));
        (producer, consumer)
    }

    fn push_constant(producer: &mut RealtimeOutputProducer, frames: usize) {
        let pcm: Vec<i16> = [16384, -8192].repeat(frames);
        producer.push_dma(&pcm, dma_bytes(4), OutputLandmarks::default());
    }

    #[test]
    fn restart_during_drain_fades_before_the_first_new_generation_slot() {
        for old_slots in [0, 1] {
            let (mut producer, mut consumer) = declicked_stereo();
            push_constant(&mut producer, 32);
            consumer.drain_into_f32(&mut [0.0; 2]);
            let barrier = std::sync::Barrier::new(2);
            let first = fn64_runtime::AiDmaId::new(7);
            let mut output = [0.0; 12];
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    producer.restart();
                    producer.push_dma(
                        &[-16384, 8192].repeat(50),
                        dma_bytes(200),
                        OutputLandmarks {
                            presentation: Some((first, 0)),
                            sync: None,
                        },
                    );
                    barrier.wait();
                });
                let mut pops = 0;
                consumer.drain_with(&mut output, |queue| {
                    // Restart after budgeting, before either the left or right slot.
                    if pops == old_slots {
                        barrier.wait();
                        barrier.wait();
                    }
                    pops += 1;
                    queue.pop()
                })
            });
            assert_eq!(result.delivered_sample_slots, old_slots);
            assert_eq!(result.landmarks, OutputLandmarks::default());
            if old_slots == 0 {
                assert_eq!(&output[..3], &[0.4, -0.2, 0.3]);
            } else {
                assert_eq!(&output[..3], &[0.5, -0.2, 0.4]);
            }
            assert_eq!(&output[9..], &[0.0; 3]);
            let resumed = consumer.drain_into_f32(&mut output);
            assert_eq!(resumed.landmarks.presentation, Some((first, 0)));
            assert_eq!(&output[..4], &[-0.1, 0.05, -0.2, 0.1]);
        }
    }

    #[test]
    fn callback_inside_restart_drain_never_swaps_stereo_lanes() {
        for old_slots in [0, 1] {
            let (mut producer, mut consumer) = declicked_stereo();
            push_constant(&mut producer, 1);
            consumer.drain_into_f32(&mut [0.0; 2]);
            let stale = fn64_runtime::AiDmaId::new(7);
            producer.push_dma(
                &[16384, -8192].repeat(64),
                dma_bytes(256),
                OutputLandmarks {
                    presentation: Some((stale, old_slots + 1)),
                    sync: Some((stale, old_slots + 2)),
                },
            );
            let barrier = std::sync::Barrier::new(2);
            let mut output = [0.0; 12];
            let mut quiet = [1.0; 12];
            let (result, retry) = std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    let mut first = true;
                    producer.restart_with(|| {
                        if std::mem::take(&mut first) {
                            // Both pulls run after the producer discards exactly one slot.
                            barrier.wait();
                            barrier.wait();
                        }
                    });
                });
                let mut pops = 0;
                let result = consumer.drain_with(&mut output, |queue| {
                    if pops == old_slots {
                        barrier.wait();
                        barrier.wait();
                    }
                    pops += 1;
                    queue.pop()
                });
                // The fade is complete, but old slots still exceed the reprime floor.
                let retry = consumer.drain_into_f32(&mut quiet);
                barrier.wait();
                (result, retry)
            });
            assert!(
                output
                    .chunks_exact(2)
                    .all(|pair| pair[0] >= 0.0 && pair[1] <= 0.0),
                "swapped stereo lanes after {old_slots} slots: {output:?}"
            );
            assert_eq!(result.delivered_sample_slots, old_slots);
            assert_eq!(result.landmarks, OutputLandmarks::default());
            assert_eq!(retry.delivered_sample_slots, 0);
            assert_eq!(retry.landmarks, OutputLandmarks::default());
            assert_eq!(quiet, [0.0; 12]);
            assert!(consumer.pending.is_none());
            assert_eq!(consumer.ring_sample_slots(), 0);
            push_constant(&mut producer, 50);
            consumer.drain_into_f32(&mut output);
            assert_eq!(&output[..4], &[0.1, -0.05, 0.2, -0.1]);
        }
    }

    #[test]
    fn restart_while_fading_discards_the_deferred_generation() {
        let (mut producer, mut consumer) = declicked_stereo();
        push_constant(&mut producer, 16);
        let mut output = [0.0; 12];
        consumer.drain_into_f32(&mut output);
        consumer.drain_with(&mut output, |queue| {
            producer.restart();
            producer.push_dma(&[-16384; 100], dma_bytes(200), OutputLandmarks::default());
            queue.pop()
        });
        assert_eq!(consumer.ring_sample_slots(), 100);
        producer.restart();
        push_constant(&mut producer, 50);
        let resumed = consumer.drain_into_f32(&mut output);
        assert_eq!(resumed.delivered_sample_slots, output.len());
        assert_eq!(&output[..4], &[0.1, -0.05, 0.2, -0.1]);
    }

    #[test]
    fn a_dropout_fades_each_channel_from_its_own_last_sample() {
        let (mut producer, mut consumer) = declicked_stereo();
        push_constant(&mut producer, 2);
        let mut out = [9.0; 16];
        let outcome = consumer.drain_into_f32(&mut out);
        assert_eq!(outcome.delivered_sample_slots, 4);
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        let right: Vec<f32> = out.iter().skip(1).step_by(2).copied().collect();
        let shape = [1.0, 1.0, 0.8, 0.6, 0.4, 0.2, 0.0, 0.0];
        for ((l, r), gain) in left.iter().zip(&right).zip(shape) {
            assert!((l - 0.5 * gain).abs() < 1e-6, "{left:?}");
            assert!((r + 0.25 * gain).abs() < 1e-6, "{right:?}");
        }
    }

    #[test]
    fn a_restarted_timeline_fades_between_old_and_new_pcm_even_when_refilled_at_once() {
        const RATE: u32 = 48_000;
        let rate = HostSampleRateHz::new(RATE);
        let (mut producer, consumer) = realtime_output_transport(RATE as usize / 2);
        let mut consumer = consumer.with_declick(ChannelCount::STEREO, rate);
        let bytes = GuestDmaByteCount::new(4);
        producer.push_dma(&[i16::MAX; 9_600], bytes, OutputLandmarks::default());
        let mut played = vec![0.0; 960];
        consumer.drain_into_f32(&mut played);
        producer.restart();
        assert_eq!(producer.len(), 0);
        producer.push_dma(&[-i16::MAX; 9_600], bytes, OutputLandmarks::default());
        let mut block = vec![0.0; 960];
        for _ in 0..4 {
            consumer.drain_into_f32(&mut block);
            played.extend_from_slice(&block);
        }
        assert!(played[950] > 0.99 && *played.last().unwrap() < -0.99);
        let ramp = 1.5 / (RATE as f32 * DECLICK_RAMP_MS as f32 / 1000.0);
        for (index, pair) in played[960 - 2..].windows(3).enumerate() {
            let step = (pair[2] - pair[0]).abs();
            assert!(step <= ramp, "step of {step} at slot {index}");
        }
    }

    #[test]
    fn a_playing_stream_accepts_earlier_dma_identities_after_a_restart() {
        let start = |id| fn64_runtime::AiDmaStart {
            id: fn64_runtime::AiDmaId::new(id),
            request: fn64_runtime::AiDmaRequest {
                dram_addr: fn64_runtime::RdramAddr::from_offset(0),
                len: 8,
                sample_rate_hz: 32_000,
            },
            started_at: fn64_runtime::EmulatedInstant::default(),
            dacrate: 0,
        };
        let now = std::time::Instant::now();
        let mut gate = HostStreamStartGate::default();
        gate.queue_dma(fn64_runtime::AiDmaId::new(9), now);
        let play = gate.notify_dma_started(start(9)).expect("first DMA plays the stream");
        gate.redeem(play, || Ok(())).expect("play");
        gate.restart();
        assert!(gate.queue_dma(fn64_runtime::AiDmaId::new(4), now).is_none());
        assert!(gate.notify_dma_started(start(4)).is_none());
        assert!(matches!(gate.state, HostStreamStartState::Playing(_)));
    }

    #[test]
    fn playback_waits_for_the_runway_then_fades_back_in() {
        let (mut producer, mut consumer) = declicked_stereo();
        let mut out = [9.0; 16];
        assert_eq!(consumer.drain_into_f32(&mut out).delivered_sample_slots, 0);

        push_constant(&mut producer, 49);
        let held = consumer.drain_into_f32(&mut out);
        assert_eq!(held.delivered_sample_slots, 0);
        assert_eq!(held.underrun_reason, Some(AudioUnderrunReason::RingShort));
        assert_eq!(out, [0.0; 16]);

        push_constant(&mut producer, 1);
        assert_eq!(consumer.drain_into_f32(&mut out).delivered_sample_slots, 16);
        for (frame, gain) in out
            .chunks_exact(2)
            .zip([0.2, 0.4, 0.6, 0.8, 1.0, 1.0, 1.0, 1.0])
        {
            assert!((frame[0] - 0.5 * gain).abs() < 1e-6, "{out:?}");
            assert!((frame[1] + 0.25 * gain).abs() < 1e-6, "{out:?}");
        }
    }

    #[test]
    fn a_half_published_frame_stays_in_the_ring() {
        let (mut producer, mut consumer) = declicked_stereo();
        producer.push_dma(&[100, 200, 300], dma_bytes(4), OutputLandmarks::default());
        let mut out = [9.0; 8];
        assert_eq!(consumer.drain_into_f32(&mut out).delivered_sample_slots, 2);
        assert_eq!(consumer.ring_sample_slots(), 1);
    }

    #[test]
    fn warmup_floor_holds_playback_until_runway_then_latches() {
        let gate = HostPcmDeliveryGate::default();
        let floor = 100;
        // Below the floor: not ready (callback outputs silence, does not drain).
        assert!(!gate.ready_to_play(0, floor, 32, 512));
        assert!(!gate.ready_to_play(100, floor, 32, 512));
        assert!(!gate.ready_to_play(131, floor, 32, 512));
        assert!(gate.ready_to_play(132, floor, 32, 512));
        assert!(gate.ready_to_play(0, floor, 32, 512));
    }

    #[test]
    fn warmup_can_start_even_if_the_first_callback_requests_the_entire_ring() {
        let gate = HostPcmDeliveryGate::default();
        assert!(!gate.ready_to_play(511, 100, 512, 512));
        assert!(gate.ready_to_play(512, 100, 512, 512));
    }

    #[test]
    fn primed_stereo_output_covers_seven_device_pulls_between_pcm_submissions() {
        let rate = HostSampleRateHz::new(48_000);
        let channels = ChannelCount::STEREO;
        let capacity = rate.get() as usize / 4 * channels.as_usize();
        let (mut producer, mut consumer) = realtime_output_transport(capacity);
        let gate = HostPcmDeliveryGate::default();
        let floor = HostPcmDeliveryGate::warmup_floor_slots(rate, channels, capacity);
        let mut callback = [0.0; 1024];
        // One millisecond per push exercises the earliest permitted start.
        while !gate.ready_to_play(
            consumer.ring_sample_slots(),
            floor,
            callback.len(),
            capacity,
        ) {
            producer.push_dma(&[127; 96], dma_bytes(192), OutputLandmarks::default());
        }
        let mut pull = || consumer.drain_into_f32(&mut callback).underrun_sample_slots;
        assert_eq!(pull(), 0);
        // The 67.38 ms gap ending at WM2000 DMA 2354 spanned seven 512-frame device pulls.
        let missing: usize = (0..7).map(|_| pull()).sum();
        assert_eq!(missing, 0);
    }

    #[test]
    fn warmup_floor_zero_primes_immediately() {
        let gate = HostPcmDeliveryGate::default();
        assert!(gate.ready_to_play(0, 0, 32, 512));
    }

    #[test]
    fn ring_reports_exact_landmark_slot_inside_callback_drain() {
        let mut ring = OutputRing::with_capacity(16);
        let id = fn64_runtime::AiDmaId::new(7);
        ring.push_dma(
            &[1; 10],
            dma_bytes(20),
            OutputLandmarks {
                presentation: None,
                sync: Some((id, 6)),
            },
        );
        let mut output = [0.0; 8];

        assert_eq!(
            ring.drain_into_f32(&mut output),
            (
                0,
                OutputLandmarks {
                    presentation: None,
                    sync: Some((id, 6)),
                },
            )
        );
    }

    #[test]
    fn sinc_landmark_waits_for_future_support_then_crosses_once() {
        let id = fn64_runtime::AiDmaId::new(9);
        let mut resampler = BandlimitedResampler::new();
        let first = vec![0; 20 * 2];
        let second = vec![0; 32 * 2];
        let mut first_output = Vec::new();
        let mut second_output = Vec::new();

        assert_eq!(
            resampler.process_tagged(
                stereo(&first),
                AiSamplePeriod::new(32_000, 1),
                host_rate(48_000),
                rate_control::RateCorrection::UNITY,
                OutputLandmarks {
                    presentation: None,
                    sync: Some((id, 18)),
                },
                &mut first_output,
            ),
            OutputLandmarks::default(),
            "the marker cannot cross before the sinc's future support arrives"
        );
        let crossed = resampler
            .process_tagged(
                stereo(&second),
                AiSamplePeriod::new(32_000, 1),
                host_rate(48_000),
                rate_control::RateCorrection::UNITY,
                OutputLandmarks::default(),
                &mut second_output,
            )
            .sync
            .expect("the retained marker crosses with the next input chunk");
        assert_eq!(crossed.0, id);
        assert_eq!(crossed.1 % 2, 0, "stereo landmark stays frame aligned");
    }

    #[test]
    fn sync_probe_selects_first_loud_frame_after_quiet_gate() {
        let mut probe = AudioSyncProbeProducer {
            threshold: 100,
            quiet_ms: 1,
            quiet_frames: 0,
            selected: false,
        };
        let mut samples = vec![0; 66];
        samples.extend_from_slice(&[101, 0, 0, 0]);

        assert_eq!(
            probe.inspect(stereo(&samples), guest_rate(32_000)),
            Some(33)
        );
        assert_eq!(
            probe.inspect(stereo(&[200, 200]), guest_rate(32_000)),
            None,
            "the bounded probe publishes only one landmark"
        );
    }

    #[test]
    fn resampler_downsamples_toward_slower_stream() {
        // 32000 -> 22050 (a slower device): fewer frames out than in.
        let mut rs = BandlimitedResampler::new();
        let input: Vec<i16> = (0..400).collect(); // 200 stereo frames
        let mut out = Vec::new();
        rs.process(
            stereo(&input),
            guest_rate(32000),
            host_rate(22050),
            &mut out,
        );
        let frames_out = out.len() / 2;
        let expected = (200.0 * 22050.0 / 32000.0) as usize; // ~137
        assert!(
            frames_out.abs_diff(expected) <= 16,
            "expected ~{expected} output frames, got {frames_out}"
        );
    }

    #[test]
    fn resampler_suppresses_linear_image_band() {
        // A 12 kHz tone is valid at the guest's ~32 kHz rate. Linear
        // interpolation leaves a strong upsampling image near 20 kHz on a
        // 48 kHz device, heard as a faint buzz on bright material.
        let input = tone(4096, 12_000.0, 32_000.0, 12_000.0);
        let linear = linear_resample_for_quality_test(&input, 2, 32_000, 48_000);
        let mut bandlimited = Vec::new();
        BandlimitedResampler::new().process(
            stereo(&input),
            guest_rate(32_000),
            host_rate(48_000),
            &mut bandlimited,
        );

        let linear_tone = goertzel_power_mono(&linear, 2, 48_000.0, 12_000.0);
        let linear_image = goertzel_power_mono(&linear, 2, 48_000.0, 20_000.0);
        let sinc_tone = goertzel_power_mono(&bandlimited, 2, 48_000.0, 12_000.0);
        let sinc_image = goertzel_power_mono(&bandlimited, 2, 48_000.0, 20_000.0);

        assert!(
            sinc_tone > linear_tone * 0.85,
            "tone should not be materially dulled"
        );
        assert!(
            sinc_image < linear_image * 0.2,
            "bandlimited image {sinc_image} should be much lower than linear image {linear_image}"
        );
    }

    mod device_loss_recovery {
        use super::*;
        use std::time::{Duration, Instant};

        const COOLDOWN: Duration = Duration::from_millis(250);

        fn installed(at_config: AudioConfig) -> (DeviceLossRecovery, Arc<AtomicBool>) {
            let mut recovery = DeviceLossRecovery::new(COOLDOWN);
            let flag = Arc::new(AtomicBool::new(false));
            recovery.install_stream(at_config, Arc::clone(&flag));
            (recovery, flag)
        }

        #[test]
        fn error_triggers_rate_limited_recovery_and_success_disarms() {
            let config = AudioConfig::new(32_000, 2);
            let (mut recovery, flag) = installed(config);
            let t0 = Instant::now();
            assert_eq!(
                recovery.begin_attempt(t0),
                None,
                "a healthy stream never recovers"
            );
            flag.store(true, Ordering::Release);
            assert_eq!(recovery.begin_attempt(t0), Some(config));
            let recreated = Arc::new(AtomicBool::new(false));
            recovery.install_stream(config, Arc::clone(&recreated));
            assert!(!recovery.stream_error_armed());
            assert_eq!(recovery.begin_attempt(t0 + COOLDOWN), None);
            // The recreated stream fails immediately: the previous attempt still
            // rate-limits the next one.
            recreated.store(true, Ordering::Release);
            assert_eq!(recovery.begin_attempt(t0 + COOLDOWN / 2), None);
            assert_eq!(recovery.begin_attempt(t0 + COOLDOWN), Some(config));
        }

        #[test]
        fn failed_recovery_stays_armed_and_retries_only_after_cooldown() {
            let config = AudioConfig::new(32_000, 2);
            let (mut recovery, flag) = installed(config);
            let t0 = Instant::now();
            flag.store(true, Ordering::Release);
            assert_eq!(recovery.begin_attempt(t0), Some(config));
            // `create` failed: nothing was installed, so the same flag stays armed.
            assert!(recovery.stream_error_armed());
            for step in [1u32, 100, 249] {
                assert_eq!(
                    recovery.begin_attempt(t0 + Duration::from_millis(u64::from(step))),
                    None,
                    "attempt at +{step} ms must wait for the cooldown"
                );
            }
            assert_eq!(recovery.begin_attempt(t0 + COOLDOWN), Some(config));
            assert_eq!(recovery.begin_attempt(t0 + COOLDOWN), None);
            assert_eq!(recovery.begin_attempt(t0 + COOLDOWN * 2), Some(config));
        }

        #[test]
        fn retiring_stream_error_cannot_trigger_recovery_of_its_replacement() {
            let config = AudioConfig::new(48_000, 2);
            let (mut recovery, retiring) = installed(config);
            let t0 = Instant::now();
            retiring.store(true, Ordering::Release);
            assert_eq!(recovery.begin_attempt(t0), Some(config));
            let replacement = Arc::new(AtomicBool::new(false));
            recovery.install_stream(config, Arc::clone(&replacement));
            // Forced interleaving: the retiring stream's error callback fires
            // again after its replacement was installed.
            let late = std::thread::spawn({
                let retiring = Arc::clone(&retiring);
                move || retiring.store(true, Ordering::Release)
            });
            late.join().unwrap();
            for later in [COOLDOWN, COOLDOWN * 4, COOLDOWN * 40] {
                assert_eq!(recovery.begin_attempt(t0 + later), None);
            }
            assert!(!replacement.load(Ordering::Acquire));
        }

        struct Scripted {
            builds: Arc<AtomicU64>,
            plays: Arc<AtomicU64>,
            fail_next_play: Arc<AtomicBool>,
        }

        fn scripted_backend() -> (CpalBackend, Scripted) {
            let script = Scripted {
                builds: Arc::default(),
                plays: Arc::default(),
                fail_next_play: Arc::default(),
            };
            let mut backend = CpalBackend::new();
            backend.scripted_streams = Some(Box::new({
                let builds = Arc::clone(&script.builds);
                let plays = Arc::clone(&script.plays);
                let fail_next_play = Arc::clone(&script.fail_next_play);
                move |_config| {
                    builds.fetch_add(1, Ordering::Relaxed);
                    Ok((
                        ScriptedHostStream {
                            fail_play: fail_next_play.swap(false, Ordering::Relaxed),
                            plays: Arc::clone(&plays),
                        },
                        host_rate(48_000),
                    ))
                }
            }));
            backend.create(&AudioConfig::new(32_000, 2)).unwrap();
            backend.preactivate_host_stream().unwrap();
            (backend, script)
        }

        fn fail_current_stream(backend: &CpalBackend) {
            backend
                .device_recovery
                .stream_error_flag
                .store(true, Ordering::Release);
        }

        fn id(raw: u64) -> fn64_runtime::AiDmaId {
            fn64_runtime::AiDmaId::new(raw)
        }

        const PCM: [i16; 64] = [7; 64];

        #[test]
        fn recovery_at_queue_dma_keeps_that_dma_startable() {
            let (mut backend, script) = scripted_backend();
            backend.queue_dma(id(1), stereo(&PCM)).unwrap();
            backend.notify_dma_started(dma_start(id(1), 10)).unwrap();
            fail_current_stream(&backend);
            backend.queue_dma(id(2), stereo(&PCM)).unwrap();
            assert_eq!(
                script.builds.load(Ordering::Relaxed),
                2,
                "queue_dma recovered"
            );
            assert!(!backend.device_recovery.stream_error_armed());
            backend.notify_dma_started(dma_start(id(2), 20)).unwrap();
            assert!(
                backend.pcm_delivery_gate.is_active(),
                "a playing stream keeps delivering"
            );
        }

        #[test]
        fn recovery_at_fifo_promotion_keeps_queued_admissions() {
            let (mut backend, script) = scripted_backend();
            backend.queue_dma(id(1), stereo(&PCM)).unwrap();
            backend.queue_dma(id(2), stereo(&PCM)).unwrap();
            backend.notify_dma_started(dma_start(id(1), 10)).unwrap();
            fail_current_stream(&backend);
            backend.notify_dma_started(dma_start(id(2), 20)).unwrap();
            assert_eq!(
                script.builds.load(Ordering::Relaxed),
                2,
                "promotion recovered"
            );

            // Before the first start: the gate's queued payload survives too.
            let (mut backend, script) = scripted_backend();
            backend.queue_dma(id(1), stereo(&PCM)).unwrap();
            fail_current_stream(&backend);
            backend.notify_dma_started(dma_start(id(1), 10)).unwrap();
            assert_eq!(script.builds.load(Ordering::Relaxed), 2);
            assert_eq!(backend.stream_start_landmark().unwrap().dma_id, id(1));
            assert!(backend.pcm_delivery_gate.is_active());
        }

        #[test]
        fn failed_replacement_play_keeps_recovery_armed_until_a_retry_succeeds() {
            let (mut backend, script) = scripted_backend();
            backend.queue_dma(id(1), stereo(&PCM)).unwrap();
            backend.notify_dma_started(dma_start(id(1), 10)).unwrap();
            let original_flag = Arc::clone(&backend.device_recovery.stream_error_flag);
            fail_current_stream(&backend);
            script.fail_next_play.store(true, Ordering::Relaxed);
            let plays_before = script.plays.load(Ordering::Relaxed);
            let t0 = Instant::now();
            backend.poll_device_recovery_at(t0);
            assert_eq!(script.builds.load(Ordering::Relaxed), 2);
            assert_eq!(script.plays.load(Ordering::Relaxed), plays_before + 1);
            assert!(
                backend.device_recovery.stream_error_armed(),
                "failure stays armed"
            );
            assert!(Arc::ptr_eq(
                &original_flag,
                &backend.device_recovery.stream_error_flag
            ));
            backend.poll_device_recovery_at(t0 + COOLDOWN / 2);
            assert_eq!(
                script.builds.load(Ordering::Relaxed),
                2,
                "cooldown holds the retry"
            );
            backend.poll_device_recovery_at(Instant::now() + COOLDOWN);
            assert_eq!(
                script.builds.load(Ordering::Relaxed),
                3,
                "retried after cooldown"
            );
            assert!(!backend.device_recovery.stream_error_armed());
            assert!(!Arc::ptr_eq(
                &original_flag,
                &backend.device_recovery.stream_error_flag
            ));
            backend.queue_dma(id(2), stereo(&PCM)).unwrap();
            backend.notify_dma_started(dma_start(id(2), 20)).unwrap();
        }

        #[test]
        fn live_dac_period_survives_recovery() {
            let (mut backend, script) = scripted_backend();
            let live = AiSamplePeriod::new(48_681_812, 1_520);
            backend.set_sample_period(live);
            let live_rate = backend.guest_rate_hz;
            fail_current_stream(&backend);
            backend.poll_device_recovery_at(Instant::now());
            assert_eq!(script.builds.load(Ordering::Relaxed), 2);
            assert_eq!(backend.guest_sample_period, Some(live));
            assert_eq!(backend.guest_rate_hz, live_rate);
        }

        #[test]
        fn recovery_without_a_created_stream_is_inert() {
            let mut recovery = DeviceLossRecovery::new(COOLDOWN);
            recovery.stream_error_flag.store(true, Ordering::Release);
            assert_eq!(recovery.begin_attempt(Instant::now()), None);
        }

        #[test]
        fn successful_device_recovery_increments_presentation_recovery_count() {
            let (mut backend, _script) = scripted_backend();
            let controls = backend.presentation_controls();
            assert_eq!(controls.device_recovery_count(), 0);
            fail_current_stream(&backend);
            backend.poll_device_recovery_at(Instant::now());
            assert_eq!(controls.device_recovery_count(), 1);
        }

        #[test]
        fn presentation_controls_apply_volume_mute_unfocus_and_soft_limiter() {
            let controls = AudioPresentationControls::new();
            assert_eq!(controls.volume(), 1.0);
            assert!(!controls.muted());
            assert!(
                !controls.limiter_enabled(),
                "soft peak compression defaults off for unmodified output"
            );

            // Default unity + limiter off is bit-exact identity.
            let mut unity = [0.5_f32, -0.95, 0.99];
            controls.process_buffer_in_place(&mut unity);
            assert_eq!(unity, [0.5_f32, -0.95, 0.99]);

            // Non-finite volume is rejected without resetting to full volume.
            controls.set_volume(0.5);
            controls.set_volume(f32::NAN);
            assert!((controls.volume() - 0.5).abs() < 1e-6);

            // First buffer ramps smoothly from 1.0 -> 0.5; second buffer is steady 0.5.
            let mut ramp_buf = [1.0_f32, 1.0, 1.0, 1.0];
            controls.process_buffer_in_place(&mut ramp_buf);
            assert!(ramp_buf[0] > ramp_buf[3] && (ramp_buf[3] - 0.5).abs() < 1e-5);
            let mut steady = [0.6_f32, -0.4, 0.0, 1.0];
            controls.process_buffer_in_place(&mut steady);
            assert!((steady[0] - 0.3).abs() < 1e-6);
            assert!((steady[1] + 0.2).abs() < 1e-6);
            assert_eq!(steady[2], 0.0);
            assert!((steady[3] - 0.5).abs() < 1e-6);

            // A netplay stall silences the output and leaves the volume alone.
            controls.set_stall_gain(0.0);
            controls.process_buffer_in_place(&mut [0.5_f32; 4]);
            let mut stalled = [0.5_f32, -0.5];
            controls.process_buffer_in_place(&mut stalled);
            assert_eq!(stalled, [0.0, 0.0]);
            assert!((controls.volume() - 0.5).abs() < 1e-6);
            controls.set_stall_gain(1.0);

            // Opt-in soft compression bends peaks above 0.85 while leaving <= 0.85 linear.
            controls.set_volume(1.0);
            controls.set_limiter_enabled(true);
            let mut settle = [0.0_f32; 2];
            controls.process_buffer_in_place(&mut settle);
            let mut loud = [0.95_f32, -0.99, 0.85];
            controls.process_buffer_in_place(&mut loud);
            assert!(loud[0] > AUDIO_LIMITER_KNEE && loud[0] < 0.95);
            assert!(loud[1] < -AUDIO_LIMITER_KNEE && loud[1] > -0.99);
            assert!((loud[2] - 0.85).abs() < 1e-6);

            // Mute and unfocused-mute ramp to silence and produce exact silence steady-state.
            controls.set_muted(true);
            let mut m_ramp = [0.5_f32, 0.5];
            controls.process_buffer_in_place(&mut m_ramp);
            assert!(m_ramp[1].abs() < 1e-6);
            let mut m = [0.5_f32, -0.5];
            controls.process_buffer_in_place(&mut m);
            assert_eq!(m, [0.0, 0.0]);
            controls.set_muted(false);

            controls.set_unfocused_muted(true);
            let mut u_ramp = [0.5_f32, 0.5];
            controls.process_buffer_in_place(&mut u_ramp);
            let mut u = [0.5_f32, -0.5];
            controls.process_buffer_in_place(&mut u);
            assert_eq!(u, [0.0, 0.0]);

            // Non-finite sample zeroes cleanly.
            assert_eq!(apply_presentation_sample(f32::NAN, 1.0, false, true), 0.0);
        }

        #[test]
        fn queue_idle_silence_is_noop_before_activation_and_prevents_idle_gap_underruns() {
            let (mut backend, _script) = scripted_backend();
            let (producer, consumer) = realtime_output_transport(backend.ring.capacity());
            backend.ring = producer;
            let mut consumer = consumer.with_declick(ChannelCount::STEREO, host_rate(48_000));
            let ntsc_32k = AiSamplePeriod::new(48_681_812, 1_520);
            backend.set_sample_period(ntsc_32k);

            // Preactivation neutrality: idle silence before the first active AI
            // DMA must never write to the ring or open the delivery gate.
            backend.queue_idle_silence(534).unwrap();
            assert_eq!(backend.ring.len(), 0);
            assert!(!backend.pcm_delivery_gate.is_active());

            // Activate playback with a real DMA (16.7 ms at ~32 kHz -> 534 stereo frames).
            let active_pcm = vec![12_000i16; 534 * 2];
            backend.queue_dma(id(1), stereo(&active_pcm)).unwrap();
            backend.notify_dma_started(dma_start(id(1), 100)).unwrap();
            assert!(backend.pcm_delivery_gate.is_active());

            // Simulate a 6-field (~100 ms) guest AI-idle transition where the
            // host callback drains 48 kHz stereo audio every 16.7 ms while the
            // emulator feeds exact idle silence at each VI retrace.
            let mut callback_buf = vec![1.0f32; 800 * 2];
            let mut underrun_slots = 0usize;
            for _ in 0..6 {
                backend.queue_idle_silence(534).unwrap();
                let outcome = consumer.drain_into_f32(&mut callback_buf);
                underrun_slots += outcome.underrun_sample_slots;
            }
            assert_eq!(
                underrun_slots, 0,
                "AI-idle silence pacing must prevent ring underruns across 100 ms scene transitions"
            );
            assert_eq!(
                backend.current_dma_bytes_remaining(),
                Some(GuestDmaByteCount::ZERO),
                "idle silence carries GuestDmaByteCount::ZERO and must not fabricate DMA bytes"
            );

            // Verify idle silence never overflows the ring or evicts buffered
            // audio / presentation landmarks during unpaced runs.
            let dropped_before = backend.dropped_sample_slots;
            backend.queue_dma(id(2), stereo(&active_pcm)).unwrap();
            backend.notify_dma_started(dma_start(id(2), 200)).unwrap();
            for _ in 0..40 {
                backend.queue_idle_silence(1024).unwrap();
            }
            assert_eq!(
                backend.dropped_sample_slots, dropped_before,
                "idle silence must never overflow the ring or drop buffered samples"
            );
        }

        #[test]
        fn queue_idle_silence_preserves_pending_sinc_landmarks_and_accounts_for_truncation() {
            // Part A: a short active DMA leaves a trailing sync landmark inside
            // the sinc resampler's future-support window. Subsequent idle
            // silence must preserve and forward that landmark into the ring
            // rather than discarding it.
            let (mut backend, _script) = scripted_backend();
            let (producer, mut consumer) = realtime_output_transport(backend.ring.capacity());
            backend.ring = producer;
            let period = AiSamplePeriod::new(32_000, 1);
            backend.set_sample_period(period);
            backend.sync_probe = Some(AudioSyncProbeProducer {
                threshold: 100,
                quiet_ms: 0,
                quiet_frames: 0,
                selected: false,
            });

            // 20 stereo frames: quiet except loud spike at frame 18 (inside the
            // sinc tail so it waits for future support from the next input).
            let mut short_pcm = vec![0i16; 20 * 2];
            short_pcm[18 * 2] = 12_000;
            short_pcm[18 * 2 + 1] = 12_000;
            backend.queue_dma(id(7), stereo(&short_pcm)).unwrap();
            backend.notify_dma_started(dma_start(id(7), 100)).unwrap();
            assert_eq!(backend.sync_probe_shared.dma_id.load(Ordering::Acquire), 7);

            // Drain what the first DMA already emitted: the trailing sync
            // landmark must not have crossed yet.
            let mut drain_buf = vec![0.0f32; 256];
            let first_outcome = consumer.drain_into_f32(&mut drain_buf);
            assert_eq!(
                first_outcome.landmarks.sync, None,
                "trailing sync landmark waits for future sinc support"
            );

            // Feed idle silence: supplies future support so the pending sync
            // landmark crosses into the ring intact.
            backend.queue_idle_silence(32).unwrap();
            let second_outcome = consumer.drain_into_f32(&mut drain_buf);
            let crossed = second_outcome
                .landmarks
                .sync
                .expect("idle silence must preserve pending sinc sync landmark");
            assert_eq!(crossed.0, id(7));
            assert_eq!(crossed.1 % 2, 0, "stereo landmark stays frame aligned");
            assert_eq!(backend.sync_probe_shared.dropped.load(Ordering::Acquire), 0);

            // Part B: when pre-push truncation trims the tail where a crossed
            // landmark lands, the dropped sync probe counter must be marked
            // explicitly instead of silently disappearing.
            let (mut tight_backend, _script2) = scripted_backend();
            let (tight_producer, _tight_consumer) = realtime_output_transport(64);
            tight_backend.ring = tight_producer;
            tight_backend.set_sample_period(period);
            tight_backend.sync_probe = Some(AudioSyncProbeProducer {
                threshold: 100,
                quiet_ms: 0,
                quiet_frames: 0,
                selected: false,
            });
            // Pre-fill 60 of 64 slots so only 4 slots remain free (2 stereo frames).
            let prefill = vec![0i16; 20 * 2];
            tight_backend.queue_dma(id(10), stereo(&prefill)).unwrap();
            tight_backend.notify_dma_started(dma_start(id(10), 100)).unwrap();
            // Queue the trailing-landmark DMA (sync at frame 18; needs >2 frames
            // of future output, so its crossed offset exceeds remaining free space).
            let mut short_pcm2 = vec![0i16; 20 * 2];
            short_pcm2[18 * 2] = 12_000;
            short_pcm2[18 * 2 + 1] = 12_000;
            tight_backend.queue_dma(id(11), stereo(&short_pcm2)).unwrap();
            tight_backend.notify_dma_started(dma_start(id(11), 200)).unwrap();
            // Leave exactly 2 stereo slots free before calling queue_idle_silence.
            let (_p, mut c) = realtime_output_transport(64);
            let _ = &mut c;
            let (fill_p, mut fill_c) = realtime_output_transport(64);
            tight_backend.ring = fill_p;
            let filler = vec![0i16; 60];
            tight_backend
                .ring
                .push_dma(&filler, GuestDmaByteCount::ZERO, OutputLandmarks::default());
            assert_eq!(tight_backend.ring.capacity() - tight_backend.ring.len(), 4);
            tight_backend.queue_idle_silence(32).unwrap();
            assert_eq!(
                tight_backend.sync_probe_shared.dropped.load(Ordering::Acquire),
                1,
                "pre-push truncation of a crossed sync landmark must explicitly mark dropped"
            );
            let mut out = vec![0.0f32; 64];
            let _ = fill_c.drain_into_f32(&mut out);
        }
    }
}
