//! Tier 4 120 Hz GPU fenced scratch replay, shared checked VRAM budgets,
//! unmodified HLE reference endpoint rendering, and bit-exact protected
//! current-HUD coverage mask compositing (Slice 1D).
//!
//! Safety invariants enforced structurally:
//! - Separate fenced [`MotionScratchSpan`] attachments — structurally disjoint
//!   from `#1235`'s `RasterCache` / `geometry_span` / `retained_span_targets`,
//!   so motion replay can NEVER mutate retained banks or reuse endpoint
//!   depth/unresolved samples.
//! - One shared checked `384 MiB` attachment budget across `#1235` retained
//!   banks + motion scratch + still-live allocations, plus a separate checked
//!   `64 MiB` auxiliary budget across compose outputs, uploads, HUD coverage
//!   masks, and status storage. Declines BEFORE allocation on any overrun.
//! - Zero `PollType::Wait` on hot paths: status ring uses nonblocking
//!   `try_acquire_slot_nonblocking`, compose pool refuses when saturated (no
//!   unpooled overflow), and GPU retirement uses `gpu_compose::Submission::retire`
//!   (`PollType::Poll` outside locks).

use std::collections::HashMap;
use std::sync::Arc;

use fn64_render::{PresentedPostViField, TriangleSource};

use crate::hle::provenance::{HleReplayOp, HleReplayPass, HleViewSample};
use crate::interpolation::cadence::RationalAlpha;
use crate::interpolation::matching::{EndpointSelection, PlannedFrameSample, PlannedPair};
use crate::interpolation::scene::{
    FrameSnapshot, InterpSkipReason, OverlayRevision, SceneEpoch, TaskSeq,
};
use crate::targets::{HostReplay, MotionScratchSpan, TrianglePipelineError};
use crate::texture_pack::TexturePackControl;
use crate::{
    PresentationComposeMode, PresentationFidelity, PresentationGeometryPrecision,
    PresentationGeometryScale, PresentationMsaa, PresentationSpriteFilter,
    TrianglePipelineRenderer, TriangleTargetExtent,
};

use super::detail;
use super::gpu_compose::{ComposePoolError, GpuComposedImage, GpuComposer, NativeComposeInput, Submission};
use super::host_draw::{
    append_solid_rect, append_triangle_draw, projected_vertex_to_raster_vertex,
};
use super::replay::{DrawTiles, Rect};

/// Shared attachment VRAM cap across `#1235` retained banks, motion scratch
/// attachments, and still-live allocations (`384 MiB`, §4).
pub(crate) const MAX_SHARED_ATTACHMENT_BYTES: u64 = 384 * 1024 * 1024;

/// Separate auxiliary VRAM cap across incremental compose outputs, uploads,
/// HUD coverage masks, and status storage (`64 MiB`, §4).
pub(crate) const MAX_MOTION_AUX_BYTES: u64 = 64 * 1024 * 1024;

/// Checked attachment byte cost per #1235 (`W * H * 8` at 1× MSAA Off, or
/// `W * H * 40` at 4× MSAA for 1 resolved + 4 unresolved RGBA8+Depth32F samples).
pub(crate) fn checked_attachment_bytes(
    extent: TriangleTargetExtent,
    msaa: PresentationMsaa,
) -> Option<u64> {
    let bpp: u64 = match msaa {
        PresentationMsaa::Off => 8,
        PresentationMsaa::X4 => 40,
    };
    u64::from(extent.width)
        .checked_mul(u64::from(extent.height))?
        .checked_mul(bpp)
}

/// Checked single-sample RGBA8+Depth32F mask scratch byte cost (`W * H * 8`).
pub(crate) fn checked_hud_mask_aux_bytes(extent: TriangleTargetExtent) -> Option<u64> {
    u64::from(extent.width)
        .checked_mul(u64::from(extent.height))?
        .checked_mul(8)
}

/// Typed host slot identity checked on enqueue, start, completion, and take (§2.1 #6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MotionSlotKey {
    pub epoch: SceneEpoch,
    pub prev_seq: TaskSeq,
    pub curr_seq: TaskSeq,
    pub overlay_rev: OverlayRevision,
    pub deadline_index: u64,
}

/// Snapshot of live and high-water VRAM accounting across attachments and aux.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VramBudgetSnapshot {
    pub attachment_cap_bytes: u64,
    pub aux_cap_bytes: u64,
    pub retained_bank_bytes: u64,
    pub scratch_attachment_bytes: u64,
    pub live_aux_bytes: u64,
    pub high_water_attachment_bytes: u64,
    pub high_water_aux_bytes: u64,
}

/// Shared checked VRAM budget enforcing the `384 MiB` attachment cap and
/// `64 MiB` auxiliary cap before every allocation.
#[derive(Clone, Debug)]
pub(crate) struct SharedVramBudget {
    attachment_cap_bytes: u64,
    aux_cap_bytes: u64,
    retained_bank_bytes: u64,
    scratch_attachment_bytes: u64,
    live_aux_bytes: u64,
    high_water_attachment_bytes: u64,
    high_water_aux_bytes: u64,
}

impl Default for SharedVramBudget {
    fn default() -> Self {
        Self::new(MAX_SHARED_ATTACHMENT_BYTES, MAX_MOTION_AUX_BYTES)
    }
}

