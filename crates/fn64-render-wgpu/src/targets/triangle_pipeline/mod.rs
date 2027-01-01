//! Host GPU triangle rendering, exact compute rasterization, and readback.
//!
//! The [`TrianglePipelineRenderer`] owns or shares the device and queue.
//! Draw completion waits for the exact submission index and observes the
//! encoder's callback before reading back.
//!
//! ## Original raster port
//!
//! Real `wgpu` vertex+fragment triangle pipeline (port card
//! `/private/tmp/fn64-rt64-gpu-pipeline-implementation-card.md`): the
//! smallest slice where the **host GPU** rasterizes a triangle, matching how
//! RT64's own D3D12/Vulkan/Metal backend works, rather than a CPU software
//! rasterizer (explicitly rejected, see the card's header).
//!
//! Restriction set (port card §3): one fixed triangle, hardcoded
//! vertex positions/colors/UVs in the test fixture (no `RawTriangle`
//! decode in this module's own fixture -- real admitted triangles decoded
//! from wire words are accepted separately via `submit_admitted_triangle`,
//! added by `2b3ed203`); opaque only (`blend: None`, no fixed-function blend state --
//! this is the actual "blend is a no-op" mechanism for this slice, not an
//! `OtherMode` bit combination. Independently verified against RT64's own
//! PSO construction (`rt64_raster_shader.cpp:311`, pinned commit
//! `5473732a822a4423b5696e7cb18fecc425a59875`): `renderTargetBlend[0]`
//! defaults to `RenderBlendDesc::Copy()` (fixed-function blend disabled),
//! only overridden to `blendEnabled = true` when the draw's `alphaBlend`
//! flag is set (line 334) -- this fixture never sets it, so `blend: None`
//! matches RT64's own real PSO exactly, not by analogy. Separately, this
//! fixture's `fixed_fixture_other_mode()` wire `(0, 0)` also happens to
//! decode to a `blend_color`/`blend.rs` selector combination
//! (`BlendColorInput::Combined`, cycle count 1) that reduces to `src`
//! unchanged if `blend.rs`'s runtime path were invoked -- but this slice
//! does not invoke it at all, so that coincidence is not the reason blend
//! is a no-op here); textureless (`renderFlagUsesTexture0/1` both false,
//! `tex_val0`/`tex_val1` zeroed in the fragment wrapper); no alpha compare,
//! no coverage-write variation, no decal, no backface culling, no MSAA, no
//! upscaling; smooth-shaded color only.
//!
//! Depth: a real `DepthStencilState` per draw, fixed-function GPU depth-test
//! hardware state, not fragment-shader arithmetic (port card §2b; RT64's own
//! `RasterPS` contains no ordinary Z-compare/write). `Z_CMP`/`Z_UPD`
//! pipeline-variant depth gating (production depth-slice task card,
//! `.claude-handoffs/production-depth-audit-review.md`): four
//! `wgpu::RenderPipeline`s are precreated once in `request()`, identical in
//! every respect except `depth_stencil.depth_compare`/
//! `depth_stencil.depth_write_enabled`, and one is selected per draw from
//! `OtherMode::depth_compare_enabled()`/`depth_update_enabled()` -- never
//! compiled synchronously on the draw path. This mirrors RT64's own
//! production mechanism, not an fn64 invention: RT64 precreates exactly
//! eight raster PSOs indexed by the `zCmp`/`zUpd`/`cvgAdd` axis (2x2x2) and
//! selects one per draw call (`docs/rt64/RT64-PUBLIC-FEATURE-INVENTORY.md:53`,
//! "ubershader-no-pipeline-stutter", pinned
//! `f0728a2520d5aa735886240de3fee75cc805f6d6`,
//! `rt64_raster_shader.cpp:460`); this slice takes the `zCmp`x`zUpd` subset
//! of that same axis (`cvgAdd`/coverage is out of scope, so 4 variants not
//! 8), matching the source's own upfront-precreation shape rather than
//! compiling on the draw path. The per-variant `depth_compare` selector is
//! `Less` when `Z_CMP` is set and `Always` when clear, independently
//! confirmed against RT64's own PSO construction (not by
//! `depth_strict_less.rs`'s name -- that module's own doc states it cites
//! only the public N64 Programming Manual/libultra, not RT64 -- coincidental
//! naming, not authority): `rt64_raster_shader.cpp:317` sets `depthFunction =
//! c.zCmp ? RenderComparisonFunction::LESS : RenderComparisonFunction::ALWAYS`,
//! pinned `5473732a822a4423b5696e7cb18fecc425a59875`, and
//! `RenderComparisonFunction::LESS` maps to each native backend's
//! non-inclusive less-than compare op. `Z_UPD` gates `depth_write_enabled`
//! the same shape of boolean toggle as `zCmp`'s ternary above; RT64's
//! `zUpd` bit is the sibling axis of the same cited `rt64_raster_shader.cpp`
//! eight-PSO table (`rt64_raster_shader.cpp:460`), not separately quoted
//! verbatim here because it is not a ternary expression the way `zCmp` is --
//! the eight-PSO table citation is `zUpd`'s own PSO-selection authority.
//! `(Z_CMP, Z_UPD) = (set, set)` reduces to `Less`/`true`, the prior
//! unconditional state, so existing draws are bit-identical through the new
//! selection path. Validated post-hoc against `depth_strict_less.rs`'s
//! oracle on the read-back depth buffer as a differential check on wgpu's
//! own depth-test hardware result, not as fragment-shader logic.
//!
//! Nonclaims (port card §7, extended by the production depth-slice task
//! card's nonclaims): no RT64 parity claim, no performance claim, no
//! `decode_stream` wiring -- draws arrive either from this module's own
//! fixture or from `production.rs` via `submit_admitted_triangle`, never
//! from the raw-DPC decode path itself.
//!
//! **Five stages this block previously declared absent are wired in the raster path and
//! are no longer nonclaims** (`docs/rt64/RT64-COVERAGE-AUDIT.md`; each verified
//! against the triangle pipeline, not against the audit's summary): the
//! `SetCombine` decode (`fragment_combine_params_bytes`), texture
//! sampling (the TMEM bytes/validity/tile-binding bindings and
//! `tmem_sample.wgsl`'s `TMEM_SAMPLE_STATUS_*` readback channel),
//! alpha compare (`fragment_alpha_compare_params_bytes`), coverage
//! (`fragment_coverage_params_bytes`), and blend
//! (`fragment_blend_params_bytes`, including the
//! framebuffer-color-reading composite path). The restriction set quoted
//! at the top of this header describes the original one-triangle fixture
//! slice and is retained as that slice's history, not as the module's
//! current surface. Stating them as absent would clear an auditor on five
//! stages that do run -- the inverse of the defect that cost 99.38% of
//! pixels, where a true nonclaim went unchecked against the ROM.
//!
//! What is genuinely still absent in those five areas: no **memory**
//! coverage read (node 2) and no sub-pixel `CoverageMask` geometry
//! (node 3) -- `fragment_coverage_params_bytes` panics by name on `Save`
//! and on the `image_read_enabled` combinations where the unsupplied
//! `memory` value could reach an output, and admits the rest only under
//! the proven `!alpha_coverage_select && force_blend` predicate; and no
//! `AlphaCompare::Dither` mode, which `collect_geometry_fixtures` refuses
//! by name (`WgpuRawDpcExecutionError::AlphaCompareDither`) and the
//! geometry span declines.
//!
//! Still absent and still nonclaimed: no decal, no backface culling
//! (`cull_mode: None`), no MSAA
//! (`wgpu::MultisampleState::default()`), no upscaling, and no
//! rasterization-algorithm claim of any
//! kind -- coverage determination routes entirely through wgpu's own
//! `TriangleList` primitive state and the host GPU's rasterizer. The
//! `Z_CMP`/`Z_UPD` pipeline-variant slice additionally makes no `DepthMode`
//! four-way dispatch claim (`mode_passes`/`depth_mode_decision`,
//! `Opaque`/`Interpenetrating`/`Translucent`/`Decal` all get plain hardware
//! `Less`/write-toggle only -- `other_mode.depth_mode()` is not read
//! anywhere in this module), no memory-Z/delta-Z/coverage-wrap/encoded-Z
//! claim, no primitive-depth-source (`SetPrimDepth`) claim, and no
//! cross-submission or memory-resident Z-buffer claim -- the transient
//! per-submission attachment and its `LoadOp::Load` cross-draw chaining
//! within one submission stay exactly as before this slice.

