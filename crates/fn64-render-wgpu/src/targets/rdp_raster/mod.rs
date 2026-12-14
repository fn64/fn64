//! Strongly-typed `RdpRasterBackend` seam separating RDP command/state
//! decoding from CPU/GPU tile rasterization and lazy RDRAM readback.
//!
//! Every boundary type makes illegal states unrepresentable (Project Decision #7):
//! - [`RdpDrawBatch`] validates that every command targets the batch's
//!   [`ColorTargetKey`].
//! - [`TmemSnapshot`] wraps an immutable 4 KiB TMEM + validity projection with
//!   an allocator-minted unique [`TmemSnapshotId`].
//! - [`ColorDepthSurfaceHandle`] is non-`Copy` / non-`Clone` and binds backend
//!   instance identity, surface identity, [`ColorTargetKey`], residency, and
//!   monotonic [`SurfaceGeneration`].
//! - [`ReadbackFence`] binds a submission to a specific
//!   `(BackendInstanceId, SurfaceId, SurfaceGeneration)` so stale, forged, or
//!   cross-backend readbacks fail loudly.
//! - [`CoverageMode`], [`DepthMode`], and [`CombinerProgram`] delegate directly
//!   to [`OtherMode`]'s typed getters rather than duplicating raw bit shifts.

#![cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use thiserror::Error;

use crate::combiner::CombineParams;
use crate::state::{
    CoverageDestination, CycleType, DepthMode as StateDepthMode, FillColor, OtherMode,
};
use crate::targets::fill::{FillExecutionError, FillPixelRectangle};
use crate::targets::fragment::{
    admitted_cycle_evaluation, require_blendable_mode_with_coverage, TexrectBlendRegisters,
    TexrectExecutionError, TexrectFragmentStages, TexrectShading, TexrectTileBinding,
};
use crate::targets::texrect::TexrectDraw;
use crate::targets::{ColorCoverageState, ColorTargetKey, RdpScissorRect, TargetError};
use crate::tmem::TmemGpuProjection;
use crate::{TextureFilter, TextureLutMode};

pub(crate) mod cpu;
pub(crate) mod gpu;
#[cfg(test)]
mod tests;

static NEXT_BACKEND_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TMEM_SNAPSHOT_ID: AtomicU64 = AtomicU64::new(1);

/// Unique identity of one [`RdpRasterBackend`] instance, preventing handles or
/// fences created by one backend from being accepted by another.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BackendInstanceId(u64);

impl BackendInstanceId {
    pub(super) fn mint() -> Self {
        Self(NEXT_BACKEND_INSTANCE_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Monotonic identifier for a resident color+depth surface owned by an
/// [`RdpRasterBackend`]. Constructible only within this module.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SurfaceId(u64);

impl SurfaceId {
    pub(super) const fn new(raw: u64) -> Self {
        Self(raw)
    }
}

/// Monotonic mutation generation for a resident surface; incremented on every
/// submitted batch so stale [`ReadbackFence`] tokens fail loudly.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SurfaceGeneration(u64);

impl SurfaceGeneration {
    pub(super) const INITIAL: Self = Self(0);

    pub(super) const fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// Where a resident surface's authoritative pixel+coverage+depth bytes live.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SurfaceResidency {
    CpuResident,
    GpuResident,
}

/// Strongly-typed handle to a resident color+depth surface.
///
/// Deliberately non-`Copy` and non-`Clone` so a caller cannot duplicate an old
/// generation and replay a stale [`ReadbackFence`]. Fields are private and
/// constructible only by an [`RdpRasterBackend`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ColorDepthSurfaceHandle {
    backend_id: BackendInstanceId,
    id: SurfaceId,
    key: ColorTargetKey,
    residency: SurfaceResidency,
    generation: SurfaceGeneration,
}

impl ColorDepthSurfaceHandle {
    pub(super) const fn new(
        backend_id: BackendInstanceId,
        id: SurfaceId,
        key: ColorTargetKey,
        residency: SurfaceResidency,
    ) -> Self {
        Self {
            backend_id,
            id,
            key,
            residency,
            generation: SurfaceGeneration::INITIAL,
        }
    }

    pub(crate) const fn backend_id(&self) -> BackendInstanceId {
        self.backend_id
    }

    pub(crate) const fn id(&self) -> SurfaceId {
        self.id
    }

    #[allow(dead_code)]
    pub(crate) const fn key(&self) -> ColorTargetKey {
        self.key
    }

    pub(crate) const fn residency(&self) -> SurfaceResidency {
        self.residency
    }

    pub(crate) const fn generation(&self) -> SurfaceGeneration {
        self.generation
    }

    pub(super) fn advance_generation(&mut self) -> SurfaceGeneration {
        self.generation = self.generation.next();
        self.generation
    }
}

/// Fence token returned by [`RdpRasterBackend::submit_batch`] authorizing a
/// lazy [`RdpRasterBackend::readback_surface`] for the exact
/// `(BackendInstanceId, SurfaceId, SurfaceGeneration)` that produced it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReadbackFence {
    backend_id: BackendInstanceId,
    surface_id: SurfaceId,
    generation: SurfaceGeneration,
}

impl ReadbackFence {
    pub(super) const fn new(
        backend_id: BackendInstanceId,
        surface_id: SurfaceId,
        generation: SurfaceGeneration,
    ) -> Self {
        Self {
            backend_id,
            surface_id,
            generation,
        }
    }