impl SharedVramBudget {
    pub(crate) const fn new(attachment_cap_bytes: u64, aux_cap_bytes: u64) -> Self {
        Self {
            attachment_cap_bytes,
            aux_cap_bytes,
            retained_bank_bytes: 0,
            scratch_attachment_bytes: 0,
            live_aux_bytes: 0,
            high_water_attachment_bytes: 0,
            high_water_aux_bytes: 0,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn attachment_cap_bytes(&self) -> u64 {
        self.attachment_cap_bytes
    }

    pub(crate) const fn aux_cap_bytes(&self) -> u64 {
        self.aux_cap_bytes
    }

    pub(crate) fn set_retained_bank_bytes(&mut self, bytes: u64) {
        self.retained_bank_bytes = bytes;
        self.update_high_water();
    }

    /// Checked test whether `retained + scratch + incoming <= attachment_cap`.
    pub(crate) fn check_attachment_fit(
        &self,
        retained_bank_bytes: u64,
        incoming_scratch_bytes: u64,
    ) -> Result<u64, MotionRenderRefusal> {
        let total = retained_bank_bytes
            .checked_add(incoming_scratch_bytes)
            .ok_or(MotionRenderRefusal::AttachmentBudgetExceeded {
                requested: incoming_scratch_bytes,
                retained: retained_bank_bytes,
                scratch: self.scratch_attachment_bytes,
                cap: self.attachment_cap_bytes,
            })?;
        if total > self.attachment_cap_bytes {
            return Err(MotionRenderRefusal::AttachmentBudgetExceeded {
                requested: incoming_scratch_bytes,
                retained: retained_bank_bytes,
                scratch: self.scratch_attachment_bytes,
                cap: self.attachment_cap_bytes,
            });
        }
        Ok(total)
    }

    /// Checked test whether `live_aux + incoming <= aux_cap`.
    pub(crate) fn check_aux_fit(
        &self,
        current_aux_bytes: u64,
        incoming_aux_bytes: u64,
    ) -> Result<u64, MotionRenderRefusal> {
        let total = current_aux_bytes
            .checked_add(incoming_aux_bytes)
            .ok_or(MotionRenderRefusal::AuxBudgetExceeded {
                requested: incoming_aux_bytes,
                live: current_aux_bytes,
                cap: self.aux_cap_bytes,
            })?;
        if total > self.aux_cap_bytes {
            return Err(MotionRenderRefusal::AuxBudgetExceeded {
                requested: incoming_aux_bytes,
                live: current_aux_bytes,
                cap: self.aux_cap_bytes,
            });
        }
        Ok(total)
    }

    pub(crate) fn set_scratch_attachment_bytes(&mut self, bytes: u64) {
        self.scratch_attachment_bytes = bytes;
        self.update_high_water();
    }

    pub(crate) fn record_live_aux_bytes(&mut self, bytes: u64) {
        self.live_aux_bytes = bytes;
        if bytes > self.high_water_aux_bytes {
            self.high_water_aux_bytes = bytes;
        }
    }

    fn update_high_water(&mut self) {
        let total = self
            .retained_bank_bytes
            .saturating_add(self.scratch_attachment_bytes);
        if total > self.high_water_attachment_bytes {
            self.high_water_attachment_bytes = total;
        }
    }

    pub(crate) const fn snapshot(&self) -> VramBudgetSnapshot {
        VramBudgetSnapshot {
            attachment_cap_bytes: self.attachment_cap_bytes,
            aux_cap_bytes: self.aux_cap_bytes,
            retained_bank_bytes: self.retained_bank_bytes,
            scratch_attachment_bytes: self.scratch_attachment_bytes,
            live_aux_bytes: self.live_aux_bytes,
            high_water_attachment_bytes: self.high_water_attachment_bytes,
            high_water_aux_bytes: self.high_water_aux_bytes,
        }
    }
}

/// Deterministic refusal codes for GPU motion scratch replay.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MotionRenderRefusal {
    AttachmentBudgetExceeded {
        requested: u64,
        retained: u64,
        scratch: u64,
        cap: u64,
    },
    AuxBudgetExceeded {
        requested: u64,
        live: u64,
        cap: u64,
    },
    ComposePoolBusy,
    StatusRingBusy,
    AdapterLimitExceeded,
    UnsupportedScaleOrMode,
    UnsafeOverlayOrMissingSeed,
    PlannerRejected(InterpSkipReason),
    EndpointUnavailable,
    StaleEpoch,
    GpuRenderFailed(String),
}

impl From<ComposePoolError> for MotionRenderRefusal {
    fn from(err: ComposePoolError) -> Self {
        match err {
            ComposePoolError::PoolBusy => Self::ComposePoolBusy,
            ComposePoolError::AuxBudgetExceeded {
                requested,
                live,
                cap,
            } => Self::AuxBudgetExceeded {
                requested,
                live,
                cap,
            },
            ComposePoolError::AdapterLimitExceeded => Self::AdapterLimitExceeded,
        }
    }
}

impl From<TrianglePipelineError> for MotionRenderRefusal {
    fn from(err: TrianglePipelineError) -> Self {
        match err {
            TrianglePipelineError::PresentationStatusRingBusy => Self::StatusRingBusy,
            other => Self::GpuRenderFailed(other.to_string()),
        }
    }
}

/// Error returned by motion scratch rendering, carrying any GPU
/// [`Submission`] that was already queued before the refusal occurred so the
/// worker ALWAYS retires submitted GPU work before reusing scratch attachments.
#[allow(dead_code)]
pub(crate) struct MotionRenderError {
    pub refusal: MotionRenderRefusal,
    pub pending_submission: Option<Submission>,
}

impl MotionRenderError {
    pub(crate) fn without_submission(refusal: MotionRenderRefusal) -> Self {
        Self {
            refusal,
            pending_submission: None,
        }
    }

    pub(crate) fn with_submission(
        refusal: MotionRenderRefusal,
        pending_submission: Option<Submission>,
    ) -> Self {
        Self {
            refusal,
            pending_submission,
        }
    }
}

impl core::fmt::Debug for MotionRenderError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MotionRenderError")
            .field("refusal", &self.refusal)
            .field("has_pending_submission", &self.pending_submission.is_some())
            .finish()
    }
}

impl From<MotionRenderRefusal> for MotionRenderError {
    fn from(refusal: MotionRenderRefusal) -> Self {
        Self::without_submission(refusal)
    }
}

impl From<ComposePoolError> for MotionRenderError {
    fn from(err: ComposePoolError) -> Self {
        Self::without_submission(err.into())
    }
}