mod compute;
mod device;
mod error;
mod fixture_upload;
mod hd_textures;
mod host_replay;
mod params;
mod presentation;
mod readback;
mod submit;
#[cfg(test)]
mod tests;

use compute::{ChainStatusReadback, ComputeHotColorBuffers, ComputeHotColorPlanScratch};
use device::GpuDevice;
use fixture_upload::FixtureUpload;
use presentation::{
    GeometrySpanTargets, PresentationPipelines, PresentationRasterResources, RetainedSpanTargets,
};
use readback::ReadbackResourcePool;

pub use compute::ComputeCoverageTriangle;
#[cfg(all(test, feature = "host-gpu-tests"))]
pub use compute::ComputeRasterSample;
pub(crate) use compute::{ComputeHotColorBatch, ComputeHotColorDispatch};
pub(crate) use device::depth_pipeline_index;
pub use device::{TrianglePipelineDeviceOutcome, UninitializedTrianglePipeline};
pub use error::TrianglePipelineError;
pub(crate) use host_replay::{
    HostDepthCompare, HostDrawState, HostReplay, EMPTY_EXTRA_TRIANGLES, HOST_WORDS,
};
#[cfg(all(test, feature = "host-gpu-tests"))]
pub(crate) use host_replay::{take_recorded_host_color_variants_mask, HostColorVariant};
#[cfg(test)]
pub use params::fixed_fixture_other_mode;
pub(crate) use params::{admitted_triangle_fixture, ResolvedFragmentBlendParams};
pub use params::{RasterVertex, TriangleFixture, TriangleRasterParams, TriangleTargetExtent};
pub(crate) use presentation::{GeometrySpanSeed, MotionScratchSpan, ReplaySpan};
pub use readback::{InFlightTriangleDraw, TriangleDrawOutput};

const COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const STATUS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Card §6's "no tile binding was snapshotted" status
/// (`tmem_sample.wgsl`'s `TMEM_SAMPLE_STATUS_NO_TILE_BINDING`) --
/// the observable-shader-failure-status channel's own status codes,
/// mirrored here so `production.rs`'s readback check does not need to
/// reach into the WGSL source to know what a non-zero status means.
pub const TMEM_SAMPLE_STATUS_OK: u32 = 0;
#[cfg(all(test, feature = "host-gpu-tests"))]
pub const TMEM_SAMPLE_STATUS_NO_TILE_BINDING: u32 = 1;
#[cfg(all(test, feature = "host-gpu-tests"))]
pub const TMEM_SAMPLE_STATUS_UNSUPPORTED_FORMAT: u32 = 4;

/// Explicit outcome of the presentation TMEM-sample status check, so
/// `ReadbackPolicy::ZeroReadback` (`Unchecked`) can never be mistaken for a
/// verified clean draw (`Checked(None)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
pub(crate) enum PresentationStatusCheck {
    Checked(Option<PresentationStatusFailure>),
    Unchecked,
}

/// The GPU-resident result of one presentation raster.
pub(crate) struct PresentationRaster {
    pub color: wgpu::Texture,
    /// Explicit status-check result (`Checked(first_failure)` vs `Unchecked`).
    pub status: PresentationStatusCheck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PresentationStatusFailure {
    pub pixel: usize,
    pub status: u32,
}

pub struct TrianglePipelineRenderer {
    geometry_span: Option<GeometrySpanTargets>,
    retained_span_targets: Option<RetainedSpanTargets>,
    presentation_resources: Option<PresentationRasterResources>,
    presentation_status_reduce_pipeline: wgpu::ComputePipeline,
    presentation_status_reduce_1x_pipeline: wgpu::ComputePipeline,
    /// Built with the first presentation raster; guest draws never need them.
    presentation_pipelines: Option<PresentationPipelines>,
    /// `None` when the device was supplied by its owner, such as the shell's presenter.
    _instance: Option<wgpu::Instance>,
    gpu: GpuDevice,
    /// Four precreated `Z_CMP`x`Z_UPD` pipeline variants, indexed by
    /// [`depth_pipeline_index`]; see module doc and [`device::DEPTH_STENCIL_VARIANTS`].
    pipelines: [wgpu::RenderPipeline; 4],
    bind_group_layout: wgpu::BindGroupLayout,
    /// Precreated transport-only compute pipeline for qualifying a dynamic
    /// packed-RGBA16 target before raster arithmetic is admitted.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    compute_raster_round_trip_pipeline: std::sync::OnceLock<wgpu::ComputePipeline>,
    /// Exact integer coverage prototype. It writes one 0..=8 count per
    /// target pixel and triangle; no color or production state reaches it.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    compute_triangle_coverage_pipeline: std::sync::OnceLock<wgpu::ComputePipeline>,
    /// Complete color-producing prototype for the leading WM2000 census
    /// state. It remains outside production dispatch until byte differential
    /// and the >=3 ms live kill gate pass.
    compute_triangle_color_pipeline: std::sync::OnceLock<wgpu::ComputePipeline>,
    /// Binding 9's shared dummy resource for every fixture in a submission
    /// whose `reads_framebuffer_color` is false -- one always-allocated
    /// buffer reused across every non-reading fixture and every submission,
    /// never a per-fixture or per-submission allocation.
    framebuffer_color_dummy_buffer: wgpu::Buffer,
    fixture_upload: FixtureUpload,
    /// High-water resource set for the exact compute-color path. Recreated
    /// only when a later batch exceeds a variable capacity; identical
    /// steady-state draws rewrite and reuse every GPU allocation.
    compute_hot_color_buffers: Vec<ComputeHotColorBuffers>,
    /// One high-water readback for every status range in an ordered chain.
    /// Distinct offsets retain per-batch failure attribution while one map
    /// replaces a map/poll callback cycle per semantic batch.
    compute_hot_color_chain_status_readback: Option<ChainStatusReadback>,
    /// Host-only two-pass planner storage. Every live element is overwritten
    /// before it is observed; retaining capacities removes target-sized heap
    /// churn without retaining dispatch, TMEM, or checkpoint ownership.
    compute_hot_color_plan_scratch: ComputeHotColorPlanScratch,
    compute_hot_color_resource_generations: u64,
    /// Cached bind groups for `compute_triangle_hot_color_chain_checkpoints`,
    /// invalidated only when `compute_hot_color_resource_generations` advances.
    compute_hot_color_chain_groups: Vec<wgpu::BindGroup>,
    compute_hot_color_chain_groups_generation: u64,
    /// Pooled readback textures/buffers reused across `submit_with_readback`
    /// calls of the same extent.
    readback_pool: Option<ReadbackResourcePool>,
    /// Observable count of synchronous `device.poll(Wait)` calls issued by
    /// this renderer (0 on steady-state zero-readback / async-deferred paths).
    sync_wait_count: u64,
    /// Lazily-created pooled zero-readback GPU VI scanout pass.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    vi_scanout_pass: Option<crate::vi_scanout::gpu::GpuViScanoutPass>,
}
