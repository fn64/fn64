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
use crate::raw_dpc::{triangle_span, RawTriangle};
use crate::state::{
    CoverageDestination, CycleType, DepthMode as StateDepthMode, FillColor, OtherMode, PrimDepth,
};
use crate::targets::fill::{FillExecutionError, FillPixelRectangle};
use crate::targets::fragment::{
    admitted_cycle_evaluation, require_blendable_mode_for, BlendCoverageAvailability,
    BlendShadeAlphaSource, CombinerPrimitive, CombinerTileUsage, LodFractionSource,
    TexrectBlendRegisters, TexrectExecutionError, TexrectFragmentStages, TexrectShading,
    TexrectTileBinding, TexrectTileBindings,
};
use crate::targets::raw_triangle::DepthCell;
use crate::targets::texrect::TexrectDraw;
use crate::targets::{
    ColorCoverageState, ColorTargetExtent, ColorTargetKey, RdpScissorRect, TargetError,
};
use crate::tmem::TmemGpuProjection;
use crate::{TextureFilter, TextureLutMode};

pub(crate) mod cpu;
pub(crate) mod gpu;
pub(crate) mod session;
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

    pub(crate) const fn as_u64(self) -> u64 {
        self.0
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

/// Strongly-typed `SetZImage` (`0x3e`) depth-buffer identity.
///
/// Keyed independently from [`ColorTargetKey`] so multiple color targets (e.g.
/// double-buffered `CFB0`/`CFB1` or offscreen color attachments) sharing one
/// `SetZImage` address share a single GPU-resident depth buffer.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ZBufferKey {
    address: fn64_render_ir::PhysicalAddress,
    extent: ColorTargetExtent,
}

impl ZBufferKey {
    pub(crate) fn try_new(
        address: fn64_render_ir::PhysicalAddress,
        extent: ColorTargetExtent,
    ) -> Result<Self, RdpRasterError> {
        let byte_len = extent
            .pixels()
            .checked_mul(2)
            .ok_or(RdpRasterError::InvalidZBufferKey {
                address: address.get(),
                extent,
            })?;
        if address.get().checked_add(byte_len).is_none() {
            return Err(RdpRasterError::InvalidZBufferKey {
                address: address.get(),
                extent,
            });
        }
        Ok(Self { address, extent })
    }

    pub(crate) const fn address(self) -> fn64_render_ir::PhysicalAddress {
        self.address
    }

    pub(crate) const fn extent(self) -> ColorTargetExtent {
        self.extent
    }

    pub(crate) const fn byte_len(self) -> u32 {
        self.extent.pixels().saturating_mul(2)
    }

    pub(crate) fn range(self) -> fn64_render_ir::PhysicalRange {
        let start = self.address.get();
        let end = start
            .checked_add(self.byte_len())
            .expect("ZBufferKey validated end address fits u32");
        self.address
            .layout()
            .range(start, end)
            .or_else(|_| fn64_render_ir::PhysicalRange::try_new(start, end))
            .expect("ZBufferKey validated range fits RDP address space")
    }

    pub(crate) const fn overlaps_range(self, range: fn64_render_ir::PhysicalRange) -> bool {
        let len = range.len();
        if len == 0 {
            return false;
        }
        let z_start = self.address.get();
        let z_end = z_start.saturating_add(self.byte_len());
        let r_start = range.start().get();
        let r_end = r_start.saturating_add(len);
        z_start < r_end && r_start < z_end
    }
}

/// Monotonic identifier for a resident depth surface owned by an
/// [`RdpRasterBackend`]. Constructible only within this module.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ZBufferId(u64);

impl ZBufferId {
    pub(super) const fn new(raw: u64) -> Self {
        Self(raw)
    }
}

/// Strongly-typed handle to a resident `SetZImage` depth surface.
///
/// Non-`Copy` and non-`Clone`, binding backend instance identity, depth surface
/// identity, [`ZBufferKey`], residency, and monotonic [`SurfaceGeneration`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ZBufferHandle {
    backend_id: BackendInstanceId,
    id: ZBufferId,
    key: ZBufferKey,
    residency: SurfaceResidency,
    generation: SurfaceGeneration,
}

