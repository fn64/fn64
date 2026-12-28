//! Stage 4b content-free synthetic CI guest and dual-run determinism gate.
//!
//! Boots a real content-free synthetic N64 guest thread via `fn64_abi::boot_thread0`
//! executing genuine `libultra` ABI shims (`osInitialize`, `osCreateMesgQueue`,
//! `osSetEventMesg`, `osViSetMode`, `osAiSetFrequency`, `osContInit`,
//! `osContStartReadData`, `osContGetReadData`, `osAiSetNextBuffer`,
//! `osViSwapBuffer`, `osRecvMesg(OS_MESG_BLOCK)`) and raw DPC MMIO fills.
//!
//! Proves that varying presentation-only configuration — render backend
//! (`ReferenceBackend` vs `WgpuBackend` raw-DPC coordinator), presentation
//! resolution scale (1× / 2× / 4× / 8×) and sprite/compose filters, host audio
//! backend & `AudioPresentationControls` (volume, mute, limiter), host wall-clock
//! jitter, `ControllerInputWait` retries, reordered `InputIngress` delivery, and
//! unused live pad noise — leaves `fn64_abi::simulation_state_digest()`
//! byte-identical at every committed frame and at session end.
//!
//! Negative controls verify that a 1-bit authoritative input flip or a
//! `Simulation`-scoped setting change (a guest projection parameter write)
//! diverges `SimulationStateDigest` at the exact poll where it takes effect.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use fn64_abi::{
    advance_virtual_time, boot_thread0, clear_raw_dpc_session, configure_tv_type,
    fn64_c_mmio_write_w, last_committed_controller_poll, next_device_deadline,
    osAiSetFrequency_recomp, osAiSetNextBuffer_recomp, osContGetReadData_recomp, osContInit_recomp,
    osContStartReadData_recomp, osCreateMesgQueue_recomp, osInitialize_recomp, osRecvMesg_recomp,
    osSetEventMesg_recomp, osViSetMode_recomp, osViSwapBuffer_recomp, run_one_step,
    set_audio_backend, set_controller_port_state, set_controller_state, set_raw_dpc_session,
    set_render_backend, sim_time, simulation_state_digest, AuthoritativeControllerInput,
    RecompContext, SimulationStateDigest,
};
use fn64_audio::{
    AudioBackend, AudioConfig, AudioError, AudioPackConfig, AudioPackLoader,
    AudioPresentationControls, AudioTrackId, AudioTrackRequest, GuestPcm16, GuestSampleRateHz,
    HostFrameCount,
};
use fn64_ui::{
    draw_distance_setting_decl, fog_end_setting_decl, fog_start_setting_decl,
    lod_distance_setting_decl, simulation_settings_digest, LodThresholdOverride, SceneHookScope,
    SettingDecl, SettingStore, SettingValue,
};
use fn64_render::{RenderBackend, RenderConfig};
use fn64_render_reference::ReferenceBackend;
use fn64_render_wgpu::interpolation::{
    mat4_identity, CameraTransform, EntityId, FrameRateTarget, GuestTransformSnapshot,
    HudElementId, HudTransform, InterpolatedFrameTransforms, InterpolationAlpha, ModelTransform,
    Quat, Transform3D, TransformInterpolationHook, Vec3,
};
use fn64_render_wgpu::{
    PresentationComposeMode, PresentationGeometryScale, PresentationMsaa, PresentationSpriteFilter,
    RomSha256, TextureHash, TexturePackConfig, WgpuBackend,
};
use fn64_runtime::{
    bounded_input_loopback, rdram::DEFAULT_RDRAM_SIZE, ContInput, ControllerInputSource,
    ControllerPollOrdinal, ControllerPort, ControllerPortSet, InputBundle, InputPollRequest,
    InputRecording, InputSourceError, NetplaySessionId, PortState, RdramAddr, RdramView,
    RdramViewMut, RecordingInputSource, ReplayInputSource, TvType,
};

// Public libultra OS_EVENT_* numbers (ultra64.h).
const OS_EVENT_SI: u32 = 5;
const OS_EVENT_AI: u32 = 6;
const OS_EVENT_VI: u32 = fn64_runtime::executor::OS_EVENT_VI;
const OS_EVENT_DP: u32 = 9;
const OS_MESG_BLOCK: u64 = 1;

const SESSION: NetplaySessionId = NetplaySessionId::from_bytes([
    0x46, 0x4E, 0x36, 0x34, 0x44, 0x45, 0x54, 0x47, 0x41, 0x54, 0x45, 0x56, 0x31, 0x00, 0x00, 0x01,
]);

const POLL_COUNT: u64 = 8;

// Layout inside 8 MiB physical RDRAM (all 8-byte / 16-byte aligned, disjoint).
const SI_QUEUE_ADDR: u32 = 0x0000_1000;
const SI_BUF_ADDR: u32 = 0x0000_1100;
const DP_QUEUE_ADDR: u32 = 0x0000_1200;
const DP_BUF_ADDR: u32 = 0x0000_1300;
const VI_QUEUE_ADDR: u32 = 0x0000_1400;
const VI_BUF_ADDR: u32 = 0x0000_1500;
const AI_QUEUE_ADDR: u32 = 0x0000_1600;
const AI_BUF_ADDR: u32 = 0x0000_1700;
const CONT_STATUS_ADDR: u32 = 0x0000_1800;
const CONT_BITPATTERN_ADDR: u32 = 0x0000_1880;
const CONT_PAD_ADDR: u32 = 0x0000_1900;
const VI_MODE_ADDR: u32 = 0x0000_1A00;
const SIM_STATE_ADDR: u32 = 0x0000_2000;
const PROJECTION_ASPECT_ADDR: u32 = 0x0000_2040;
const LOD_THRESHOLD_ADDR: u32 = 0x0000_2044;
const INTERP_TRANSFORM_ADDR: u32 = 0x0000_2100;
const NATIVE_LOD_Z_RAW: u32 = 1024;
const DPC_CMD_ADDR: u32 = 0x0000_4000;
const AUDIO_PCM_ADDR: u32 = 0x0000_8000;
const AUDIO_PCM_BYTES: u32 = 256; // 64 stereo i16 frames, 8-byte aligned
const TEX_SRC_ADDR: u32 = 0x0000_9000;
const TEX_WIDTH: u32 = 8;
const TEX_HEIGHT: u32 = 8;

// Color image: 32×16 RGBA16 (1024 bytes) — admitted by both ReferenceBackend
// and WgpuBackend raw-DPC fills/texrects without requiring a GPU device.
const FB_WIDTH: u32 = 32;
const FB_HEIGHT: u32 = 16;
const FB_ADDR_A: u32 = 0x0010_0000;
const FB_ADDR_B: u32 = 0x0010_4000;

// Raw RDP opcodes (64-bit big-endian command words).
const RDP_TEXTURE_RECTANGLE: u8 = 0x24;
const RDP_LOAD_SYNC: u8 = 0x26;
const RDP_PIPE_SYNC: u8 = 0x27;
const RDP_FULL_SYNC: u8 = 0x29;
const RDP_SET_SCISSOR: u8 = 0x2D;
const RDP_SET_OTHER_MODE: u8 = 0x2F;
const RDP_SET_TILE_SIZE: u8 = 0x32;
const RDP_LOAD_BLOCK: u8 = 0x33;
const RDP_SET_TILE: u8 = 0x35;
const RDP_FILL_RECTANGLE: u8 = 0x36;
const RDP_SET_FILL_COLOR: u8 = 0x37;
const RDP_SET_COMBINE: u8 = 0x3C;
const RDP_SET_TEXTURE_IMAGE: u8 = 0x3D;
const RDP_SET_COLOR_IMAGE: u8 = 0x3F;

// Raw DPC MMIO registers (KSEG1).
const DPC_START_REG: u64 = 0xA410_0000;
const DPC_END_REG: u64 = 0xA410_0004;

thread_local! {
    /// Per-thread `Simulation`-scoped override `(from_poll, aspect_ratio)` for
    /// the negative-control test (16:9 widescreen or 21:9 ultrawide guest write).
    static SIM_WIDESCREEN_FROM_POLL: Cell<Option<(u64, f32)>> = const { Cell::new(None) };
    /// Per-thread `Simulation`-scoped LOD switch-threshold override
    /// `(from_poll, LodThresholdOverride)` for the LOD negative-control test.
    static SIM_LOD_FROM_POLL: Cell<Option<(u64, LodThresholdOverride)>> = const { Cell::new(None) };
    /// Per-thread count of frames completed by the synthetic guest coroutine.
    static GUEST_FRAMES_DONE: Cell<u64> = const { Cell::new(0) };
}

fn session_ports() -> ControllerPortSet {
    ControllerPortSet::from_ports([
        ControllerPort::PORT_1,
        ControllerPort::PORT_2,
        ControllerPort::PORT_3,
    ])
}

fn kseg0(offset: u32) -> u64 {
    0x8000_0000 | u64::from(offset)
}

fn ctx_zeroed() -> RecompContext {
    // SAFETY: RecompContext is a plain repr(C) register struct where all-zero
    // bits represent zeroed GPRs/FPRs and null f_odd.
    unsafe { std::mem::zeroed() }
}