impl From<TrianglePipelineError> for MotionRenderError {
    fn from(err: TrianglePipelineError) -> Self {
        Self::without_submission(err.into())
    }
}

/// Result of one fenced motion scratch render or endpoint selection.
#[allow(dead_code)]
pub(crate) struct MotionRenderOutcome {
    pub image: Arc<GpuComposedImage>,
    /// Present whenever GPU work was submitted; caller MUST call
    /// `submission.retire()` before reusing scratch attachments on the next job.
    pub submission: Option<Submission>,
    pub used_endpoint_shortcut: Option<EndpointSelection>,
    pub hud_mask_applied: bool,
    pub vram: VramBudgetSnapshot,
}

/// Convert an [`HleReplayPass`] into an unmodified [`HostReplay`] (pose
/// substitution bypassed) for rendering the unmodified HD reference endpoint.
#[allow(dead_code)]
pub(crate) fn build_unmodified_hle_host_replay(
    pass: &HleReplayPass,
    guest: TriangleTargetExtent,
    scale: u32,
    sprite_filter: PresentationSpriteFilter,
    fidelity: PresentationFidelity,
    max_anisotropy: u16,
) -> HostReplay {
    let mut out = HostReplay::default();
    for op in &pass.ops {
        match op {
            HleReplayOp::ColorFill {
                rect,
                rgba,
                is_full_clear,
                ..
            } => {
                if *is_full_clear && pass.clear_rgba == Some(*rgba) {
                    continue;
                }
                append_solid_rect(
                    &mut out,
                    guest,
                    scale,
                    Rect {
                        x0: rect.x0,
                        y0: rect.y0,
                        x1: rect.x1,
                        y1: rect.y1,
                    },
                    *rgba,
                    None,
                );
            }
            HleReplayOp::DepthFill {
                rect, depth_norm, ..
            } => {
                append_solid_rect(
                    &mut out,
                    guest,
                    scale,
                    Rect {
                        x0: rect.x0,
                        y0: rect.y0,
                        x1: rect.x1,
                        y1: rect.y1,
                    },
                    [0; 4],
                    Some(*depth_norm),
                );
            }
            HleReplayOp::Draw3dTriangle {
                retrieved,
                tmem,
                tiles,
                high_precision_vertices,
                ..
            }
            | HleReplayOp::DrawNon3d {
                retrieved,
                tmem,
                tiles,
                high_precision_vertices,
                ..
            } => {
                let draw_tiles = tiles.map(|t| DrawTiles {
                    table: t.table,
                    base: t.base,
                    max_level: t.max_level,
                });
                let vertices_override = if fidelity.geometry_precision
                    == PresentationGeometryPrecision::FloatVertex32BitZ
                    && retrieved.source != TriangleSource::TextureRectangle
                {
                    *high_precision_vertices
                } else {
                    None
                };
                append_triangle_draw(
                    &mut out,
                    guest,
                    scale,
                    sprite_filter,
                    fidelity,
                    max_anisotropy,
                    retrieved,
                    **tmem,
                    draw_tiles.as_ref(),
                    vertices_override,
                    None,
                );
            }
        }
    }
    out
}