impl ZBufferHandle {
    pub(super) const fn new(
        backend_id: BackendInstanceId,
        id: ZBufferId,
        key: ZBufferKey,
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

    pub(crate) const fn id(&self) -> ZBufferId {
        self.id
    }

    pub(crate) const fn key(&self) -> ZBufferKey {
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

/// Fence token authorizing a lazy [`RdpRasterBackend::readback_z_buffer`] for
/// the exact `(BackendInstanceId, ZBufferId, SurfaceGeneration)` that produced it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ZBufferReadbackFence {
    backend_id: BackendInstanceId,
    z_buffer_id: ZBufferId,
    generation: SurfaceGeneration,
}

impl ZBufferReadbackFence {
    pub(super) const fn new(
        backend_id: BackendInstanceId,
        z_buffer_id: ZBufferId,
        generation: SurfaceGeneration,
    ) -> Self {
        Self {
            backend_id,
            z_buffer_id,
            generation,
        }
    }

    pub(crate) const fn backend_id(self) -> BackendInstanceId {
        self.backend_id
    }

    pub(crate) const fn z_buffer_id(self) -> ZBufferId {
        self.z_buffer_id
    }

    pub(crate) const fn generation(self) -> SurfaceGeneration {
        self.generation
    }
}

/// Typed fence pair returned by [`RdpRasterBackend::submit_batch`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct BatchSubmitFences {
    color: ReadbackFence,
    depth: Option<ZBufferReadbackFence>,
}

impl BatchSubmitFences {
    pub(super) const fn new(color: ReadbackFence, depth: Option<ZBufferReadbackFence>) -> Self {
        Self { color, depth }
    }

    pub(crate) const fn color_fence(self) -> ReadbackFence {
        self.color
    }

    pub(crate) const fn depth_fence(self) -> Option<ZBufferReadbackFence> {
        self.depth
    }
}

/// Strongly-typed depth attachment passed to [`RdpRasterBackend::submit_batch`].
pub(crate) enum RdpBatchDepthAttachment<'a> {
    /// Batch contains no depth-reading or depth-writing draws.
    None,
    /// Batch binds a resident `SetZImage` depth buffer shared across any color
    /// targets that reference the same [`ZBufferKey`].
    Bound(&'a mut ZBufferHandle),
}

/// Initial depth-plane seed for [`RdpRasterBackend::create_z_buffer`].
#[derive(Copy, Clone, Debug)]
pub(crate) enum DepthSeed<'a> {
    /// Zeroed depth plane `(z=0, dz=0)`, matching `raw_triangle.rs`'s default
    /// when no prior RDP target has written the Z address.
    Zeroed,
    /// Cleared far-plane depth `(z=0x3fffc, dz=0)` (standard N64 Z-clear).
    MaxDepth,
    /// Explicit per-pixel `(18-bit Z, 4-bit encoded DeltaZ)` cells.
    ExistingCells(&'a [DepthCell]),
}

/// Initial pixel+coverage seed when creating a resident color surface.
///
/// Depth residency is managed independently via [`ZBufferKey`] and
/// [`RdpRasterBackend::create_z_buffer`].
pub(crate) enum SurfaceSeed<'a> {
    /// Zeroed color with full coverage (`8`) on every pixel, with visible
    /// coverage bits consistent with `Coverage::FULL` (RGBA16 low bit = `1`,
    /// RGBA32 alpha top 3 bits = `0xe0`).
    ZeroedFullCoverage,
    /// Explicit guest-endian device bytes + exact per-pixel coverage state
    /// (every cell in `1..=8`, with visible coverage bits matching `bytes`).
    Existing {
        bytes: &'a [u8],
        coverage: &'a ColorCoverageState,
    },
}

/// Host-visible color+coverage readback snapshot produced lazily by
/// [`RdpRasterBackend::readback_surface`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SurfaceReadback {
    pub(crate) key: ColorTargetKey,
    pub(crate) generation: SurfaceGeneration,
    pub(crate) bytes: Vec<u8>,
    pub(crate) coverage: ColorCoverageState,
}

