//! Pure-Rust wgpu renderer ownership for fn64.
//!
//! The production raw-DPC executor binds captured guest reads to checked
//! LoadBlock, LoadTile, and LoadTLUT transfer words. Tile and block loads
//! exchange the halves of linear odd-row words and map RGBA32 channels to
//! separate 2 KiB banks. TLUT loads replicate each two-byte entry into four
//! 16-bit lanes. Undefined word padding remains invalid.
//! Physical TMEM retains per-byte validity and last-touch generations. The
//! packet transaction preserves intermediate post-images for draws and
//! publishes the final generation after the matching guest commit.
//!
//! M4.3.3a adds `RawTexel`, a format-neutral raw-value carrier reusable by
//! later CI/TLUT and YUV layers, and `decode_direct_texel`, a pure,
//! allocation-free RGBA8888 decoder for the standard direct texel pairs
//! (RGBA16, RGBA32, IA4, IA8, IA16, I4, I8) and the RGBA4/8 and I16 aliases.
//! M4.3.3b adds pure CI4/CI8 index normalization and typed TLUT-mode
//! resolution. With the TLUT disabled, CI4/8 use the normalized index as
//! I8 and CI16 repeats the byte pair as I16 does. Enabled
//! RGBA16/IA16 modes return a lookup value consumed with one caller-supplied
//! big-endian 16-bit entry. It performs no physical TMEM read, validity,
//! generation, sampling, cache, shader, or production-dispatch work.
//! M4.3.3c adds `read_committed_texel`, a CPU-only reader over durable
//! `PhysicalTmemState`. It preflights through the pure decoders, takes
//! explicit first-row parity, requires every direct/index/TLUT footprint byte
//! to be valid, accepts valid bytes touched by earlier generations, and binds
//! the result to one captured state identity/generation. Enabled CI accepts
//! only canonical low-half sources and a conservative all-eight-valid/equal
//! quadricated TLUT subset; partial/unequal sample-lane behavior remains a
//! hardware-measurement frontier. It adds no coordinate normalization,
//! sampling, filtering, LOD, cache, WGSL/GPU, or production path.
//! M4.3.3d composes that reader with an integer-only CPU point-addressing
//! layer. It accepts already-quantized signed S10.5 coordinates, applies the
//! public tile shift and S10.2 origin, then clamp-before-mirror/mask addressing.
//! First-row parity remains explicit caller input. Float/perspective
//! quantization, copy addressing, filter selection and lanes, unequal TLUT
//! banks, cache, GPU, raster integration, parity, and performance remain out
//! of scope.
//! M4.3.3e extends the same integer path to the containing texture cell. It
//! exposes exact post-shift/post-origin five-bit fractions, addresses all four
//! semantic corners independently, and can gather four committed decoded
//! texels with corner-located failures and unchanged snapshot identity. It
//! does not select three-nearest corners or their exact validity footprint,
//! settle diagonal/tie behavior, trigger or round an average, interpolate
//! colors, fix filter accumulator width or reciprocal quantization, decode
//! filter state, implement copy mode, convert float/perspective coordinates,
//! infer first-row parity, relax unequal TLUT lanes, or add LOD, YUV, cache,
//! WGSL, or GPU work. It adds no production-DPC integration; primitive,
//! rectangle, or triangle decode; combiner, coverage, depth, blend, target,
//! or VI behavior; derivatives, detail/sharpen, or two-cycle selection;
//! full-ROM qualification; RT64 pixel parity; visual/silicon parity; or
//! performance claim.
//! The standalone M2.5.3a direct-texel and three-nearest candidate WGSL
//! manifests and device-profile receipt machinery were retired once live
//! production triangle/compute WGSL assembly superseded them; `shader_manifest`
//! now retains only the live WGSL assembly functions and their frozen digests.
//! The RT64 color combiner port (characterization-first, source: MIT RT64
//! pinned commit `5473732a822a4423b5696e7cb18fecc425a59875`,
//! `docs/rt64/RT64-PORT-AUTHORITY.md`'s Rust-port source pin) adds typed
//! `ColorInput`/`AlphaInput`/`CombineParams` selector decode, exact and
//! complete for every wire-legal index (matching RT64 bit-for-bit); full
//! one-cycle `(A-B)*C+D` arithmetic evaluating every selector either enum
//! can hold — including KEY_CENTER/KEY_SCALE/K4/K5, NOISE,
//! LOD_FRACTION/PRIM_LOD_FRAC, and the `*_ALPHA`/COMBINED_ALPHA cross-reads
//! — as caller-supplied typed `CombinerInputs` fields, not a PRNG or
//! derivative computed here; and full two-cycle mode
//! (`run_combiner`/`run_two_cycle`) with cycle-0-then-cycle-1 ordering,
//! `COMBINED`/`COMBINED_ALPHA` cross-cycle reads, the `TEXEL0`/`TEXEL1`
//! cycle-1 swap, the `twoCycle`-conditioned pre-arithmetic
//! `wrapInputC`/`wrapInputABD` cross-cycle-carry wrap (range chosen
//! independently per channel by that channel's own slot-C selector), and
//! `alphaCompareValue`'s cycle-0 capture timing. An independently-derived
//! Rust oracle (`run_one_cycle`, `run_combiner`) with a matching owned
//! WGSL transcription (`shaders/color_combiner.wgsl`, Naga-validated). It
//! adds no copy mode, shader-keying, `RdpState`/`SetCombine` wiring,
//! draw-path integration, real NOISE/LOD generation, or native/GPU-verified
//! behavior.
//! Hardware fields and transfer rules come from the public SGI *Nintendo 64
//! RDP Command Summary*, Tables 1, 3, and 6–10, public Programming Manual
//! section 13.9, and the public libultra `gbi.h` `gDPLoadTLUTCmd` macro. RT64
//! is not hardware authority for this slice. M4.2a does not execute guest
//! reads, assemble backend reports, issue lifecycle receipts, migrate
//! production dispatch, or establish parity or performance.
//! T3 Phase A adds `PendingTmemTransaction::into_physical_successor`, the
//! inactive-slot `next_physical` shape `fn64_render::RawDpcCoordinator::
//! complete_execution` needs. T3 Phase B (`production` module) adds the
//! concrete `WgpuBackend`: it owns that coordinator, plans through T1's real
//! decoder/push loop (`raw_dpc::production_adapter`), executes a sealed
//! `BoundSubmittedRawDpc` using only its authority-scoped `execution_view`
//! (never the private decoder's own `SubmittedTicket`/`BoundTmemTransfer`),
//! and publishes as exactly `self.coordinator.prepare_publication(
//! publication).commit()`. Scope is TMEM-only, no-FullSync, no-guest-write,
//! headless; `process_task`/`present` are honest named rejections, not
//! general gfx-task/presentation support. See `docs/DESIGN.md`'s "T3 Phase
//! A/B" section for the full account.
//!
//! `raw_dpc::triangle` decodes all eight raw RDP triangle opcodes
//! (`0x08..=0x0f`) into `RawTriangle`: tile/level/flip, signed YL/YM/YH,
//! signed Q16.16 XL/XH/XM and their three edge slopes, and every present raw
//! shade/texture/depth coefficient word (opaque `RawWord` pairs, no float
//! conversion). `RawDpcCommandKind::RawTriangle` wires it into
//! `decode_raw_dpc`; the T1 production adapter rejects it exactly like every
//! other command kind outside its TMEM/state subset -- loudly, never
//! silently. It adds no edge walk, rasterization, RDP state-machine
//! transition, clipping/scissor, texture sampling, combiner/blender/depth/
//! target write, GPU pipeline, production dispatch, or parity/performance
//! claim. See the crate README's "Raw RDP triangle command decode" section.
//!
//! Crate privacy and move-only (non-`Clone`) ownership carry the internal TMEM
//! and raw-DPC invariants: `StagedTmemTransaction`, `DefinedPhysicalTmemWordBytes`,
//! `PendingTmemTransaction`, `RdpState`, and `CompletedColorTargetWrite` are
//! crate-private rather than exported at the crate root, and `decode_raw_dpc` /
//! `decode_raw_dpc_after` / `DecodedRawDpc` are test-only. Downstream callers
//! cannot construct, clone, relabel, or reuse transaction-local state.
//!
//! Blender (port card §1, characterization-first port of
//! `/private/tmp/rt64-blender-depth-port-card.md`) adds full one-cycle/
//! two-cycle selector and cycle semantics: [`blend::BlendColorInput`]/
//! [`blend::BlendAlphaInput`]/[`blend::BlendBInput`] selector resolution over
//! the already-landed `state::BlenderCycle` wire decode, sequential cycle
//! handoff, the no-`FORCE_BL` last-cycle bypass, the zero-factor divisor
//! collapse, and a lazy destination read: the memory sample is requested only
//! when a framebuffer-dependent term reaches the output, and with `IM_RD`
//! clear it is still the destination color with full memory coverage
//! (paraLLEl-RDP `decode_memory_color`). [`blend::DualSourceBlendOutput`]/
//! [`blend::manual_blend_composite`] reuse the exact native-dual-source and
//! manual-fallback contract the accepted M2.2 Metal-execution evidence
//! proved executable (M2.2 headless Metal probe), rather than
//! inventing a third blend model. It adds no combiner, coverage, alpha
//! compare, depth, framebuffer resource binding/readback, raster primitive
//! execution, target storage, presentation, native adapter qualification,
//! full-ROM/pixel parity, or performance claim.
//!
//! The characterization-only RT64 shader-port leaves (`math_hlsli`,
//! `endian_swap`, `texture_gen`, `formats_dither`, `random`, `raster_vs`, and
//! the RGBA16 quantizer half of `rgb_dither`) live in the inert sibling crate
//! `fn64-rt64-characterization` rather than in this backend crate.
// Denied rather than forbidden for exactly one exception: the raster band
// pool's Darwin QoS call (`targets/raw_triangle/band_pool.rs`).
#![deny(unsafe_code)]