/// Convert the 3D prefix of `pass` into a [`HostReplay`] with validated 3D
/// interpolated vertices substituted from `sample`, omitting the HUD suffix so
/// the 3D layer starts from a verified clean clear seed with ZERO old HUD.
pub(crate) fn build_interpolated_3d_host_replay(
    pass: &HleReplayPass,
    curr_snapshot: &FrameSnapshot,
    sample: &PlannedFrameSample,
    guest: TriangleTargetExtent,
    scale: u32,
    fidelity: PresentationFidelity,
    max_anisotropy: u16,
) -> Result<HostReplay, MotionRenderRefusal> {
    if !curr_snapshot.flags.has_clear_seed
        || pass.clear_rgba.is_none()
        || curr_snapshot.flags.has_translucent_or_mixed_order_hud
        || curr_snapshot.flags.has_cpu_overlay_patch
    {
        return Err(MotionRenderRefusal::UnsafeOverlayOrMissingSeed);
    }

    let prefix_end = pass.hud_suffix_start.unwrap_or(pass.ops.len());
    let mut sample_by_order: HashMap<u32, usize> = HashMap::with_capacity(sample.draws.len());
    for (idx, d) in sample.draws.iter().enumerate() {
        sample_by_order.insert(d.draw_order, idx);
    }

    let mut out = HostReplay::default();
    for op in &pass.ops[..prefix_end] {
        match op {
            HleReplayOp::ColorFill { is_full_clear, .. } => {
                if !*is_full_clear {
                    return Err(MotionRenderRefusal::UnsafeOverlayOrMissingSeed);
                }
            }
            HleReplayOp::DepthFill {
                rect, depth_norm, ..
            } => {
                append_solid_rect(
                    &mut out,
                    guest,
                    scale,
                    Rect {
                        x0: rect.x0,
                        y0: rect.y0,
                        x1: rect.x1,
                        y1: rect.y1,
                    },
                    [0; 4],
                    Some(*depth_norm),
                );
            }
            HleReplayOp::Draw3dTriangle {
                draw_record_index,
                local_triangle_index,
                retrieved,
                tmem,
                tiles,
                texture_scale,
                flat_rgba,
                ..
            } => {
                let record = curr_snapshot
                    .draws
                    .get(*draw_record_index)
                    .ok_or(MotionRenderRefusal::UnsafeOverlayOrMissingSeed)?;
                let &sample_idx = sample_by_order
                    .get(&record.draw_order)
                    .ok_or(MotionRenderRefusal::PlannerRejected(
                        InterpSkipReason::UnmatchedDraw,
                    ))?;
                let planned_draw = &sample.draws[sample_idx];
                let &[i0, i1, i2] = record
                    .local_triangles
                    .get(*local_triangle_index)
                    .ok_or(MotionRenderRefusal::PlannerRejected(
                        InterpSkipReason::MeshTopologyOrVertexChanged,
                    ))?;
                let idxs = [usize::from(i0), usize::from(i1), usize::from(i2)];
                let pvs = [
                    planned_draw
                        .projected_vertices
                        .get(idxs[0])
                        .ok_or(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::MeshTopologyOrVertexChanged,
                        ))?,
                    planned_draw
                        .projected_vertices
                        .get(idxs[1])
                        .ok_or(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::MeshTopologyOrVertexChanged,
                        ))?,
                    planned_draw
                        .projected_vertices
                        .get(idxs[2])
                        .ok_or(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::MeshTopologyOrVertexChanged,
                        ))?,
                ];
                let locals = [
                    record
                        .local_vertices
                        .get(idxs[0])
                        .ok_or(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::MeshTopologyOrVertexChanged,
                        ))?,
                    record
                        .local_vertices
                        .get(idxs[1])
                        .ok_or(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::MeshTopologyOrVertexChanged,
                        ))?,
                    record
                        .local_vertices
                        .get(idxs[2])
                        .ok_or(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::MeshTopologyOrVertexChanged,
                        ))?,
                ];
                let mut w_min = f64::INFINITY;
                for pv in pvs {
                    if !pv.inv_w.is_finite() || pv.inv_w <= 0.0 {
                        return Err(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::ClipWTooSmall,
                        ));
                    }
                    let w = 1.0 / pv.inv_w;
                    if !w.is_finite() || w <= 0.0 {
                        return Err(MotionRenderRefusal::PlannerRejected(
                            InterpSkipReason::ClipWTooSmall,
                        ));
                    }
                    w_min = w_min.min(w);
                }
                let rv0 = projected_vertex_to_raster_vertex(
                    pvs[0],
                    locals[0],
                    *texture_scale,
                    *flat_rgba,
                    w_min,
                )
                .ok_or(MotionRenderRefusal::PlannerRejected(
                    InterpSkipReason::NonFiniteInput,
                ))?;
                let rv1 = projected_vertex_to_raster_vertex(
                    pvs[1],
                    locals[1],
                    *texture_scale,
                    *flat_rgba,
                    w_min,
                )
                .ok_or(MotionRenderRefusal::PlannerRejected(
                    InterpSkipReason::NonFiniteInput,
                ))?;
                let rv2 = projected_vertex_to_raster_vertex(
                    pvs[2],
                    locals[2],
                    *texture_scale,
                    *flat_rgba,
                    w_min,
                )
                .ok_or(MotionRenderRefusal::PlannerRejected(
                    InterpSkipReason::NonFiniteInput,
                ))?;
                let draw_tiles = tiles.map(|t| DrawTiles {
                    table: t.table,
                    base: t.base,
                    max_level: t.max_level,
                });
                append_triangle_draw(
                    &mut out,
                    guest,
                    scale,
                    PresentationSpriteFilter::Off,
                    fidelity,
                    max_anisotropy,
                    retrieved,
                    **tmem,
                    draw_tiles.as_ref(),
                    Some([rv0, rv1, rv2]),
                    None,
                );
            }
            HleReplayOp::DrawNon3d { .. } => {
                return Err(MotionRenderRefusal::UnsafeOverlayOrMissingSeed);
            }
        }
    }
    Ok(out)
}

/// Convert the separable final opaque HUD suffix of `pass` into a solid-white
/// `[255, 255, 255, 255]` coverage mask [`HostReplay`] preserving exact
/// quarter-pixel scissors and edge geometry.
pub(crate) fn build_hud_mask_host_replay(
    pass: &HleReplayPass,
    guest: TriangleTargetExtent,
    scale: u32,
) -> Result<HostReplay, MotionRenderRefusal> {
    let mut out = HostReplay::default();
    let Some(start) = pass.hud_suffix_start else {
        return Ok(out);
    };
    for op in &pass.ops[start..] {
        match op {
            HleReplayOp::ColorFill {
                rect,
                is_hud_suffix,
                is_opaque_hud,
                ..
            } => {
                if !*is_hud_suffix || !*is_opaque_hud {
                    return Err(MotionRenderRefusal::UnsafeOverlayOrMissingSeed);
                }
                append_solid_rect(
                    &mut out,
                    guest,
                    scale,
                    Rect {
                        x0: rect.x0,
                        y0: rect.y0,
                        x1: rect.x1,
                        y1: rect.y1,
                    },
                    [255, 255, 255, 255],
                    None,
                );
            }
            HleReplayOp::DrawNon3d {
                retrieved,
                tmem,
                tiles,
                is_hud_suffix,
                is_opaque_hud,
                ..
            } => {
                if !*is_hud_suffix || !*is_opaque_hud {
                    return Err(MotionRenderRefusal::UnsafeOverlayOrMissingSeed);
                }
                let draw_tiles = tiles.map(|t| DrawTiles {
                    table: t.table,
                    base: t.base,
                    max_level: t.max_level,
                });
                append_triangle_draw(
                    &mut out,
                    guest,
                    scale,
                    PresentationSpriteFilter::Off,
                    PresentationFidelity::default(),
                    1,
                    retrieved,
                    **tmem,
                    draw_tiles.as_ref(),
                    None,
                    Some([255, 255, 255, 255]),
                );
            }
            _ => return Err(MotionRenderRefusal::UnsafeOverlayOrMissingSeed),
        }
    }
    Ok(out)
}

/// Separate fenced GPU scratch renderer for 120 Hz guarded 3D motion replay.
///
/// Owns its own [`MotionScratchSpan`] attachments (structurally disjoint from
/// `#1235`'s `RasterCache` retained banks) and enforces one shared checked
/// `384 MiB` attachment + `64 MiB` aux VRAM budget before every allocation.
pub(crate) struct MotionScratchRenderer {
    scratch_3d: Option<MotionScratchSpan>,
    scratch_hud_mask: Option<MotionScratchSpan>,
    budget: SharedVramBudget,
}

impl Default for MotionScratchRenderer {
    fn default() -> Self {
        Self::new(SharedVramBudget::default())
    }
}