/// Host-visible depth readback snapshot produced lazily by
/// [`RdpRasterBackend::readback_z_buffer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ZBufferReadback {
    pub(crate) key: ZBufferKey,
    pub(crate) generation: SurfaceGeneration,
    pub(crate) cells: Vec<DepthCell>,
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

/// Typed depth source selector (`G_ZS_PIXEL` vs `G_ZS_PRIM`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DepthSource {
    Pixel,
    Primitive,
}

/// Strongly-typed depth configuration projected from [`OtherMode`]'s typed getters.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct DepthMode {
    surface_mode: StateDepthMode,
    compare: DepthToggle,
    update: DepthToggle,
    source: DepthSource,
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
        let source = if other_mode.primitive_depth_source() {
            DepthSource::Primitive
        } else {
            DepthSource::Pixel
        };
        Self {
            surface_mode: other_mode.depth_mode(),
            compare,
            update,
            source,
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

    pub(crate) const fn source(self) -> DepthSource {
        self.source
    }
}

/// Typed texture coordinate perspective mode for `RawTriangle`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TexturePerspective {
    Affine,
    Perspective,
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
            if shading.reads_noise(cycles) {
                return Err(RdpRasterError::UnsupportedCombinerNoise);
            }
        }
        Ok(Self {
            cycle_type,
            shading,
        })
    }

    pub(crate) fn try_new_for_triangle(
        other_mode: OtherMode,
        shading: TexrectShading,
        texel0_available: bool,
    ) -> Result<Self, RdpRasterError> {
        let cycle_type = other_mode.cycle_type();
        let evaluation = admitted_cycle_evaluation(cycle_type)
            .map_err(RdpRasterError::TexrectValidation)?;
        let Some(cycles) = evaluation.validated_cycles() else {
            return Err(RdpRasterError::UnsupportedTriangleCycle(cycle_type));
        };
        let validated = shading
            .validate_combiner_program_for_tiles(
                CombinerPrimitive::Triangle,
                cycles,
                texel0_available,
                false,
                LodFractionSource::Unavailable,
            )
            .map_err(RdpRasterError::TexrectValidation)?;
        if validated.references_tile1(cycles) {
            return Err(RdpRasterError::UnsupportedTriangleTexel1);
        }
        if shading.reads_noise(cycles) {
            return Err(RdpRasterError::UnsupportedCombinerNoise);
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

    /// Whether the cycles this program evaluates read `K4`, `K5`,
    /// `KEY_CENTER` or `KEY_SCALE`.
    pub(crate) fn reads_constant_registers(self) -> bool {
        admitted_cycle_evaluation(self.cycle_type)
            .ok()
            .and_then(|evaluation| evaluation.validated_cycles())
            .is_some_and(|cycles| self.shading.reads_constant_registers(cycles))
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
/// [`TmemSnapshot`], [`CombinerProgram`], and [`CoverageMode`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RdpTexRectOp {
    draw: TexrectDraw,
    tile: Option<TexrectTileBinding>,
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
        tiles: TexrectTileBindings,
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
        let tile_usage = match evaluation.validated_cycles() {
            Some(cycles) => shading.tile_usage(cycles),
            None => CombinerTileUsage::Tile0Only,
        };
        let active_tile0 = if tile_usage.needs_tile0() {
            Some(tiles.tile0.unwrap_or_else(TexrectTileBinding::power_on))
        } else {
            None
        };
        let active_tile1 = if tile_usage.needs_tile1() {
            if other_mode.texture_lod() {
                return Err(RdpRasterError::TexrectValidation(
                    TexrectExecutionError::UnsupportedLodTexel1,
                ));
            }
            Some(tiles.tile1.unwrap_or_else(TexrectTileBinding::power_on))
        } else {
            None
        };
        let blend_state = blend_registers.mode_state(other_mode);
        require_blendable_mode_for(
            blend_state,
            BlendCoverageAvailability::ExactSidecar,
            BlendShadeAlphaSource::RectangleZero,
        )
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
            tile: active_tile0,
            tile1: active_tile1,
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

    pub(crate) const fn tile(&self) -> Option<TexrectTileBinding> {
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

/// Strongly-typed texture binding for a textured [`RdpRawTriangleOp`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RdpTriangleTexture {
    tile: TexrectTileBinding,
    tmem: TmemSnapshot,
    lut_mode: TextureLutMode,
    filter: TextureFilter,
    perspective: TexturePerspective,
}

impl RdpTriangleTexture {
    pub(crate) fn new(
        tile: TexrectTileBinding,
        tmem: TmemSnapshot,
        other_mode: OtherMode,
    ) -> Self {
        let lut_mode = other_mode.texture_lut_mode();
        let perspective = if other_mode.texture_perspective() {
            TexturePerspective::Perspective
        } else {
            TexturePerspective::Affine
        };
        Self {
            tile,
            tmem,
            lut_mode,
            filter: other_mode.texture_filter(),
            perspective,
        }
    }

    pub(crate) const fn tile(&self) -> TexrectTileBinding {
        self.tile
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

    pub(crate) const fn perspective(&self) -> TexturePerspective {
        self.perspective
    }
}

/// Non-empty clipped screen-pixel bounding box for a [`RdpRawTriangleOp`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrianglePixelBounds {
    x0: u32,
    y0: u32,
    width: u32,
    height: u32,
}

impl TrianglePixelBounds {
    pub(crate) const fn x0(self) -> u32 {
        self.x0
    }

    pub(crate) const fn y0(self) -> u32 {
        self.y0
    }

    pub(crate) const fn width(self) -> u32 {
        self.width
    }

    pub(crate) const fn height(self) -> u32 {
        self.height
    }
}

/// Validated `RawTriangle` operation tied to its target [`ColorTargetKey`],
/// carrying edge/attribute coefficients, [`CombinerProgram`], [`CoverageMode`],
/// [`DepthMode`], optional [`RdpTriangleTexture`], and clipped [`TrianglePixelBounds`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RdpRawTriangleOp {
    target_key: ColorTargetKey,
    triangle: RawTriangle,
    bounds: TrianglePixelBounds,
    other_mode: OtherMode,
    combiner: CombinerProgram,
    blend_registers: TexrectBlendRegisters,
    coverage_mode: CoverageMode,
    depth_mode: DepthMode,
    prim_depth: Option<PrimDepth>,
    texture: Option<RdpTriangleTexture>,
}

impl RdpRawTriangleOp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_new(
        key: ColorTargetKey,
        other_mode: OtherMode,
        triangle: RawTriangle,
        shading: TexrectShading,
        blend_registers: TexrectBlendRegisters,
        texture: Option<RdpTriangleTexture>,
        prim_depth: Option<PrimDepth>,
        scissor: RdpScissorRect,
    ) -> Result<Option<Self>, RdpRasterError> {
        // Compute scissored pixel bounds FIRST: empty or fully scissored-away
        // RDP triangles are valid 0-pixel hardware no-ops (`Ok(None)`), never
        // `Err`, even if other registers carry unsupported modes.
        let extent = key.extent();
        let rows = triangle_span::covered_rows(&triangle, extent.width(), extent.height());
        let sc_x0 = scissor.first_column();
        let sc_x1 = scissor.column_limit().min(extent.width());
        let sc_y0 = scissor.first_row();
        let sc_y1 = scissor.row_limit().min(extent.height());
        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        let mut min_y = u32::MAX;
        let mut max_y = 0u32;
        for row in rows {
            if row.y < sc_y0 || row.y >= sc_y1 {
                continue;
            }
            let x0 = row.x0.max(sc_x0);
            let x1 = row.x1.min(sc_x1);
            if x0 >= x1 {
                continue;
            }
            min_x = min_x.min(x0);
            max_x = max_x.max(x1);
            min_y = min_y.min(row.y);
            max_y = max_y.max(row.y + 1);
        }
        if min_x >= max_x || min_y >= max_y {
            return Ok(None);
        }

        if texture.is_some() && triangle.texture().is_none() {
            return Err(RdpRasterError::UnexpectedTextureOnUntexturedTriangle);
        }
        let texel0_available = texture.is_some();
        let combiner = CombinerProgram::try_new_for_triangle(
            other_mode,
            shading,
            texel0_available,
        )?;
        let cycles = admitted_cycle_evaluation(other_mode.cycle_type())
            .map_err(RdpRasterError::TexrectValidation)?
            .validated_cycles()
            .ok_or(RdpRasterError::UnsupportedTriangleCycle(
                other_mode.cycle_type(),
            ))?;
        let tile_usage = shading.tile_usage(cycles);
        if tile_usage.needs_tile1() {
            return Err(RdpRasterError::UnsupportedTriangleTexel1);
        }
        let texture = if tile_usage.needs_tile0() {
            texture
        } else {
            None
        };
        let blend_state = blend_registers.mode_state(other_mode);
        let shade_alpha_source = if triangle.shade().is_some() {
            BlendShadeAlphaSource::InterpolatedVertexShade
        } else {
            BlendShadeAlphaSource::Unavailable
        };
        require_blendable_mode_for(
            blend_state,
            BlendCoverageAvailability::ExactSidecar,
            shade_alpha_source,
        )
        .map_err(RdpRasterError::TexrectValidation)?;
        let _stages = TexrectFragmentStages::try_new(other_mode, blend_registers.blend_color)
            .map_err(RdpRasterError::TexrectValidation)?;

        let depth_mode = DepthMode::from_other_mode(other_mode);
        let depth_active =
            depth_mode.compare() == DepthToggle::Enabled || depth_mode.update() == DepthToggle::Enabled;
        if depth_active {
            match depth_mode.source() {
                DepthSource::Pixel => {
                    if triangle.depth().is_none() {
                        return Err(RdpRasterError::MissingTriangleDepthSource);
                    }
                }
                DepthSource::Primitive => {
                    if prim_depth.is_none() {
                        return Err(RdpRasterError::MissingTriangleDepthSource);
                    }
                }
            }
        }

        Ok(Some(Self {
            target_key: key,
            triangle,
            bounds: TrianglePixelBounds {
                x0: min_x,
                y0: min_y,
                width: max_x - min_x,
                height: max_y - min_y,
            },
            other_mode,
            combiner,
            blend_registers,
            coverage_mode: CoverageMode::from_other_mode(other_mode),
            depth_mode,
            prim_depth,
            texture,
        }))
    }

    pub(crate) const fn target_key(&self) -> ColorTargetKey {
        self.target_key
    }

    pub(crate) const fn triangle(&self) -> &RawTriangle {
        &self.triangle
    }

    pub(crate) const fn bounds(&self) -> TrianglePixelBounds {
        self.bounds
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

    pub(crate) const fn coverage_mode(&self) -> CoverageMode {
        self.coverage_mode
    }

    pub(crate) const fn depth_mode(&self) -> DepthMode {
        self.depth_mode
    }

    pub(crate) const fn prim_depth(&self) -> Option<PrimDepth> {
        self.prim_depth
    }

    pub(crate) fn texture(&self) -> Option<&RdpTriangleTexture> {
        self.texture.as_ref()
    }
}

/// One validated RDP draw command admitted by [`RdpRasterBackend`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RdpDrawCommand {
    FillRect(RdpFillRectOp),
    TexRect(RdpTexRectOp),
    RawTriangle(RdpRawTriangleOp),
}

/// Ordered batch of validated RDP draw commands targeting one color+depth
/// surface. Every `FillRect` and `RawTriangle` command is guaranteed to have
/// been clipped against `target_key`.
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
            match cmd {
                RdpDrawCommand::FillRect(op) if op.target_key() != target_key => {
                    return Err(RdpRasterError::TargetKeyMismatch {
                        surface: target_key,
                        batch: op.target_key(),
                    });
                }
                RdpDrawCommand::RawTriangle(op) if op.target_key() != target_key => {
                    return Err(RdpRasterError::TargetKeyMismatch {
                        surface: target_key,
                        batch: op.target_key(),
                    });
                }
                _ => {}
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

    /// Production lowering removes empty rectangles. Count only after the
    /// GPU path accepts the batch, since a readback trap retries it on CPU.
    pub(crate) fn count_gpu_rectangle_shade_reads(&self) {
        if !fn64_diag::armed() {
            return;
        }
        for command in &self.commands {
            if let RdpDrawCommand::TexRect(op) = command {
                let state = op.blend_registers().mode_state(op.other_mode());
                if super::fragment::blend_state_reads_shade_alpha(state) {
                    super::fragment::count_rectangle_shade_alpha_zero();
                }
            }
        }
    }

    pub(crate) fn requires_depth(&self) -> bool {
        self.commands.iter().any(|cmd| match cmd {
            RdpDrawCommand::RawTriangle(op) => {
                op.depth_mode().compare() == DepthToggle::Enabled
                    || op.depth_mode().update() == DepthToggle::Enabled
            }
            RdpDrawCommand::FillRect(_) | RdpDrawCommand::TexRect(_) => false,
        })
    }

    pub(crate) fn updates_depth(&self) -> bool {
        self.commands.iter().any(|cmd| match cmd {
            RdpDrawCommand::RawTriangle(op) => op.depth_mode().update() == DepthToggle::Enabled,
            RdpDrawCommand::FillRect(_) | RdpDrawCommand::TexRect(_) => false,
        })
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
            crate::targets::ColorTargetFormat::Index8 => continue, // No coverage bit in the visible byte.
            crate::targets::ColorTargetFormat::Rgba16 => bytes[i * 2 + 1] & 1,
            crate::targets::ColorTargetFormat::Rgba32 => (bytes[i * 4 + 3] >> 7) & 1,
        };
        if visible_top_bit != expected_top_bit {
            return Err(RdpRasterError::InconsistentSeedCoverage { pixel: i });
        }
    }
    Ok(())
}