fn scripted_input(poll: u64, port: ControllerPort) -> ContInput {
    let lane = port.wire_index();
    ContInput {
        button: (((poll as u16) + 1) << 3) ^ (u16::from(lane) << 11) ^ 0x8001,
        stick_x: ((poll as i8).wrapping_mul(17)).wrapping_add((lane as i8) * 11),
        stick_y: ((poll as i8).wrapping_mul(-9)).wrapping_sub((lane as i8) * 7),
    }
}

fn scripted_bundle(poll: u64) -> InputBundle {
    InputBundle::try_new(
        SESSION,
        ControllerPollOrdinal::new(poll),
        session_ports()
            .iter()
            .map(|port| (port, scripted_input(poll, port))),
    )
    .expect("non-empty unique port set")
}

/// Shared wrapper so baseline runs can recover their `RecordingInputSource`
/// after the `AuthoritativeControllerInput` guard drops.
struct SharedSource<S>(Rc<RefCell<S>>);

impl<S: ControllerInputSource> ControllerInputSource for SharedSource<S> {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        self.0.borrow_mut().take_for_poll(request)
    }
}

/// Silent audio backend that accepts buffers without processing.
struct NullAudioBackend;

impl AudioBackend for NullAudioBackend {
    fn create(&mut self, _cfg: &AudioConfig) -> Result<(), AudioError> {
        Ok(())
    }

    fn queue_samples(&mut self, _pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        Ok(())
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        Ok(HostFrameCount::new(0))
    }

    fn set_frequency(&mut self, _hz: GuestSampleRateHz) {}
}

/// Audio backend that runs every queued DMA buffer through
/// `AudioPresentationControls` (volume, mute, soft peak limiter) and tracks
/// received frames to prove host audio presentation runs without touching guest
/// simulation state.
struct PresentingAudioBackend {
    controls: AudioPresentationControls,
    samples_processed: Arc<AtomicU64>,
}

impl AudioBackend for PresentingAudioBackend {
    fn create(&mut self, _cfg: &AudioConfig) -> Result<(), AudioError> {
        Ok(())
    }

    fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        let mut float_buf: Vec<f32> = pcm
            .samples()
            .iter()
            .map(|&s| f32::from(s) / 32768.0)
            .collect();
        self.controls.process_buffer_in_place(&mut float_buf);
        self.samples_processed
            .fetch_add(float_buf.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        Ok(HostFrameCount::new(0))
    }

    fn set_frequency(&mut self, _hz: GuestSampleRateHz) {}
}

#[derive(Clone, Copy, Debug)]
enum RendererVariant {
    Reference,
    Wgpu {
        scale: Option<PresentationGeometryScale>,
        compose: PresentationComposeMode,
        sprite_filter: PresentationSpriteFilter,
        msaa: PresentationMsaa,
        vi_deblur: bool,
        /// When true, actively toggles `PresentationGeometryControl` knobs
        /// (`msaa`, `vi_deblur`, `sprite_filter`, HD texture overrides, and
        /// Debug async texture dumping) on every guest frame to prove live
        /// presentation-control toggles never perturb simulation state.
        live_toggle_presentation_controls: bool,
        /// When true, configures a Presentation-only HD texture pack with an
        /// indexed PNG override matching the guest texture's hash and an
        /// enabled async texture dumper. Because the synthetic guest emits a
        /// Copy-cycle `TextureRectangle`, this exercises real guest TMEM
        /// decode/hash/dump and override control-plane toggles across 1x/2x/8x;
        /// GPU `@group(1)` OneCycle HD override sampling is verified separately
        /// on Metal in `fn64-render-wgpu::texture_pack::tests`.
        enable_texture_pack_and_dumper: bool,
        /// Presentation-only target frame rate (`Native`, `Hz60`, `Hz120`).
        frame_rate_target: FrameRateTarget,
        /// When true, installs a read-only `TransformInterpolationHook` that
        /// snapshots guest camera/model/HUD transforms from RDRAM on every tick
        /// and evaluates scheduled presentation sub-frames.
        enable_interpolation_hook: bool,
    },
}

/// Read-only per-title transform hook for the synthetic determinism-gate guest
/// (30 Hz logic cadence). Reads strictly from `&[u8]` RDRAM at
/// `INTERP_TRANSFORM_ADDR`.
struct SyntheticTransformHook;

impl TransformInterpolationHook for SyntheticTransformHook {
    fn guest_tick_hz(&self) -> u32 {
        30
    }