    pub(crate) const fn backend_id(self) -> BackendInstanceId {
        self.backend_id
    }

    pub(crate) const fn surface_id(self) -> SurfaceId {
        self.surface_id
    }

    pub(crate) const fn generation(self) -> SurfaceGeneration {
        self.generation
    }
}

/// Initial pixel seed when creating a resident color+depth surface.
pub(crate) enum SurfaceSeed<'a> {
    /// Zeroed color with full coverage (`8`) on every pixel, with visible
    /// coverage bits consistent with `Coverage::FULL` (RGBA16 low bit = `1`,
    /// RGBA32 alpha top 3 bits = `0xe0`).
    ZeroedFullCoverage,
    /// Explicit guest-endian device bytes + exact per-pixel coverage state
    /// (every cell in `1..=8`, with visible coverage bits matching `bytes`).
    ExistingBytes {
        bytes: &'a [u8],
        coverage: &'a ColorCoverageState,
    },
}

/// Host-visible readback snapshot produced lazily by
/// [`RdpRasterBackend::readback_surface`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SurfaceReadback {
    pub(crate) key: ColorTargetKey,
    pub(crate) generation: SurfaceGeneration,
    pub(crate) bytes: Vec<u8>,
    pub(crate) coverage: ColorCoverageState,
}

/// Allocator-minted unique identity of an immutable [`TmemSnapshot`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TmemSnapshotId(u64);

impl TmemSnapshotId {
    fn mint() -> Self {
        Self(NEXT_TMEM_SNAPSHOT_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub(super) const fn get(self) -> u64 {
        self.0
    }
}

/// Immutable 4 KiB TMEM byte + validity snapshot shared cheaply across draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TmemSnapshot {
    id: TmemSnapshotId,
    projection: Arc<TmemGpuProjection>,
}

impl TmemSnapshot {
    pub(crate) fn new(projection: TmemGpuProjection) -> Self {
        Self {
            id: TmemSnapshotId::mint(),
            projection: Arc::new(projection),
        }
    }

    pub(crate) const fn id(&self) -> TmemSnapshotId {
        self.id
    }

    pub(crate) fn projection(&self) -> &TmemGpuProjection {
        &self.projection
    }
}

/// Typed toggle replacing raw `bool` across coverage boundaries.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CoverageToggle {
    Disabled,
    Enabled,
}

/// Typed coverage configuration projected from [`OtherMode`]'s typed getters.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CoverageMode {
    destination: CoverageDestination,
    alpha_cvg_sel: CoverageToggle,
    cvg_x_alpha: CoverageToggle,
}

impl CoverageMode {
    pub(crate) const fn from_other_mode(other_mode: OtherMode) -> Self {
        let alpha_cvg_sel = if other_mode.alpha_coverage_select() {
            CoverageToggle::Enabled
        } else {
            CoverageToggle::Disabled
        };
        let cvg_x_alpha = if other_mode.coverage_times_alpha() {
            CoverageToggle::Enabled
        } else {
            CoverageToggle::Disabled
        };
        Self {
            destination: other_mode.coverage_destination(),
            alpha_cvg_sel,
            cvg_x_alpha,
        }
    }

    pub(crate) const fn destination(self) -> CoverageDestination {
        self.destination
    }

    pub(crate) const fn alpha_cvg_sel(self) -> CoverageToggle {
        self.alpha_cvg_sel
    }

    pub(crate) const fn cvg_x_alpha(self) -> CoverageToggle {
        self.cvg_x_alpha
    }
}

/// Typed toggle replacing raw `bool` across depth boundaries.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DepthToggle {
    Disabled,
    Enabled,
}

/// Strongly-typed depth configuration projected from [`OtherMode`]'s typed getters.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct DepthMode {
    surface_mode: StateDepthMode,
    compare: DepthToggle,
    update: DepthToggle,
}

