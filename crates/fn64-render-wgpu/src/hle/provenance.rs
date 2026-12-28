//! Opt-in, strictly bounded HLE 3D transform provenance capture and exact
//! RDP-word batch joiner (Tier 4 120 Hz Slice 1B).
//!
//! Strictly Presentation-scoped:
//! - When disabled (`observer: None`), pure GBI lowering performs zero
//!   provenance allocations, zero second RDRAM reads, and zero extra work.
//! - Never enters guest packets, journals, `SimulationStateDigest`, or save
//!   states.
//! - Exhausting any V1 cap (`1` view, `4,096` source triangles, `8,192` loaded
//!   vertices, `1,024` matrix records, `8 MiB` owned metadata) latches
//!   `capture_limit_latched` for presentation while ordinary HLE execution
//!   continues unchanged.
//! - Atomic publication: `PendingHlePass` is only published after full HLE
//!   execution and commit succeed; any fallback, failure, or raw/LLE write
//!   invalidates overlapping target associations even when visible bytes match.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use fn64_render::{NeutralTriangleVertex, RectViewportPixels, TriangleSource};
use fn64_render_ir::{Mat4, PhysicalAddress, PhysicalRange, Vec4};

use crate::combiner::CombineParams;
#[cfg(test)]
use crate::interpolation::scene::MotionGuardPolicy;
use crate::interpolation::scene::{
    CameraKey, CapturedDrawRecord, DepthRegime, DrawSurfaceFlags, DrawTransformId, FieldParity,
    FramePassFlags, FrameSnapshot, LocalVertex, MatrixStackRole,
    OverlayRevision, ProjectionKind, RawS15_16Matrix, RetraceOrdinal, SceneEpoch, ScissorRect,
    TaskSeq, TransformFactorization, TriangleWinding, ViewId, ViewportBounds,
};
use crate::interpolation::{SceneTransformPipeline, VertexChurnPercent, ViStandard, ViSwapCount};
use crate::raw_dpc::{
    decode_triangle_vertices, texture_rectangle_vertices, RawTextureRectangle, RawTriangle,
    RetrievedTriangleDraw,
};
use crate::state::{
    Color4, CycleType, FillColor, OtherMode, PrimColor, RdpState,
};
use crate::targets::rdp_raster::{RdpDrawCommand, ZBufferKey};
use crate::targets::{ColorTargetFormat, ColorTargetKey, RdpScissorRect};
use crate::tmem::{
    project_tmem, HlePhysicalTmemShadow, TileBindingParams, TileIndex, TmemGpuProjection,
};
use crate::{CombinerConstantRegisters, FillRectangle, ImageFormat, PixelSize};

use super::gbi::{
    ClipRatioState, MatrixLoadMode, MatrixPushPolicy, MatrixStackTarget,
};
use super::{KnownGraphicsUcode, UcodeDigest};

/// V1 strict provenance caps matching Guard Policy v1 (§2.1 #6).
#[cfg_attr(not(test), allow(dead_code))]
pub const PROVENANCE_MAX_VIEWS: usize = 1;
pub const PROVENANCE_MAX_TRIANGLES: usize = 4_096;
pub const PROVENANCE_MAX_VERTICES: usize = 8_192;
pub const PROVENANCE_MAX_MATRICES: usize = 1_024;
pub const PROVENANCE_MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
pub const PROVENANCE_MAX_RETAINED_SAMPLES_PER_VIEW: usize = 2;

/// Compact handle referencing one recorded matrix operation in a task.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct MatrixHandle(pub u32);

/// Unique identity minted on every `G_VTX` slot load within a task so later
/// slot overwrites never alias or clobber earlier frozen snapshots.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct VertexRef {
    pub task_seq: TaskSeq,
    pub slot: u8,
    pub load_generation: u32,
}

/// Recorded `G_MTX` operation with exact raw S15.16 bits and one-time
/// transposed column-vector `fn64_render_ir::Mat4`.
#[derive(Clone, Debug, PartialEq)]
pub struct MatrixRecord {
    pub handle: MatrixHandle,
    pub parent_handle: Option<MatrixHandle>,
    pub target: MatrixStackTarget,
    pub load_mode: MatrixLoadMode,
    pub push_policy: MatrixPushPolicy,
    pub stack_depth: u8,
    pub raw_s15_16: RawS15_16Matrix,
    pub column_mat4: Mat4,
    pub resolved_addr: PhysicalAddress,
    pub call_site_hash: u64,
}

/// Frozen by-value vertex snapshot minted at `G_VTX` load time.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedVertexSnapshot {
    pub vref: VertexRef,
    pub local: LocalVertex,
    pub mv_handle: MatrixHandle,
    pub proj_handle: MatrixHandle,
    pub factorization: TransformFactorization,
    pub stack_role: MatrixStackRole,
    pub parent_id: Option<u64>,
    pub raw_matrix_bits: Option<RawS15_16Matrix>,
    pub camera_view: Option<Mat4>,
    pub camera_projection: Mat4,
    pub viewport: ViewportBounds,
    pub lighting: bool,
    pub fog: bool,
    pub texture_enabled: bool,
    pub in_frustum: bool,
    pub has_unproven_overwrite: bool,
}

/// Exact half-open `u32` word range in `LoweredDisplayList::rdp_words()`
/// emitted for one source primitive (plus fan index when clipped).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct EmittedWordRange {
    pub word_start: usize,
    pub word_end: usize,
    pub fan_index: u16,
}

/// One GBI source triangle captured before clipping (`G_TRI1`/`G_TRI2`/`G_QUAD`).
#[derive(Clone, Debug, PartialEq)]
pub struct SourcePrimitiveRecord {
    pub primitive_index: u32,
    pub call_site_hash: u64,
    pub vertex_refs: [VertexRef; 3],
    pub vertex_snapshot_indices: [usize; 3],
    pub provoking_vertex: u8,
    pub cull_front: bool,
    pub cull_back: bool,
    pub shade: bool,
    pub smooth_shading: bool,
    pub zbuffer: bool,
    pub textured: bool,
    pub texture_scale: [f32; 2],
    pub was_clipped: bool,
    pub was_culled_or_empty: bool,
    pub has_mixed_matrix_vertices: bool,
    pub emitted_ranges: Vec<EmittedWordRange>,
}

/// Provenance captured during pure GBI lowering, before RDP batching.
#[derive(Clone, Debug, PartialEq)]
pub struct LoweredProvenance {
    pub task_seq: TaskSeq,
    pub ucode: KnownGraphicsUcode,
    pub ucode_digest: UcodeDigest,
    pub viewport: Option<ViewportBounds>,
    pub clip_ratio: ClipRatioState,
    pub matrices: Vec<MatrixRecord>,
    pub vertex_snapshots: Vec<LoadedVertexSnapshot>,
    pub primitives: Vec<SourcePrimitiveRecord>,
    pub capture_limit_latched: bool,
    pub estimated_bytes: usize,
}

impl LoweredProvenance {
    pub fn emitted_range_count(&self) -> usize {
        self.primitives.iter().map(|p| p.emitted_ranges.len()).sum()
    }
}

#[derive(Clone, Copy, Debug)]
enum ProjStackState {
    Identity {
        handle: MatrixHandle,
    },
    Pure {
        handle: MatrixHandle,
        mat: Mat4,
        kind: ProjectionKind,
    },
    /// Perspective projection multiplied by a single rigid view matrix on the
    /// projection stack (`P * V` in column-vector order).
    PerspectiveWithView {
        handle: MatrixHandle,
        projection: Mat4,
        view: Mat4,
    },
    Opaque {
        handle: MatrixHandle,
        mat: Mat4,
    },
}

impl ProjStackState {
    fn handle(self) -> MatrixHandle {
        match self {
            Self::Identity { handle }
            | Self::Pure { handle, .. }
            | Self::PerspectiveWithView { handle, .. }
            | Self::Opaque { handle, .. } => handle,
        }
    }

