//! Production wgpu renderer for fn64.
//!
//! [`WgpuBackend`] implements the render and raw DPC backend contracts from
//! `fn64-render`. The production modules plan commands, capture guest reads,
//! stage color, depth and TMEM effects, then publish committed writes in order.
//! Graphics tasks can use the HLE decoder or defer to low-level execution.
//!
//! Guest rendering uses CPU rasterization, including ordered color batches
//! and parallel strips, and a GPU tile rasterizer for supported schedules.
//! [`DpcReadbackMode`] controls whether GPU results are materialized for
//! host digests or kept resident until a consumer needs them.
//!
//! VI presentation samples guest output. Host geometry replay, texture
//! replacements, interpolation and post-processing enhance the presented
//! image without changing the guest's render targets.
//!
//! [`WgpuKnobs`] supplies launch policy. The `conformance-runner` feature
//! exposes adapterless checks. Device tests require `host-gpu-tests`.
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
pub use knobs::{DpcReadbackMode, WgpuKnobs, RETIRED_RASTER_ENV};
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
pub(crate) use targets::TMEM_SAMPLE_STATUS_NO_TILE_BINDING;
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
pub(crate) use tmem::{PreparedTextureSampler, TextureCellCorner};
pub use vi_scanout::PresentedField;