impl DepthMode {
    pub(crate) const fn from_other_mode(other_mode: OtherMode) -> Self {
        let compare = if other_mode.depth_compare_enabled() {
            DepthToggle::Enabled
        } else {
            DepthToggle::Disabled
        };
        let update = if other_mode.depth_update_enabled() {
            DepthToggle::Enabled
        } else {
            DepthToggle::Disabled
        };
        Self {
            surface_mode: other_mode.depth_mode(),
            compare,
            update,
        }
    }

    pub(crate) const fn surface_mode(self) -> StateDepthMode {
        self.surface_mode
    }

    pub(crate) const fn compare(self) -> DepthToggle {
        self.compare
    }

    pub(crate) const fn update(self) -> DepthToggle {
        self.update
    }
}

/// Validated RDP combiner program + constant color registers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CombinerProgram {
    cycle_type: CycleType,
    shading: TexrectShading,
}

impl CombinerProgram {
    pub(crate) fn try_new(
        other_mode: OtherMode,
        shading: TexrectShading,
    ) -> Result<Self, RdpRasterError> {
        let cycle_type = other_mode.cycle_type();
        let evaluation = admitted_cycle_evaluation(cycle_type)
            .map_err(RdpRasterError::TexrectValidation)?;
        if let Some(cycles) = evaluation.validated_cycles() {
            let _ = shading
                .validate_combiner_program(cycles)
                .map_err(RdpRasterError::TexrectValidation)?;
        }
        Ok(Self {
            cycle_type,
            shading,
        })
    }

    pub(crate) const fn cycle_type(self) -> CycleType {
        self.cycle_type
    }

    pub(crate) const fn params(self) -> CombineParams {
        self.shading.combine()
    }

    pub(crate) const fn shading(self) -> TexrectShading {
        self.shading
    }
}

/// Validated Fill-cycle `FillRectangle` operation tied to its target [`ColorTargetKey`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct RdpFillRectOp {
    target_key: ColorTargetKey,
    rect: FillPixelRectangle,
    fill_color: FillColor,
}

impl RdpFillRectOp {
    pub(crate) fn try_new(
        key: ColorTargetKey,
        other_mode: OtherMode,
        fill_color: FillColor,
        rectangle: crate::FillRectangle,
        scissor: RdpScissorRect,
    ) -> Result<Option<Self>, RdpRasterError> {
        if !matches!(other_mode.cycle_type(), CycleType::Fill) {
            return Err(RdpRasterError::FillValidation(
                FillExecutionError::NotFillCycle,
            ));
        }
        let depth_mode = DepthMode::from_other_mode(other_mode);
        if depth_mode.compare() == DepthToggle::Enabled
            || depth_mode.update() == DepthToggle::Enabled
            || other_mode.image_read_enabled()
        {
            return Err(RdpRasterError::UnsafeFillCycleBypass);
        }
        let crate::targets::PrimitiveClip::Visible(pixel_rect) =
            crate::targets::fill::resolve_fill_pixel_rectangle(
                rectangle.upper_left_x(),
                rectangle.upper_left_y(),
                rectangle.lower_right_x(),
                rectangle.lower_right_y(),
            )
        else {
            return Ok(None);
        };
        let crate::targets::PrimitiveClip::Visible(clipped) =
            crate::targets::fill::clip_fill_rectangle(pixel_rect, scissor, key)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            target_key: key,
            rect: clipped,
            fill_color,
        }))
    }

    pub(crate) const fn target_key(self) -> ColorTargetKey {
        self.target_key
    }

    pub(crate) const fn rect(self) -> FillPixelRectangle {
        self.rect
    }

    pub(crate) const fn fill_color(self) -> FillColor {
        self.fill_color
    }
}

/// Validated `TextureRectangle` operation carrying its own immutable
/// [`TmemSnapshot`], [`CombinerProgram`], [`CoverageMode`], and [`DepthMode`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RdpTexRectOp {
    draw: TexrectDraw,
    tile: TexrectTileBinding,
    tile1: Option<TexrectTileBinding>,
    tmem: TmemSnapshot,
    lut_mode: TextureLutMode,
    filter: TextureFilter,
    other_mode: OtherMode,
    combiner: CombinerProgram,
    blend_registers: TexrectBlendRegisters,
    scissor: Option<RdpScissorRect>,
    coverage_mode: CoverageMode,
}