mod alpha_compare;
mod blend;
// Public only under `conformance-runner`: the adapterless entry point the
// renderer-conformance harness's wgpu runner drives. Off by default, so the
// default build's public surface is unchanged.
mod combiner;
#[cfg(feature = "conformance-runner")]
pub mod conformance;
mod coverage;
mod depth_mode;
#[cfg(test)]
mod depth_strict_less;
mod device;
mod diag_env;
pub mod interpolation;
mod knobs;
mod pipeline_timing;
pub use pipeline_timing::pipeline_totals;
pub mod post_process;
mod solo_screen;
pub use solo_screen::{CropSettings, SoloScreenCrop};
mod production;
mod raw_dpc;
pub mod hle;
#[cfg(test)]
mod rdp_harness;
mod rgb_dither;
pub mod rt64_blender_analysis;
mod rt64_gbi_rdp_decode;
pub(crate) mod rt64_vi_registers;
mod shader_manifest;
mod state;
mod targets;
pub mod texture_pack;
mod tmem;
mod vi_scanout;
#[cfg(test)]
mod wire_words;

/// The characterization portfolio left this crate in Task 4.6 of
/// `docs/plans/CLEANUP-2026-09.md`. Its 66 modules -- 61 RT64 literal ports
/// plus the 5 unwired companions (`color_converter`, `color_hlsli`,
/// `depth_encode`, `fbcommon`, `texture_lod`) -- now live in
/// `fn64-rt64-characterization`, which depends on this crate rather than the
/// other way round.
///
/// Inertness used to be spelled as a `cfg` gate that had to be re-applied
/// correctly on every new module. It is now structural: a port cannot reach
/// a draw path from a crate this one does not depend on. What remains to
/// enforce here is the absence itself -- a characterization port
/// reintroduced into the backend is a port admitted to production without
/// the parity evidence the conveyor exists to require. The one intentional
/// exception is `rt64_gbi_rdp_decode`, which `raw_dpc` calls explicitly for
/// `decode_set_scissor` and which therefore never was inert.
#[cfg(test)]
mod characterization_gate_tests {
    /// Ports that stay in this crate, each with the reason. The list
    /// mirrors `DELIBERATELY_WIRED` in
    /// `scripts/lint-rt64-ports-inert.py`.
    /// Listed in declaration order, which is alphabetical.
    const WIRED: &[&str] = &[
        // Consumed by this crate's OWN tests, which is why it cannot live in
        // the portfolio: `fn64-render-wgpu` must not depend on
        // `fn64-rt64-characterization` or the portfolio stops being inert.
        // `targets/texrect.rs` pins its `cycle_count` against this port's
        // `blend_cycle_count`/`combine_cycle_count`.
        "pub mod rt64_blender_analysis;",
        // `raw_dpc` calls `decode_set_scissor` explicitly. The only port
        // that reaches a rendered frame, and the only one that never was
        // inert.
        "mod rt64_gbi_rdp_decode;",
        // `vi_scanout`'s tests read the ported `rt64_vi.h` bitfield extents.
        // Kept here for the same reason as `rt64_blender_analysis`.
        "pub(crate) mod rt64_vi_registers;",
    ];