impl MotionScratchRenderer {
    pub(crate) fn new(budget: SharedVramBudget) -> Self {
        Self {
            scratch_3d: None,
            scratch_hud_mask: None,
            budget,
        }
    }

    pub(crate) const fn budget(&self) -> &SharedVramBudget {
        &self.budget
    }

    #[allow(dead_code)]
    pub(crate) fn budget_mut(&mut self) -> &mut SharedVramBudget {
        &mut self.budget
    }

    pub(crate) fn release_scratch(&mut self) {
        self.scratch_3d = None;
        self.scratch_hud_mask = None;
        self.budget.set_scratch_attachment_bytes(0);
    }

    fn ensure_scratch_3d(
        &mut self,
        pipeline: &TrianglePipelineRenderer,
        extent: TriangleTargetExtent,
        msaa: PresentationMsaa,
        retained_bank_bytes: u64,
    ) -> Result<(), MotionRenderRefusal> {
        self.budget.set_retained_bank_bytes(retained_bank_bytes);
        if self
            .scratch_3d
            .as_ref()
            .is_some_and(|s| s.extent() == extent && s.msaa() == msaa)
        {
            let cost = self.scratch_3d.as_ref().map_or(0, MotionScratchSpan::byte_cost);
            self.budget.check_attachment_fit(retained_bank_bytes, cost)?;
            return Ok(());
        }
        if !pipeline.supports_geometry_replay_extent(extent) {
            return Err(MotionRenderRefusal::AdapterLimitExceeded);
        }
        let byte_cost = checked_attachment_bytes(extent, msaa)
            .ok_or(MotionRenderRefusal::AdapterLimitExceeded)?;
        // Check shared 384 MiB cap BEFORE allocating!
        self.budget
            .check_attachment_fit(retained_bank_bytes, byte_cost)?;
        // Drop old scratch first so live VRAM never spikes above budget.
        self.scratch_3d = None;
        self.budget.set_scratch_attachment_bytes(0);
        let span = pipeline.create_motion_scratch_span(extent, msaa, byte_cost)?;
        self.scratch_3d = Some(span);
        self.budget.set_scratch_attachment_bytes(byte_cost);
        Ok(())
    }

    fn ensure_scratch_hud_mask(
        &mut self,
        pipeline: &TrianglePipelineRenderer,
        composer: &GpuComposer,
        extent: TriangleTargetExtent,
        projected_pipeline_aux_bytes: u64,
    ) -> Result<(), MotionRenderRefusal> {
        if self
            .scratch_hud_mask
            .as_ref()
            .is_some_and(|s| s.extent() == extent && s.msaa() == PresentationMsaa::Off)
        {
            return Ok(());
        }
        if !pipeline.supports_geometry_replay_extent(extent) {
            return Err(MotionRenderRefusal::AdapterLimitExceeded);
        }
        let byte_cost = checked_hud_mask_aux_bytes(extent)
            .ok_or(MotionRenderRefusal::AdapterLimitExceeded)?;
        let current_aux = composer
            .aux_resident_bytes()
            .saturating_add(projected_pipeline_aux_bytes);
        self.budget.check_aux_fit(current_aux, byte_cost)?;
        self.scratch_hud_mask = None;
        let span = pipeline.create_motion_scratch_span(extent, PresentationMsaa::Off, byte_cost)?;
        self.scratch_hud_mask = Some(span);
        self.budget
            .record_live_aux_bytes(current_aux.saturating_add(byte_cost));
        Ok(())
    }

    fn current_mask_aux_bytes(&self) -> u64 {
        self.scratch_hud_mask
            .as_ref()
            .map_or(0, MotionScratchSpan::byte_cost)
    }

    /// Render one unmodified HD reference endpoint from `sample.replay_pass`
    /// (pose substitution bypassed) using separate scratch attachments and
    /// bounded Direct compose.
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(crate) fn render_unmodified_hle_endpoint(
        &mut self,
        pipeline: &mut TrianglePipelineRenderer,
        composer: &mut GpuComposer,
        sample: &HleViewSample,
        native_field: &PresentedPostViField,
        scale: PresentationGeometryScale,
        msaa: PresentationMsaa,
        visible: std::ops::Range<u32>,
        texture_pack: Option<&TexturePackControl>,
        fidelity: PresentationFidelity,
        retained_bank_bytes: u64,
        force_status_reduce: bool,
    ) -> Result<(Arc<GpuComposedImage>, Submission), MotionRenderError> {
        let Some((guest, extent)) = super::extents(sample.target_key, scale) else {
            return Err(MotionRenderError::without_submission(
                MotionRenderRefusal::UnsupportedScaleOrMode,
            ));
        };
        let scale_factor = scale.factor();
        let tables = detail::tables(
            native_field,
            sample.target_key,
            scale_factor,
            PresentationComposeMode::Direct,
        )
        .map_err(|_| MotionRenderRefusal::UnsupportedScaleOrMode)?;
        if (tables.geometry_width, tables.geometry_height) != (extent.width, extent.height) {
            return Err(MotionRenderError::without_submission(
                MotionRenderRefusal::UnsupportedScaleOrMode,
            ));
        }
        let projected_pipeline_aux = pipeline
            .projected_motion_aux_bytes(extent, msaa)
            .ok_or(MotionRenderRefusal::AdapterLimitExceeded)?;
        let base_aux = composer
            .aux_resident_bytes()
            .saturating_add(self.current_mask_aux_bytes());
        self.budget.check_aux_fit(base_aux, projected_pipeline_aux)?;
        self.ensure_scratch_3d(pipeline, extent, msaa, retained_bank_bytes)?;
        let replay = build_unmodified_hle_host_replay(
            &sample.replay_pass,
            guest,
            scale_factor,
            PresentationSpriteFilter::Off,
            fidelity,
            pipeline.max_anisotropy(),
        );
        let clear_rgba = sample.replay_pass.clear_rgba.unwrap_or([0, 0, 0, 255]);
        let clear_color = wgpu::Color {
            r: f64::from(clear_rgba[0]) / 255.0,
            g: f64::from(clear_rgba[1]) / 255.0,
            b: f64::from(clear_rgba[2]) / 255.0,
            a: f64::from(clear_rgba[3]) / 255.0,
        };
        let extra_aux = self
            .current_mask_aux_bytes()
            .saturating_add(projected_pipeline_aux);
        let prepared = composer.prepare_visible_pooled(
            NativeComposeInput::HostBytes(native_field.rgba8()),
            &tables,
            scale_factor,
            visible,
            None,
            fidelity.color_32bit,
            extra_aux,
            self.budget.aux_cap_bytes(),
        )?;
        let scratch = self
            .scratch_3d
            .as_ref()
            .expect("ensure_scratch_3d initialized scratch_3d");
        let mut submission: Option<Submission> = None;
        let raster = match pipeline.draw_motion_scratch_resident(
            scratch,
            &replay,
            clear_color,
            texture_pack,
            fidelity,
            force_status_reduce,
            |encoder, color| {
                submission = Some(composer.encode(encoder, color, &prepared));
            },
        ) {
            Ok(raster) => raster,
            Err(err) => {
                return Err(MotionRenderError::with_submission(err.into(), submission));
            }
        };
        self.budget.record_live_aux_bytes(
            composer
                .aux_resident_bytes()
                .saturating_add(self.current_mask_aux_bytes())
                .saturating_add(pipeline.motion_aux_resident_bytes()),
        );
        if let crate::targets::PresentationStatusCheck::Checked(Some(fail)) = raster.status {
            return Err(MotionRenderError::with_submission(
                MotionRenderRefusal::GpuRenderFailed(format!(
                    "TMEM status failure {} at pixel {}",
                    fail.status, fail.pixel
                )),
                submission,
            ));
        }
        let sub = submission.ok_or_else(|| {
            MotionRenderRefusal::GpuRenderFailed("missing compose submission".into())
        })?;
        Ok((prepared.output, sub))
    }