    fn capture_transforms(
        &self,
        rdram: &[u8],
        tick_ordinal: u64,
    ) -> Option<GuestTransformSnapshot> {
        let view = RdramView::from_storage(rdram);
        let read_f32 = |idx: u32| {
            f32::from_bits(view.read_u32(RdramAddr::from_offset(
                INTERP_TRANSFORM_ADDR + idx * 4,
            )))
        };
        let cam_x = read_f32(0);
        let cam_yaw = read_f32(1);
        let model_x = read_f32(2);
        let model_rot = read_f32(3);
        let hud_x = read_f32(4);
        let hud_y = read_f32(5);

        let cam_view = Transform3D {
            translation: Vec3::new(cam_x, 8.0, -40.0),
            rotation: Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), cam_yaw).ok()?,
            scale: Vec3::splat(1.0),
        }
        .to_mat4();
        let model_mat = Transform3D {
            translation: Vec3::new(model_x, 2.0, 0.0),
            rotation: Quat::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), model_rot).ok()?,
            scale: Vec3::splat(1.0),
        }
        .to_mat4();

        Some(GuestTransformSnapshot {
            tick_ordinal,
            camera: Some(CameraTransform {
                view: cam_view,
                projection: mat4_identity(),
                cut: false,
            }),
            models: vec![ModelTransform {
                id: EntityId::new(1),
                matrix: model_mat,
                discontinuous: false,
            }],
            hud: vec![HudTransform {
                id: HudElementId::new(1),
                position: [hud_x, hud_y],
                scale: [1.0, 1.0],
                rotation_rad: 0.0,
                opacity: 1.0,
                discontinuous: false,
            }],
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum AudioVariant {
    Null,
    Presenting {
        volume: f32,
        music_volume: f32,
        sfx_volume: f32,
        muted: bool,
        limiter: bool,
        enable_audio_pack: bool,
        live_toggle_audio_controls: bool,
    },
}

#[derive(Clone, Debug)]
struct RunProfile {
    label: &'static str,
    renderer: RendererVariant,
    audio: AudioVariant,
    host_jitter_ms: u64,
    inject_waits_and_reorder: bool,
    live_pad_noise: bool,
    /// Optional `Simulation`-scoped override: writes a different projection
    /// aspect float `(poll, aspect_f32)` at `PROJECTION_ASPECT_ADDR` starting at `poll`.
    widescreen_sim_override_from_poll: Option<(u64, f32)>,
    /// Optional `Simulation`-scoped LOD hook override: scales guest LOD Z
    /// threshold written at `LOD_THRESHOLD_ADDR` starting at `poll`.
    lod_sim_override_from_poll: Option<(u64, LodThresholdOverride)>,
}

#[derive(Debug)]
struct RunOutcome {
    per_poll_digests: Vec<SimulationStateDigest>,
    final_digest: SimulationStateDigest,
    fb_nonzero_bytes: usize,
    waits_observed: u32,
    audio_samples_processed: u64,
    music_frames_mixed: u64,
    textures_dumped: u64,
    dumped_guest_texture_matched: bool,
    interpolated_subframes: Vec<InterpolatedFrameTransforms>,
}

// 100%-synthetic 22,050 Hz stereo mathematical sine wave (440 Hz L / 880 Hz R,
// 128 frames, reference `flac -8 --no-padding`). Zero copyrighted content.
const SYNTHETIC_GATE_FLAC: &[u8] = &[
    0x66, 0x4C, 0x61, 0x43, 0x00, 0x00, 0x00, 0x22, 0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x81, 0x00,
    0x00, 0x81, 0x05, 0x62, 0x22, 0xF0, 0x00, 0x00, 0x00, 0x80, 0x42, 0x91, 0x58, 0x24, 0xB5, 0xFB,
    0x1D, 0x54, 0x8B, 0xE5, 0x8D, 0xA1, 0x26, 0x49, 0x0F, 0x66, 0x03, 0x00, 0x00, 0x12, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80,
    0x84, 0x00, 0x00, 0x28, 0x20, 0x00, 0x00, 0x00, 0x72, 0x65, 0x66, 0x65, 0x72, 0x65, 0x6E, 0x63,
    0x65, 0x20, 0x6C, 0x69, 0x62, 0x46, 0x4C, 0x41, 0x43, 0x20, 0x31, 0x2E, 0x35, 0x2E, 0x30, 0x20,
    0x32, 0x30, 0x32, 0x35, 0x30, 0x32, 0x31, 0x31, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xF8, 0x66, 0x18,
    0x00, 0x7F, 0x17, 0x18, 0x00, 0x00, 0x08, 0x01, 0x0F, 0xE1, 0x17, 0x82, 0x00, 0xB9, 0x23, 0x33,
    0x11, 0x98, 0xC4, 0x32, 0x10, 0x4C, 0xC2, 0x72, 0x11, 0xC9, 0x3D, 0xC5, 0xBD, 0xD4, 0xB4, 0x5E,
    0x57, 0xE2, 0xC3, 0xD7, 0xC5, 0xDD, 0x39, 0x39, 0x11, 0x90, 0x84, 0x40, 0x90, 0xC6, 0x63, 0x63,
    0x13, 0x84, 0x72, 0x6B, 0x64, 0x3B, 0x0E, 0x82, 0xAA, 0xA9, 0xD4, 0xBC, 0xF4, 0xAB, 0x0B, 0x3E,
    0xFB, 0x26, 0x64, 0x62, 0x31, 0x08, 0x46, 0x1A, 0x0D, 0x88, 0x6A, 0x4C, 0x92, 0x21, 0x00, 0x00,
    0x03, 0xF8, 0xDA, 0x9F, 0x03, 0x00, 0x00, 0x09, 0x97, 0x39, 0x28, 0x64, 0xC3, 0x0E, 0x72, 0xCE,
    0x52, 0x68, 0x4C, 0x24, 0x98, 0x67, 0x32, 0xE6, 0x93, 0x32, 0x13, 0x02, 0x93, 0x3E, 0x6C, 0xE6,
    0x66, 0x49, 0x24, 0xA4, 0xD2, 0x52, 0xE6, 0x66, 0x64, 0x98, 0x53, 0x93, 0x7A,
];

fn synthetic_gate_wav() -> Vec<u8> {
    let frames = 64usize;
    let mut data = Vec::with_capacity(frames * 4);
    for i in 0..frames {
        let l: i16 = if (i & 1) == 0 { 12_000 } else { -12_000 };
        let r: i16 = if (i & 2) == 0 { 8_000 } else { -8_000 };
        data.extend_from_slice(&l.to_le_bytes());
        data.extend_from_slice(&r.to_le_bytes());
    }
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&(32_000u32 * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

fn rdp_word(opcode: u8, payload: u32) -> u32 {
    (u32::from(opcode) << 24) | payload
}

/// Deterministic 8×8 RGBA5551 guest texture written to `TEX_SRC_ADDR` and its
/// canonical RGBA8888 decoding + [`TextureHash`].
fn guest_rgba16_texture() -> (Vec<u8>, Vec<u8>, TextureHash) {
    let mut rdram_bytes = Vec::with_capacity((TEX_WIDTH * TEX_HEIGHT * 2) as usize);
    let mut rgba8 = Vec::with_capacity((TEX_WIDTH * TEX_HEIGHT * 4) as usize);
    for y in 0..TEX_HEIGHT {
        for x in 0..TEX_WIDTH {
            let r5 = ((x * 4 + y) & 0x1F) as u16;
            let g5 = ((y * 4 + 3) & 0x1F) as u16;
            let b5 = (((x ^ y) * 3) & 0x1F) as u16;
            let a1 = 1u16;
            let word = (r5 << 11) | (g5 << 6) | (b5 << 1) | a1;
            rdram_bytes.extend_from_slice(&word.to_be_bytes());
            let expand5 = |v: u16| -> u8 { ((v << 3) | (v >> 2)) as u8 };
            rgba8.extend_from_slice(&[expand5(r5), expand5(g5), expand5(b5), 255]);
        }
    }
    let hash = TextureHash::from_rgba8(TEX_WIDTH, TEX_HEIGHT, &rgba8).expect("valid 8x8 hash");
    (rdram_bytes, rgba8, hash)
}

fn build_fill_and_texrect_dpc_stream(target_addr: u32, fill_color: u32) -> Vec<u32> {
    let mut words = Vec::with_capacity(32);
    // SetScissor covering the entire 32×16 color target (10.2 fixed point).
    words.extend([
        rdp_word(RDP_SET_SCISSOR, 0),
        ((FB_WIDTH << 2) << 12) | (FB_HEIGHT << 2),
    ]);
    // SetOtherMode: cycle_type = 3 (Fill) at bits 53:52 (bit 20 of w0).
    words.extend([rdp_word(RDP_SET_OTHER_MODE, 3 << 20), 0]);
    // SetColorImage: RGBA (0), 16b (2), width - 1.
    words.extend([
        rdp_word(RDP_SET_COLOR_IMAGE, (2 << 19) | (FB_WIDTH - 1)),
        target_addr,
    ]);
    // SetFillColor: packed 2×RGBA5551 pixel word.
    words.extend([rdp_word(RDP_SET_FILL_COLOR, 0), fill_color]);
    // FillRectangle covering the entire target (10.2 fixed point).
    let lrx = (FB_WIDTH - 1) << 2;
    let lry = (FB_HEIGHT - 1) << 2;
    words.extend([rdp_word(RDP_FILL_RECTANGLE, (lrx << 12) | lry), 0]);
    // PipeSync before texture load.
    words.extend([rdp_word(RDP_PIPE_SYNC, 0), 0]);
    // SetTextureImage: RGBA (0), 16b (2), width = 8 (encoded as width - 1).
    words.extend([
        rdp_word(RDP_SET_TEXTURE_IMAGE, (2 << 19) | (TEX_WIDTH - 1)),
        TEX_SRC_ADDR,
    ]);
    // SetTile (load tile 7): RGBA16 (format=0, size=2), line=0 (required for LoadBlock), tmem=0.
    words.extend([rdp_word(RDP_SET_TILE, 2 << 19), 7 << 24]);
    // LoadSync + LoadBlock (64 RGBA16 texels; dxt = 1024 so odd rows apply N64 XOR4 swizzle).
    words.extend([rdp_word(RDP_LOAD_SYNC, 0), 0]);
    words.extend([
        rdp_word(RDP_LOAD_BLOCK, 0),
        (7 << 24) | ((TEX_WIDTH * TEX_HEIGHT - 1) << 12) | 1024,
    ]);
    // PipeSync + SetTile (render tile 0): RGBA16, line=2 (8 texels/row), tmem=0, clamp S/T.
    words.extend([rdp_word(RDP_PIPE_SYNC, 0), 0]);
    words.extend([
        rdp_word(RDP_SET_TILE, (2 << 19) | (2 << 9)),
        (1 << 19) | (1 << 9),
    ]);
    // SetTileSize: render tile 0, (0,0)..(7,7) in 10.2 fixed point.
    words.extend([
        rdp_word(RDP_SET_TILE_SIZE, 0),
        (((TEX_WIDTH - 1) << 2) << 12) | ((TEX_HEIGHT - 1) << 2),
    ]);
    // SetOtherMode: cycle_type = 2 (Copy), point-sampled.
    words.extend([rdp_word(RDP_SET_OTHER_MODE, 2 << 20), 0]);
    // SetCombine: canonical N64 G_CC_DECALRGBA = (0 - 0) * 0 + TEXEL0 (color and alpha).
    words.extend([rdp_word(RDP_SET_COMBINE, 0x00FF_FFFF), 0xFFFC_F279]);
    // TextureRectangle in Copy cycle: inclusive lrx/lry, dsdx = 4.0 (0x1000 -> 1 texel/px after Copy >> 2), dtdy = 1.0 (0x0400).
    let ulx = 4 << 2;
    let uly = 2 << 2;
    let tex_lrx = (4 + TEX_WIDTH - 1) << 2;
    let tex_lry = (2 + TEX_HEIGHT - 1) << 2;
    words.extend([
        rdp_word(RDP_TEXTURE_RECTANGLE, (tex_lrx << 12) | tex_lry),
        (ulx << 12) | uly,
        0,
        (0x1000 << 16) | 0x0400,
    ]);
    // FullSync so DP interrupt fires at deterministic retirement.
    words.extend([rdp_word(RDP_FULL_SYNC, 0), 0]);
    words
}

unsafe fn write_dpc_words(rdram: *mut u8, addr: u32, words: &[u32]) -> u32 {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
    let dst = std::slice::from_raw_parts_mut(rdram.add(addr as usize), bytes.len());
    dst.copy_from_slice(&bytes);
    addr + bytes.len() as u32
}

unsafe fn write_vi_mode_ntsc_lan1(rdram: *mut u8) {
    let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
    let mut view = RdramViewMut::from_storage(slice);
    let words: [(u32, u32); 15] = [
        (0x00, 2),
        (0x04, 0x0000_320E),
        (0x08, FB_WIDTH),
        (0x0C, 0x03E5_2239),
        (0x10, 0x0000_020D),
        (0x14, 0x0000_0C15),
        (0x18, 0x0C15_0C15),
        (0x1C, 0x006C_02EC),
        (0x20, 0x0000_0200),
        (0x24, 0x0000_0000),
        (0x28, FB_WIDTH * 2),
        (0x2C, 0x0000_0400),
        (0x30, 0x0025_01FF),
        (0x34, 0x000E_0204),
        (0x38, 0x0000_0200),
    ];
    for (off, val) in words {
        view.write_u32(RdramAddr::from_offset(VI_MODE_ADDR + off), val);
    }
}

unsafe fn guest_create_queue(rdram: *mut u8, queue_addr: u32, buf_addr: u32, count: u32) {
    let mut ctx = ctx_zeroed();
    ctx.r4 = kseg0(queue_addr);
    ctx.r5 = kseg0(buf_addr);
    ctx.r6 = u64::from(count);
    osCreateMesgQueue_recomp(rdram, &mut ctx);
}

unsafe fn guest_bind_event(rdram: *mut u8, event: u32, queue_addr: u32, msg: u32) {
    let mut ctx = ctx_zeroed();
    ctx.r4 = u64::from(event);
    ctx.r5 = kseg0(queue_addr);
    ctx.r6 = u64::from(msg);
    osSetEventMesg_recomp(rdram, &mut ctx);
}

unsafe fn guest_recv_blocking(rdram: *mut u8, queue_addr: u32) {
    let mut ctx = ctx_zeroed();
    ctx.r4 = kseg0(queue_addr);
    ctx.r5 = 0;
    ctx.r6 = OS_MESG_BLOCK;
    osRecvMesg_recomp(rdram, &mut ctx);
}

/// Content-free synthetic N64 guest thread booted via `fn64_abi::boot_thread0`.
///
/// Exercises real SI controller polls, deterministic RDRAM state mutation, raw
/// DPC framebuffer fills, AI DMA audio submission, and VI buffer swaps across
/// `POLL_COUNT` frames.
unsafe extern "C" fn synthetic_guest_entry(rdram: *mut u8, _ctx: *mut RecompContext) {
    let mut ctx = ctx_zeroed();
    osInitialize_recomp(rdram, &mut ctx);

    guest_create_queue(rdram, SI_QUEUE_ADDR, SI_BUF_ADDR, 4);
    guest_create_queue(rdram, DP_QUEUE_ADDR, DP_BUF_ADDR, 4);
    guest_create_queue(rdram, VI_QUEUE_ADDR, VI_BUF_ADDR, 4);
    guest_create_queue(rdram, AI_QUEUE_ADDR, AI_BUF_ADDR, 4);
    guest_bind_event(rdram, OS_EVENT_SI, SI_QUEUE_ADDR, 0x5100);
    guest_bind_event(rdram, OS_EVENT_DP, DP_QUEUE_ADDR, 0xD900);
    guest_bind_event(rdram, OS_EVENT_VI, VI_QUEUE_ADDR, 0x7100);
    guest_bind_event(rdram, OS_EVENT_AI, AI_QUEUE_ADDR, 0xA100);

    write_vi_mode_ntsc_lan1(rdram);
    let mut vi_ctx = ctx_zeroed();
    vi_ctx.r4 = kseg0(VI_MODE_ADDR);
    osViSetMode_recomp(rdram, &mut vi_ctx);

    let mut ai_freq = ctx_zeroed();
    ai_freq.r4 = 32_000;
    osAiSetFrequency_recomp(rdram, &mut ai_freq);

    // osContInit(si_queue, &bitpattern, status) — yields on OS_EVENT_SI.
    let mut cont_init = ctx_zeroed();
    cont_init.r4 = kseg0(SI_QUEUE_ADDR);
    cont_init.r5 = kseg0(CONT_BITPATTERN_ADDR);
    cont_init.r6 = kseg0(CONT_STATUS_ADDR);
    osContInit_recomp(rdram, &mut cont_init);

    let widescreen_from = SIM_WIDESCREEN_FROM_POLL.get();
    let lod_from = SIM_LOD_FROM_POLL.get();
    let mut state_acc: u32 = 0x1357_9BDF;

    for poll in 0..POLL_COUNT {
        // 1. Poll controllers through the authoritative SI gate.
        let mut start_read = ctx_zeroed();
        start_read.r4 = kseg0(SI_QUEUE_ADDR);
        osContStartReadData_recomp(rdram, &mut start_read);
        guest_recv_blocking(rdram, SI_QUEUE_ADDR);

        let mut get_read = ctx_zeroed();
        get_read.r4 = kseg0(CONT_PAD_ADDR);
        osContGetReadData_recomp(rdram, &mut get_read);

        // 2. Deterministic simulation state update from polled pads.
        let read_pad_word = |view: &RdramView<'_>, base: u32| -> u32 {
            let btn = u32::from(view.read_u16(RdramAddr::from_offset(base)));
            let sx = u32::from(view.read_u8(RdramAddr::from_offset(base + 2)));
            let sy = u32::from(view.read_u8(RdramAddr::from_offset(base + 3)));
            (btn << 16) | (sx << 8) | sy
        };
        let (p0_word, p1_word, p2_word) = {
            let slice = std::slice::from_raw_parts(rdram, DEFAULT_RDRAM_SIZE);
            let view = RdramView::from_storage(slice);
            (
                read_pad_word(&view, CONT_PAD_ADDR),
                read_pad_word(&view, CONT_PAD_ADDR + 6),
                read_pad_word(&view, CONT_PAD_ADDR + 12),
            )
        };
        state_acc = state_acc
            .wrapping_mul(1_664_525)
            .wrapping_add(p0_word ^ p1_word.rotate_left(7) ^ p2_word.rotate_right(5));
        let aspect_bits: u32 = match widescreen_from {
            Some((from, ratio)) if poll >= from => ratio.to_bits(),
            _ => (4.0f32 / 3.0).to_bits(),
        };
        let lod_z_threshold: u32 = match lod_from {
            Some((from, lod_override)) if poll >= from => {
                lod_override.scale_z_raw(NATIVE_LOD_Z_RAW)
            }
            _ => NATIVE_LOD_Z_RAW,
        };
        {
            let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
            let mut view = RdramViewMut::from_storage(slice);
            view.write_u32(RdramAddr::from_offset(SIM_STATE_ADDR), state_acc);
            view.write_u32(RdramAddr::from_offset(SIM_STATE_ADDR + 4), poll as u32);
            view.write_u32(RdramAddr::from_offset(PROJECTION_ASPECT_ADDR), aspect_bits);
            view.write_u32(RdramAddr::from_offset(LOD_THRESHOLD_ADDR), lod_z_threshold);
            // Smoothly advancing camera/model/HUD transforms in RDRAM for the
            // read-only Stage 6e interpolation hook (written identically on
            // baseline and every variant).
            let p = poll as f32;
            let interp_floats: [f32; 6] = [
                p * 12.0,
                p * 0.25,
                p * 4.0,
                p * 0.4,
                32.0 + p * 8.0,
                16.0 + p * 2.0,
            ];
            for (idx, val) in interp_floats.into_iter().enumerate() {
                view.write_u32(
                    RdramAddr::from_offset(INTERP_TRANSFORM_ADDR + (idx as u32) * 4),
                    val.to_bits(),
                );
            }

            for i in 0..(AUDIO_PCM_BYTES / 4) {
                let sample_l = ((state_acc.wrapping_add(i * 257)) >> 16) as i16;
                let sample_r = ((state_acc.wrapping_sub(i * 131)) >> 16) as i16;
                let packed = (u32::from(sample_l as u16) << 16) | u32::from(sample_r as u16);
                view.write_u32(RdramAddr::from_offset(AUDIO_PCM_ADDR + i * 4), packed);
            }
        }

        // Populate deterministic 8×8 RGBA16 guest texture in RDRAM using N64
        // logical addressing (`RdramViewMut` handles XOR-3 host word swizzle).
        let (tex_rdram, _, _) = guest_rgba16_texture();
        {
            let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
            let mut view = RdramViewMut::from_storage(slice);
            for (i, &byte) in tex_rdram.iter().enumerate() {
                view.write_u8(RdramAddr::from_offset(TEX_SRC_ADDR + i as u32), byte);
            }
        }

        // 3. Submit raw-DPC FillRectangle + LoadBlock + TextureRectangle + FullSync.
        let fb_addr = if poll % 2 == 0 { FB_ADDR_A } else { FB_ADDR_B };
        let px16 = ((state_acc as u16) | 0x0001) as u32;
        let fill_color = (px16 << 16) | px16;
        let dpc_words = build_fill_and_texrect_dpc_stream(fb_addr, fill_color);
        let dpc_end = write_dpc_words(rdram, DPC_CMD_ADDR, &dpc_words);
        fn64_c_mmio_write_w(DPC_START_REG, DPC_CMD_ADDR);
        fn64_c_mmio_write_w(DPC_END_REG, dpc_end);
        guest_recv_blocking(rdram, DP_QUEUE_ADDR);

        // 4. Submit audio DMA buffer to registered AudioBackend.
        let mut ai_next = ctx_zeroed();
        ai_next.r4 = kseg0(AUDIO_PCM_ADDR);
        ai_next.r5 = u64::from(AUDIO_PCM_BYTES);
        osAiSetNextBuffer_recomp(rdram, &mut ai_next);

        // 5. Swap VI buffer and wait for the VI retrace boundary.
        let mut swap = ctx_zeroed();
        swap.r4 = kseg0(fb_addr);
        osViSwapBuffer_recomp(rdram, &mut swap);

        GUEST_FRAMES_DONE.set(poll + 1);
        guest_recv_blocking(rdram, VI_QUEUE_ADDR);
    }
}

fn run_synthetic_guest(
    profile: RunProfile,
    recording_in: Option<InputRecording>,
) -> (RunOutcome, Option<InputRecording>) {
    // Run on a dedicated thread so every run gets pristine `fn64-abi` TLS state.
    std::thread::spawn(move || {
        SIM_WIDESCREEN_FROM_POLL.set(profile.widescreen_sim_override_from_poll);
        SIM_LOD_FROM_POLL.set(profile.lod_sim_override_from_poll);
        GUEST_FRAMES_DONE.set(0);

        let rdram = vec![0u8; DEFAULT_RDRAM_SIZE].leak();
        configure_tv_type(TvType::Ntsc);

        // Configure renderer variant.
        let render_cfg = RenderConfig {
            width: FB_WIDTH,
            height: FB_HEIGHT,
            tv_type: TvType::Ntsc,
        };
        let mut wgpu_control = None;
        let mut live_toggle_presentation_controls = false;
        let mut interpolation_hook_enabled = false;
        let mut interpolated_subframes: Vec<InterpolatedFrameTransforms> = Vec::new();
        struct TempDirGuard(Option<std::path::PathBuf>);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                if let Some(dir) = self.0.take() {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        let mut _texpack_temp_guard = TempDirGuard(None);
        match profile.renderer {
            RendererVariant::Reference => {
                let mut backend = ReferenceBackend::new();
                backend
                    .create(&render_cfg)
                    .expect("ReferenceBackend::create");
                set_render_backend(Box::new(backend), rdram.len());
            }
            RendererVariant::Wgpu {
                scale,
                compose,
                sprite_filter,
                msaa,
                vi_deblur,
                live_toggle_presentation_controls: live_toggle,
                enable_texture_pack_and_dumper,
                frame_rate_target,
                enable_interpolation_hook,
            } => {
                let (mut backend, session) =
                    WgpuBackend::try_new().expect("WgpuBackend::try_new");
                let control = backend.presentation_geometry_control();
                control.set_compose_mode(compose);
                control.set_sprite_filter(sprite_filter);
                control.set_msaa(msaa);
                control.set_vi_deblur(vi_deblur);
                control.set_frame_rate_target(frame_rate_target);
                control.set_scale(scale);
                if enable_interpolation_hook {
                    control
                        .set_interpolation_hook(Some(Arc::new(SyntheticTransformHook)))
                        .expect("install SyntheticTransformHook");
                    interpolation_hook_enabled = true;
                }
                if enable_texture_pack_and_dumper {
                    let temp_root = std::env::temp_dir().join(format!(
                        "fn64-det-gate-texpack-{}-{}",
                        std::process::id(),
                        profile.label
                    ));
                    let rom_sha = RomSha256::try_new("d".repeat(64)).unwrap();
                    let mut cfg = TexturePackConfig::for_rom(&temp_root, &rom_sha);
                    cfg.overrides_enabled = true;
                    cfg.dump_enabled = true;
                    std::fs::create_dir_all(&cfg.override_dir).unwrap();
                    let (_, _, guest_hash) = guest_rgba16_texture();
                    let hd_override_rgba = [0x11u8, 0xEE, 0x33, 0xFF].repeat(16 * 16);
                    let png = fn64_render_wgpu::texture_pack::encode_rgba8_png(
                        16,
                        16,
                        &hd_override_rgba,
                    )
                    .unwrap();
                    std::fs::write(cfg.override_dir.join(format!("{guest_hash}.png")), png)
                        .unwrap();
                    let indexed = control
                        .configure_texture_pack(cfg)
                        .expect("configure_texture_pack");
                    assert_eq!(indexed, 1, "guest HD override must be indexed");
                    _texpack_temp_guard = TempDirGuard(Some(temp_root));
                }
                let _ = backend.create(&render_cfg);
                wgpu_control = Some(control);
                live_toggle_presentation_controls = live_toggle;
                set_render_backend(Box::new(backend), rdram.len());
                set_raw_dpc_session(session);
            }
        }

        // Configure audio backend variant.
        let audio_samples_processed = Arc::new(AtomicU64::new(0));
        let mut _audiopack_temp_guard = TempDirGuard(None);
        let mut audio_controls_handle: Option<AudioPresentationControls> = None;
        let mut audio_pack_loader: Option<AudioPackLoader> = None;
        let mut live_toggle_audio_controls = false;
        match profile.audio {
            AudioVariant::Null => {
                set_audio_backend(Box::new(NullAudioBackend), rdram.len());
            }
            AudioVariant::Presenting {
                volume,
                music_volume,
                sfx_volume,
                muted,
                limiter,
                enable_audio_pack,
                live_toggle_audio_controls: live_audio_toggle,
            } => {
                let controls = AudioPresentationControls::new();
                controls.set_volume(volume);
                controls.set_music_volume(music_volume);
                controls.set_sfx_volume(sfx_volume);
                controls.set_muted(muted);
                controls.set_limiter_enabled(limiter);
                controls.set_custom_audio_pack_enabled(enable_audio_pack);
                if enable_audio_pack {
                    let temp_root = std::env::temp_dir().join(format!(
                        "fn64-det-gate-audiopack-{}-{}",
                        std::process::id(),
                        profile.label
                    ));
                    std::fs::create_dir_all(&temp_root).unwrap();
                    _audiopack_temp_guard = TempDirGuard(Some(temp_root.clone()));
                    let rom_sha = "e".repeat(64);
                    let cfg = AudioPackConfig::for_rom(&temp_root, &rom_sha);
                    std::fs::create_dir_all(&cfg.pack_dir).unwrap();
                    std::fs::write(cfg.pack_dir.join("stage_a.wav"), synthetic_gate_wav()).unwrap();
                    std::fs::write(cfg.pack_dir.join("stage_b.flac"), SYNTHETIC_GATE_FLAC).unwrap();
                    let loader = AudioPackLoader::start(cfg, controls.clone())
                        .expect("start AudioPackLoader");
                    assert_eq!(loader.tracks_indexed(), 2);
                    assert!(loader.request_track(
                        AudioTrackRequest::try_new(
                            AudioTrackId::try_new("stage_a").unwrap(),
                            true,
                            0.4,
                        )
                        .unwrap()
                    ));
                    assert!(loader.wait_for_pending(Duration::from_secs(5)));
                    assert_eq!(loader.last_error(), None);
                    audio_pack_loader = Some(loader);
                }
                audio_controls_handle = Some(controls.clone());
                live_toggle_audio_controls = live_audio_toggle;
                set_audio_backend(
                    Box::new(PresentingAudioBackend {
                        controls,
                        samples_processed: Arc::clone(&audio_samples_processed),
                    }),
                    rdram.len(),
                );
            }
        }

        // Configure 3 physical controllers matching `session_ports()`.
        for port in [0usize, 1, 2] {
            set_controller_port_state(port, PortState::StandardControllerNoPak);
        }
        set_controller_port_state(3, PortState::Absent);

        // Install authoritative controller input source.
        let mut recorder_handle: Option<Rc<RefCell<RecordingInputSource<_>>>> = None;
        let mut pending_ingress = None;
        let mut queued_bundles: BTreeMap<u64, InputBundle> = BTreeMap::new();

        let gate = match (recording_in, profile.inject_waits_and_reorder) {
            (None, _) => {
                let (ingress, broker) = bounded_input_loopback(
                    SESSION,
                    session_ports(),
                    NonZeroUsize::new(16).unwrap(),
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap();
                for poll in 0..POLL_COUNT {
                    ingress.try_submit(scripted_bundle(poll)).unwrap();
                }
                let shared = Rc::new(RefCell::new(
                    RecordingInputSource::new(
                        broker,
                        SESSION,
                        session_ports(),
                        ControllerPollOrdinal::ZERO,
                    )
                    .unwrap(),
                ));
                recorder_handle = Some(Rc::clone(&shared));
                AuthoritativeControllerInput::install(
                    Box::new(SharedSource(shared)),
                    SESSION,
                    session_ports(),
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap()
            }
            (Some(recording), false) => {
                let replay = ReplayInputSource::new(recording);
                AuthoritativeControllerInput::install(
                    Box::new(replay),
                    SESSION,
                    session_ports(),
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap()
            }
            (Some(recording), true) => {
                let (ingress, broker) = bounded_input_loopback(
                    SESSION,
                    session_ports(),
                    NonZeroUsize::new(16).unwrap(),
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap();
                for bundle in recording.bundles() {
                    queued_bundles.insert(bundle.poll_ordinal().get(), *bundle);
                }
                pending_ingress = Some(ingress);
                AuthoritativeControllerInput::install(
                    Box::new(broker),
                    SESSION,
                    session_ports(),
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap()
            }
        };

        // Boot thread 0 running our synthetic N64 guest coroutine.
        // SAFETY: `rdram` stays pinned on this thread until the coroutine
        // completes and all backends are dropped before thread exit.
        unsafe {
            boot_thread0(
                rdram.as_mut_ptr(),
                rdram.len(),
                synthetic_guest_entry,
                1,
                10,
            );
        }

        let mut per_poll_digests = Vec::with_capacity(POLL_COUNT as usize);
        let mut waits_observed = 0u32;
        let mut captured_frames = 0u64;
        let mut delivered_up_to: Option<u64> = None;

        // Host pump loop: mirrors `fn64-shell`'s pump contract while capturing
        // fail-closed `SimulationStateDigest` at every committed frame boundary.
        for _step in 0..100_000 {
            if profile.live_pad_noise {
                let noise = captured_frames as u16;
                set_controller_state(0, 0xFFFF ^ noise, 127, -128);
                set_controller_state(1, 0xAAAA ^ noise, -64, 64);
                set_controller_state(2, 0x5555 ^ noise, 42, -42);
            }

            // Deliver next bundle for the wait+reorder variant (holding back
            // polls 2, 4, 6 so `ControllerInputWait` fires and poll+1 arrives first).
            if let Some(ingress) = pending_ingress.as_mut() {
                let next_needed = last_committed_controller_poll()
                    .map_or(0, |c| c.ordinal.get() + 1);
                if next_needed < POLL_COUNT && delivered_up_to != Some(next_needed) {
                    let late = matches!(next_needed, 2 | 4 | 6);
                    if !late {
                        if let Some(bundle) = queued_bundles.remove(&next_needed) {
                            ingress.try_submit(bundle).unwrap();
                        }
                    } else if let Some(next_bundle) = queued_bundles.remove(&(next_needed + 1)) {
                        // Queue poll+1 ahead of poll to exercise reorder buffer.
                        ingress.try_submit(next_bundle).unwrap();
                    }
                    delivered_up_to = Some(next_needed);
                }
            }

            if run_one_step() {
                continue;
            }

            // Guest is quiescent (blocked on SI, DP, or VI queue, or exited).
            let done_now = GUEST_FRAMES_DONE.get();
            if done_now > captured_frames {
                if live_toggle_audio_controls {
                    if let Some(controls) = &audio_controls_handle {
                        let toggle = done_now % 2 == 1;
                        controls.set_music_volume(if toggle { 0.35 } else { 0.85 });
                        controls.set_sfx_volume(if toggle { 0.9 } else { 0.5 });
                        controls.set_custom_audio_pack_enabled(true);
                        if done_now == 3 {
                            if let Some(loader) = &audio_pack_loader {
                                assert!(loader.request_track(AudioTrackRequest::looping(
                                    AudioTrackId::try_new("stage_b").unwrap()
                                )));
                                assert!(loader.wait_for_pending(Duration::from_secs(5)));
                            }
                        }
                    }
                }
                if live_toggle_presentation_controls {
                    if let Some(control) = &wgpu_control {
                        let toggle = done_now % 2 == 1;
                        control.set_msaa(if toggle {
                            PresentationMsaa::Off
                        } else {
                            PresentationMsaa::X4
                        });
                        control.set_vi_deblur(toggle);
                        control.set_texture_overrides_enabled(toggle);
                        control
                            .set_texture_dump_enabled(!toggle)
                            .expect("toggle async texture dump");
                        control.set_sprite_filter(match done_now % 4 {
                            0 => PresentationSpriteFilter::Off,
                            1 => PresentationSpriteFilter::Smooth,
                            2 => PresentationSpriteFilter::EdgeSmooth,
                            _ => PresentationSpriteFilter::Smart2d,
                        });
                        control.set_frame_rate_target(match done_now % 3 {
                            0 => FrameRateTarget::Native,
                            1 => FrameRateTarget::Hz60,
                            _ => FrameRateTarget::Hz120,
                        });
                    }
                }
                if interpolation_hook_enabled {
                    if let Some(control) = &wgpu_control {
                        control
                            .capture_guest_tick_transforms(&rdram, done_now)
                            .expect("capture_guest_tick_transforms");
                        interpolated_subframes.extend(
                            control
                                .interpolation()
                                .evaluate_last_tick_subframes()
                                .expect("evaluate_last_tick_subframes"),
                        );
                    }
                }
                if profile.host_jitter_ms > 0 {
                    std::thread::sleep(Duration::from_millis(
                        (done_now % 3) + 1 + (profile.host_jitter_ms % 2),
                    ));
                }
                assert_eq!(
                    advance_virtual_time(sim_time()).controller_input_wait(),
                    None
                );
                let digest = simulation_state_digest().unwrap_or_else(|err| {
                    let exec = fn64_abi::executor_control_evidence_snapshot();
                    let dev = fn64_abi::device_snapshot();
                    panic!(
                        "profile `{}` frame {done_now}: simulation_state_digest failed: {err:?} (sim_time={}, dev_now={}, running={:?}, last_poll={:?}, vi_swaps={})",
                        profile.label,
                        exec.sim_time,
                        dev.now.get(),
                        exec.running,
                        last_committed_controller_poll(),
                        fn64_abi::vi_swap_count(),
                    )
                });
                per_poll_digests.push(digest);
                captured_frames = done_now;
                if captured_frames == POLL_COUNT {
                    // Drain final VI wake so thread 0 returns cleanly before TLS drop.
                    if let Some(vi_deadline) = fn64_abi::next_vi_deadline() {
                        assert_eq!(
                            advance_virtual_time(vi_deadline).controller_input_wait(),
                            None
                        );
                    }
                    while run_one_step() {}
                    break;
                }
            }

            let deadline = next_device_deadline().expect("guest blocked with no device deadline");
            let adv = advance_virtual_time(deadline);
            if let Some(wait) = adv.controller_input_wait() {
                waits_observed += 1;
                // Retry once while still missing to prove pure-query invariance
                // and verify `run_one_step()` stays false while waiting.
                assert!(!run_one_step(), "guest must not step while input is missing");
                let retry = advance_virtual_time(deadline);
                assert_eq!(retry.controller_input_wait(), Some(wait));
                waits_observed += 1;

                let ingress = pending_ingress
                    .as_mut()
                    .expect("wait only expected in wait+reorder variant");
                let bundle = queued_bundles
                    .remove(&wait.ordinal.get())
                    .expect("late bundle must exist in queue");
                ingress.try_submit(bundle).unwrap();

                let resumed = advance_virtual_time(deadline);
                assert_eq!(resumed.controller_input_wait(), None);
            }
        }

        assert_eq!(
            captured_frames, POLL_COUNT,
            "profile `{}` did not complete all {POLL_COUNT} frames",
            profile.label
        );

        // Advance one final tick and capture end-of-session digest.
        assert_eq!(
            advance_virtual_time(sim_time() + 1).controller_input_wait(),
            None
        );
        let final_digest = simulation_state_digest().expect("final simulation_state_digest");

        let fb_nonzero_bytes = rdram
            [FB_ADDR_A as usize..(FB_ADDR_A as usize + (FB_WIDTH * FB_HEIGHT * 2) as usize)]
            .iter()
            .filter(|&&b| b != 0)
            .count();

        drop(gate);
        let recorded = recorder_handle.map(|rc| rc.borrow().recording().clone());
        let mut textures_dumped = 0u64;
        let mut dumped_guest_texture_matched = false;
        if let Some(control) = wgpu_control.take() {
            assert!(control.wait_for_pending_texture_overrides(Duration::from_secs(5)));
            assert!(control.flush_texture_dumps(Duration::from_secs(5)));
            let stats = control.texture_pack_stats();
            textures_dumped = stats.dumped_count;
            if let Some(dump_dir) = stats.dump_dir {
                let (_, expected_rgba, guest_hash) = guest_rgba16_texture();
                let dumped_path = dump_dir.join(format!("{guest_hash}.png"));
                if dumped_path.is_file() {
                    let decoded = fn64_render_wgpu::texture_pack::decode_png(
                        &std::fs::read(&dumped_path).expect("read dumped guest PNG"),
                    )
                    .expect("decode dumped guest PNG");
                    dumped_guest_texture_matched = decoded.width() == TEX_WIDTH
                        && decoded.height() == TEX_HEIGHT
                        && decoded.rgba8() == expected_rgba.as_slice()
                        && decoded.hash() == guest_hash;
                }
            }
        }
        let music_frames_mixed = audio_controls_handle
            .as_ref()
            .map_or(0, AudioPresentationControls::music_frames_mixed);
        drop(audio_pack_loader);
        clear_raw_dpc_session();

        (
            RunOutcome {
                per_poll_digests,
                final_digest,
                fb_nonzero_bytes,
                waits_observed,
                audio_samples_processed: audio_samples_processed.load(Ordering::Relaxed),
                music_frames_mixed,
                textures_dumped,
                dumped_guest_texture_matched,
                interpolated_subframes,
            },
            recorded,
        )
    })
    .join()
    .expect("synthetic guest thread panicked")
}

#[test]
fn dual_run_determinism_gate_matches_across_renderer_scale_audio_and_host_load() {
    let (baseline, recording) = run_synthetic_guest(
        RunProfile {
            label: "baseline-reference-1x-null-audio",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        None,
    );
    let recording = recording.expect("baseline produced recording");
    assert_eq!(recording.bundles().len(), POLL_COUNT as usize);
    assert!(
        baseline.fb_nonzero_bytes > 0,
        "synthetic guest must actually render non-zero framebuffer pixels into RDRAM"
    );

    let variants = [
        RunProfile {
            label: "wgpu-1x-direct",
            renderer: RendererVariant::Wgpu {
                scale: None,
                compose: PresentationComposeMode::Direct,
                sprite_filter: PresentationSpriteFilter::Off,
                msaa: PresentationMsaa::X4,
                vi_deblur: false,
                live_toggle_presentation_controls: false,
                enable_texture_pack_and_dumper: false,
                frame_rate_target: FrameRateTarget::Native,
                enable_interpolation_hook: false,
            },
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        RunProfile {
            label: "wgpu-1x-texture-pack-and-dumper",
            renderer: RendererVariant::Wgpu {
                scale: None,
                compose: PresentationComposeMode::Direct,
                sprite_filter: PresentationSpriteFilter::Off,
                msaa: PresentationMsaa::Off,
                vi_deblur: false,
                live_toggle_presentation_controls: false,
                enable_texture_pack_and_dumper: true,
                frame_rate_target: FrameRateTarget::Native,
                enable_interpolation_hook: false,
            },
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        RunProfile {
            label: "wgpu-2x-native-mean-smooth-msaa-off-vi-deblur-audio-pack",
            renderer: RendererVariant::Wgpu {
                scale: Some(PresentationGeometryScale::X2),
                compose: PresentationComposeMode::NativeMean,
                sprite_filter: PresentationSpriteFilter::Smooth,
                msaa: PresentationMsaa::Off,
                vi_deblur: true,
                live_toggle_presentation_controls: false,
                enable_texture_pack_and_dumper: true,
                frame_rate_target: FrameRateTarget::Hz60,
                enable_interpolation_hook: true,
            },
            audio: AudioVariant::Presenting {
                volume: 0.5,
                music_volume: 0.75,
                sfx_volume: 0.6,
                muted: false,
                limiter: true,
                enable_audio_pack: true,
                live_toggle_audio_controls: false,
            },
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: true,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        RunProfile {
            label: "wgpu-4x-direct-edge-smooth-muted",
            renderer: RendererVariant::Wgpu {
                scale: Some(PresentationGeometryScale::X4),
                compose: PresentationComposeMode::Direct,
                sprite_filter: PresentationSpriteFilter::EdgeSmooth,
                msaa: PresentationMsaa::X4,
                vi_deblur: false,
                live_toggle_presentation_controls: false,
                enable_texture_pack_and_dumper: false,
                frame_rate_target: FrameRateTarget::Hz120,
                enable_interpolation_hook: true,
            },
            audio: AudioVariant::Presenting {
                volume: 0.0,
                music_volume: 1.0,
                sfx_volume: 1.0,
                muted: true,
                limiter: false,
                enable_audio_pack: false,
                live_toggle_audio_controls: false,
            },
            host_jitter_ms: 2,
            inject_waits_and_reorder: true,
            live_pad_noise: true,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        RunProfile {
            label: "wgpu-8x-direct-jitter-waits-and-presentation-toggles",
            renderer: RendererVariant::Wgpu {
                scale: Some(PresentationGeometryScale::X8),
                compose: PresentationComposeMode::Direct,
                sprite_filter: PresentationSpriteFilter::EdgeSmooth,
                msaa: PresentationMsaa::Off,
                vi_deblur: true,
                live_toggle_presentation_controls: true,
                enable_texture_pack_and_dumper: true,
                frame_rate_target: FrameRateTarget::Hz60,
                enable_interpolation_hook: true,
            },
            audio: AudioVariant::Presenting {
                volume: 0.9,
                music_volume: 0.8,
                sfx_volume: 0.7,
                muted: false,
                limiter: true,
                enable_audio_pack: true,
                live_toggle_audio_controls: true,
            },
            host_jitter_ms: 3,
            inject_waits_and_reorder: true,
            live_pad_noise: true,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        RunProfile {
            label: "reference-presenting-audio-pack-and-jitter",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Presenting {
                volume: 0.25,
                music_volume: 0.9,
                sfx_volume: 0.4,
                muted: false,
                limiter: true,
                enable_audio_pack: true,
                live_toggle_audio_controls: true,
            },
            host_jitter_ms: 1,
            inject_waits_and_reorder: true,
            live_pad_noise: true,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
    ];

    for variant in variants {
        let label = variant.label;
        let expect_waits = variant.inject_waits_and_reorder;
        let expect_audio = matches!(variant.audio, AudioVariant::Presenting { .. });
        let expect_audio_pack = matches!(
            variant.audio,
            AudioVariant::Presenting {
                enable_audio_pack: true,
                ..
            }
        );
        let expect_dump = matches!(
            variant.renderer,
            RendererVariant::Wgpu {
                enable_texture_pack_and_dumper: true,
                ..
            }
        );
        let (outcome, _) = run_synthetic_guest(variant, Some(recording.clone()));

        assert_eq!(
            outcome.per_poll_digests, baseline.per_poll_digests,
            "variant `{label}` diverged from baseline per-poll SimulationStateDigest"
        );
        assert_eq!(
            outcome.final_digest, baseline.final_digest,
            "variant `{label}` diverged from baseline final SimulationStateDigest"
        );
        assert_eq!(
            outcome.fb_nonzero_bytes, baseline.fb_nonzero_bytes,
            "variant `{label}` produced different rendered framebuffer occupancy"
        );
        if expect_dump {
            assert_eq!(
                outcome.textures_dumped, 1,
                "variant `{label}` must decode, hash, and dump the live guest 8×8 texture"
            );
            assert!(
                outcome.dumped_guest_texture_matched,
                "variant `{label}` dumped PNG must match the exact guest 8×8 RGBA16 texture and hash"
            );
        }
        if expect_waits {
            assert_eq!(
                outcome.waits_observed, 6,
                "variant `{label}` should observe 2 wait retries on each of polls 2, 4, 6"
            );
        }
        if expect_audio {
            assert!(
                outcome.audio_samples_processed > 0,
                "variant `{label}` audio presentation path must actually run"
            );
        }
        if expect_audio_pack {
            assert!(
                outcome.music_frames_mixed > 0,
                "variant `{label}` custom audio pack must decode and mix frames into host output"
            );
        }
    }
}

#[test]
fn determinism_gate_negative_controls_detect_input_and_simulation_setting_divergence() {
    let (baseline, recording) = run_synthetic_guest(
        RunProfile {
            label: "baseline",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        None,
    );
    let recording = recording.expect("baseline produced recording");

    // Negative control 1: flip 1 bit of Port 2's button mask at poll 3.
    let mut mutated_bundles: Vec<InputBundle> = recording.bundles().to_vec();
    let orig = mutated_bundles[3];
    let flipped = InputBundle::try_new(
        orig.session(),
        orig.poll_ordinal(),
        orig.inputs().map(|(port, mut input)| {
            if port == ControllerPort::PORT_2 {
                input.button ^= 0x0001;
            }
            (port, input)
        }),
    )
    .unwrap();
    mutated_bundles[3] = flipped;
    let mut mutated_recording =
        InputRecording::new(SESSION, session_ports(), ControllerPollOrdinal::ZERO).unwrap();
    for bundle in mutated_bundles {
        mutated_recording.append(bundle).unwrap();
    }

    let (flipped_run, _) = run_synthetic_guest(
        RunProfile {
            label: "neg-control-1bit-input-flip",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        Some(mutated_recording),
    );
    assert_eq!(
        flipped_run.per_poll_digests[..3],
        baseline.per_poll_digests[..3]
    );
    assert_ne!(
        flipped_run.per_poll_digests[3], baseline.per_poll_digests[3],
        "1-bit input flip at poll 3 must diverge digest at poll 3"
    );
    assert_ne!(flipped_run.final_digest, baseline.final_digest);

    // Negative control 2: toggle Simulation-scoped setting (16:9 & 21:9 guest
    // projection/HUD matrix mutation) at poll 4.
    let (widescreen_run, _) = run_synthetic_guest(
        RunProfile {
            label: "neg-control-simulation-setting-16x9",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: Some((4, 16.0 / 9.0)),
            lod_sim_override_from_poll: None,
        },
        Some(recording.clone()),
    );
    assert_eq!(
        widescreen_run.per_poll_digests[..4],
        baseline.per_poll_digests[..4]
    );
    assert_ne!(
        widescreen_run.per_poll_digests[4], baseline.per_poll_digests[4],
        "Simulation-scoped 16:9 setting change at poll 4 must diverge digest at poll 4"
    );
    assert_ne!(widescreen_run.final_digest, baseline.final_digest);

    let (ultrawide_run, _) = run_synthetic_guest(
        RunProfile {
            label: "neg-control-simulation-setting-21x9",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: Some((4, 21.0 / 9.0)),
            lod_sim_override_from_poll: None,
        },
        Some(recording.clone()),
    );
    assert_eq!(
        ultrawide_run.per_poll_digests[..4],
        baseline.per_poll_digests[..4]
    );
    assert_ne!(
        ultrawide_run.per_poll_digests[4], baseline.per_poll_digests[4],
        "Simulation-scoped 21:9 setting change at poll 4 must diverge digest at poll 4"
    );
    assert_ne!(
        ultrawide_run.per_poll_digests[4], widescreen_run.per_poll_digests[4],
        "Simulation-scoped 21:9 and 16:9 guest mutations must produce distinct digests"
    );
    assert_ne!(ultrawide_run.final_digest, baseline.final_digest);

    // Negative control 3: drive a Simulation-scoped LOD override from the same
    // declarative `SettingStore` that feeds `simulation_settings_digest`,
    // proving the setting changes both the policy digest and live guest RDRAM.
    const LOD_DECLS: &[SettingDecl] = &[lod_distance_setting_decl(SceneHookScope::GuestSimulation)];
    let base_lod_store = SettingStore::new();
    let mut lod_store = base_lod_store.clone();
    lod_store
        .set(&LOD_DECLS[0], SettingValue::Float(3.0))
        .expect("valid lod-distance setting");
    assert_ne!(
        simulation_settings_digest(LOD_DECLS, &lod_store),
        simulation_settings_digest(LOD_DECLS, &base_lod_store),
        "Simulation LOD setting must alter the mechanical policy digest"
    );
    let lod_override =
        LodThresholdOverride::from_setting_value(&lod_store.effective(&LOD_DECLS[0]))
            .expect("parse LodThresholdOverride from SettingStore");
    let (lod_run, _) = run_synthetic_guest(
        RunProfile {
            label: "neg-control-simulation-lod-hook-3x",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: Some((5, lod_override)),
        },
        Some(recording),
    );
    assert_eq!(lod_run.per_poll_digests[..5], baseline.per_poll_digests[..5]);
    assert_ne!(
        lod_run.per_poll_digests[5], baseline.per_poll_digests[5],
        "Simulation-scoped LOD threshold mutation at poll 5 must diverge digest at poll 5"
    );
    assert_ne!(lod_run.final_digest, baseline.final_digest);
}

#[test]
fn scene_hooks_fold_simulation_lod_into_policy_digest_and_exclude_presentation_overrides() {
    const MIXED_DECLS: &[SettingDecl] = &[
        draw_distance_setting_decl(SceneHookScope::GuestSimulation),
        lod_distance_setting_decl(SceneHookScope::GuestSimulation),
        fog_start_setting_decl(SceneHookScope::PresentationUniform, 960),
        fog_end_setting_decl(SceneHookScope::PresentationUniform, 1000),
    ];

    let baseline_store = SettingStore::new();
    let baseline_policy = simulation_settings_digest(MIXED_DECLS, &baseline_store);

    // Presentation-only fog uniform changes must leave the mechanical
    // simulation policy digest byte-identical.
    let mut presentation_only = baseline_store.clone();
    presentation_only
        .set(&MIXED_DECLS[2], SettingValue::Int(840))
        .unwrap();
    presentation_only
        .set(&MIXED_DECLS[3], SettingValue::Int(990))
        .unwrap();
    assert_eq!(
        simulation_settings_digest(MIXED_DECLS, &presentation_only),
        baseline_policy,
        "Presentation fog overrides must not perturb policy digest"
    );

    // Simulation-scoped draw-distance and LOD hooks MUST fold into policy digest.
    let mut sim_draw = baseline_store.clone();
    sim_draw
        .set(&MIXED_DECLS[0], SettingValue::Float(2.0))
        .unwrap();
    let draw_policy = simulation_settings_digest(MIXED_DECLS, &sim_draw);
    assert_ne!(draw_policy, baseline_policy);

    let mut sim_lod = baseline_store.clone();
    sim_lod
        .set(&MIXED_DECLS[1], SettingValue::Float(3.0))
        .unwrap();
    let lod_policy = simulation_settings_digest(MIXED_DECLS, &sim_lod);
    assert_ne!(lod_policy, baseline_policy);
    assert_ne!(lod_policy, draw_policy);

    // Simulation-scoped fog planes also fold into policy digest.
    const SIM_FOG_DECLS: &[SettingDecl] = &[
        fog_start_setting_decl(SceneHookScope::GuestSimulation, 960),
        fog_end_setting_decl(SceneHookScope::GuestSimulation, 1000),
    ];
    let fog_baseline = simulation_settings_digest(SIM_FOG_DECLS, &SettingStore::new());
    let mut sim_fog = SettingStore::new();
    sim_fog
        .set(&SIM_FOG_DECLS[0], SettingValue::Int(880))
        .unwrap();
    assert_ne!(
        simulation_settings_digest(SIM_FOG_DECLS, &sim_fog),
        fog_baseline
    );
}

#[test]
fn frame_rate_target_interpolation_preserves_simulation_digest_and_produces_smooth_transforms() {
    let (baseline, recording) = run_synthetic_guest(
        RunProfile {
            label: "interp-baseline-reference",
            renderer: RendererVariant::Reference,
            audio: AudioVariant::Null,
            host_jitter_ms: 0,
            inject_waits_and_reorder: false,
            live_pad_noise: false,
            widescreen_sim_override_from_poll: None,
            lod_sim_override_from_poll: None,
        },
        None,
    );
    let recording = recording.expect("baseline recording");

    let run_target = |label: &'static str, target: FrameRateTarget| {
        run_synthetic_guest(
            RunProfile {
                label,
                renderer: RendererVariant::Wgpu {
                    scale: Some(PresentationGeometryScale::X2),
                    compose: PresentationComposeMode::Direct,
                    sprite_filter: PresentationSpriteFilter::Off,
                    msaa: PresentationMsaa::X4,
                    vi_deblur: false,
                    live_toggle_presentation_controls: false,
                    enable_texture_pack_and_dumper: false,
                    frame_rate_target: target,
                    enable_interpolation_hook: true,
                },
                audio: AudioVariant::Null,
                host_jitter_ms: 0,
                inject_waits_and_reorder: false,
                live_pad_noise: false,
                widescreen_sim_override_from_poll: None,
                lod_sim_override_from_poll: None,
            },
            Some(recording.clone()),
        )
        .0
    };

    let native = run_target("wgpu-native", FrameRateTarget::Native);
    let hz60 = run_target("wgpu-60hz", FrameRateTarget::Hz60);
    let hz120 = run_target("wgpu-120hz", FrameRateTarget::Hz120);

    // 1. Native, 60 Hz, and 120 Hz must produce byte-identical SimulationStateDigest
    //    at every committed poll and at session end.
    for (name, run) in [("Native", &native), ("Hz60", &hz60), ("Hz120", &hz120)] {
        assert_eq!(
            run.per_poll_digests, baseline.per_poll_digests,
            "{name} diverged from baseline per-poll SimulationStateDigest"
        );
        assert_eq!(
            run.final_digest, baseline.final_digest,
            "{name} diverged from baseline final SimulationStateDigest"
        );
        assert_eq!(run.fb_nonzero_bytes, baseline.fb_nonzero_bytes);
    }

    // 2. Native emits 1 presentation frame per guest tick (always alpha = 1.0).
    assert_eq!(native.interpolated_subframes.len(), POLL_COUNT as usize);
    assert!(native
        .interpolated_subframes
        .iter()
        .all(|f| f.alpha == InterpolationAlpha::ONE));

    // 3. 60 Hz on 30 Hz guest emits 1 initial tick + 2 sub-frames for each subsequent
    //    tick (alpha = 0.5, 1.0) with smooth midpoint camera/model/HUD transforms.
    assert_eq!(
        hz60.interpolated_subframes.len(),
        1 + 2 * (POLL_COUNT as usize - 1)
    );
    let tick3_hz60: Vec<&InterpolatedFrameTransforms> = hz60
        .interpolated_subframes
        .iter()
        .filter(|f| f.tick_ordinal == 3)
        .collect();
    assert_eq!(tick3_hz60.len(), 2);
    assert!((tick3_hz60[0].alpha.get() - 0.5).abs() < 1e-6);
    assert_eq!(tick3_hz60[1].alpha, InterpolationAlpha::ONE);
    // Tick ordinal 2 -> poll 1 (cam_x = 12, model_x = 4, hud = [40, 18]);
    // Tick ordinal 3 -> poll 2 (cam_x = 24, model_x = 8, hud = [48, 20]).
    // Midpoint at alpha = 0.5 must land at cam_x = 18, model_x = 6, hud = [44, 19].
    let mid60 = tick3_hz60[0];
    assert!(!mid60.camera_snapped);
    let cam60 = Transform3D::from_mat4(mid60.camera.unwrap().view).unwrap();
    assert!((cam60.translation.x - 18.0).abs() < 1e-3);
    let model60 = Transform3D::from_mat4(mid60.model(EntityId::new(1)).unwrap().matrix).unwrap();
    assert!((model60.translation.x - 6.0).abs() < 1e-3);
    let hud60 = mid60.hud_element(HudElementId::new(1)).unwrap();
    assert!((hud60.position[0] - 44.0).abs() < 1e-3);
    assert!((hud60.position[1] - 19.0).abs() < 1e-3);

    // 4. 120 Hz on 30 Hz guest emits 1 initial tick + 4 sub-frames per subsequent tick
    //    (alpha = 0.25, 0.5, 0.75, 1.0) with strictly monotonic smooth transforms.
    assert_eq!(
        hz120.interpolated_subframes.len(),
        1 + 4 * (POLL_COUNT as usize - 1)
    );
    let tick3_hz120: Vec<&InterpolatedFrameTransforms> = hz120
        .interpolated_subframes
        .iter()
        .filter(|f| f.tick_ordinal == 3)
        .collect();
    assert_eq!(tick3_hz120.len(), 4);
    for (idx, frame) in tick3_hz120.iter().enumerate() {
        let t = (idx + 1) as f32 * 0.25;
        assert!((frame.alpha.get() - t).abs() < 1e-6);
        let cam = Transform3D::from_mat4(frame.camera.unwrap().view).unwrap();
        assert!((cam.translation.x - (12.0 + 12.0 * t)).abs() < 1e-3);
        let mdl = Transform3D::from_mat4(frame.model(EntityId::new(1)).unwrap().matrix).unwrap();
        assert!((mdl.translation.x - (4.0 + 4.0 * t)).abs() < 1e-3);
        let hud = frame.hud_element(HudElementId::new(1)).unwrap();
        assert!((hud.position[0] - (40.0 + 8.0 * t)).abs() < 1e-3);
        assert!((hud.position[1] - (18.0 + 2.0 * t)).abs() < 1e-3);
    }
}