    #[test]
    fn the_backend_declares_no_unwired_rt64_characterization_ports() {
        let source = include_str!("lib.rs");
        let ports: Vec<&str> = source
            .lines()
            // Any visibility spelling counts: what matters is that a port
            // module is DECLARED here at all, not how visible it is. A
            // narrower prefix list would let a new spelling slip past.
            .filter(|line| {
                line.trim_start_matches("pub(crate) ")
                    .trim_start_matches("pub ")
                    .starts_with("mod rt64_")
                    && line.ends_with(';')
            })
            .collect();
        for port in &ports {
            assert!(
                WIRED.contains(port),
                "`{port}` is a characterization port declared in the renderer \
                 backend; it belongs in fn64-rt64-characterization unless it \
                 is deliberately wired, in which case add it to WIRED here \
                 and to DELIBERATELY_WIRED in scripts/lint-rt64-ports-inert.py"
            );
        }
        assert_eq!(ports, WIRED, "the wired-port inventory is exactly WIRED");
    }

    #[test]
    fn the_unwired_companion_modules_left_with_the_portfolio() {
        let source = include_str!("lib.rs");
        for module in [
            "mod color_converter;",
            "mod color_hlsli;",
            "mod depth_encode;",
            "mod fbcommon;",
            "mod texture_lod;",
        ] {
            assert!(
                !source.lines().any(|line| line == module),
                "`{module}` moved to fn64-rt64-characterization in Task 4.6"
            );
        }
    }