    /// Render one 120 Hz motion slot for `(prev_sample, curr_sample)` at
    /// `alpha` enforcing the exact §3 pixel contract, separate scratch
    /// attachments, shared checked VRAM budget, nonblocking status ring,
    /// bounded compose pool, and bit-exact current-HUD coverage mask copy.
    ///
    /// On any post-submit refusal (e.g. HUD mask status-ring busy or status
    /// failure after 3D submission), returns `MotionRenderError` carrying the
    /// submitted [`Submission`] so the caller ALWAYS retires GPU work before
    /// reusing scratch attachments.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_motion_slot(
        &mut self,
        pipeline: &mut TrianglePipelineRenderer,
        composer: &mut GpuComposer,
        pair: &PlannedPair,
        prev_sample: &HleViewSample,
        curr_sample: &HleViewSample,
        prev_endpoint: &Arc<GpuComposedImage>,
        curr_endpoint: &Arc<GpuComposedImage>,
        native_field: &PresentedPostViField,
        alpha: RationalAlpha,
        latest_overlay_rev: OverlayRevision,
        scale: PresentationGeometryScale,
        msaa: PresentationMsaa,
        visible: std::ops::Range<u32>,
        texture_pack: Option<&TexturePackControl>,
        fidelity: PresentationFidelity,
        retained_bank_bytes: u64,
        force_full_reconstruct: bool,
        force_status_reduce: bool,
    ) -> Result<MotionRenderOutcome, MotionRenderError> {
        self.budget.set_retained_bank_bytes(retained_bank_bytes);
        if !force_full_reconstruct {
            if alpha.is_one() {
                return Ok(MotionRenderOutcome {
                    image: Arc::clone(curr_endpoint),
                    submission: None,
                    used_endpoint_shortcut: Some(EndpointSelection::Curr),
                    hud_mask_applied: false,
                    vram: self.budget.snapshot(),
                });
            }
            if alpha.is_zero()
                && prev_sample.hud_suffix_signature == curr_sample.hud_suffix_signature
            {
                return Ok(MotionRenderOutcome {
                    image: Arc::clone(prev_endpoint),
                    submission: None,
                    used_endpoint_shortcut: Some(EndpointSelection::Prev),
                    hud_mask_applied: false,
                    vram: self.budget.snapshot(),
                });
            }
        }

        // V1 motion requires Direct compose (no NativeMean).
        let planned = if force_full_reconstruct {
            pair.evaluate_reconstructed(alpha, latest_overlay_rev)
        } else {
            pair.evaluate_at(alpha, latest_overlay_rev)
        }
        .map_err(MotionRenderRefusal::PlannerRejected)?;

        let Some((guest, extent)) = super::extents(curr_sample.target_key, scale) else {
            return Err(MotionRenderError::without_submission(
                MotionRenderRefusal::UnsupportedScaleOrMode,
            ));
        };
        let scale_factor = scale.factor();
        let tables = detail::tables(
            native_field,
            curr_sample.target_key,
            scale_factor,
            PresentationComposeMode::Direct,
        )
        .map_err(|_| MotionRenderRefusal::UnsupportedScaleOrMode)?;
        if (tables.geometry_width, tables.geometry_height) != (extent.width, extent.height) {
            return Err(MotionRenderError::without_submission(
                MotionRenderRefusal::UnsupportedScaleOrMode,
            ));
        }

        let has_hud = curr_sample.replay_pass.has_opaque_hud_suffix();
        // Guard against cross-instance `wgpu::Device` ID aliasing before
        // touching `curr_endpoint.texture()` in the protected HUD copy pass.
        if has_hud
            && (curr_endpoint.device_token() != pipeline.device_token()
                || curr_endpoint.device() != pipeline.device())
        {
            return Err(MotionRenderError::without_submission(
                MotionRenderRefusal::GpuRenderFailed(
                    "motion endpoint texture belongs to a different GPU device".to_owned(),
                ),
            ));
        }
        // V1 refuses MSAA X4 combined with a protected HUD suffix to avoid
        // per-slot 4x/1x `presentation_resources` reallocations and status
        // ring contention between the 3D and 1x HUD mask passes.
        if has_hud && msaa == PresentationMsaa::X4 {
            return Err(MotionRenderError::without_submission(
                MotionRenderRefusal::UnsupportedScaleOrMode,
            ));
        }

        let replay_3d = build_interpolated_3d_host_replay(
            &curr_sample.replay_pass,
            &curr_sample.snapshot,
            &planned,
            guest,
            scale_factor,
            fidelity,
            pipeline.max_anisotropy(),
        )?;
        let hud_mask_replay = if has_hud {
            Some(build_hud_mask_host_replay(
                &curr_sample.replay_pass,
                guest,
                scale_factor,
            )?)
        } else {
            None
        };

        let projected_pipeline_aux = pipeline
            .projected_motion_aux_bytes(extent, msaa)
            .ok_or(MotionRenderRefusal::AdapterLimitExceeded)?;

        // Check budgets BEFORE allocating any attachment or aux texture!
        let base_aux = composer
            .aux_resident_bytes()
            .saturating_add(self.current_mask_aux_bytes());
        self.budget.check_aux_fit(base_aux, projected_pipeline_aux)?;
        self.ensure_scratch_3d(pipeline, extent, msaa, retained_bank_bytes)?;
        if has_hud {
            self.ensure_scratch_hud_mask(pipeline, composer, extent, projected_pipeline_aux)?;
        }

        let clear_rgba = curr_sample.replay_pass.clear_rgba.unwrap_or([0, 0, 0, 255]);
        let clear_color = wgpu::Color {
            r: f64::from(clear_rgba[0]) / 255.0,
            g: f64::from(clear_rgba[1]) / 255.0,
            b: f64::from(clear_rgba[2]) / 255.0,
            a: f64::from(clear_rgba[3]) / 255.0,
        };

        let extra_aux = self
            .current_mask_aux_bytes()
            .saturating_add(projected_pipeline_aux);
        let prepared_3d = composer.prepare_visible_pooled(
            NativeComposeInput::HostBytes(native_field.rgba8()),
            &tables,
            scale_factor,
            visible,
            None,
            fidelity.color_32bit,
            extra_aux,
            self.budget.aux_cap_bytes(),
        )?;

        // When a protected opaque HUD suffix exists, reserve the final output
        // texture from the bounded pool UP FRONT (before submitting 3D work) so
        // pool saturation fails cleanly with zero wasted GPU submits.
        let hud_final_output = if has_hud {
            let out_w = tables
                .native_width
                .checked_mul(scale_factor)
                .ok_or(MotionRenderRefusal::AdapterLimitExceeded)?;
            let out_h = tables
                .native_height
                .checked_mul(scale_factor)
                .ok_or(MotionRenderRefusal::AdapterLimitExceeded)?;
            Some(composer.try_acquire_pooled(
                out_w,
                out_h,
                extra_aux,
                self.budget.aux_cap_bytes(),
            )?)
        } else {
            None
        };

        let scratch_3d = self
            .scratch_3d
            .as_ref()
            .expect("ensure_scratch_3d initialized scratch_3d");
        let mut sub_3d: Option<Submission> = None;
        let raster_3d = match pipeline.draw_motion_scratch_resident(
            scratch_3d,
            &replay_3d,
            clear_color,
            texture_pack,
            fidelity,
            force_status_reduce,
            |encoder, color| {
                sub_3d = Some(composer.encode(encoder, color, &prepared_3d));
            },
        ) {
            Ok(raster) => raster,
            Err(err) => {
                return Err(MotionRenderError::with_submission(err.into(), sub_3d));
            }
        };
        self.budget.record_live_aux_bytes(
            composer
                .aux_resident_bytes()
                .saturating_add(self.current_mask_aux_bytes())
                .saturating_add(pipeline.motion_aux_resident_bytes()),
        );
        if let crate::targets::PresentationStatusCheck::Checked(Some(fail)) = raster_3d.status {
            return Err(MotionRenderError::with_submission(
                MotionRenderRefusal::GpuRenderFailed(format!(
                    "TMEM status failure {} at pixel {}",
                    fail.status, fail.pixel
                )),
                sub_3d,
            ));
        }

        if let (Some(mask_replay), Some(final_output)) = (hud_mask_replay, hud_final_output) {
            let scratch_mask = self
                .scratch_hud_mask
                .as_ref()
                .expect("ensure_scratch_hud_mask initialized scratch_hud_mask");
            let mut sub_hud: Option<Submission> = None;
            let raster_mask = match pipeline.draw_motion_scratch_resident(
                scratch_mask,
                &mask_replay,
                wgpu::Color::TRANSPARENT,
                None,
                PresentationFidelity::default(),
                force_status_reduce,
                |encoder, mask_color| {
                    sub_hud = Some(composer.encode_protected_hud_copy(
                        encoder,
                        &prepared_3d,
                        mask_color,
                        curr_endpoint.texture(),
                        prepared_3d.output.texture(),
                        &final_output,
                    ));
                },
            ) {
                Ok(raster) => raster,
                Err(err) => {
                    // Always return `sub_hud.or(sub_3d)` so the already-submitted
                    // 3D pass retires before the worker runs any subsequent job!
                    return Err(MotionRenderError::with_submission(
                        err.into(),
                        sub_hud.or(sub_3d),
                    ));
                }
            };
            self.budget.record_live_aux_bytes(
                composer
                    .aux_resident_bytes()
                    .saturating_add(self.current_mask_aux_bytes())
                    .saturating_add(pipeline.motion_aux_resident_bytes()),
            );
            if let crate::targets::PresentationStatusCheck::Checked(Some(fail)) = raster_mask.status
            {
                return Err(MotionRenderError::with_submission(
                    MotionRenderRefusal::GpuRenderFailed(format!(
                        "HUD mask status failure {} at pixel {}",
                        fail.status, fail.pixel
                    )),
                    sub_hud.or(sub_3d),
                ));
            }
            // Queue ordering guarantees `sub_hud` completes strictly after `sub_3d`.
            return Ok(MotionRenderOutcome {
                image: final_output,
                submission: sub_hud.or(sub_3d),
                used_endpoint_shortcut: None,
                hud_mask_applied: true,
                vram: self.budget.snapshot(),
            });
        }

        Ok(MotionRenderOutcome {
            image: prepared_3d.output,
            submission: sub_3d,
            used_endpoint_shortcut: None,
            hud_mask_applied: false,
            vram: self.budget.snapshot(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interpolation::pose::ProjectedVertex;
    use crate::interpolation::scene::LocalVertex;

    #[test]
    fn shared_vram_budget_exact_1235_math_and_declines_562_5_mib_before_allocation() {
        // 320x240 @ 2x -> 640x480: 2.34375 MiB (1x) / 11.71875 MiB (4x).
        let ext_320_2x = TriangleTargetExtent {
            width: 640,
            height: 480,
        };
        assert_eq!(
            checked_attachment_bytes(ext_320_2x, PresentationMsaa::Off),
            Some(2_457_600)
        );
        assert_eq!(
            checked_attachment_bytes(ext_320_2x, PresentationMsaa::X4),
            Some(12_288_000)
        );

        // 320x240 @ 4x -> 1280x960: 9.375 MiB (1x) / 46.875 MiB (4x).
        let ext_320_4x = TriangleTargetExtent {
            width: 1280,
            height: 960,
        };
        assert_eq!(
            checked_attachment_bytes(ext_320_4x, PresentationMsaa::Off),
            Some(9_830_400)
        );
        assert_eq!(
            checked_attachment_bytes(ext_320_4x, PresentationMsaa::X4),
            Some(49_152_000)
        );

        // 640x480 @ 4x -> 2560x1920: 187.5 MiB each; 2 retained banks = 375 MiB,
        // adding a 3rd 4x multisampled scratch target totals 562.5 MiB > 384 MiB
        // and MUST decline BEFORE allocation!
        let ext_640_4x = TriangleTargetExtent {
            width: 2560,
            height: 1920,
        };
        let one_4x = checked_attachment_bytes(ext_640_4x, PresentationMsaa::X4).unwrap();
        assert_eq!(one_4x, 196_608_000);
        let budget = SharedVramBudget::default();
        assert_eq!(budget.attachment_cap_bytes(), 384 * 1024 * 1024);
        assert!(budget.check_attachment_fit(one_4x, one_4x).is_ok());
        assert_eq!(
            budget.check_attachment_fit(one_4x * 2, one_4x),
            Err(MotionRenderRefusal::AttachmentBudgetExceeded {
                requested: one_4x,
                retained: one_4x * 2,
                scratch: 0,
                cap: MAX_SHARED_ATTACHMENT_BYTES,
            })
        );
    }

    #[test]
    fn shared_vram_budget_enforces_64_mib_aux_cap_before_allocation() {
        let mut budget = SharedVramBudget::default();
        assert_eq!(budget.aux_cap_bytes(), 64 * 1024 * 1024);
        let half = 32 * 1024 * 1024;
        assert!(budget.check_aux_fit(half, half).is_ok());
        budget.record_live_aux_bytes(half + 1);
        assert_eq!(
            budget.check_aux_fit(half + 1, half),
            Err(MotionRenderRefusal::AuxBudgetExceeded {
                requested: half,
                live: half + 1,
                cap: MAX_MOTION_AUX_BYTES,
            })
        );
        assert_eq!(budget.snapshot().high_water_aux_bytes, half + 1);
    }

    #[test]
    fn projected_vertex_to_raster_vertex_matches_gbi_conventions_and_rejects_bad_inputs() {
        let pv = ProjectedVertex {
            clip: [0.0, 0.0, 0.0, 4.0],
            ndc: [0.0, 0.0, 0.0],
            screen_x: 160.125,
            screen_y: 120.375,
            screen_z: 16352.0,
            normalized_z: 0.5,
            inv_w: 0.25,
        };
        let local = LocalVertex {
            position: [0, 0, 0],
            st: [512, 1024],
            rgba_or_normal: [255, 128, 0, 255],
        };
        let rv = projected_vertex_to_raster_vertex(&pv, &local, [1.0, 0.5], None, 2.0)
            .expect("valid projected vertex converts");
        // Must NOT snap screen_x (160.125 stays 160.125!).
        assert_eq!(rv.position[0], 160.125);
        assert_eq!(rv.position[1], 120.375);
        // Depth normalized via raw_dpc's 1/32768 scale.
        assert!((rv.position[2] - (16352.0 / 32768.0)).abs() <= 1e-6);
        // Projective w = (1 / 0.25) / 2.0 = 2.0.
        assert!((rv.position[3] - 2.0).abs() <= 1e-6);
        assert_eq!(rv.uv, [512.0, 512.0]);
        assert!((rv.color[0] - 1.0).abs() <= 1e-6);
        assert!((rv.color[1] - (128.0 / 255.0)).abs() <= 1e-6);

        // Flat shade overrides vertex color cleanly.
        let flat = projected_vertex_to_raster_vertex(
            &pv,
            &local,
            [1.0, 1.0],
            Some([0.25, 0.5, 0.75, 1.0]),
            4.0,
        )
        .unwrap();
        assert_eq!(flat.color, [0.25, 0.5, 0.75, 1.0]);

        // Rejects non-finite and non-positive inv_w.
        let mut bad = pv;
        bad.inv_w = 0.0;
        assert!(projected_vertex_to_raster_vertex(&bad, &local, [1.0, 1.0], None, 1.0).is_none());
        bad.inv_w = 0.25;
        bad.screen_x = f64::NAN;
        assert!(projected_vertex_to_raster_vertex(&bad, &local, [1.0, 1.0], None, 1.0).is_none());
    }
}