impl RdpTexRectOp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_new(
        other_mode: OtherMode,
        draw: TexrectDraw,
        tile: TexrectTileBinding,
        tile1: Option<TexrectTileBinding>,
        tmem: TmemSnapshot,
        lut_mode: TextureLutMode,
        shading: TexrectShading,
        blend_registers: TexrectBlendRegisters,
        scissor: Option<RdpScissorRect>,
    ) -> Result<Self, RdpRasterError> {
        let depth_mode = DepthMode::from_other_mode(other_mode);
        if depth_mode.compare() == DepthToggle::Enabled
            || depth_mode.update() == DepthToggle::Enabled
        {
            return Err(RdpRasterError::UnsupportedDepthOnTexRect);
        }
        let combiner = CombinerProgram::try_new(other_mode, shading)?;
        let evaluation = admitted_cycle_evaluation(other_mode.cycle_type())
            .map_err(RdpRasterError::TexrectValidation)?;
        let needs_tile1 = evaluation
            .validated_cycles()
            .is_some_and(|cycles| shading.references_tile1(cycles));
        if needs_tile1 {
            if other_mode.texture_lod() {
                return Err(RdpRasterError::TexrectValidation(
                    TexrectExecutionError::UnsupportedLodTexel1,
                ));
            }
            if tile1.is_none() {
                return Err(RdpRasterError::TexrectValidation(
                    TexrectExecutionError::UnboundTile,
                ));
            }
        }
        let blend_state = blend_registers.mode_state(other_mode);
        require_blendable_mode_with_coverage(blend_state, true)
            .map_err(RdpRasterError::TexrectValidation)?;
        let _stages = TexrectFragmentStages::try_new(other_mode, blend_registers.blend_color)
            .map_err(RdpRasterError::TexrectValidation)?;
        let filter = match combiner.cycle_type() {
            CycleType::Copy => TextureFilter::Point,
            CycleType::OneCycle | CycleType::TwoCycle => other_mode.texture_filter(),
            CycleType::Fill => unreachable!("CombinerProgram rejects Fill cycle"),
        };
        Ok(Self {
            draw,
            tile,
            tile1,
            tmem,
            lut_mode,
            filter,
            other_mode,
            combiner,
            blend_registers,
            scissor,
            coverage_mode: CoverageMode::from_other_mode(other_mode),
        })
    }

    pub(crate) const fn draw(&self) -> TexrectDraw {
        self.draw
    }

    pub(crate) const fn tile(&self) -> TexrectTileBinding {
        self.tile
    }

    pub(crate) const fn tile1(&self) -> Option<TexrectTileBinding> {
        self.tile1
    }

    pub(crate) fn tmem(&self) -> &TmemSnapshot {
        &self.tmem
    }

    pub(crate) const fn lut_mode(&self) -> TextureLutMode {
        self.lut_mode
    }

    pub(crate) const fn filter(&self) -> TextureFilter {
        self.filter
    }

    pub(crate) const fn other_mode(&self) -> OtherMode {
        self.other_mode
    }

    pub(crate) const fn combiner(&self) -> CombinerProgram {
        self.combiner
    }

    pub(crate) const fn blend_registers(&self) -> TexrectBlendRegisters {
        self.blend_registers
    }

    pub(crate) const fn scissor(&self) -> Option<RdpScissorRect> {
        self.scissor
    }

    pub(crate) const fn coverage_mode(&self) -> CoverageMode {
        self.coverage_mode
    }
}

/// One validated RDP draw command admitted by [`RdpRasterBackend`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RdpDrawCommand {
    FillRect(RdpFillRectOp),
    TexRect(RdpTexRectOp),
}

/// Ordered batch of validated RDP draw commands targeting one color+depth
/// surface. Every `FillRect` command is guaranteed to have been clipped against
/// `target_key`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RdpDrawBatch {
    target_key: ColorTargetKey,
    commands: Vec<RdpDrawCommand>,
}

impl RdpDrawBatch {
    pub(crate) fn try_new(
        target_key: ColorTargetKey,
        commands: Vec<RdpDrawCommand>,
    ) -> Result<Self, RdpRasterError> {
        for cmd in &commands {
            if let RdpDrawCommand::FillRect(op) = cmd {
                if op.target_key() != target_key {
                    return Err(RdpRasterError::TargetKeyMismatch {
                        surface: target_key,
                        batch: op.target_key(),
                    });
                }
            }
        }
        Ok(Self {
            target_key,
            commands,
        })
    }

    pub(crate) const fn target_key(&self) -> ColorTargetKey {
        self.target_key
    }

    pub(crate) fn commands(&self) -> &[RdpDrawCommand] {
        &self.commands
    }
}