    /// No module in this crate is compiled only under a characterization
    /// feature any more, so a surviving `cfg(any(test, feature = ...))`
    /// gate on a `mod` line would mean a module was left half-moved.
    #[test]
    fn no_characterization_feature_gate_survives_in_the_backend() {
        let source = include_str!("lib.rs");
        let gated = source
            .lines()
            .zip(source.lines().skip(1))
            .filter(|(attr, next)| {
                attr.starts_with("#[cfg(any(test, feature =") && next.starts_with("mod ")
            })
            .count();
        assert_eq!(gated, 0, "a characterization-gated module remains");
    }
}

pub(crate) use blend::BlendModeState;
pub use blend::{BlendAlphaInput, BlendBInput, BlendColorInput, ResolvedBlendCycle};
#[cfg(test)]
pub(crate) use combiner::{AlphaInput, AlphaInputSlot, ColorInput, ColorInputSlot};
pub(crate) use combiner::{CombineParams, CombinerInputs};
#[cfg(test)]
pub(crate) use coverage::{coverage_result, CoverageModeBits};
pub(crate) use coverage::{Coverage, CoverageMask};
pub(crate) use device::{adapter_selection::NoAdapter, HeadlessBackend};
pub use interpolation::{
    apply_hud_transform_delta_to_rect_fixture, apply_screen_offset_to_triangle_fixture,
    decode_n64_mtx_as_column_transform, decode_n64_mtx_row_vector, mat4_identity, mat4_inverse,
    mat4_mul, mat4_transpose, read_f32_mat4_from_rdram, read_n64_mtx_from_rdram, CameraTransform,
    EntityId, FrameRateCompatibility, FrameRateCompatibilityTracker, FrameRateCompatibilityWarning,
    FrameRateTarget, GuestTransformSnapshot, HudElementId, HudTransform,
    InterpolatedFrameTransforms, InterpolationAlpha, InterpolationError, InterpolationStats,
    ModelTransform, NativeMotionLimitReason, ObservedLogicCadence,
    PresentationInterpolationControl, Quat, SceneTransformPipeline, SubframeInterpolationState,
    SubframeScheduler, Transform3D, TransformInterpolationHook, TransformInterpolationPolicy,
    TransformInterpolator, VertexChurnPercent, ViStandard, ViSwapCount,
};
pub use hle::{
    classify_column_vector_projection, classify_row_vector_projection, PresentationWidescreenMode,
    WidescreenCanvasLayout, WidescreenProjectionClass,
};
pub use knobs::{DpcReadbackMode, WgpuKnobs};
pub use post_process::{
    presentation_viewport, presentation_viewport_for_config, select_surface_config,
    PostOutputEncoding, PostPassKind, PostProcessChain, PostProcessConfig, PostProcessPlan,
    PresentationAntiAliasing, PresentationCrtMode, PresentationDisplayFilter,
    PresentationFrameShape, PresentationHdrMode, PresentationSurfaceConfig, PresentationViewport,
    RemasterLightingMode, HDR_OVERLAY_TARGET_FORMAT,
};
#[doc(hidden)]
pub use production::renderer_state_shape;
pub use production::{
    task_cpu_phase_running_totals, GeometryTraceSelect, GpuComposedImage, GpuDeviceToken,
    MotionEndpointKey,
    MotionEndpoints, MotionRenderRefusal, MotionSlotKey, MotionSlotRequest,
    PresentationAnisotropy, PresentationComposeMode, PresentationFallbackDiagnostic,
    PresentationGeometryControl, PresentationGeometryPrecision, PresentationGeometryScale,
    PresentationMsaa, PresentationSpriteFilter, PresentationTextureFilter,
    TaskCpuPhaseRunningTotals, VramBudgetSnapshot, WgpuBackend, WgpuBackendConstructionError,
};
pub(crate) use production::PresentationFidelity;
#[cfg(test)]
pub(crate) use raw_dpc::{
    decode_raw_dpc, texture_rectangle_vertices, DecodedRawDpc, RawDpcDecodeError,
    RawTextureRectangle,
};
pub use raw_dpc::{
    decode_triangle_vertices, RawTriangle, TriangleDecodeError, TriangleVertex, TriangleVertices,
};
pub(crate) use raw_dpc::{
    neutral_vertex_to_raster_vertex, DecodedRawDpcCommand, FillRectangle, RawDpcCommandKind,
    RawDpcCommandLocation, RawDpcResourcePlan, RetrievedTriangleDraw,
};
pub use rgb_dither::{
    dither_pattern_value, DitherNoiseByte, DitherThreshold, DitherThresholdError,
};
/// The ported `rt64_vi.h` two-bit STATUS `type` field values, published for
/// `fn64-rt64-characterization`'s VI timing characterization -- the only
/// symbols of the ported register model that cross the crate boundary. The
/// rest of `rt64_vi_registers` (the `ViField` bitfield machinery and the
/// nine register sub-modules) stays crate-private, read only by
/// `vi_scanout`'s own tests.
pub use rt64_vi_registers::{
    VI_STATUS_TYPE_16_BIT, VI_STATUS_TYPE_32_BIT, VI_STATUS_TYPE_BLANK, VI_STATUS_TYPE_RESERVED,
};
#[cfg(test)]
pub(crate) use state::BlenderCycle;
pub(crate) use state::{
    AlphaCompare, ColorImage, FillColor, PrimColor, RdpState, RdpStateDelta, TextureFilter,
    TextureLutMode,
};
pub use state::{
    AlphaDither, Color4, CombinerConstantRegisters, CycleType, ImageFormat, OtherMode, PixelSize,
    PrimDepth, RgbDither,
};
pub use targets::TargetGeneration;
pub(crate) use targets::{
    resolve_fill_pixel_rectangle, ColorTargetFormat, ColorTargetKey,
    ColorTargetRegistry, DeviceColorBytes, FillExecutionError, InitializedCandidateColorTarget,
    PrimitiveClip, RasterVertex, TargetError, TriangleDrawOutput, TrianglePipelineDeviceOutcome,
    TrianglePipelineError, TrianglePipelineRenderer, TriangleRasterParams, TriangleTargetExtent,
    UninitializedTrianglePipeline, TMEM_SAMPLE_STATUS_OK,
};
#[cfg(test)]
pub(crate) use targets::ColorTargetExtent;
#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) use targets::{ComputeCoverageTriangle, TMEM_SAMPLE_STATUS_NO_TILE_BINDING};
#[cfg(test)]
pub(crate) use targets::{TexrectDraw, TexrectTileBinding};
pub use texture_pack::{
    DecodedTexture, OverrideLookupKey, RiceTextureKey, RomSha256, TextureHash,
    TextureOverrideFormat, TextureOverrideImage, TexturePackConfig, TexturePackControl,
    TexturePackError, TexturePackFormat, TexturePackIndex, TexturePackStats,
};
pub use tmem::{
    decode_direct_texel, DecodedTexel, DirectTexelDecodeError, RawTexel, RawTexelError,
};
#[cfg(test)]
pub(crate) use tmem::{
    filter_three_nearest_committed_cell, gather_committed_texture_cell, project_committed_tmem,
    read_texel, sample_committed_point, sample_point, AddressedTmemTexel, PhysicalTexelReadError,
    PointSampleCoordinates, PointSampleRequest, TextureCoordinateS10_5, TileCoordinate,
    TmemFirstRowParity, TmemWordAddress, TMEM_VALIDITY_WORDS,
};
pub(crate) use tmem::{
    project_tmem, PhysicalTmemError, PhysicalTmemPacketTransaction, PhysicalTmemState,
    TextureImage, TileAddressMode, TileDescriptor, TileIndex, TileSize, TmemByteSource,
    TmemGpuProjection, TmemLoad, TmemLoadKind, TmemLoadSourceIdentity, TmemSnapshotIdentity,
    TmemTransferLayout, TmemTransferPhysicalWord, TmemTransferWord,
};
#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) use tmem::{PreparedTextureSampler, TextureCellCorner, TileBindingParams};
pub use vi_scanout::PresentedField;