/// Validates and expands a [`DepthSeed`] into `pixels` `DepthCell`s.
pub(super) fn materialize_depth_seed(
    extent: ColorTargetExtent,
    depth: DepthSeed<'_>,
) -> Result<Vec<DepthCell>, RdpRasterError> {
    let expected_pixels = extent.pixels() as usize;
    match depth {
        DepthSeed::Zeroed => Ok(vec![(0u32, 0u8); expected_pixels]),
        DepthSeed::MaxDepth => Ok(vec![(0x3fffcu32, 0u8); expected_pixels]),
        DepthSeed::ExistingCells(cells) => {
            if cells.len() != expected_pixels {
                return Err(RdpRasterError::SeedDepthLengthMismatch {
                    expected: expected_pixels,
                    actual: cells.len(),
                });
            }
            for (i, &(z, dz)) in cells.iter().enumerate() {
                if z > 0x3ffff || dz > 15 {
                    return Err(RdpRasterError::InvalidSeedDepthCell { pixel: i, z, dz });
                }
            }
            Ok(cells.to_vec())
        }
    }
}

/// Loud error surface for [`RdpRasterBackend`].
#[derive(Debug, Error)]
pub(crate) enum RdpRasterError {
    #[error("unknown resident surface handle {0:?}")]
    UnknownSurface(SurfaceId),
    #[error("unknown resident z-buffer handle {0:?}")]
    UnknownZBuffer(ZBufferId),
    #[error("invalid z-buffer key at 0x{address:08x} with extent {extent:?}")]
    InvalidZBufferKey {
        address: u32,
        extent: ColorTargetExtent,
    },
    #[error("batch requires a bound SetZImage depth buffer but none was attached")]
    MissingDepthAttachment,
    #[error("z-buffer extent {depth:?} does not match color target extent {color:?}")]
    DepthExtentMismatch {
        color: ColorTargetExtent,
        depth: ColorTargetExtent,
    },
    #[error(
        "z-buffer readback fence ({fence_z:?}, gen {fence_gen:?}) does not match z-buffer ({z_buffer:?}, gen {z_gen:?})"
    )]
    InvalidZReadbackFence {
        z_buffer: ZBufferId,
        z_gen: SurfaceGeneration,
        fence_z: ZBufferId,
        fence_gen: SurfaceGeneration,
    },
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
    #[error("surface seed depth length {actual} does not match target pixel count {expected}")]
    SeedDepthLengthMismatch { expected: usize, actual: usize },
    #[error("surface seed depth cell at pixel {pixel} out of range (z={z:#x}, dz={dz})")]
    InvalidSeedDepthCell { pixel: usize, z: u32, dz: u8 },
    #[error("surface seed coverage contains unreconciled or out-of-range cell (must be 1..=8)")]
    UnreconciledSeedCoverage,
    #[error("surface seed visible coverage bit at pixel {pixel} disagrees with coverage plane")]
    InconsistentSeedCoverage { pixel: usize },
    #[error("Fill-cycle FillRectangle cannot run with Z_CMP, Z_UPD, or IM_RD enabled")]
    UnsafeFillCycleBypass,
    #[error("TextureRectangle with Z_CMP or Z_UPD enabled is not admitted by RdpRasterBackend")]
    UnsupportedDepthOnTexRect,
    /// Temporary lane gap: `RdpRasterBackend` admits only 1-cycle and 2-cycle
    /// triangles (Copy/Fill triangles are not yet ported to the compute tile
    /// backend; `fn64-render-reference` handles Fill-cycle triangles).
    #[error("RawTriangle is not admitted in cycle type {0:?}")]
    UnsupportedTriangleCycle(CycleType),
    /// Temporary lane gap: `rdp_tile_raster.wgsl` samples only a single tile
    /// for triangles and initializes `tex_val1` to zero before the 2-cycle
    /// `TEXEL0`/`TEXEL1` swap, so any triangle combiner referencing `tile1`
    /// (explicit `TEXEL1`/`TEXEL1_ALPHA` or 2-cycle second-pass `TEXEL0`)
    /// must be rejected here and handled on the CPU dual-tile path.
    #[error("RawTriangle referencing secondary tile (TEXEL1 or 2-cycle second-pass TEXEL0) is not admitted by RdpRasterBackend")]
    UnsupportedTriangleTexel1,
    /// Both batch lanes fold the combiner per draw and have no per-fragment
    /// `NOISE` feed; the per-draw CPU executors supply it.
    #[error("combiner NOISE is not admitted by RdpRasterBackend")]
    UnsupportedCombinerNoise,
    /// Temporary lane gap matching `targets/raw_triangle.rs`: `Z_CMP`/`Z_UPD`
    /// with `DepthSource::Pixel` requires Z-coefficient words on `RawTriangle`,
    /// and `DepthSource::Primitive` requires `SetPrimDepth`.
    #[error("RawTriangle with Z_CMP or Z_UPD enabled is missing its required depth source")]
    MissingTriangleDepthSource,
    /// Strong-type boundary guard: a caller supplied `Some(RdpTriangleTexture)`
    /// for a `RawTriangle` whose wire command carries no texture coefficients.
    #[error("RdpTriangleTexture supplied for a RawTriangle without texture coefficients")]
    UnexpectedTextureOnUntexturedTriangle,
    #[error("fill validation failed: {0}")]
    FillValidation(#[from] FillExecutionError),
    #[error("texrect validation failed: {0}")]
    TexrectValidation(#[from] TexrectExecutionError),
    #[error("target error: {0}")]
    Target(#[from] TargetError),
    #[error("GPU RDP rasterizer unsupported operation: {0}")]
    GpuUnsupported(String),
    #[error("GPU RDP rasterizer shader trap (status code {status_code:#x})")]
    GpuShaderTrap { status_code: u32 },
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

    fn create_z_buffer(
        &mut self,
        key: ZBufferKey,
        seed: DepthSeed<'_>,
    ) -> Result<ZBufferHandle, RdpRasterError>;

    fn submit_batch(
        &mut self,
        surface: &mut ColorDepthSurfaceHandle,
        depth: RdpBatchDepthAttachment<'_>,
        batch: &RdpDrawBatch,
    ) -> Result<BatchSubmitFences, RdpRasterError>;

    fn readback_surface(
        &mut self,
        surface: &ColorDepthSurfaceHandle,
        fence: ReadbackFence,
    ) -> Result<SurfaceReadback, RdpRasterError>;

    fn readback_z_buffer(
        &mut self,
        z_buffer: &ZBufferHandle,
        fence: ZBufferReadbackFence,
    ) -> Result<ZBufferReadback, RdpRasterError>;

    fn release_surface(&mut self, surface: ColorDepthSurfaceHandle) -> Result<(), RdpRasterError>;

    fn release_z_buffer(&mut self, z_buffer: ZBufferHandle) -> Result<(), RdpRasterError>;
}