    fn effective_projection(self) -> Mat4 {
        match self {
            Self::Identity { .. } => mat4_identity(),
            Self::Pure { mat, .. } => mat,
            Self::PerspectiveWithView { projection, .. } => projection,
            Self::Opaque { mat, .. } => mat,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum MvLineage {
    Identity,
    /// Single matrix loaded onto the root MV slot (either a shared camera view
    /// if followed by `Mul` pushes, or a combined eye-space MV if drawn directly).
    RootLoad {
        mat: Mat4,
        raw: RawS15_16Matrix,
    },
    /// One rigid model matrix multiplied onto a `RootLoad` camera view.
    ModelOnView {
        view: Mat4,
        model: Mat4,
        raw: RawS15_16Matrix,
    },
    /// Multi-level hierarchy (`depth >= 2` model multiplies on top of view);
    /// records `parent_id` so V1 Guard Policy rejects articulated bones cleanly.
    ChildOnModel {
        view: Mat4,
        model: Mat4,
        parent_id: u64,
        raw: RawS15_16Matrix,
    },
    /// Non-root load (e.g., overwriting an existing nested stack slot without
    /// clear view ancestry) or opaque chain.
    Opaque {
        raw: RawS15_16Matrix,
    },
}

#[derive(Clone, Copy, Debug)]
struct MvStackEntry {
    handle: MatrixHandle,
    combined_mv: Mat4,
    lineage: MvLineage,
}

/// Bounded optional observer wired into pure GBI lowering (`hle/mod.rs` +
/// `hle/gbi.rs`). Zero cost when `Option<&mut HleProvenanceObserver>` is `None`.
#[derive(Debug)]
pub(crate) struct HleProvenanceObserver {
    task_seq: TaskSeq,
    ucode: KnownGraphicsUcode,
    ucode_digest: UcodeDigest,
    dl_base_pc: u32,
    dl_call_hash_stack: Vec<u64>,
    current_dl_path_hash: u64,
    current_call_site_hash: u64,
    dl_local_cmd_index: u32,
    viewport: Option<ViewportBounds>,
    clip_ratio: ClipRatioState,
    matrices: Vec<MatrixRecord>,
    next_matrix_handle: u32,
    proj_state: ProjStackState,
    mv_stack: Vec<MvStackEntry>,
    vertex_snapshots: Vec<LoadedVertexSnapshot>,
    active_slot_snapshots: [Option<usize>; 32],
    slot_generations: [u32; 32],
    primitives: Vec<SourcePrimitiveRecord>,
    capture_limit_latched: bool,
    estimated_bytes: usize,
    max_triangles: usize,
    max_vertices: usize,
    max_matrices: usize,
    max_metadata_bytes: usize,
}

impl HleProvenanceObserver {
    pub(crate) fn new(
        task_seq: TaskSeq,
        ucode: KnownGraphicsUcode,
        ucode_digest: UcodeDigest,
        dl_base_pc: u32,
    ) -> Self {
        Self::with_caps(
            task_seq,
            ucode,
            ucode_digest,
            dl_base_pc,
            PROVENANCE_MAX_TRIANGLES,
            PROVENANCE_MAX_VERTICES,
            PROVENANCE_MAX_MATRICES,
            PROVENANCE_MAX_METADATA_BYTES,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_caps(
        task_seq: TaskSeq,
        ucode: KnownGraphicsUcode,
        ucode_digest: UcodeDigest,
        dl_base_pc: u32,
        max_triangles: usize,
        max_vertices: usize,
        max_matrices: usize,
        max_metadata_bytes: usize,
    ) -> Self {
        Self {
            task_seq,
            ucode,
            ucode_digest,
            dl_base_pc,
            dl_call_hash_stack: Vec::new(),
            current_dl_path_hash: 0xcbf2_9ce4_8422_2325u64,
            current_call_site_hash: 0xcbf2_9ce4_8422_2325u64,
            dl_local_cmd_index: 0,
            viewport: None,
            clip_ratio: ClipRatioState::default(),
            matrices: Vec::new(),
            next_matrix_handle: 1,
            proj_state: ProjStackState::Identity {
                handle: MatrixHandle(0),
            },
            mv_stack: vec![MvStackEntry {
                handle: MatrixHandle(0),
                combined_mv: mat4_identity(),
                lineage: MvLineage::Identity,
            }],
            vertex_snapshots: Vec::new(),
            active_slot_snapshots: [None; 32],
            slot_generations: [0; 32],
            primitives: Vec::new(),
            capture_limit_latched: false,
            estimated_bytes: core::mem::size_of::<LoweredProvenance>(),
            max_triangles,
            max_vertices,
            max_matrices,
            max_metadata_bytes,
        }
    }

    fn try_charge_bytes(&mut self, bytes: usize) -> bool {
        if self.capture_limit_latched {
            return false;
        }
        match self.estimated_bytes.checked_add(bytes) {
            Some(next) if next <= self.max_metadata_bytes => {
                self.estimated_bytes = next;
                true
            }
            _ => {
                self.capture_limit_latched = true;
                false
            }
        }
    }

    pub(crate) fn on_command_site(&mut self, pc: u32, opcode: u8) {
        self.dl_local_cmd_index = self.dl_local_cmd_index.wrapping_add(1);
        // Normalize PC relative to dl_base_pc when in the root display list,
        // and mix with the DL call-stack path hash so nested DL call sites are
        // uniquely identified without depending on absolute RDRAM relocation.
        let rel = pc.wrapping_sub(self.dl_base_pc);
        let mut h = self.current_dl_path_hash;
        h = fnv1a_bytes(h, &rel.to_le_bytes());
        h = fnv1a_bytes(h, &[opcode]);
        self.current_call_site_hash = h;
    }

    pub(crate) fn on_dl_call(&mut self, push: bool, call_site_pc: u32, _target_pc: u32) {
        if push {
            self.dl_call_hash_stack.push(self.current_dl_path_hash);
            let rel = call_site_pc.wrapping_sub(self.dl_base_pc);
            self.current_dl_path_hash = fnv1a_bytes(self.current_dl_path_hash, &rel.to_le_bytes());
        } else {
            self.current_dl_path_hash =
                fnv1a_bytes(self.current_dl_path_hash, &self.dl_local_cmd_index.to_le_bytes());
        }
    }

    pub(crate) fn on_dl_return(&mut self) {
        if let Some(prev) = self.dl_call_hash_stack.pop() {
            self.current_dl_path_hash = prev;
        }
    }

    pub(crate) fn on_clip_ratio(&mut self, ratio: ClipRatioState) {
        self.clip_ratio = ratio;
    }

    pub(crate) fn on_viewport(&mut self, vp: ViewportBounds) {
        self.viewport = Some(vp);
    }

    pub(crate) fn on_matrix(
        &mut self,
        target: MatrixStackTarget,
        load_mode: MatrixLoadMode,
        push_policy: MatrixPushPolicy,
        resolved_addr: PhysicalAddress,
        raw_s15_16: RawS15_16Matrix,
    ) {
        // Transpose ONCE at the observer boundary from N64 row-vector S15.16
        // into `fn64_render_ir::Mat4` column-vector layout.
        let col_mat = raw_s15_16.to_column_mat4();
        let handle = MatrixHandle(self.next_matrix_handle);
        self.next_matrix_handle = self.next_matrix_handle.wrapping_add(1);

        let parent_handle = match target {
            MatrixStackTarget::Projection => Some(self.proj_state.handle()),
            MatrixStackTarget::ModelView => self.mv_stack.last().map(|e| e.handle),
        };

        // Always update stack tracking so vertex/draw lineage stays exact even
        // if the matrix history vector hits its cap.
        let stack_depth = match target {
            MatrixStackTarget::Projection => {
                self.proj_state = match (load_mode, self.proj_state) {
                    (MatrixLoadMode::Load, _) => {
                        let kind = classify_projection_kind(col_mat);
                        ProjStackState::Pure {
                            handle,
                            mat: col_mat,
                            kind,
                        }
                    }
                    (
                        MatrixLoadMode::Multiply,
                        ProjStackState::Pure {
                            mat: proj,
                            kind: ProjectionKind::Perspective,
                            ..
                        },
                    ) if is_affine_bottom_row(col_mat) => ProjStackState::PerspectiveWithView {
                        handle,
                        projection: proj,
                        view: col_mat,
                    },
                    (MatrixLoadMode::Multiply, prev) => {
                        // In N64 row-vector: `proj_new = mtx * proj_old`,
                        // transposed column-vector: `proj_new_col = proj_old_col * mtx_col`.
                        let prev_eff = match prev {
                            ProjStackState::PerspectiveWithView {
                                projection, view, ..
                            } => mat4_mul_ir(projection, view),
                            other => other.effective_projection(),
                        };
                        ProjStackState::Opaque {
                            handle,
                            mat: mat4_mul_ir(prev_eff, col_mat),
                        }
                    }
                };
                0u8
            }
            MatrixStackTarget::ModelView => {
                let current = self.mv_stack.last().copied().unwrap_or(MvStackEntry {
                    handle: MatrixHandle(0),
                    combined_mv: mat4_identity(),
                    lineage: MvLineage::Identity,
                });
                let next_depth = match push_policy {
                    MatrixPushPolicy::Push => self.mv_stack.len(),
                    MatrixPushPolicy::NoPush => self.mv_stack.len().saturating_sub(1),
                };
                let (combined_mv, lineage) = match load_mode {
                    MatrixLoadMode::Load => {
                        let lin = if next_depth == 0 {
                            MvLineage::RootLoad {
                                mat: col_mat,
                                raw: raw_s15_16,
                            }
                        } else {
                            MvLineage::Opaque { raw: raw_s15_16 }
                        };
                        (col_mat, lin)
                    }
                    MatrixLoadMode::Multiply => {
                        // N64 row-vector `next = mtx * current` transposes to
                        // column-vector `next_col = current_col * mtx_col`.
                        let combined = mat4_mul_ir(current.combined_mv, col_mat);
                        let lin = match current.lineage {
                            MvLineage::Identity => MvLineage::RootLoad {
                                mat: col_mat,
                                raw: raw_s15_16,
                            },
                            MvLineage::RootLoad { mat: view, .. } => MvLineage::ModelOnView {
                                view,
                                model: col_mat,
                                raw: raw_s15_16,
                            },
                            MvLineage::ModelOnView {
                                view,
                                model: prev_model,
                                ..
                            } => MvLineage::ChildOnModel {
                                view,
                                model: mat4_mul_ir(prev_model, col_mat),
                                parent_id: u64::from(current.handle.0),
                                raw: raw_s15_16,
                            },
                            MvLineage::ChildOnModel {
                                view,
                                model: prev_model,
                                ..
                            } => MvLineage::ChildOnModel {
                                view,
                                model: mat4_mul_ir(prev_model, col_mat),
                                parent_id: u64::from(current.handle.0),
                                raw: raw_s15_16,
                            },
                            MvLineage::Opaque { .. } => MvLineage::Opaque { raw: raw_s15_16 },
                        };
                        (combined, lin)
                    }
                };
                let entry = MvStackEntry {
                    handle,
                    combined_mv,
                    lineage,
                };
                match push_policy {
                    MatrixPushPolicy::Push => self.mv_stack.push(entry),
                    MatrixPushPolicy::NoPush => {
                        if let Some(last) = self.mv_stack.last_mut() {
                            *last = entry;
                        } else {
                            self.mv_stack.push(entry);
                        }
                    }
                }
                self.mv_stack.len().saturating_sub(1).min(u8::MAX as usize) as u8
            }
        };

        if self.capture_limit_latched {
            return;
        }
        if self.matrices.len() >= self.max_matrices
            || !self.try_charge_bytes(core::mem::size_of::<MatrixRecord>())
        {
            self.capture_limit_latched = true;
            return;
        }
        self.matrices.push(MatrixRecord {
            handle,
            parent_handle,
            target,
            load_mode,
            push_policy,
            stack_depth,
            raw_s15_16,
            column_mat4: col_mat,
            resolved_addr,
            call_site_hash: self.current_call_site_hash,
        });
    }

    pub(crate) fn on_pop_matrix(&mut self, count: u32) {
        let count = count as usize;
        if count < self.mv_stack.len() {
            self.mv_stack.truncate(self.mv_stack.len() - count);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_vertex_load(
        &mut self,
        slot: usize,
        local: LocalVertex,
        lighting: bool,
        fog: bool,
        texture_enabled: bool,
        in_frustum: bool,
    ) {
        if slot >= self.active_slot_snapshots.len() {
            return;
        }
        self.slot_generations[slot] = self.slot_generations[slot].wrapping_add(1);
        let load_generation = self.slot_generations[slot];
        if self.capture_limit_latched {
            self.active_slot_snapshots[slot] = None;
            return;
        }
        if self.vertex_snapshots.len() >= self.max_vertices
            || !self.try_charge_bytes(core::mem::size_of::<LoadedVertexSnapshot>())
        {
            self.capture_limit_latched = true;
            self.active_slot_snapshots[slot] = None;
            return;
        }
        let mv = self.mv_stack.last().copied().unwrap_or(MvStackEntry {
            handle: MatrixHandle(0),
            combined_mv: mat4_identity(),
            lineage: MvLineage::Identity,
        });
        let proj_mat = self.proj_state.effective_projection();
        let (factorization, stack_role, parent_id, raw_matrix_bits, camera_view) =
            self.classify_current_transform(mv);
        let viewport = self.viewport.unwrap_or(ViewportBounds {
            sx_q2: 0,
            sy_q2: 0,
            sz: 0,
            tx_q2: 0,
            ty_q2: 0,
            tz: 0,
        });
        let idx = self.vertex_snapshots.len();
        self.vertex_snapshots.push(LoadedVertexSnapshot {
            vref: VertexRef {
                task_seq: self.task_seq,
                slot: slot as u8,
                load_generation,
            },
            local,
            mv_handle: mv.handle,
            proj_handle: self.proj_state.handle(),
            factorization,
            stack_role,
            parent_id,
            raw_matrix_bits,
            camera_view,
            camera_projection: proj_mat,
            viewport,
            lighting,
            fog,
            texture_enabled,
            in_frustum,
            has_unproven_overwrite: false,
        });
        self.active_slot_snapshots[slot] = Some(idx);
    }

    fn classify_current_transform(
        &self,
        mv: MvStackEntry,
    ) -> (
        TransformFactorization,
        MatrixStackRole,
        Option<u64>,
        Option<RawS15_16Matrix>,
        Option<Mat4>,
    ) {
        match self.proj_state {
            ProjStackState::Pure {
                mat: proj,
                kind: ProjectionKind::Perspective,
                ..
            } => match mv.lineage {
                MvLineage::ModelOnView {
                    view, model, raw, ..
                } => {
                    let captured_mvp = mat4_mul_ir(proj, mv.combined_mv);
                    (
                        TransformFactorization::Separated {
                            projection: proj,
                            view,
                            model,
                            captured_mvp: Some(captured_mvp),
                        },
                        MatrixStackRole::ModelFromView,
                        None,
                        Some(raw),
                        Some(view),
                    )
                }
                MvLineage::ChildOnModel {
                    view,
                    model,
                    parent_id,
                    raw,
                } => {
                    let captured_mvp = mat4_mul_ir(proj, mv.combined_mv);
                    (
                        TransformFactorization::Separated {
                            projection: proj,
                            view,
                            model,
                            captured_mvp: Some(captured_mvp),
                        },
                        MatrixStackRole::ModelFromView,
                        Some(parent_id),
                        Some(raw),
                        Some(view),
                    )
                }
                MvLineage::RootLoad { mat, raw, .. } => (
                    TransformFactorization::CombinedMv {
                        projection: proj,
                        modelview: mat,
                    },
                    MatrixStackRole::CombinedModelView,
                    None,
                    Some(raw),
                    None,
                ),
                MvLineage::Identity => (
                    TransformFactorization::CombinedMv {
                        projection: proj,
                        modelview: mat4_identity(),
                    },
                    MatrixStackRole::CombinedModelView,
                    None,
                    None,
                    None,
                ),
                MvLineage::Opaque { raw } => (
                    TransformFactorization::OpaqueProjective,
                    MatrixStackRole::Unknown,
                    None,
                    Some(raw),
                    None,
                ),
            },
            ProjStackState::PerspectiveWithView {
                projection, view, ..
            } => match mv.lineage {
                MvLineage::RootLoad { mat: model, raw, .. } => {
                    let captured_mvp =
                        mat4_mul_ir(mat4_mul_ir(projection, view), model);
                    (
                        TransformFactorization::Separated {
                            projection,
                            view,
                            model,
                            captured_mvp: Some(captured_mvp),
                        },
                        MatrixStackRole::ModelFromView,
                        None,
                        Some(raw),
                        Some(view),
                    )
                }
                MvLineage::Identity => {
                    let captured_mvp = mat4_mul_ir(projection, view);
                    (
                        TransformFactorization::Separated {
                            projection,
                            view,
                            model: mat4_identity(),
                            captured_mvp: Some(captured_mvp),
                        },
                        MatrixStackRole::CameraView,
                        None,
                        None,
                        Some(view),
                    )
                }
                MvLineage::ModelOnView { raw, .. }
                | MvLineage::ChildOnModel { raw, .. }
                | MvLineage::Opaque { raw } => (
                    TransformFactorization::OpaqueProjective,
                    MatrixStackRole::Unknown,
                    None,
                    Some(raw),
                    Some(view),
                ),
            },
            ProjStackState::Pure {
                kind: ProjectionKind::Orthographic,
                ..
            } => (
                TransformFactorization::OpaqueProjective,
                MatrixStackRole::OrthographicOverlay,
                None,
                None,
                None,
            ),
            ProjStackState::Identity { .. }
            | ProjStackState::Pure { .. }
            | ProjStackState::Opaque { .. } => (
                TransformFactorization::OpaqueProjective,
                MatrixStackRole::Unknown,
                None,
                None,
                None,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_primitive(
        &mut self,
        slots: [usize; 3],
        provoking_vertex: u8,
        cull_front: bool,
        cull_back: bool,
        shade: bool,
        smooth_shading: bool,
        zbuffer: bool,
        textured: bool,
        texture_scale: [f32; 2],
    ) -> Option<usize> {
        if self.capture_limit_latched {
            return None;
        }
        if self.primitives.len() >= self.max_triangles
            || !self.try_charge_bytes(core::mem::size_of::<SourcePrimitiveRecord>())
        {
            self.capture_limit_latched = true;
            return None;
        }
        let s0 = (*self.active_slot_snapshots.get(slots[0])?)?;
        let s1 = (*self.active_slot_snapshots.get(slots[1])?)?;
        let s2 = (*self.active_slot_snapshots.get(slots[2])?)?;
        let v0 = &self.vertex_snapshots[s0];
        let v1 = &self.vertex_snapshots[s1];
        let v2 = &self.vertex_snapshots[s2];
        let has_mixed_matrix_vertices = v0.mv_handle != v1.mv_handle
            || v0.mv_handle != v2.mv_handle
            || v0.proj_handle != v1.proj_handle
            || v0.proj_handle != v2.proj_handle;
        let prim_idx = self.primitives.len();
        self.primitives.push(SourcePrimitiveRecord {
            primitive_index: prim_idx as u32,
            call_site_hash: self.current_call_site_hash,
            vertex_refs: [v0.vref, v1.vref, v2.vref],
            vertex_snapshot_indices: [s0, s1, s2],
            provoking_vertex,
            cull_front,
            cull_back,
            shade,
            smooth_shading,
            zbuffer,
            textured,
            texture_scale,
            was_clipped: false,
            was_culled_or_empty: false,
            has_mixed_matrix_vertices,
            emitted_ranges: Vec::new(),
        });
        Some(prim_idx)
    }

    pub(crate) fn record_primitive_emitted_range(
        &mut self,
        prim_idx: usize,
        word_start: usize,
        word_end: usize,
        fan_index: u16,
    ) {
        if self.capture_limit_latched {
            return;
        }
        if !self.try_charge_bytes(core::mem::size_of::<EmittedWordRange>()) {
            return;
        }
        if let Some(prim) = self.primitives.get_mut(prim_idx) {
            prim.emitted_ranges.push(EmittedWordRange {
                word_start,
                word_end,
                fan_index,
            });
        }
    }

    pub(crate) fn finish_primitive(
        &mut self,
        prim_idx: usize,
        was_clipped: bool,
        was_culled_or_empty: bool,
    ) {
        if let Some(prim) = self.primitives.get_mut(prim_idx) {
            prim.was_clipped = was_clipped;
            prim.was_culled_or_empty = was_culled_or_empty || prim.emitted_ranges.is_empty();
        }
    }

    pub(crate) fn finish(self) -> LoweredProvenance {
        LoweredProvenance {
            task_seq: self.task_seq,
            ucode: self.ucode,
            ucode_digest: self.ucode_digest,
            viewport: self.viewport,
            clip_ratio: self.clip_ratio,
            matrices: self.matrices,
            vertex_snapshots: self.vertex_snapshots,
            primitives: self.primitives,
            capture_limit_latched: self.capture_limit_latched,
            estimated_bytes: self.estimated_bytes,
        }
    }
}

/// Guest-pixel rectangle for HLE replay clears and fills (half-open `[x0, x1) x [y0, y1)`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct HleReplayRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl HleReplayRect {
    pub const fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    pub const fn covers_extent(self, width: u32, height: u32) -> bool {
        self.x0 == 0 && self.y0 == 0 && self.x1 >= width && self.y1 >= height
    }
}

/// Tile table snapshot for an HLE replay draw (mirrors `presentation_geometry::replay::DrawTiles`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HleDrawTiles {
    pub table: [TileBindingParams; 8],
    pub base: u8,
    pub max_level: u8,
}

/// One immutable HLE replay operation preserved in exact command order so both
/// unmodified reference HD endpoints and 120 Hz interpolated scratch frames
/// execute through the same `HostReplay` infrastructure as raw DPC.
#[derive(Clone, Debug)]
pub enum HleReplayOp {
    ColorFill {
        rect: HleReplayRect,
        rgba: [u8; 4],
        is_full_clear: bool,
        is_hud_suffix: bool,
        is_opaque_hud: bool,
    },
    DepthFill {
        rect: HleReplayRect,
        depth_norm: f32,
    },
    Draw3dTriangle {
        draw_record_index: usize,
        local_triangle_index: usize,
        retrieved: RetrievedTriangleDraw,
        tmem: TmemGpuProjection,
        tiles: Option<HleDrawTiles>,
        texture_scale: [f32; 2],
        flat_rgba: Option<[f32; 4]>,
    },
    DrawNon3d {
        retrieved: RetrievedTriangleDraw,
        tmem: TmemGpuProjection,
        tiles: Option<HleDrawTiles>,
        is_hud_suffix: bool,
        is_opaque_hud: bool,
    },
}

/// Complete immutable HLE replay pass for one color target, ready for
/// unmodified HD reference endpoint rendering and 120 Hz scratch replay.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct HleReplayPass {
    pub target_key: ColorTargetKey,
    pub z_key: Option<ZBufferKey>,
    pub clear_rgba: Option<[u8; 4]>,
    pub ops: Vec<HleReplayOp>,
    pub hud_suffix_start: Option<usize>,
    pub hud_suffix_signature: u64,
    pub estimated_bytes: usize,
}

impl HleReplayPass {
    pub fn has_opaque_hud_suffix(&self) -> bool {
        self.hud_suffix_start
            .is_some_and(|start| start < self.ops.len())
    }
}

/// Real observed HLE pipeline risk flags (replacing placeholder zeros/falses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HlePipelineObservation {
    pub active_3d_matrices: u32,
    pub framebuffer_feedback: bool,
    pub correspondence_unstable: bool,
    pub cpu_skinned_churn: VertexChurnPercent,
}

impl HlePipelineObservation {
    pub fn into_scene_pipeline(self) -> SceneTransformPipeline {
        match NonZeroU32::new(self.active_3d_matrices) {
            Some(active_3d_matrices) => SceneTransformPipeline::Hle3d {
                active_3d_matrices,
                cpu_skinned_churn: self.cpu_skinned_churn,
                framebuffer_feedback: self.framebuffer_feedback,
                correspondence_unstable: self.correspondence_unstable,
            },
            None => SceneTransformPipeline::HlePure2d,
        }
    }
}

/// Private staged HLE provenance pass attached to `CommittedHleExecution` and
/// published atomically ONLY after the entire HLE commit completes.
#[derive(Clone, Debug)]
pub struct PendingHlePass {
    pub task_seq: TaskSeq,
    pub ucode: KnownGraphicsUcode,
    pub ucode_digest: UcodeDigest,
    pub target_key: ColorTargetKey,
    pub z_key: Option<ZBufferKey>,
    pub touched_ranges: Vec<PhysicalRange>,
    pub snapshot_template: FrameSnapshot,
    pub replay_pass: Arc<HleReplayPass>,
    pub pipeline_observation: HlePipelineObservation,
    pub provenance_valid: bool,
}

/// Committed HLE pass published into `CommittedViState` after full atomic HLE
/// commit, indexed by target key / physical range, write generation, and epoch.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct CommittedHlePass {
    pub task_seq: TaskSeq,
    pub epoch: SceneEpoch,
    pub write_generation: u64,
    pub ucode: KnownGraphicsUcode,
    pub ucode_digest: UcodeDigest,
    pub target_key: ColorTargetKey,
    pub z_key: Option<ZBufferKey>,
    pub touched_ranges: Vec<PhysicalRange>,
    pub committed_target_bytes: Arc<Vec<u8>>,
    pub snapshot_template: FrameSnapshot,
    pub replay_pass: Arc<HleReplayPass>,
    pub provenance_valid: bool,
}

/// Owned, frozen VI-associated presentation view sample (zero borrowed RDRAM).
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct HleViewSample {
    pub snapshot: Arc<FrameSnapshot>,
    pub replay_pass: Arc<HleReplayPass>,
    pub committed_target_bytes: Arc<Vec<u8>>,
    pub target_key: ColorTargetKey,
    pub write_generation: u64,
    pub hud_suffix_signature: u64,
    pub estimated_bytes: usize,
}

/// Bounded store of committed HLE passes and newest-two VI-associated view
/// samples inside `CommittedViState`.
#[derive(Debug, Default)]
pub struct HleProvenanceStore {
    passes: Vec<CommittedHlePass>,
    retained_samples: Vec<Arc<HleViewSample>>,
    next_write_generation: u64,
    scene_epoch: SceneEpoch,
    retrace_counter: u64,
    overlay_rev: OverlayRevision,
    last_overlay_signature: Option<u64>,
    saw_lle_or_raw_invalidation: bool,
}

impl HleProvenanceStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn scene_epoch(&self) -> SceneEpoch {
        self.scene_epoch
    }

    pub fn bump_epoch(&mut self) -> SceneEpoch {
        self.scene_epoch = SceneEpoch::new(self.scene_epoch.get().wrapping_add(1));
        self.retained_samples.clear();
        self.passes.clear();
        self.scene_epoch
    }

    #[allow(dead_code)]
    pub fn latest_overlay_rev(&self) -> OverlayRevision {
        self.overlay_rev
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn retained_samples(&self) -> &[Arc<HleViewSample>] {
        &self.retained_samples
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn committed_pass_count(&self) -> usize {
        self.passes.len()
    }

    pub fn committed_pass_for_origin(
        &self,
        origin: u32,
        row_step_matches: impl Fn(ColorTargetKey) -> bool,
    ) -> Option<&CommittedHlePass> {
        self.passes
            .iter()
            .filter(|pass| {
                let key = pass.target_key;
                key.address().get() <= origin
                    && origin < key.range().end()
                    && row_step_matches(key)
            })
            .max_by_key(|pass| (pass.write_generation, pass.target_key.address().get()))
    }

    /// Atomically publish a committed HLE pass after all RDRAM/RDP/TMEM/registry
    /// updates have completed. Invalidates overlapping older passes.
    pub fn publish_committed(
        &mut self,
        pending: PendingHlePass,
        committed_target_bytes: Arc<Vec<u8>>,
    ) -> u64 {
        for range in &pending.touched_ranges {
            self.invalidate_overlapping_range_internal(*range, false);
        }
        self.next_write_generation = self.next_write_generation.wrapping_add(1);
        let write_generation = self.next_write_generation;
        self.passes.push(CommittedHlePass {
            task_seq: pending.task_seq,
            epoch: self.scene_epoch,
            write_generation,
            ucode: pending.ucode,
            ucode_digest: pending.ucode_digest,
            target_key: pending.target_key,
            z_key: pending.z_key,
            touched_ranges: pending.touched_ranges,
            committed_target_bytes,
            snapshot_template: pending.snapshot_template,
            replay_pass: pending.replay_pass,
            provenance_valid: pending.provenance_valid,
        });
        // Keep bounded pass table (at most 4 targets).
        if self.passes.len() > 4 {
            let excess = self.passes.len() - 4;
            self.passes.drain(0..excess);
        }
        write_generation
    }

    /// Invalidate any committed HLE pass whose color or depth range overlaps
    /// `range` — even when visible RDRAM bytes happen to match (raw write or
    /// LLE handoff).
    pub fn invalidate_overlapping_range(&mut self, range: PhysicalRange) {
        self.invalidate_overlapping_range_internal(range, true);
    }

    fn invalidate_overlapping_range_internal(&mut self, range: PhysicalRange, external_write: bool) {
        let before = self.passes.len();
        self.passes.retain(|pass| {
            !pass
                .touched_ranges
                .iter()
                .any(|r| crate::targets::physical_ranges_overlap(*r, range))
        });
        if external_write && self.passes.len() != before {
            self.saw_lle_or_raw_invalidation = true;
        }
    }

    /// Record an LLE fallback or failed HLE task so stale provenance cannot
    /// bridge across an unobserved LLE/raw pass.
    pub fn record_lle_or_failure(&mut self, clear_passes: bool) {
        self.saw_lle_or_raw_invalidation = true;
        if clear_passes {
            self.passes.clear();
        }
    }

    pub fn clear(&mut self) {
        self.passes.clear();
        self.retained_samples.clear();
        self.last_overlay_signature = None;
        self.saw_lle_or_raw_invalidation = false;
    }

    /// Freeze an owned `Arc<HleViewSample>` at VI scanout, keeping at most the
    /// newest two distinct scene samples within the 8 MiB metadata cap.
    #[allow(clippy::too_many_arguments)]
    pub fn freeze_vi_sample(
        &mut self,
        pass: &CommittedHlePass,
        retrace_ordinal: Option<RetraceOrdinal>,
        emulated_timestamp_ns: u64,
        vi_swap_count: ViSwapCount,
        vi_standard: ViStandard,
        field_parity: Option<FieldParity>,
        is_interlaced_serrated: bool,
        has_cpu_overlay_patch: bool,
    ) -> Arc<HleViewSample> {
        self.retrace_counter = self.retrace_counter.wrapping_add(1);
        let ordinal = retrace_ordinal.unwrap_or_else(|| RetraceOrdinal::new(self.retrace_counter));

        let sig = pass.replay_pass.hud_suffix_signature;
        if self.last_overlay_signature != Some(sig) {
            self.overlay_rev = OverlayRevision::new(self.overlay_rev.get().wrapping_add(1));
            self.last_overlay_signature = Some(sig);
        }

        let mut snapshot = pass.snapshot_template.clone();
        snapshot.epoch = self.scene_epoch;
        snapshot.retrace_ordinal = ordinal;
        snapshot.emulated_timestamp_ns = emulated_timestamp_ns;
        snapshot.vi_swap_count = vi_swap_count;
        snapshot.vi_standard = vi_standard;
        snapshot.overlay_rev = self.overlay_rev;
        snapshot.flags.field_parity = field_parity;
        snapshot.flags.is_interlaced_serrated = is_interlaced_serrated;
        snapshot.flags.has_cpu_overlay_patch |= has_cpu_overlay_patch;
        if self.saw_lle_or_raw_invalidation {
            snapshot.flags.fallback_or_lle_occurred = true;
            self.saw_lle_or_raw_invalidation = false;
        }
        if !pass.provenance_valid {
            snapshot.flags.has_unmatched_writes = true;
        }

        let estimated_bytes = snapshot
            .estimated_metadata_bytes
            .saturating_add(pass.replay_pass.estimated_bytes);
        let sample = Arc::new(HleViewSample {
            snapshot: Arc::new(snapshot),
            replay_pass: Arc::clone(&pass.replay_pass),
            committed_target_bytes: Arc::clone(&pass.committed_target_bytes),
            target_key: pass.target_key,
            write_generation: pass.write_generation,
            hud_suffix_signature: sig,
            estimated_bytes,
        });

        // Keep the newest two distinct scene samples per admitted view,
        // respecting the 8 MiB metadata cap across retained samples.
        let is_duplicate_scene = self.retained_samples.last().is_some_and(|last| {
            last.snapshot.epoch == sample.snapshot.epoch
                && last.snapshot.has_same_canonical_3d_scene(&sample.snapshot)
        });
        if is_duplicate_scene {
            // Update the newest slot's overlay/target metadata without erasing
            // the distinct previous scene sample.
            if let Some(last) = self.retained_samples.last_mut() {
                *last = Arc::clone(&sample);
            }
        } else {
            self.retained_samples.push(Arc::clone(&sample));
            // bounded-n: PROVENANCE_MAX_RETAINED_SAMPLES_PER_VIEW = 2
            while self.retained_samples.len() > PROVENANCE_MAX_RETAINED_SAMPLES_PER_VIEW {
                self.retained_samples.remove(0); // bounded-n: <= 2 retained samples per view
            }
        }

        // Enforce aggregate 8 MiB metadata cap across retained samples.
        while self.retained_samples.len() > 1 {
            let total: usize = self
                .retained_samples
                .iter()
                .map(|s| s.estimated_bytes)
                .fold(0usize, usize::saturating_add);
            if total <= PROVENANCE_MAX_METADATA_BYTES {
                break;
            }
            self.retained_samples.remove(0); // bounded-n: <= 2 retained samples per view
        }

        sample
    }
}

/// Joiner run inside `build_hle_rdp_batches` BEFORE run coalescing to bind
/// every emitted RDP word range `(cmd_start..cmd_end)` to its exact source
/// primitive and produce a private [`PendingHlePass`].
pub(crate) struct ProvenanceBatchJoiner<'a> {
    provenance: &'a LoweredProvenance,
    /// Map `(word_start, word_end) -> (primitive_index, fan_index)`.
    range_lookup: HashMap<(usize, usize), (usize, u16)>,
    claimed_ranges: HashMap<(usize, usize), u32>,
    invalidated: bool,
    multi_view_detected: bool,
    primary_target: Option<ColorTargetKey>,
    primary_z_key: Option<ZBufferKey>,
    /// Tracks whether each Z address received a full-target clear fill before 3D draws.
    cleared_z_targets: HashMap<u32, (u16, HleReplayRect)>,
    /// Tracks whether each color address received a full-target uniform clear fill before 3D draws.
    cleared_color_targets: HashMap<u32, ([u8; 4], HleReplayRect)>,
    color_clear_rgba: Option<[u8; 4]>,
    has_clear_seed: bool,
    has_3d_draws: bool,
    saw_hud_before_3d_finished: bool,
    has_translucent_hud: bool,
    has_feedback_or_raw: bool,
    used_primitive_depth: bool,
    used_no_depth: bool,
    z_aliases_color: bool,
    z_was_freshly_cleared: bool,
    pass_clear_signature: u64,
    first_3d_scissor: Option<ScissorRect>,
    scissor_changed_during_3d: bool,
    /// Ordered replay operations on the primary color target + Z clears.
    ops: Vec<HleReplayOp>,
    /// Grouped `CapturedDrawRecord`s (indexed by `draw_record_index`).
    draw_records: Vec<CapturedDrawRecord>,
    /// Active grouping state for consecutive 3D triangles sharing matrix & material.
    active_group: Option<ActiveDrawGroup>,
    /// Indices of source primitives that were skipped as empty/scissored in batching.
    skipped_empty_primitives: usize,
    touched_ranges: Vec<PhysicalRange>,
    /// Active non-3D draw count after 3D draws (candidate HUD suffix).
    hud_suffix_start: Option<usize>,
    /// Cached projected TMEM for reuse across consecutive draws.
    cached_tmem: Option<TmemGpuProjection>,
    estimated_bytes: usize,
}

struct ActiveDrawGroup {
    draw_record_index: usize,
    mv_handle: MatrixHandle,
    proj_handle: MatrixHandle,
    call_site_hash: u64,
    material_hash: u64,
    winding: TriangleWinding,
    surface: DrawSurfaceFlags,
    /// Maps `vertex_snapshot_index -> local_vertex_index` inside `CapturedDrawRecord`.
    snapshot_to_local: HashMap<usize, u16>,
}

impl<'a> ProvenanceBatchJoiner<'a> {
    pub(crate) fn new(provenance: &'a LoweredProvenance) -> Self {
        let mut range_lookup = HashMap::with_capacity(provenance.emitted_range_count());
        let mut invalidated = provenance.capture_limit_latched;
        for (prim_idx, prim) in provenance.primitives.iter().enumerate() {
            for r in &prim.emitted_ranges {
                if range_lookup
                    .insert((r.word_start, r.word_end), (prim_idx, r.fan_index))
                    .is_some()
                {
                    // Duplicate/overlapping emitted range invalidates provenance.
                    invalidated = true;
                }
            }
        }
        Self {
            provenance,
            range_lookup,
            claimed_ranges: HashMap::new(),
            invalidated,
            multi_view_detected: false,
            primary_target: None,
            primary_z_key: None,
            cleared_z_targets: HashMap::new(),
            cleared_color_targets: HashMap::new(),
            color_clear_rgba: None,
            has_clear_seed: false,
            has_3d_draws: false,
            saw_hud_before_3d_finished: false,
            has_translucent_hud: false,
            has_feedback_or_raw: false,
            used_primitive_depth: false,
            used_no_depth: false,
            z_aliases_color: false,
            z_was_freshly_cleared: false,
            pass_clear_signature: 0xcbf2_9ce4_8422_2325u64,
            first_3d_scissor: None,
            scissor_changed_during_3d: false,
            ops: Vec::new(),
            draw_records: Vec::new(),
            active_group: None,
            skipped_empty_primitives: 0,
            touched_ranges: Vec::new(),
            hud_suffix_start: None,
            cached_tmem: None,
            estimated_bytes: provenance.estimated_bytes,
        }
    }

    pub(crate) fn invalidate_tmem_cache(&mut self) {
        self.cached_tmem = None;
    }

    pub(crate) fn note_tmem_feedback(&mut self) {
        self.has_feedback_or_raw = true;
    }

    fn current_tmem(&mut self, phys: &HlePhysicalTmemShadow) -> TmemGpuProjection {
        *self.cached_tmem.get_or_insert_with(|| project_tmem(phys))
    }

    fn record_touched_range(&mut self, range: PhysicalRange) {
        if !self.touched_ranges.contains(&range) {
            self.touched_ranges.push(range);
        }
    }

    fn ensure_primary_target(&mut self, key: ColorTargetKey) -> bool {
        self.record_touched_range(key.range());
        match self.primary_target {
            None => {
                self.primary_target = Some(key);
                true
            }
            Some(existing) if existing == key => true,
            Some(_) => {
                self.multi_view_detected = true;
                false
            }
        }
    }

    pub(crate) fn on_fill_rect(
        &mut self,
        key: ColorTargetKey,
        mode: OtherMode,
        fill_color: FillColor,
        fill: FillRectangle,
        scissor: RdpScissorRect,
        was_skipped_empty: bool,
    ) {
        self.record_touched_range(key.range());
        if was_skipped_empty {
            return;
        }
        let whole = HleReplayRect {
            x0: 0,
            y0: 0,
            x1: key.extent().width(),
            y1: key.extent().height(),
        };
        let Some(rect) = resolve_fill_rect(fill, scissor, whole) else {
            return;
        };
        let is_full = rect.covers_extent(key.extent().width(), key.extent().height());

        // A FillRectangle on a 16-bit target before any 3D draw may be a Z clear
        // (we confirm when a later 3D draw binds that address as ZImage).
        if mode.cycle_type() == CycleType::Fill && key.format() == ColorTargetFormat::Rgba16 {
            let hi = (fill_color.value() >> 16) as u16;
            let lo = fill_color.value() as u16;
            if hi == lo && is_full && !self.has_3d_draws {
                self.cleared_z_targets
                    .insert(key.address().get(), (hi, rect));
            }
        }

        // Determine if this fill targets a Z-only buffer (i.e. will not be
        // presented as the primary color target if a different color target
        // receives the 3D draws) or the active color target.
        let rgba = match uniform_fill_rgba(key.format(), fill_color) {
            Some(c) => c,
            None => {
                // Packed dual-color fill is not a clean uniform clear/HUD.
                if self.primary_target == Some(key) {
                    self.invalidated = true;
                }
                return;
            }
        };

        if !self.has_3d_draws && is_full && mode.cycle_type() == CycleType::Fill {
            // Defer locking `primary_target` until the first 3D draw so an
            // initial Z clear (in either Z-then-Color or Color-then-Z order)
            // never hijacks the color clear or primary target identity.
            self.cleared_color_targets
                .insert(key.address().get(), (rgba, rect));
            return;
        }

        // Fill after 3D draws on the primary color target -> protected HUD suffix!
        if self.has_3d_draws && self.primary_target == Some(key) {
            self.active_group = None;
            if self.hud_suffix_start.is_none() {
                self.hud_suffix_start = Some(self.ops.len());
            }
            let is_opaque = mode.cycle_type() == CycleType::Fill
                || (!mode.force_blend() && rgba[3] == 255);
            if !is_opaque {
                self.has_translucent_hud = true;
            }
            self.ops.push(HleReplayOp::ColorFill {
                rect,
                rgba,
                is_full_clear: false,
                is_hud_suffix: true,
                is_opaque_hud: is_opaque,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_raw_triangle(
        &mut self,
        cmd_start: usize,
        cmd_end: usize,
        key: ColorTargetKey,
        cmd_z_key: Option<ZBufferKey>,
        triangle: &RawTriangle,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
        was_skipped_empty: bool,
    ) {
        // Exact (cmd_start, cmd_end) range join BEFORE run coalescing.
        let Some(&(prim_idx, _fan_index)) = self.range_lookup.get(&(cmd_start, cmd_end)) else {
            self.invalidated = true;
            return;
        };
        let count = self.claimed_ranges.entry((cmd_start, cmd_end)).or_insert(0);
        *count += 1;
        if *count > 1 {
            // Multiply owned emitted range invalidates the pass.
            self.invalidated = true;
            return;
        }

        if was_skipped_empty {
            self.skipped_empty_primitives += 1;
            return;
        }

        // First 3D triangle locks the primary color target and materializes its
        // proven Z and Color full-target clears in deterministic order.
        if self.primary_target.is_none() {
            self.primary_target = Some(key);
            self.record_touched_range(key.range());
            if let Some(zk) = cmd_z_key {
                self.primary_z_key = Some(zk);
                if let Some(&(clear_val, z_rect)) = self.cleared_z_targets.get(&zk.address().get())
                {
                    self.z_was_freshly_cleared = true;
                    let depth_norm = decode_z_clear_norm(clear_val);
                    self.pass_clear_signature =
                        fnv1a_bytes(self.pass_clear_signature, &clear_val.to_le_bytes());
                    self.ops.push(HleReplayOp::DepthFill {
                        rect: z_rect,
                        depth_norm,
                    });
                }
            }
            if let Some(&(rgba, c_rect)) = self.cleared_color_targets.get(&key.address().get()) {
                self.color_clear_rgba = Some(rgba);
                self.has_clear_seed = true;
                self.pass_clear_signature = fnv1a_bytes(self.pass_clear_signature, &rgba);
                self.ops.push(HleReplayOp::ColorFill {
                    rect: c_rect,
                    rgba,
                    is_full_clear: true,
                    is_hud_suffix: false,
                    is_opaque_hud: false,
                });
            }
        } else if !self.ensure_primary_target(key) {
            return;
        }

        if let Some(zk) = cmd_z_key {
            if let Some(z_end) = zk.address().get().checked_add(zk.byte_len()) {
                if let Ok(zr) = zk.address().layout().range(zk.address().get(), z_end) {
                    self.record_touched_range(zr);
                    if crate::targets::physical_ranges_overlap(zr, key.range()) {
                        self.z_aliases_color = true;
                    }
                }
            }
            if self.primary_z_key.is_none() {
                self.primary_z_key = Some(zk);
            } else if self.primary_z_key != Some(zk) {
                self.z_aliases_color = true;
            }
        }

        let mode = state.other_mode();
        if mode.primitive_depth_source() {
            self.used_primitive_depth = true;
        }
        if cmd_z_key.is_none() {
            self.used_no_depth = true;
        }

        let prim = &self.provenance.primitives[prim_idx];
        let snaps = [
            &self.provenance.vertex_snapshots[prim.vertex_snapshot_indices[0]],
            &self.provenance.vertex_snapshots[prim.vertex_snapshot_indices[1]],
            &self.provenance.vertex_snapshots[prim.vertex_snapshot_indices[2]],
        ];

        // If a non-3D overlay already started, receiving a 3D perspective draw
        // afterwards means mixed 2D/3D order -> reject fail-closed in V1.
        let is_ortho_overlay = snaps[0].stack_role == MatrixStackRole::OrthographicOverlay;
        if is_ortho_overlay {
            if self.has_3d_draws {
                self.active_group = None;
                if self.hud_suffix_start.is_none() {
                    self.hud_suffix_start = Some(self.ops.len());
                }
                let is_opaque = !mode.force_blend();
                if !is_opaque {
                    self.has_translucent_hud = true;
                }
                let (retrieved, tmem, tiles) = self.build_retrieved_raw_triangle(
                    triangle,
                    state,
                    tmem_shadow,
                    Some(scissor),
                );
                self.ops.push(HleReplayOp::DrawNon3d {
                    retrieved,
                    tmem,
                    tiles,
                    is_hud_suffix: true,
                    is_opaque_hud: is_opaque,
                });
            } else {
                self.saw_hud_before_3d_finished = true;
            }
            return;
        }

        if self.hud_suffix_start.is_some() {
            self.saw_hud_before_3d_finished = true;
        }
        self.has_3d_draws = true;

        let scissor_rect = ScissorRect {
            ulx_q2: scissor.upper_left_x(),
            uly_q2: scissor.upper_left_y(),
            lrx_q2: scissor.lower_right_x(),
            lry_q2: scissor.lower_right_y(),
        };
        match self.first_3d_scissor {
            None => self.first_3d_scissor = Some(scissor_rect),
            Some(prev) if prev != scissor_rect => self.scissor_changed_during_3d = true,
            _ => {}
        }

        let winding = match (prim.cull_front, prim.cull_back) {
            (false, true) => TriangleWinding::Ccw,
            (true, false) => TriangleWinding::Cw,
            _ => TriangleWinding::DoubleSided,
        };
        let (retrieved, tmem, tiles) =
            self.build_retrieved_raw_triangle(triangle, state, tmem_shadow, Some(scissor));

        let uses_texturing = prim.textured
            || state.combine().references_texels_in_first_cycle()
            || mode.cycle_type() == CycleType::Copy;
        let uses_lighting = snaps.iter().any(|s| s.lighting);
        let uses_fog = snaps.iter().any(|s| s.fog);
        let uses_blend_or_coverage_dep = mode.force_blend()
            || mode.alpha_compare() != crate::state::AlphaCompare::None
            || mode.alpha_coverage_select()
            || mode.coverage_times_alpha();
        let uses_dither_or_noise = mode.alpha_compare() == crate::state::AlphaCompare::Dither;
        let all_in_frustum = !prim.was_clipped && snaps.iter().all(|s| s.in_frustum);
        let is_opaque_flat_shaded = !uses_lighting
            && !uses_fog
            && !uses_texturing
            && !uses_blend_or_coverage_dep
            && !uses_dither_or_noise;
        let surface = DrawSurfaceFlags {
            is_opaque_flat_shaded,
            uses_lighting,
            uses_fog,
            uses_texturing,
            uses_animated_alpha: false,
            uses_blend_or_coverage_dep,
            uses_dither_or_noise,
            is_billboard: false,
            has_mixed_matrix_vertices: prim.has_mixed_matrix_vertices,
            has_cache_slot_overwrite_without_lineage: snaps
                .iter()
                .any(|s| s.has_unproven_overwrite),
            all_triangles_in_frustum: all_in_frustum,
            is_empty_or_culled: false,
            order_independent_opaque: is_opaque_flat_shaded
                && mode.depth_compare_enabled()
                && mode.depth_update_enabled(),
        };

        let material_hash = compute_material_hash(
            mode,
            state.combine(),
            state.prim_color(),
            state.env_color(),
            state.blend_color(),
            state.fog_color(),
            prim.textured,
        );

        let can_extend = self.active_group.as_ref().is_some_and(|g| {
            g.mv_handle == snaps[0].mv_handle
                && g.proj_handle == snaps[0].proj_handle
                && g.material_hash == material_hash
                && g.winding == winding
                && g.surface == surface
        });

        let (draw_record_index, local_triangle_index) = if let Some(g) =
            self.active_group.as_mut().filter(|_| can_extend)
        {
            let rec = &mut self.draw_records[g.draw_record_index];
            let mut local_tri = [0u16; 3];
            for k in 0..3 {
                let snap_idx = prim.vertex_snapshot_indices[k];
                let local_idx = if let Some(&existing) = g.snapshot_to_local.get(&snap_idx) {
                    existing
                } else {
                    let next_idx = rec.local_vertices.len().min(u16::MAX as usize) as u16;
                    rec.local_vertices.push(snaps[k].local);
                    g.snapshot_to_local.insert(snap_idx, next_idx);
                    next_idx
                };
                local_tri[k] = local_idx;
            }
            let tri_idx = rec.local_triangles.len();
            rec.local_triangles.push(local_tri);
            rec.id = DrawTransformId::from_geometry(
                g.call_site_hash,
                snaps[0].stack_role,
                &rec.local_vertices,
                &rec.local_triangles,
                g.winding,
                g.material_hash,
                1,
            );
            (g.draw_record_index, tri_idx)
        } else {
            let draw_order = self.draw_records.len() as u32;
            let mut local_vertices = Vec::with_capacity(3);
            let mut snapshot_to_local = HashMap::with_capacity(3);
            let mut local_tri = [0u16; 3];
            for k in 0..3 {
                let snap_idx = prim.vertex_snapshot_indices[k];
                let local_idx = if let Some(&existing) = snapshot_to_local.get(&snap_idx) {
                    existing
                } else {
                    let next_idx = local_vertices.len() as u16;
                    local_vertices.push(snaps[k].local);
                    snapshot_to_local.insert(snap_idx, next_idx);
                    next_idx
                };
                local_tri[k] = local_idx;
            }
            let local_triangles = vec![local_tri];
            let id = DrawTransformId::from_geometry(
                prim.call_site_hash,
                snaps[0].stack_role,
                &local_vertices,
                &local_triangles,
                winding,
                material_hash,
                1,
            );
            let record_idx = self.draw_records.len();
            self.draw_records.push(CapturedDrawRecord {
                id,
                draw_order,
                parent_id: snaps[0].parent_id,
                transform: snaps[0].factorization,
                raw_matrix_bits: snaps[0].raw_matrix_bits,
                local_vertices,
                local_triangles,
                surface,
                is_protected_overlay: false,
            });
            self.active_group = Some(ActiveDrawGroup {
                draw_record_index: record_idx,
                mv_handle: snaps[0].mv_handle,
                proj_handle: snaps[0].proj_handle,
                call_site_hash: prim.call_site_hash,
                material_hash,
                winding,
                surface,
                snapshot_to_local,
            });
            (record_idx, 0)
        };

        let flat_rgba = if prim.shade && !prim.smooth_shading {
            let c = snaps[0].local.rgba_or_normal;
            Some([
                f32::from(c[0]) / 255.0,
                f32::from(c[1]) / 255.0,
                f32::from(c[2]) / 255.0,
                f32::from(c[3]) / 255.0,
            ])
        } else {
            None
        };

        self.ops.push(HleReplayOp::Draw3dTriangle {
            draw_record_index,
            local_triangle_index,
            retrieved,
            tmem,
            tiles,
            texture_scale: prim.texture_scale,
            flat_rgba,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_texrect(
        &mut self,
        key: ColorTargetKey,
        raw_rect: &RawTextureRectangle,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: RdpScissorRect,
        was_skipped_empty: bool,
    ) {
        self.record_touched_range(key.range());
        if was_skipped_empty {
            return;
        }
        if !self.has_3d_draws {
            self.saw_hud_before_3d_finished = true;
            return;
        }
        if self.primary_target != Some(key) {
            return;
        }
        let mode = state.other_mode();
        let Some(verts) = texture_rectangle_vertices(*raw_rect, mode.cycle_type()) else {
            return;
        };
        let is_opaque =
            mode.cycle_type() == CycleType::Copy || (!mode.force_blend() && !mode.alpha_coverage_select());
        if !is_opaque {
            self.has_translucent_hud = true;
        }
        self.active_group = None;
        if self.hud_suffix_start.is_none() {
            self.hud_suffix_start = Some(self.ops.len());
        }
        let tmem = self.current_tmem(tmem_shadow);
        let tiles = snapshot_draw_tiles(state, raw_rect.tile(), 0);
        let tile_binding = tiles.table[usize::from(raw_rect.tile() & 7)];
        let combiner_constants = CombinerConstantRegisters {
            convert: state.convert(),
            key_r: state.key_r(),
            key_gb: state.key_gb(),
        };
        let mk_vert = |idx: usize| {
            let v = verts.vertex(idx);
            let pos = v.position();
            NeutralTriangleVertex {
                x: pos[0],
                y: pos[1],
                z: 0.0,
                w: 1.0,
                texcoord: v.texcoord(),
                color: [1.0; 4],
            }
        };
        let tris = [
            [mk_vert(0), mk_vert(1), mk_vert(2)],
            [mk_vert(3), mk_vert(4), mk_vert(5)],
        ];
        for vertices in tris {
            let retrieved = RetrievedTriangleDraw {
                vertices,
                source: TriangleSource::TextureRectangle,
                viewport: Some(RectViewportPixels {
                    left: verts.viewport.left,
                    top: verts.viewport.top,
                    right: verts.viewport.right,
                    bottom: verts.viewport.bottom,
                }),
                other_mode: mode,
                combine_params: state.combine(),
                tile_binding,
                blend_color: state.blend_color(),
                env_color: state.env_color(),
                prim_color: state.prim_color(),
                fog_color: state.fog_color(),
                scissor: Some(scissor),
                prim_depth: state.prim_depth(),
                combiner_constants,
            };
            self.ops.push(HleReplayOp::DrawNon3d {
                retrieved,
                tmem,
                tiles: Some(tiles),
                is_hud_suffix: true,
                is_opaque_hud: is_opaque,
            });
        }
    }

    fn build_retrieved_raw_triangle(
        &mut self,
        triangle: &RawTriangle,
        state: &RdpState,
        tmem_shadow: &HlePhysicalTmemShadow,
        scissor: Option<RdpScissorRect>,
    ) -> (RetrievedTriangleDraw, TmemGpuProjection, Option<HleDrawTiles>) {
        let mode = state.other_mode();
        let tv = decode_triangle_vertices(triangle, mode.texture_perspective());
        let to_neutral = |idx: usize| {
            let v = tv.vertex(idx);
            NeutralTriangleVertex {
                x: v.x(),
                y: v.y(),
                z: v.z(),
                w: v.w(),
                texcoord: v.texcoord(),
                color: v.color(),
            }
        };
        let vertices = [to_neutral(0), to_neutral(1), to_neutral(2)];
        let tile_idx = triangle.tile().array_index() as u8;
        let tiles = snapshot_draw_tiles(state, tile_idx, triangle.level());
        let tile_binding = if triangle.flags().textured() {
            tiles.table[usize::from(tile_idx & 7)]
        } else {
            TileBindingParams::unbound()
        };
        let tmem = if triangle.flags().textured() {
            self.current_tmem(tmem_shadow)
        } else {
            TmemGpuProjection {
                bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
                validity_words: [0; crate::tmem::TMEM_VALIDITY_WORDS],
            }
        };
        let combiner_constants = CombinerConstantRegisters {
            convert: state.convert(),
            key_r: state.key_r(),
            key_gb: state.key_gb(),
        };
        let retrieved = RetrievedTriangleDraw {
            vertices,
            source: TriangleSource::RawTriangle,
            viewport: None,
            other_mode: mode,
            combine_params: state.combine(),
            tile_binding,
            blend_color: state.blend_color(),
            env_color: state.env_color(),
            prim_color: state.prim_color(),
            fog_color: state.fog_color(),
            scissor,
            prim_depth: state.prim_depth(),
            combiner_constants,
        };
        (retrieved, tmem, Some(tiles))
    }

    pub(crate) fn finish(
        mut self,
        active_3d_matrices: u32,
        _runs_count: usize,
    ) -> Option<PendingHlePass> {
        // Verify exact 1:1 coverage of all emitted ranges.
        for (&range, _) in &self.range_lookup {
            if self.claimed_ranges.get(&range).copied() != Some(1) {
                self.invalidated = true;
            }
        }

        let target_key = self.primary_target?;

        // Append preserved 0-pixel culled/empty source primitives explicitly as
        // valid no-op records so hardware 0-pixel draws are never treated as errors.
        for prim in &self.provenance.primitives {
            if prim.was_culled_or_empty {
                let s0 = &self.provenance.vertex_snapshots[prim.vertex_snapshot_indices[0]];
                let local_vertices = vec![
                    s0.local,
                    self.provenance.vertex_snapshots[prim.vertex_snapshot_indices[1]].local,
                    self.provenance.vertex_snapshots[prim.vertex_snapshot_indices[2]].local,
                ];
                let local_triangles = vec![[0u16, 1, 2]];
                let winding = match (prim.cull_front, prim.cull_back) {
                    (false, true) => TriangleWinding::Ccw,
                    (true, false) => TriangleWinding::Cw,
                    _ => TriangleWinding::DoubleSided,
                };
                let id = DrawTransformId::from_geometry(
                    prim.call_site_hash,
                    s0.stack_role,
                    &local_vertices,
                    &local_triangles,
                    winding,
                    0,
                    1,
                );
                let mut surface = DrawSurfaceFlags::v1_safe_opaque();
                surface.is_empty_or_culled = true;
                self.draw_records.push(CapturedDrawRecord {
                    id,
                    draw_order: self.draw_records.len() as u32,
                    parent_id: s0.parent_id,
                    transform: s0.factorization,
                    raw_matrix_bits: s0.raw_matrix_bits,
                    local_vertices,
                    local_triangles,
                    surface,
                    is_protected_overlay: false,
                });
            }
        }

        // Compute protected overlay suffix signature & record overlay draw marker.
        let mut hud_suffix_signature = 0xcbf2_9ce4_8422_2325u64;
        let mut overlay_draws_count = 0u32;
        if let Some(start) = self.hud_suffix_start {
            for op in &self.ops[start..] {
                overlay_draws_count = overlay_draws_count.saturating_add(1);
                match op {
                    HleReplayOp::ColorFill { rect, rgba, .. } => {
                        hud_suffix_signature = fnv1a_bytes(hud_suffix_signature, &[1]);
                        hud_suffix_signature =
                            fnv1a_bytes(hud_suffix_signature, &rect.x0.to_le_bytes());
                        hud_suffix_signature =
                            fnv1a_bytes(hud_suffix_signature, &rect.y0.to_le_bytes());
                        hud_suffix_signature =
                            fnv1a_bytes(hud_suffix_signature, &rect.x1.to_le_bytes());
                        hud_suffix_signature =
                            fnv1a_bytes(hud_suffix_signature, &rect.y1.to_le_bytes());
                        hud_suffix_signature = fnv1a_bytes(hud_suffix_signature, rgba);
                    }
                    HleReplayOp::DrawNon3d { retrieved, .. } => {
                        hud_suffix_signature = fnv1a_bytes(hud_suffix_signature, &[2]);
                        for v in retrieved.vertices {
                            hud_suffix_signature =
                                fnv1a_bytes(hud_suffix_signature, &v.x.to_bits().to_le_bytes());
                            hud_suffix_signature =
                                fnv1a_bytes(hud_suffix_signature, &v.y.to_bits().to_le_bytes());
                        }
                        hud_suffix_signature = fnv1a_bytes(
                            hud_suffix_signature,
                            &retrieved.prim_color.color().rgba8(),
                        );
                    }
                    _ => {}
                }
            }
            if overlay_draws_count > 0 {
                let hud_id = DrawTransformId::from_geometry(
                    0xdead_beef_0000_0001,
                    MatrixStackRole::OrthographicOverlay,
                    &[],
                    &[],
                    TriangleWinding::DoubleSided,
                    hud_suffix_signature,
                    1,
                );
                self.draw_records.push(CapturedDrawRecord {
                    id: hud_id,
                    draw_order: self.draw_records.len() as u32,
                    parent_id: None,
                    transform: TransformFactorization::OpaqueProjective,
                    raw_matrix_bits: None,
                    local_vertices: Vec::new(),
                    local_triangles: Vec::new(),
                    surface: DrawSurfaceFlags::v1_safe_opaque(),
                    is_protected_overlay: true,
                });
            }
        }

        let (camera_projection, camera_view, projection_kind) =
            extract_camera_transforms(&self.draw_records);

        let depth_regime = if self.used_primitive_depth {
            DepthRegime::PrimitiveDepth
        } else if self.z_aliases_color || (self.has_3d_draws && !self.z_was_freshly_cleared) {
            DepthRegime::SharedOrAliasedZ
        } else if self.used_no_depth || self.primary_z_key.is_none() {
            DepthRegime::NoDepthBuffer
        } else {
            let clear_value = self
                .primary_z_key
                .and_then(|zk| self.cleared_z_targets.get(&zk.address().get()))
                .map_or(0xfffc, |(val, _)| *val);
            DepthRegime::FreshClearedZBuffer { clear_value }
        };

        let (image_format, pixel_size) = match target_key.format() {
            ColorTargetFormat::Index8 => (ImageFormat::ColorIndex, PixelSize::Bits8),
            ColorTargetFormat::Rgba16 => (ImageFormat::Rgba, PixelSize::Bits16),
            ColorTargetFormat::Rgba32 => (ImageFormat::Rgba, PixelSize::Bits32),
        };
        let width = target_key.extent().width().min(u16::MAX as u32) as u16;
        let height = target_key.extent().height().min(u16::MAX as u32) as u16;
        let viewport = self
            .provenance
            .viewport
            .unwrap_or_else(|| ViewportBounds::from_pixels((width / 2) as i16, (height / 2) as i16, (width / 2) as i16, (height / 2) as i16));
        let scissor = self
            .first_3d_scissor
            .unwrap_or_else(|| ScissorRect::from_pixels(0, 0, width, height));

        let camera_key = CameraKey {
            ucode_family: self.provenance.ucode,
            view_id: ViewId::PRIMARY,
            width,
            height,
            image_format,
            pixel_size,
            viewport,
            scissor,
            projection_kind,
            depth_regime,
            pass_clear_signature: self.pass_clear_signature,
        };

        let ops_bytes = self
            .ops
            .len()
            .saturating_mul(core::mem::size_of::<HleReplayOp>());
        let records_bytes = self
            .draw_records
            .iter()
            .map(|r| {
                core::mem::size_of::<CapturedDrawRecord>()
                    .saturating_add(
                        r.local_vertices
                            .len()
                            .saturating_mul(core::mem::size_of::<LocalVertex>()),
                    )
                    .saturating_add(
                        r.local_triangles
                            .len()
                            .saturating_mul(core::mem::size_of::<[u16; 3]>()),
                    )
            })
            .fold(0usize, usize::saturating_add);
        let total_metadata_bytes = self
            .estimated_bytes
            .saturating_add(records_bytes);
        let capture_limit_latched = self.provenance.capture_limit_latched
            || total_metadata_bytes > PROVENANCE_MAX_METADATA_BYTES
            || self.multi_view_detected;

        let flags = FramePassFlags {
            has_clear_seed: self.has_clear_seed,
            has_previous_frame_dependency: !self.has_clear_seed,
            has_unmatched_writes: self.invalidated || self.scissor_changed_during_3d,
            has_sampled_render_target_feedback: self.has_feedback_or_raw,
            has_read_after_write: self.has_feedback_or_raw,
            has_partial_background: !self.has_clear_seed,
            has_cpu_overlay_patch: false,
            has_translucent_or_mixed_order_hud: self.has_translucent_hud
                || self.saw_hud_before_3d_finished,
            is_interlaced_serrated: false,
            field_parity: None,
            capture_limit_latched,
            fallback_or_lle_occurred: false,
            explicit_cut: false,
            settings_or_texture_gen_changed: false,
            device_lost_or_reset: false,
            rollback_or_state_load: false,
        };

        let snapshot_template = FrameSnapshot {
            task_seq: self.provenance.task_seq,
            epoch: SceneEpoch::new(0),
            retrace_ordinal: RetraceOrdinal::new(0),
            emulated_timestamp_ns: 0,
            vi_swap_count: ViSwapCount::new(0),
            vi_standard: ViStandard::Ntsc60,
            overlay_rev: OverlayRevision::new(0),
            camera_key,
            physical_color_addr: target_key.address().get(),
            camera_view,
            camera_projection,
            draws: self.draw_records,
            overlay_draws_count,
            flags,
            estimated_metadata_bytes: total_metadata_bytes,
        };

        let replay_pass = Arc::new(HleReplayPass {
            target_key,
            z_key: self.primary_z_key,
            clear_rgba: self.color_clear_rgba,
            ops: self.ops,
            hud_suffix_start: self.hud_suffix_start,
            hud_suffix_signature,
            estimated_bytes: ops_bytes,
        });

        let pipeline_observation = HlePipelineObservation {
            active_3d_matrices,
            framebuffer_feedback: self.has_feedback_or_raw,
            correspondence_unstable: self.invalidated || capture_limit_latched,
            cpu_skinned_churn: VertexChurnPercent::ZERO,
        };

        Some(PendingHlePass {
            task_seq: self.provenance.task_seq,
            ucode: self.provenance.ucode,
            ucode_digest: self.provenance.ucode_digest,
            target_key,
            z_key: self.primary_z_key,
            touched_ranges: self.touched_ranges,
            snapshot_template,
            replay_pass,
            pipeline_observation,
            provenance_valid: !self.invalidated && !capture_limit_latched,
        })
    }
}

fn extract_camera_transforms(
    draws: &[CapturedDrawRecord],
) -> (Mat4, Option<Mat4>, ProjectionKind) {
    for d in draws {
        if d.is_protected_overlay {
            continue;
        }
        match d.transform {
            TransformFactorization::Separated {
                projection, view, ..
            } => {
                return (
                    projection,
                    Some(view),
                    classify_projection_kind(projection),
                );
            }
            TransformFactorization::CombinedMv { projection, .. } => {
                return (projection, None, classify_projection_kind(projection));
            }
            TransformFactorization::OpaqueProjective => {}
        }
    }
    (mat4_identity(), None, ProjectionKind::Unknown)
}

fn snapshot_draw_tiles(state: &RdpState, base: u8, max_level: u8) -> HleDrawTiles {
    let table = core::array::from_fn(|idx| {
        let Some(tile_idx) = TileIndex::try_new(idx as u8).ok() else {
            return TileBindingParams::unbound();
        };
        let tile = state.tmem().tile(tile_idx);
        match (tile.descriptor(), tile.size()) {
            (Some(desc), Some(size)) => TileBindingParams::bound(desc, size),
            _ => TileBindingParams::unbound(),
        }
    });
    HleDrawTiles {
        table,
        base,
        max_level,
    }
}

fn resolve_fill_rect(
    fill: FillRectangle,
    scissor: RdpScissorRect,
    whole: HleReplayRect,
) -> Option<HleReplayRect> {
    let crate::PrimitiveClip::Visible(pixels) = crate::resolve_fill_pixel_rectangle(
        fill.upper_left_x(),
        fill.upper_left_y(),
        fill.lower_right_x(),
        fill.lower_right_y(),
    ) else {
        return None;
    };
    let x0 = pixels.x0().max(scissor.first_column()).max(whole.x0);
    let y0 = pixels
        .y0()
        .max(u32::from(scissor.upper_left_y()).div_ceil(4))
        .max(whole.y0);
    let x1 = (pixels.x1() + 1).min(scissor.column_limit()).min(whole.x1);
    let y1 = (pixels.y1() + 1)
        .min(u32::from(scissor.lower_right_y()).div_ceil(4))
        .min(whole.y1);
    let rect = HleReplayRect { x0, y0, x1, y1 };
    (!rect.is_empty()).then_some(rect)
}

fn uniform_fill_rgba(format: ColorTargetFormat, fill: FillColor) -> Option<[u8; 4]> {
    match format {
        ColorTargetFormat::Rgba16 => {
            let hi = (fill.value() >> 16) as u16;
            let lo = fill.value() as u16;
            (hi == lo).then(|| fn64_render::presented_rgba5551_to_rgba8888(hi))
        }
        ColorTargetFormat::Rgba32 => Some(fill.value().to_be_bytes()),
        ColorTargetFormat::Index8 => {
            let [a, b, c, d] = fill.value().to_be_bytes();
            (a == b && b == c && c == d).then_some([a, a, a, 255])
        }
    }
}

fn decode_z_clear_norm(raw_u16: u16) -> f32 {
    let working = crate::depth_mode::decode_z(raw_u16 >> 2);
    if working >= 0x3_ffff {
        1.0
    } else {
        working as f32 / 262_144.0
    }
}

fn mat4_identity() -> Mat4 {
    Mat4::from_rows([
        Vec4::new(1.0, 0.0, 0.0, 0.0),
        Vec4::new(0.0, 1.0, 0.0, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 0.0),
        Vec4::new(0.0, 0.0, 0.0, 1.0),
    ])
}

fn mat4_mul_ir(a: Mat4, b: Mat4) -> Mat4 {
    let ar = [
        [a.rows[0].x, a.rows[0].y, a.rows[0].z, a.rows[0].w],
        [a.rows[1].x, a.rows[1].y, a.rows[1].z, a.rows[1].w],
        [a.rows[2].x, a.rows[2].y, a.rows[2].z, a.rows[2].w],
        [a.rows[3].x, a.rows[3].y, a.rows[3].z, a.rows[3].w],
    ];
    let br = [
        [b.rows[0].x, b.rows[0].y, b.rows[0].z, b.rows[0].w],
        [b.rows[1].x, b.rows[1].y, b.rows[1].z, b.rows[1].w],
        [b.rows[2].x, b.rows[2].y, b.rows[2].z, b.rows[2].w],
        [b.rows[3].x, b.rows[3].y, b.rows[3].z, b.rows[3].w],
    ];
    let mut out = [[0.0f32; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = (f64::from(ar[r][0]) * f64::from(br[0][c])
                + f64::from(ar[r][1]) * f64::from(br[1][c])
                + f64::from(ar[r][2]) * f64::from(br[2][c])
                + f64::from(ar[r][3]) * f64::from(br[3][c])) as f32;
        }
    }
    Mat4::from_rows([
        Vec4::new(out[0][0], out[0][1], out[0][2], out[0][3]),
        Vec4::new(out[1][0], out[1][1], out[1][2], out[1][3]),
        Vec4::new(out[2][0], out[2][1], out[2][2], out[2][3]),
        Vec4::new(out[3][0], out[3][1], out[3][2], out[3][3]),
    ])
}

fn is_affine_bottom_row(m: Mat4) -> bool {
    let r = m.rows[3];
    r.x.is_finite()
        && r.y.is_finite()
        && r.z.is_finite()
        && r.w.is_finite()
        && r.x.abs() <= 1e-5
        && r.y.abs() <= 1e-5
        && r.z.abs() <= 1e-5
        && (r.w - 1.0).abs() <= 1e-5
}

fn classify_projection_kind(p: Mat4) -> ProjectionKind {
    let r3 = p.rows[3];
    if !r3.x.is_finite() || !r3.y.is_finite() || !r3.z.is_finite() || !r3.w.is_finite() {
        return ProjectionKind::Unknown;
    }
    if p.rows[0].x.abs() > 1e-6
        && p.rows[1].y.abs() > 1e-6
        && r3.z.abs() > 1e-6
        && r3.x.abs() <= 1e-5
        && r3.y.abs() <= 1e-5
        && r3.w.abs() <= 1e-5
    {
        ProjectionKind::Perspective
    } else if is_affine_bottom_row(p) && p.rows[0].x.abs() > 1e-6 && p.rows[1].y.abs() > 1e-6 {
        ProjectionKind::Orthographic
    } else {
        ProjectionKind::Unknown
    }
}

fn compute_material_hash(
    mode: OtherMode,
    combine: CombineParams,
    prim: PrimColor,
    env: Color4,
    blend: Color4,
    fog: Color4,
    textured: bool,
) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fnv1a_bytes(h, &mode.high().to_le_bytes());
    h = fnv1a_bytes(h, &mode.low().to_le_bytes());
    h = fnv1a_bytes(h, &combine.low().to_le_bytes());
    h = fnv1a_bytes(h, &combine.high().to_le_bytes());
    h = fnv1a_bytes(h, &prim.color().rgba8());
    h = fnv1a_bytes(h, &env.rgba8());
    h = fnv1a_bytes(h, &blend.rgba8());
    h = fnv1a_bytes(h, &fog.rgba8());
    h = fnv1a_bytes(h, &[u8::from(textured)]);
    h
}

fn fnv1a_bytes(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Compile-time/test guarantee that provenance caps match `MotionGuardPolicy::v1()`.
#[cfg(test)]
pub fn verify_policy_cap_alignment(policy: &MotionGuardPolicy) -> bool {
    policy.max_views == PROVENANCE_MAX_VIEWS
        && policy.max_source_triangles == PROVENANCE_MAX_TRIANGLES
        && policy.max_loaded_vertices == PROVENANCE_MAX_VERTICES
        && policy.max_matrix_records == PROVENANCE_MAX_MATRICES
        && policy.max_metadata_bytes == PROVENANCE_MAX_METADATA_BYTES
}

#[allow(dead_code)]
fn _assert_draw_command_types(_cmd: &RdpDrawCommand) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hle::{
        lower_display_list_with_carry_in, lower_display_list_with_carry_in_and_provenance,
        KnownGraphicsUcode,
    };
    use crate::interpolation::tests::scenes::{
        scene_discriminating_translation_midpoint, scene_translated_camera_and_occluded_markers,
        write_synthetic_f3dex2_scene_to_rdram, SyntheticF3dex2Layout,
    };
    use fn64_render::{OsTask, M_GFXTASK};
    use fn64_runtime::{RdramAddr, RdramViewMut, RSP_MEMORY_BANK_SIZE};

    fn make_task(dl_addr: u32) -> OsTask {
        OsTask {
            task_type: M_GFXTASK,
            flags: 0,
            ucode_boot: 0,
            ucode_boot_size: 0,
            ucode: 0,
            ucode_size: RSP_MEMORY_BANK_SIZE as u32,
            ucode_data: 0,
            ucode_data_size: 0,
            dram_stack: 0,
            dram_stack_size: 0,
            output_buff: 0,
            output_buff_size: 0,
            data_ptr: dl_addr,
            data_size: 0,
        }
    }

    #[test]
    fn provenance_caps_match_guard_policy_v1() {
        assert!(verify_policy_cap_alignment(&MotionGuardPolicy::v1()));
    }

    #[test]
    fn provenance_observer_off_path_emits_none_and_matches_on_path_rdp_words() {
        let layout = SyntheticF3dex2Layout::default();
        let script = scene_discriminating_translation_midpoint(0);
        let mut rdram = vec![0u8; 1024 * 1024];
        write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, true, layout);

        let task = make_task(layout.dl_addr);
        let off = lower_display_list_with_carry_in(
            KnownGraphicsUcode::F3dEx2,
            &rdram,
            &task,
            OtherMode::POWER_ON,
        )
        .expect("off lower succeeds");
        assert!(off.provenance().is_none(), "off path must emit no provenance");

        let digest = UcodeDigest::from_text(&[0x55u8; RSP_MEMORY_BANK_SIZE]);
        let obs = HleProvenanceObserver::new(
            TaskSeq::new(1),
            KnownGraphicsUcode::F3dEx2,
            digest,
            layout.dl_addr,
        );
        let on = lower_display_list_with_carry_in_and_provenance(
            KnownGraphicsUcode::F3dEx2,
            &rdram,
            &task,
            OtherMode::POWER_ON,
            Some(obs),
        )
        .expect("on lower succeeds");

        assert_eq!(
            off.rdp_words(),
            on.rdp_words(),
            "observer must NEVER alter emitted RDP words"
        );
        let prov = on.provenance().expect("on path must capture provenance");
        assert!(!prov.capture_limit_latched);
        assert_eq!(prov.task_seq, TaskSeq::new(1));
        assert_eq!(prov.matrices.len(), 3, "proj + view + 1 model matrix");
        assert_eq!(prov.vertex_snapshots.len(), 4);
        assert_eq!(prov.primitives.len(), 2);
        for prim in &prov.primitives {
            assert_eq!(prim.emitted_ranges.len(), 1);
            assert!(!prim.was_clipped);
            assert!(!prim.was_culled_or_empty);
            assert!(!prim.has_mixed_matrix_vertices);
            let r = prim.emitted_ranges[0];
            assert!(r.word_end > r.word_start);
            assert!(r.word_end <= on.rdp_words().len());
            let op = ((on.rdp_words()[r.word_start] >> 24) & 0x3f) as u8;
            assert!((0x08..=0x0f).contains(&op), "range must point to RawTriangle");
        }
    }

    #[test]
    fn provenance_freezes_vertex_ref_snapshots_across_slot_overwrites_and_mixed_matrices() {
        let layout = SyntheticF3dex2Layout::default();
        let script = scene_translated_camera_and_occluded_markers(0);
        let mut rdram = vec![0u8; 1024 * 1024];
        write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, true, layout);

        // Append a second display list at 0x0000_4000 that loads slots 0..3
        // under model A, draws TRI1(0,1,2), then overwrites slot 0 under
        // model B and draws TRI1(0,1,2) (mixed-matrix vertices + overwritten slot 0).
        let dl2 = 0x0000_4000u32;
        let proj_addr = layout.mtx_base;
        let view_addr = layout.mtx_base + 64;
        let model_a_addr = layout.mtx_base + 128;
        let model_b_addr = layout.mtx_base + 192;
        let vtx_a = layout.vtx_base;
        let vtx_b = layout.vtx_base + 3 * 16;

        let dl: Vec<(u32, u32)> = vec![
            ((0xdau32 << 24) | (0x04 | 0x02 | 0x01), proj_addr),
            ((0xdau32 << 24) | (0x02 | 0x01), view_addr),
            ((0xdcu32 << 24) | (1 << 19) | 0x08, layout.vp_addr),
            (0xd900_0000, 0x0020_0005),
            // Push model A, load 3 vertices into slots 0..3, emit tri 0.
            (0xdau32 << 24, model_a_addr),
            ((0x01u32 << 24) | (3 << 12) | 6, vtx_a),
            ((0x05u32 << 24) | (2 << 8) | 4, 0),
            ((0xd8u32 << 24) | 0x0038_0002, 64),
            // Push model B, overwrite slot 0 ONLY (slots 1,2 stay from model A!), emit tri 1.
            (0xdau32 << 24, model_b_addr),
            ((0x01u32 << 24) | (1 << 12) | 2, vtx_b),
            ((0x05u32 << 24) | (2 << 8) | 4, 0),
            ((0xd8u32 << 24) | 0x0038_0002, 64),
            (0xe9u32 << 24, 0),
            (0xdfu32 << 24, 0),
        ];
        {
            let mut view = RdramViewMut::from_storage(&mut rdram);
            let mut off = dl2;
            for (w0, w1) in dl {
                view.write_u32(RdramAddr::from_offset(off), w0);
                view.write_u32(RdramAddr::from_offset(off + 4), w1);
                off += 8;
            }
        }

        let digest = UcodeDigest::from_text(&[0x56u8; RSP_MEMORY_BANK_SIZE]);
        let obs = HleProvenanceObserver::new(
            TaskSeq::new(7),
            KnownGraphicsUcode::F3dEx2,
            digest,
            dl2,
        );
        let lowered = lower_display_list_with_carry_in_and_provenance(
            KnownGraphicsUcode::F3dEx2,
            &rdram,
            &make_task(dl2),
            OtherMode::POWER_ON,
            Some(obs),
        )
        .expect("lower succeeds");
        let prov = lowered.provenance().expect("provenance present");
        assert_eq!(prov.primitives.len(), 2);

        let p0 = &prov.primitives[0];
        let p1 = &prov.primitives[1];
        // First triangle kept frozen slot-0 generation 1 (not overwritten by tri 1!).
        assert_eq!(p0.vertex_refs[0].slot, 0);
        assert_eq!(p0.vertex_refs[0].load_generation, 1);
        assert!(!p0.has_mixed_matrix_vertices);

        // Second triangle saw slot-0 generation 2 (model B) mixed with slots 1,2 (model A).
        assert_eq!(p1.vertex_refs[0].slot, 0);
        assert_eq!(p1.vertex_refs[0].load_generation, 2);
        assert_eq!(p1.vertex_refs[1].load_generation, 1);
        assert!(p1.has_mixed_matrix_vertices);

        // Frozen snapshots retain distinct local coordinates by value.
        let s0_old = &prov.vertex_snapshots[p0.vertex_snapshot_indices[0]];
        let s0_new = &prov.vertex_snapshots[p1.vertex_snapshot_indices[0]];
        assert_ne!(s0_old.mv_handle, s0_new.mv_handle);
        assert_eq!(s0_old.local, script.objects[0].local_vertices[0]);
        assert_eq!(s0_new.local, script.objects[1].local_vertices[0]);
    }

    #[test]
    fn provenance_records_zero_one_and_many_clipped_fan_word_ranges() {
        let layout = SyntheticF3dex2Layout::default();
        let script = scene_discriminating_translation_midpoint(0);
        let mut rdram = vec![0u8; 1024 * 1024];
        write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, false, layout);

        // Build 3 vertices that straddle the right frustum plane (producing a
        // clipped fan of >= 2 emitted triangles) plus 3 vertices completely
        // outside +X (trivially rejected = 0 emitted ranges).
        let vtx_custom = 0x0007_8000u32;
        let custom_verts: [([i16; 3], [u8; 4]); 6] = [
            // Straddling +X plane at z = -4 (scale 1/16 -> x=±120 -> ±7.5 world units > 4):
            ([0, 16, 0], [255, 0, 0, 255]),
            ([0, -16, 0], [255, 0, 0, 255]),
            ([160, 0, 0], [255, 0, 0, 255]),
            // All three completely outside +X (trivially rejected -> 0 emitted ranges):
            ([200, 16, 0], [0, 255, 0, 255]),
            ([200, -16, 0], [0, 255, 0, 255]),
            ([260, 0, 0], [0, 255, 0, 255]),
        ];
        {
            let mut view = RdramViewMut::from_storage(&mut rdram);
            for (idx, (pos, rgba)) in custom_verts.iter().enumerate() {
                let mut buf = [0u8; 16];
                buf[0..2].copy_from_slice(&pos[0].to_be_bytes());
                buf[2..4].copy_from_slice(&pos[1].to_be_bytes());
                buf[4..6].copy_from_slice(&pos[2].to_be_bytes());
                buf[12..16].copy_from_slice(rgba);
                view.write_logical_bytes(
                    RdramAddr::from_offset(vtx_custom + (idx as u32) * 16),
                    &buf,
                );
            }
        }

        let dl3 = 0x0000_5000u32;
        let proj_addr = layout.mtx_base;
        let view_addr = layout.mtx_base + 64;
        let model_addr = layout.mtx_base + 128;
        let dl: Vec<(u32, u32)> = vec![
            ((0xdau32 << 24) | (0x04 | 0x02 | 0x01), proj_addr),
            ((0xdau32 << 24) | (0x02 | 0x01), view_addr),
            ((0xdcu32 << 24) | (1 << 19) | 0x08, layout.vp_addr),
            (0xd900_0000, 0x0020_0005),
            (0xdau32 << 24, model_addr),
            // In-frustum triangle from script (1 emitted range).
            ((0x01u32 << 24) | (3 << 12) | 6, layout.vtx_base),
            ((0x05u32 << 24) | (2 << 8) | 4, 0),
            // Clipped + trivially-rejected custom vertices.
            ((0x01u32 << 24) | (6 << 12) | 12, vtx_custom),
            // Clipped triangle -> fan of >= 2 emitted ranges!
            ((0x05u32 << 24) | (2 << 8) | 4, 0),
            // Trivially rejected triangle -> 0 emitted ranges!
            ((0x05u32 << 24) | (6 << 16) | (8 << 8) | 10, 0),
            ((0xd8u32 << 24) | 0x0038_0002, 64),
            (0xe9u32 << 24, 0),
            (0xdfu32 << 24, 0),
        ];
        {
            let mut view = RdramViewMut::from_storage(&mut rdram);
            let mut off = dl3;
            for (w0, w1) in dl {
                view.write_u32(RdramAddr::from_offset(off), w0);
                view.write_u32(RdramAddr::from_offset(off + 4), w1);
                off += 8;
            }
        }

        let digest = UcodeDigest::from_text(&[0x57u8; RSP_MEMORY_BANK_SIZE]);
        let obs = HleProvenanceObserver::new(
            TaskSeq::new(9),
            KnownGraphicsUcode::F3dEx2,
            digest,
            dl3,
        );
        let lowered = lower_display_list_with_carry_in_and_provenance(
            KnownGraphicsUcode::F3dEx2,
            &rdram,
            &make_task(dl3),
            OtherMode::POWER_ON,
            Some(obs),
        )
        .expect("lower succeeds");
        let prov = lowered.provenance().expect("provenance present");
        assert_eq!(prov.primitives.len(), 3);
        assert_eq!(prov.primitives[0].emitted_ranges.len(), 1);
        assert!(!prov.primitives[0].was_clipped);
        assert!(
            prov.primitives[1].was_clipped && prov.primitives[1].emitted_ranges.len() >= 2,
            "clipped triangle must record fan ranges (got {:?})",
            prov.primitives[1].emitted_ranges
        );
        assert_eq!(prov.primitives[1].emitted_ranges[0].fan_index, 0);
        assert_eq!(prov.primitives[1].emitted_ranges[1].fan_index, 1);
        assert!(prov.primitives[2].was_culled_or_empty);
        assert!(prov.primitives[2].emitted_ranges.is_empty());
    }

    #[test]
    fn provenance_cap_exhaustion_latches_limit_without_failing_lowering() {
        let layout = SyntheticF3dex2Layout::default();
        let script = scene_discriminating_translation_midpoint(0);
        let mut rdram = vec![0u8; 1024 * 1024];
        write_synthetic_f3dex2_scene_to_rdram(&mut rdram, &script, 0.0, true, layout);

        let task = make_task(layout.dl_addr);
        let baseline = lower_display_list_with_carry_in(
            KnownGraphicsUcode::F3dEx2,
            &rdram,
            &task,
            OtherMode::POWER_ON,
        )
        .expect("baseline lower succeeds");

        let digest = UcodeDigest::from_text(&[0x58u8; RSP_MEMORY_BANK_SIZE]);
        for (label, caps) in [
            ("tri_cap", (1usize, 8192usize, 1024usize, PROVENANCE_MAX_METADATA_BYTES)),
            ("vtx_cap", (4096, 2, 1024, PROVENANCE_MAX_METADATA_BYTES)),
            ("mtx_cap", (4096, 8192, 1, PROVENANCE_MAX_METADATA_BYTES)),
            ("byte_cap", (4096, 8192, 1024, 256)),
        ] {
            let obs = HleProvenanceObserver::with_caps(
                TaskSeq::new(11),
                KnownGraphicsUcode::F3dEx2,
                digest,
                layout.dl_addr,
                caps.0,
                caps.1,
                caps.2,
                caps.3,
            );
            let lowered = lower_display_list_with_carry_in_and_provenance(
                KnownGraphicsUcode::F3dEx2,
                &rdram,
                &task,
                OtherMode::POWER_ON,
                Some(obs),
            )
            .unwrap_or_else(|err| panic!("{label}: cap exhaustion must NOT fail lowering: {err:?}"));
            assert_eq!(
                lowered.rdp_words(),
                baseline.rdp_words(),
                "{label}: RDP words must remain bit-identical"
            );
            let prov = lowered.provenance().expect("provenance present");
            assert!(
                prov.capture_limit_latched,
                "{label}: capture_limit_latched must be set"
            );
        }
    }
}