/// Validates that `bytes` and `coverage` agree on every pixel's visible
/// coverage bit, rejecting unreconciled (`0`) or corrupted (`> 8`) cells.
pub(super) fn validate_seed_bytes_and_coverage(
    key: ColorTargetKey,
    bytes: &[u8],
    coverage: &ColorCoverageState,
) -> Result<(), RdpRasterError> {
    let expected_pixels = key.extent().pixels() as usize;
    let expected_bytes = expected_pixels * key.format().bytes_per_pixel() as usize;
    if bytes.len() != expected_bytes {
        return Err(RdpRasterError::SeedByteLengthMismatch {
            expected: expected_bytes,
            actual: bytes.len(),
        });
    }
    if coverage.len() != expected_pixels {
        return Err(RdpRasterError::SeedCoverageLengthMismatch {
            expected: expected_pixels,
            actual: coverage.len(),
        });
    }
    for (i, &c) in coverage.cells().iter().enumerate() {
        if c == 0 || c > 8 {
            return Err(RdpRasterError::UnreconciledSeedCoverage);
        }
        let cov = crate::coverage::Coverage::new(c);
        let expected_top_bit = (cov.stored() >> 2) & 1;
        let visible_top_bit = match key.format() {
            crate::targets::ColorTargetFormat::Rgba16 => bytes[i * 2 + 1] & 1,
            crate::targets::ColorTargetFormat::Rgba32 => (bytes[i * 4 + 3] >> 7) & 1,
        };
        if visible_top_bit != expected_top_bit {
            return Err(RdpRasterError::InconsistentSeedCoverage { pixel: i });
        }
    }
    Ok(())
}

/// Loud error surface for [`RdpRasterBackend`].
#[derive(Debug, Error)]
pub(crate) enum RdpRasterError {
    #[error("unknown resident surface handle {0:?}")]
    UnknownSurface(SurfaceId),
    #[error("surface handle belongs to backend {handle:?}, expected {expected:?}")]
    BackendMismatch {
        expected: BackendInstanceId,
        handle: BackendInstanceId,
    },
    #[error("batch target key {batch:?} does not match surface target key {surface:?}")]
    TargetKeyMismatch {
        surface: ColorTargetKey,
        batch: ColorTargetKey,
    },
    #[error(
        "readback fence ({fence_surface:?}, gen {fence_gen:?}) does not match surface ({surface:?}, gen {surface_gen:?})"
    )]
    InvalidReadbackFence {
        surface: SurfaceId,
        surface_gen: SurfaceGeneration,
        fence_surface: SurfaceId,
        fence_gen: SurfaceGeneration,
    },
    #[error("surface seed byte length {actual} does not match target byte length {expected}")]
    SeedByteLengthMismatch { expected: usize, actual: usize },
    #[error("surface seed coverage length {actual} does not match target pixel count {expected}")]
    SeedCoverageLengthMismatch { expected: usize, actual: usize },
    #[error("surface seed coverage contains unreconciled or out-of-range cell (must be 1..=8)")]
    UnreconciledSeedCoverage,
    #[error("surface seed visible coverage bit at pixel {pixel} disagrees with coverage plane")]
    InconsistentSeedCoverage { pixel: usize },
    #[error("Fill-cycle FillRectangle cannot run with Z_CMP, Z_UPD, or IM_RD enabled")]
    UnsafeFillCycleBypass,
    #[error("TextureRectangle with Z_CMP or Z_UPD enabled is not admitted by RdpRasterBackend")]
    UnsupportedDepthOnTexRect,
    #[error("fill validation failed: {0}")]
    FillValidation(#[from] FillExecutionError),
    #[error("texrect validation failed: {0}")]
    TexrectValidation(#[from] TexrectExecutionError),
    #[error("target error: {0}")]
    Target(#[from] TargetError),
    #[error("GPU RDP rasterizer unsupported operation: {0}")]
    GpuUnsupported(String),
    #[error("GPU RDP rasterizer readback failed: {0}")]
    GpuReadback(String),
}

/// Earned abstraction seam separating RDP command/state decoding from CPU/GPU
/// tile rasterization and lazy RDRAM readback.
pub(crate) trait RdpRasterBackend {
    fn create_surface(
        &mut self,
        key: ColorTargetKey,
        seed: SurfaceSeed<'_>,
    ) -> Result<ColorDepthSurfaceHandle, RdpRasterError>;

    fn submit_batch(
        &mut self,
        surface: &mut ColorDepthSurfaceHandle,
        batch: &RdpDrawBatch,
    ) -> Result<ReadbackFence, RdpRasterError>;

    fn readback_surface(
        &mut self,
        surface: &ColorDepthSurfaceHandle,
        fence: ReadbackFence,
    ) -> Result<SurfaceReadback, RdpRasterError>;
}
