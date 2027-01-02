use super::presentation_geometry::trace::{self as geometry_trace, Kind as GeometryEvent};
use super::*;
use crate::device::pass_timing::TimedEncoder;
use std::borrow::Cow;
use std::collections::HashSet;

mod committed_vi;
pub(super) mod prefix;
mod save_state;
pub use save_state::renderer_state_shape;
use committed_vi::{CommittedVi, ScannedField, WgpuConcurrentViPresenter};

/// The ten durable RDP draw registers the plan walk seeds from durable state
/// and then tracks, in stream order, as the packet's own state commands
/// arrive.
///
/// Before task 4.1 these ten fields existed in three places: as
/// `PlanCollector`'s ten `current_*` fields, mirrored field-for-field by
/// `RawDpcCarryIn`, and re-listed as nine positional parameters in a
/// test-only `seeded_from_parts` constructor. The three copies had to be
/// edited together for every register added, and the positional constructor
/// silently accepted a transposed pair of same-typed arguments. One struct
/// owning both the fields and their per-command update rule
/// ([`RdpDrawState::apply`]) makes each register appear once.
///
/// One value represents one stream instant; its fields cannot drift across
/// the packet boundary independently.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RdpDrawState {
    /// `SetOtherMode` current at this stream position, or the register's
    /// power-on value if none has been issued (see `RdpState`).
    pub(super) other_mode: OtherMode,
    /// `SetCombine` current at this stream position, or the register's
    /// power-on value if none has been issued (see `RdpState`).
    pub(super) combine: CombineParams,
    /// `G_SETBLENDCOLOR` current at this stream position.
    pub(super) blend_color: Color4,
    /// `G_SETENVCOLOR` current at this stream position.
    pub(super) env_color: Color4,
    /// `G_SETPRIMCOLOR` current at this stream position.
    pub(super) prim_color: PrimColor,
    /// `G_SETFOGCOLOR` current at this stream position. Needed by the
    /// production blend-cycle wiring's `Fog` selector.
    pub(super) fog_color: Color4,
    /// `G_SETSCISSOR` current at this stream position. Seeding matters more
    /// here than for the color registers: a display list commonly sets the
    /// scissor once per frame and then submits several packets, so a
    /// per-packet reset would unscissor every packet after the first.
    pub(super) scissor: Option<crate::targets::RdpScissorRect>,
    /// `G_SETPRIMDEPTH` current at this stream position. Read by the CPU
    /// raster path's z-compare under `G_ZS_PRIM`.
    pub(super) prim_depth: Option<crate::state::PrimDepth>,
    /// `G_SETCIMG` current at this stream position.
    ///
    /// **The durable seed is load-bearing, not defensive.** The decoder
    /// already derives a texrect's declared `ColorFramebuffer` write
    /// accesses from `state.color_image()` -- durable state -- in
    /// `raw_dpc::plan_texture_rectangle`. Deriving the executor's
    /// [`ColorTargetKey`] from a packet-local `FillRectangle` instead made
    /// those two derivations disagree for any packet whose texrects follow
    /// an earlier packet's `SetColorImage`. One example was a
    /// packet of 14 texrects, 4 TMEM loads and **zero** fills, whose
    /// texrects every one declared a real four-access write run.
    pub(super) color_image: Option<ColorImage>,
    /// `G_SETZIMG` / `G_SETMASKIMG` physical RDRAM address current at this stream position.
    pub(super) z_image_address: Option<u32>,
    /// Every tile's `SetTile`/`SetTileSize` current at this stream position,
    /// indexed by the RDP's own 0..=7 tile index.
    ///
    /// The RDP's eight tile descriptors are durable registers, so a packet
    /// that re-declares none still has them. Seeding `[(None, None); 8]`
    /// made every texrect in such a packet a `TexrectUnboundTile` refusal:
    /// in one capture, the packet that follows the load-free texrect
    /// admission carries 46 texrects and an entirely empty tile table.
    ///
    /// The whole table, not tile 0 alone, because EVERY admitted draw
    /// names its own tile in its own wire word: a texture rectangle in
    /// word 1 bits 26:24, a raw triangle in word 0 bits 18:16. Tracking
    /// only tile 0 made every non-zero-tile texrect an `UnboundTile`
    /// refusal and made every non-zero-tile
    /// raw triangle silently bind tile 0's descriptor in the GPU uniform.
    pub(super) tiles: [(
        Option<fn64_render::NeutralTileDescriptor>,
        Option<fn64_render::NeutralTileSize>,
    ); 8],
    /// `SetConvert`/`SetKeyR`/`SetKeyGB` current at this stream position,
    /// read by the combiner's `K4`/`K5`/`KEY_CENTER`/`KEY_SCALE` inputs.
    pub(super) combiner_constants: crate::CombinerConstantRegisters,
}

impl RdpDrawState {
    /// Every durable RDP draw register as of `state`.
    pub(super) fn capture(state: &RdpState) -> Self {
        Self {
            other_mode: state.other_mode(),
            combine: state.combine(),
            blend_color: state.blend_color(),
            env_color: state.env_color(),
            prim_color: state.prim_color(),
            fog_color: state.fog_color(),
            scissor: state.scissor(),
            prim_depth: state.prim_depth(),
            color_image: state.color_image(),
            z_image_address: state.z_image().map(|z| z.address().get()),
            tiles: durable_neutral_tiles(state),
            combiner_constants: crate::CombinerConstantRegisters {
                convert: state.convert(),
                key_r: state.key_r(),
                key_gb: state.key_gb(),
            },
        }
    }

    /// Advances this running value by one state command, in plan order.
    ///
    /// The single implementation of the seed-then-track update rule, moved
    /// here verbatim from `PlanCollector`'s own `ExactRawDpcPlanVisitor`
    /// arms -- same order, same conditions. Commands this walk reads no
    /// field of leave the value untouched; they are still counted for
    /// `command_index` continuity by the caller.
    pub(super) fn apply(&mut self, state: &RdpStateCommand) {
        match state {
            RdpStateCommand::SetOtherMode { other_mode, .. } => {
                self.other_mode = OtherMode::from_wire(other_mode.high, other_mode.low);
            }
            RdpStateCommand::SetCombine { combine, .. } => {
                self.combine = CombineParams::from_wire(combine.low, combine.high);
            }
            RdpStateCommand::SetBlendColor { color, .. } => {
                self.blend_color = Color4::from_wire(color.value);
            }
            RdpStateCommand::SetEnvColor { color, .. } => {
                self.env_color = Color4::from_wire(color.value);
            }
            RdpStateCommand::SetPrimColor { color, .. } => {
                self.prim_color = PrimColor::from_wire(
                    u32::from(color.lod_frac) | (u32::from(color.lod_min) << 8),
                    color.color,
                );
            }
            RdpStateCommand::SetFogColor { color, .. } => {
                self.fog_color = Color4::from_wire(color.value);
            }
            RdpStateCommand::SetPrimDepth { depth, .. } => {
                // Reconstruct the wire form (`z` in bits 16:31, `dz` in
                // bits 0:15) so `PrimDepth::from_wire` re-applies the
                // 15-bit z / 16-bit dz masks the decoder used.
                self.prim_depth = Some(crate::state::PrimDepth::from_wire(
                    (u32::from(depth.z) << 16) | u32::from(depth.dz),
                ));
            }
            // Latched verbatim in wire quarter-pixels. Public libultra
            // `include/ultra64/gbi.h:4794-4837` encodes each coordinate
            // as a twelve-bit value scaled by four (or accepts the
            // fractional wire value directly).
            RdpStateCommand::SetScissor { scissor, .. } => {
                self.scissor = Some(crate::targets::RdpScissorRect::from_wire_quarter_pixels(
                    scissor.mode,
                    scissor.upper_left_x,
                    scissor.upper_left_y,
                    scissor.lower_right_x,
                    scissor.lower_right_y,
                ));
            }
            RdpStateCommand::SetColorImage { image, .. } => {
                self.color_image = Some(ColorImage::from_wire(
                    image_format(image.format),
                    pixel_size(image.size),
                    image.width,
                    image.address,
                ));
            }
            RdpStateCommand::SetZImage { address, .. } => {
                self.z_image_address = Some(*address);
            }
            RdpStateCommand::SetConvert { convert, .. } => {
                let [k0, k1, k2, k3, k4, k5] = convert.coefficients;
                self.combiner_constants.convert = Some(crate::state::SetConvertState {
                    k0,
                    k1,
                    k2,
                    k3,
                    k4,
                    k5,
                });
            }
            RdpStateCommand::SetKeyR { key, .. } => {
                self.combiner_constants.key_r = Some(crate::state::SetKeyRState {
                    width_r: key.width,
                    center_r: key.center,
                    scale_r: key.scale,
                });
            }
            RdpStateCommand::SetKeyGb { key, .. } => {
                self.combiner_constants.key_gb = Some(crate::state::SetKeyGbState {
                    width_g: key.width_g,
                    width_b: key.width_b,
                    center_g: key.center_g,
                    scale_g: key.scale_g,
                    center_b: key.center_b,
                    scale_b: key.scale_b,
                });
            }
            RdpStateCommand::SetTile {
                tile_index,
                descriptor,
                ..
            } => {
                if let Some(slot) = self.tiles.get_mut(usize::from(*tile_index)) {
                    slot.0 = Some(*descriptor);
                }
            }
            RdpStateCommand::SetTileSize {
                tile_index, size, ..
            } => {
                if let Some(slot) = self.tiles.get_mut(usize::from(*tile_index)) {
                    slot.1 = Some(*size);
                }
            }
            _ => {}
        }
    }

    /// Mirrors `TmemState::commit_load`'s hardware 10.2 tile-size write on
    /// `LoadTile`/`LoadTlut` so commands later in the same packet observe the
    /// same tile bounds as a cross-packet carry-in.
    pub(super) fn apply_tmem_load(&mut self, load: &fn64_render::TmemLoadSemantics) {
        if let Some(size) = crate::raw_dpc::tmem_load_tile_size(load) {
            if let Some(slot) = self.tiles.get_mut(usize::from(load.tile_index())) {
                slot.1 = Some(size);
            }
        }
    }
}

impl Default for RdpDrawState {
    fn default() -> Self {
        Self::capture(&RdpState::default())
    }
}

/// Every durable RDP register the execution walk may read before this
/// submission issues its first state command. One value represents one stream
/// instant; its fields cannot drift across the packet boundary independently.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub(super) struct RawDpcCarryIn {
    pub(super) draw: RdpDrawState,
    /// The rows each colour image keys in this submission: the decoder's
    /// record after planning it ([`Self::with_planned_rows`]), so the
    /// executor binds the keys the plan declared.
    pub(super) target_rows: crate::targets::ColorImageRows,
}

impl RawDpcCarryIn {
    pub(super) fn capture(state: &RdpState) -> Self {
        Self {
            draw: RdpDrawState::capture(state),
            target_rows: *state.target_rows(),
        }
    }

    /// This carry-in with the rows `planned` holds after its submission was
    /// planned.
    pub(super) fn with_planned_rows(self, planned: &RdpState) -> Self {
        Self {
            target_rows: *planned.target_rows(),
            ..self
        }
    }
}

/// Planning can cheaply rule out members whose command shape can never form
/// a compute segment. `ComputeCandidate` is deliberately not an execution
/// capability: exact program/TMEM/tile admission happens against captured
/// execution state and yields a separate move-only `ComputeEligibleTaskMember`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PlannedTaskCpuReason {
    NoRawTriangle(PlannedNoRawTriangleReason),
    MixedFillOrTexrect,
    DefinitelyCpu(TaskComputeAdmissionRefusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum PlannedNoRawTriangleReason {
    FillOnly,
    TexrectOnly,
    FillAndTexrect,
    TmemLoadOnly,
    FillAndTmemLoad,
    TexrectAndTmemLoad,
    FillTexrectAndTmemLoad,
    SyncStateOnly,
    NoOpOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ComputeProgramAttribution {
    Program(u32),
    MixedPrograms,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlannedTaskExecution {
    Cpu(PlannedTaskCpuReason),
    ComputeCandidate,
}

pub(super) struct PlannedRawDpcTaskMember {
    pub(super) carry_in: RawDpcCarryIn,
    pub(super) execution: PlannedTaskExecution,
    geometry: Option<super::presentation_geometry::MemberPlan>,
}

/// One pending value binds every member's carry-in state to its planning
/// disposition. It is installed only after the whole batch plans, so a
/// mid-batch failure cannot advance durable RDP state or leave parallel queue
/// prefixes for a later execution call to mis-pair.
pub(super) struct PlannedRawDpcTaskBatch {
    prefix: Option<prefix::Pending>,
    readback_mode: crate::DpcReadbackMode,
    pub(super) members: VecDeque<PlannedRawDpcTaskMember>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PresentedFieldDelivery {
    ConcreteDiagnostic,
    Source,
    PostVi,
}

/// The pure-Rust wgpu production raw-DPC backend. Owns its coordinator
/// outright -- there is exactly one route to one, at construction, per
/// `RawDpcBackendAuthority::into_coordinator`'s own doc comment.
pub struct WgpuBackend {
    private_prefix: Option<prefix::Pending>,
    prefix_storage: Vec<u8>,
    prefix_policy: prefix::Policy,
    pub(super) coordinator: RawDpcCoordinator<PhysicalTmemState>,
    /// Durable RDP registers carried across submissions. Planning forks a
    /// working copy and applies the returned `RdpStateDelta` back only on
    /// commit (skipping that would silently re-decode later submissions from
    /// default state). This includes the conversion and keying registers; the
    /// per-draw snapshot contains only registers read during execution.
    pub(super) rdp_state: RdpState,
    /// The matching successful plan's complete pre-delta register state.
    /// Captured immediately before `RdpState::apply`; execution consumes this
    /// value as a unit, so no register can be seeded from the packet's final
    /// state while a sibling is seeded from its carry-in state.
    pub(super) raw_dpc_carry_in_before_last_plan: Option<RawDpcCarryIn>,
    /// The one move-only task value retained by the explicitly batched plan
    /// seam. Ordinary planning never writes it.
    pub(super) pending_raw_dpc_task_batch: Option<PlannedRawDpcTaskBatch>,
    /// `Some` only after a successful `RenderBackend::create`; `try_new`
    /// never populates it. Always `Some` together with
    /// `triangle_target_extent`, never one without the other.
    pub(super) triangle_pipeline: Option<Box<TrianglePipelineRenderer>>,
    /// Exact-digest Graphics HLE admission catalog (`Fast3D`/`F3DEX`/`F3DEX2`/`S2DEX`).
    pub(super) hle_catalog: crate::hle::GraphicsHleCatalog,
    /// Presentation-only shadow HLE passes captured read-only during
    /// `process_task` for standard public Nintendo SDK microcodes while guest
    /// RDRAM execution proceeds bit-identically via LLE, attached when LLE's
    /// final `publish_raw_dpc` commits the exact framebuffer bytes.
    pub(super) pending_shadow_hle: Option<PendingShadowHlePresentation>,
    /// Monotonic Presentation-only graphics task sequence for opt-in HLE
    /// transform provenance capture (never enters guest state or saves).
    pub(super) hle_task_seq: u64,
    /// Most recent `process_task` HLE disposition (`Executed` or `FallbackToLle`).
    pub(super) last_hle_outcome: Option<crate::hle::GraphicsHleOutcome>,
    /// DP FullSync status observed by the most recent HLE-executed `process_task`.
    pub(super) last_dp_full_sync: fn64_render::DpFullSyncStatus,
    /// Lazily initialized GPU-resident RDP compute tile rasterizer session,
    /// sharing `triangle_pipeline`'s `wgpu::Device`/`wgpu::Queue` once first
    /// invoked. Live `execute_raw_dpc` draw routing uses this session by
    /// default whenever a GPU adapter is present, with shared `SetZImage`
    /// (`ZBufferKey`) residency and lazy fence-guarded RDRAM readbacks.
    pub(super) rdp_raster_session: Option<crate::targets::rdp_raster::session::GpuRdpRasterSession>,
    /// Committed color targets whose authoritative bytes have not yet been
    /// written back to guest RDRAM (kept independent of `rdp_raster_session`'s
    /// GPU dirty flag so CPU fallbacks and mode transitions never strand stale
    /// RDRAM bytes).
    pub(super) rdram_stale_color_targets: HashSet<ColorTargetKey>,
    /// Committed `SetZImage` depth buffers whose authoritative bytes have not
    /// yet been written back to guest RDRAM.
    pub(super) rdram_stale_z_buffers: HashSet<crate::targets::rdp_raster::ZBufferKey>,
    /// Isolated GPU RDP rasterizer session reserved for speculative HLE
    /// execution in [`RenderBackend::process_task`], keeping live raw-DPC
    /// residency in `rdp_raster_session` completely untouched until an HLE
    /// task commits atomically.
    pub(super) hle_raster_session: Option<crate::targets::rdp_raster::session::GpuRdpRasterSession>,
    /// The render-target extent for triangle draws, sized from `create`'s
    /// own `RenderConfig`. Always `Some` together with `triangle_pipeline`,
    /// never one without the other; replaced atomically with it on every
    /// `create()` call.
    pub(super) triangle_target_extent: Option<TriangleTargetExtent>,
    /// The most recent successful triangle draw's GPU-observed output.
    /// Replaced only when every triangle in a draw call succeeds; a
    /// failed draw leaves the prior value untouched. An explicit offline
    /// geometry span includes earlier packets on the same attachment.
    pub(super) triangle_draw_output: Option<TriangleDrawOutput>,
    #[cfg(feature = "host-gpu-tests")]
    collected_geometry_span: Option<Vec<crate::targets::TriangleFixture>>,
    /// Every launch-time probe/diagnostic boolean this backend holds,
    /// resolved ONCE at construction from the host's [`crate::WgpuKnobs`].
    ///
    /// Before task 2.2b these were seven loose `bool` fields, each read
    /// straight from the environment inside `try_new`. Collecting them lets
    /// a caller (a test, or `fn64-shell`) state the policy as a value
    /// instead of mutating the process environment, and puts every default
    /// in one documented place.
    pub(super) probes: ProbePolicy,
    /// Active only around an explicitly bounded offline replay window. The
    /// window retains each packet's typed compute fixtures until one final
    /// submit can prove exact intermediate target checkpoints.
    pub(super) compute_raster_checkpoint_probe: Option<ComputeRasterCheckpointProbe>,
    /// Most recent successful probe execution, consumed by the offline
    /// replay's phase accounting. An ineligible packet leaves this `None`.
    pub(super) compute_raster_probe_receipt: Option<ComputeRasterProbeReceipt>,
    /// Most recent packet whose guest-visible target was produced by the
    /// replacement chain rather than the CPU rasterizer.
    pub(super) compute_raster_replace_receipt: Option<ComputeRasterProbeReceipt>,
    pub(super) task_cpu_phase_census: Option<task_cpu_phase_census::Task>,
    pub(super) last_task_batch_execution_mechanism:
        Option<fn64_render::RawDpcTaskBatchExecutionMechanism>,
    pub(super) last_published_visual_target: Option<(
        fn64_render_ir::SubmissionIdentity,
        PublishedVisualTargetMarker,
    )>,
    /// The host-configured framebuffer extent from the most recent
    /// `RenderBackend::create` call, recorded *before* the GPU device
    /// request rather than inside its success branch.
    ///
    /// This is the only color-image height source this backend has: the
    /// RDP's `SetColorImage` carries `format`/`size`/`width`/`address` and
    /// **no height** field (`crate::ColorImage`), so an admitted
    /// `FillRectangle`'s `ColorTargetKey` must take its height from here.
    /// Deliberately separate from `triangle_target_extent` (which is only
    /// populated on GPU-device success): a `FillRectangle` is executed
    /// entirely CPU-side and has no adapter dependency, so gating fill
    /// admission on a real GPU would make an adapterless host silently
    /// unable to execute a command it is fully capable of executing.
    ///
    /// Honest nonclaim: this is a *host-configured* height, not a
    /// wire-decoded one. The RDP never states a color image's height, so a
    /// stream setting an offscreen color image of a different height would
    /// derive a `ColorTargetKey` whose range is wrong. A command outside
    /// that range surfaces loudly (`RectangleOutOfBounds` from
    /// `CandidateColorTarget::plan_rows`). An over-tall range that overlaps
    /// another target supersedes it at publication; guest writes stay exact
    /// because both targets reseed from guest RDRAM, but the superseded
    /// target loses its residency.
    pub(super) configured_target_extent: Option<TriangleTargetExtent>,
    /// `None` until the first admitted `FillRectangle` reaches
    /// `execute_raw_dpc_inner`. Built there, from that capture's own
    /// `PhysicalMemoryLayout` -- neither `try_new` nor `create` has a layout
    /// to build it from (`RenderConfig` carries a pixel extent, not an RDRAM
    /// byte size), and inventing one would be a fabricated fact. A later
    /// capture whose layout differs is rejected loudly by
    /// `ColorTargetRegistry::begin_candidate`'s existing
    /// `MemoryLayoutMismatch` check, never by silently rebuilding the
    /// registry and dropping every resident generation.
    pub(super) color_targets: Option<ColorTargetRegistry>,
    /// Set by `execute_raw_dpc_inner` when a fill staged an
    /// `InitializedCandidateColorTarget`; redeemed by `publish_raw_dpc`.
    /// See [`PendingFillPublication`].
    pub(super) pending_fill_publication: Option<PendingFillPublication>,
    /// Ordered color successors produced by one task batch. Each token is
    /// redeemed only by its own later per-submission publication.
    pub(super) task_batch_pending_fill_publications: VecDeque<PendingFillPublication>,
    /// The most recent successfully presented VI field, and nothing else.
    ///
    /// `None` until the first `present` succeeds. A `present` that returns a
    /// named refusal or a typed bounds/alignment error leaves the previous
    /// field in place rather than clearing it: the retrace that failed
    /// produced no image, and discarding the last good one would fabricate a
    /// black frame the VI never scanned out. A *successful* present always
    /// replaces it, so this is never an accumulated history.
    pub(super) presented_field: Option<crate::PresentedField>,
    pub(super) presented_source_field: Option<fn64_render::PresentedSourceField>,
    pub(super) presented_post_vi_field: Option<fn64_render::PresentedPostViField>,
    /// Preparation half of presentation geometry; travels with the backend.
    pub(super) geometry: super::presentation_geometry::LiveGeometry,
    /// Delivery selection (one explicit stage owner: source and post-VI
    /// receipts are different types and cannot both claim one presentation
    /// boundary) plus published geometry, shared with
    /// [`RenderBackend::concurrent_vi_presenter`]. See `committed_vi`.
    committed_vi: CommittedVi,
}

/// One completed game-derived hottest-state compute differential. The time
/// includes the prototype's uploads, dispatch, waits, and two readbacks; it
/// intentionally does not pretend those costs are shader-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeRasterProbeReceipt {
    pub(super) submission_count: u32,
    pub(super) batch_count: u32,
    pub(super) draw_count: u32,
    pub(super) target_pixels: u32,
    pub(super) admission_elapsed: Duration,
    pub(super) elapsed: Duration,
    pub(super) effects_elapsed: Duration,
}

impl ComputeRasterProbeReceipt {
    pub const fn submission_count(self) -> u32 {
        self.submission_count
    }

    pub const fn batch_count(self) -> u32 {
        self.batch_count
    }

    pub const fn draw_count(self) -> u32 {
        self.draw_count
    }

    pub const fn target_pixels(self) -> u32 {
        self.target_pixels
    }

    pub const fn elapsed(self) -> Duration {
        self.elapsed
    }

    pub const fn admission_elapsed(self) -> Duration {
        self.admission_elapsed
    }

    pub const fn effects_elapsed(self) -> Duration {
        self.effects_elapsed
    }
}

pub(super) struct ComputeRasterProbe {
    pub(super) ordinal: u64,
    pub(super) batch: ComputeRasterBatch,
    pub(super) extent: TriangleTargetExtent,
    pub(super) resident_bytes: Vec<u8>,
    pub(super) triangles: Box<[ComputeCoverageTriangle]>,
    pub(super) tmem: TmemGpuProjection,
    pub(super) tile: TileBindingParams,
    pub(super) expected_bytes: Vec<u8>,
}

/// Replay-only proof vehicle for the task transport: every packet must add
/// at least one complete probe, and every probe must begin with the exact
/// bytes produced by its predecessor. Those constraints make the retained
/// checkpoint limits real packet boundaries rather than a synthetic stream.
pub(super) struct ComputeRasterCheckpointProbe {
    pub(super) probes: Vec<ComputeRasterProbe>,
    pub(super) checkpoint_limits: Vec<usize>,
    pub(super) packet_count: usize,
    pub(super) restore_probe_enabled: bool,
}

impl ComputeRasterCheckpointProbe {
    pub(super) fn new(restore_probe_enabled: bool) -> Self {
        Self {
            probes: Vec::new(),
            checkpoint_limits: Vec::new(),
            packet_count: 0,
            restore_probe_enabled,
        }
    }

    pub(super) fn push_packet(
        &mut self,
        packet: Vec<ComputeRasterProbe>,
        has_target_write: bool,
    ) -> Result<(), WgpuRawDpcExecutionError> {
        if packet.is_empty() {
            if has_target_write {
                return Err(
                    WgpuRawDpcExecutionError::ComputeRasterCheckpointPacketIneligible {
                        packet: self.packet_count,
                    },
                );
            }
            self.packet_count += 1;
            return Ok(());
        }
        for (index, probe) in packet.iter().enumerate() {
            let previous = if index == 0 {
                self.probes.last()
            } else {
                Some(&packet[index - 1])
            };
            if let Some(previous) = previous {
                if probe.extent != previous.extent
                    || probe.batch.target() != previous.batch.target()
                    || probe.resident_bytes != previous.expected_bytes
                {
                    return Err(
                        WgpuRawDpcExecutionError::ComputeRasterCheckpointDiscontinuity {
                            previous_ordinal: previous.ordinal,
                            ordinal: probe.ordinal,
                        },
                    );
                }
            }
        }
        self.probes.extend(packet);
        self.checkpoint_limits.push(self.probes.len());
        self.packet_count += 1;
        Ok(())
    }
}

pub(super) struct ComputeRasterDispatch {
    pub(super) batch: ComputeRasterBatch,
    pub(super) extent: TriangleTargetExtent,
    pub(super) triangles: Box<[ComputeCoverageTriangle]>,
    pub(super) tmem: TmemGpuProjection,
    pub(super) tile: TileBindingParams,
}

pub(super) struct ComputeRasterProbeBuilder {
    pub(super) batch: ComputeRasterBatchBuilder,
    pub(super) extent: TriangleTargetExtent,
    pub(super) resident_bytes: Vec<u8>,
    pub(super) triangles: Vec<ComputeCoverageTriangle>,
    pub(super) shared_tmem_identity: Option<crate::TmemSnapshotIdentity>,
    pub(super) shared_tmem: Option<TmemGpuProjection>,
    pub(super) shared_tile: Option<TileBindingParams>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ComputeRasterProbePush {
    Admitted,
    SplitDispatch,
    Refused(ComputeRasterAdmissionRefusal),
}

impl ComputeRasterProbeBuilder {
    pub(super) fn new(candidate: &CandidateColorTarget, resident_bytes: Vec<u8>) -> Self {
        let key = candidate.key();
        Self {
            batch: ComputeRasterBatchBuilder::new(key, candidate.generation()),
            extent: TriangleTargetExtent {
                width: key.extent().width(),
                height: key.extent().height(),
            },
            resident_bytes,
            triangles: Vec::new(),
            shared_tmem_identity: None,
            shared_tmem: None,
            shared_tile: None,
        }
    }

    pub(super) fn push<S: crate::TmemByteSource + ?Sized>(
        &mut self,
        collector: &ExecutionCollector<'_>,
        candidate: &CandidateColorTarget,
        index: CommandIndex,
        tmem: &S,
    ) -> Result<ComputeRasterProbePush, WgpuRawDpcExecutionError> {
        let scheduled = &collector.plan.raw_triangle_commands[index];
        let draw = &collector.plan.triangles[scheduled.triangle_index].draw;
        let triangle = decode_scheduled_raw_triangle(collector, index)?;
        let program = match ComputeRasterProgramKey::try_admit(
            candidate.key(),
            draw.combine_params,
            draw.other_mode,
            triangle.flags().textured(),
        ) {
            Ok(program) => program,
            Err(reason) => return Ok(ComputeRasterProbePush::Refused(reason)),
        };
        let accesses = scheduled_raw_triangle_accesses(collector, candidate, index)?;
        let identity = crate::TmemByteSource::snapshot(tmem);
        let projection = crate::project_tmem(tmem);
        let tile = draw
            .tile_binding
            .with_lut_mode(draw.other_mode.texture_lut_mode());
        if self
            .shared_tmem_identity
            .is_some_and(|shared| shared != identity)
            || self.shared_tmem.is_some_and(|shared| shared != projection)
            || self.shared_tile.is_some_and(|shared| shared != tile)
        {
            return Ok(ComputeRasterProbePush::SplitDispatch);
        }
        let admission = match ComputeRasterDrawAdmission::try_new(
            candidate.key(),
            draw.scissor,
            scheduled.command_index,
            scheduled.triangle_index.get(),
            program,
            identity,
            accesses,
        ) {
            Ok(admission) => admission,
            Err(reason) => return Ok(ComputeRasterProbePush::Refused(reason)),
        };
        if let Err(reason) = self.batch.push(admission) {
            return Ok(ComputeRasterProbePush::Refused(reason));
        }
        self.shared_tmem_identity = Some(identity);
        self.shared_tmem = Some(projection);
        self.shared_tile = Some(tile);
        self.triangles.push(
            ComputeCoverageTriangle::from_raw(triangle)
                .with_material(draw.env_color, draw.prim_color)
                .with_program(program.shader_id()),
        );
        Ok(ComputeRasterProbePush::Admitted)
    }

    pub(super) fn finish_dispatch(self) -> Option<(ComputeRasterDispatch, Vec<u8>)> {
        Some((
            ComputeRasterDispatch {
                batch: self.batch.finish().ok()?,
                extent: self.extent,
                triangles: self.triangles.into_boxed_slice(),
                tmem: self.shared_tmem?,
                tile: self.shared_tile?,
            },
            self.resident_bytes,
        ))
    }

    pub(super) fn finish(
        self,
        ordinal: u64,
        expected_bytes: Vec<u8>,
    ) -> Option<ComputeRasterProbe> {
        let (dispatch, resident_bytes) = self.finish_dispatch()?;
        Some(ComputeRasterProbe {
            ordinal,
            batch: dispatch.batch,
            extent: dispatch.extent,
            resident_bytes,
            triangles: dispatch.triangles,
            tmem: dispatch.tmem,
            tile: dispatch.tile,
            expected_bytes,
        })
    }
}

pub(super) fn retain_compute_probe_draw<S: crate::TmemByteSource + ?Sized>(
    builder: &mut Option<ComputeRasterProbeBuilder>,
    collector: &ExecutionCollector<'_>,
    candidate: &CandidateColorTarget,
    index: CommandIndex,
    tmem: &S,
    resident_before: &[u8],
) -> Result<Option<ComputeRasterProbeBuilder>, WgpuRawDpcExecutionError> {
    if let Some(active) = builder.as_mut() {
        if active.push(collector, candidate, index, tmem)? == ComputeRasterProbePush::Admitted {
            return Ok(None);
        }
    }
    let previous = builder.take();
    let mut next = ComputeRasterProbeBuilder::new(candidate, resident_before.to_vec());
    if next.push(collector, candidate, index, tmem)? == ComputeRasterProbePush::Admitted {
        *builder = Some(next);
    }
    Ok(previous)
}

pub(super) fn flush_compute_probe(
    builder: &mut Option<ComputeRasterProbeBuilder>,
    ordinal: u64,
    expected_bytes: &[u8],
    probes: &mut Vec<ComputeRasterProbe>,
) {
    let Some(builder) = builder.take() else {
        return;
    };
    push_finished_compute_probe(builder, ordinal, expected_bytes, probes);
}

pub(super) fn push_finished_compute_probe(
    builder: ComputeRasterProbeBuilder,
    ordinal: u64,
    expected_bytes: &[u8],
    probes: &mut Vec<ComputeRasterProbe>,
) {
    if let Some(probe) = builder.finish(ordinal, expected_bytes.to_vec()) {
        probes.push(probe);
    }
}

pub(super) fn validate_compute_probe_output(
    first_probe: &ComputeRasterProbe,
    last_probe: &ComputeRasterProbe,
    actual_bytes: &[u8],
) -> Result<(), WgpuRawDpcExecutionError> {
    if actual_bytes.len() != last_probe.expected_bytes.len() {
        return Err(WgpuRawDpcExecutionError::ComputeRasterProbeLength {
            expected: last_probe.expected_bytes.len(),
            actual: actual_bytes.len(),
        });
    }
    let Some(byte) = actual_bytes
        .iter()
        .zip(&last_probe.expected_bytes)
        .position(|(actual, expected)| actual != expected)
    else {
        return Ok(());
    };
    let pixel = byte / 2;
    let pair = pixel * 2;
    let expected = u16::from_be_bytes([
        last_probe.expected_bytes[pair],
        last_probe.expected_bytes[pair + 1],
    ]);
    let actual = u16::from_be_bytes([actual_bytes[pair], actual_bytes[pair + 1]]);
    let first_draw = first_probe
        .batch
        .draws()
        .first()
        .expect("a sealed compute batch contains at least one draw");
    let last_draw = last_probe
        .batch
        .draws()
        .last()
        .expect("a sealed compute batch contains at least one draw");
    Err(WgpuRawDpcExecutionError::ComputeRasterProbeMismatch {
        ordinal: first_probe.ordinal,
        first_program: first_draw.program().words(),
        last_program: last_draw.program().words(),
        first_command_index: first_draw.command_index(),
        last_command_index: last_draw.command_index(),
        first_triangle_index: first_draw.triangle_index(),
        last_triangle_index: last_draw.triangle_index(),
        x: pixel as u32 % last_probe.extent.width,
        y: pixel as u32 / last_probe.extent.width,
        expected,
        actual,
    })
}

/// Threshold for evicting committed color targets. The registry can stay
/// above it after a large transaction. A new disjoint key evicts
/// the least recently installed resident that is committed to RDRAM and not
/// pinned by the current transaction (`ColorTargetRegistry`). A transaction
/// whose own targets hold every resident installs past this count instead:
/// its targets never overlap, so installed RDRAM bounds them. Resident color
/// and coverage buffers are `Arc`-backed copy-on-write, so cloning the
/// registry per task copies only metadata handles; 20 control ROMs never held
/// more than 4 residents.
pub(super) const COLOR_TARGET_REGISTRY_CAPACITY: usize = 6;

/// A later member may consume GPU writes while only the task's private
/// registry exists. Replay those reads before publishing the consumer so
/// a deferred clear cannot overwrite its newer Z cells at the next sync.
pub(super) enum TaskGpuReadback {
    Color(crate::targets::rdp_raster::SurfaceReadback),
    Depth(crate::targets::StagedDepthSurface),
}

/// One admitted color-target write, staged and validated during
/// `execute_raw_dpc` but deliberately **not yet published** into the
/// registry. Keyed by the submission it belongs to so `publish_raw_dpc` can
/// prove the capsule it is about to publish is the same submission that
/// staged this write -- never "whatever fill was staged last".
///
/// Why a deferred token rather than a held `ResidentPublication`: that type
/// exclusively borrows the registry, and the guest-commit call it would have
/// to be held across happens in `fn64-abi`, which reaches this backend only
/// through a `RefCell<Option<Box<dyn RenderBackend>>>` in a `with` block
/// that has already returned by then. A borrow cannot survive that; a token
/// can.
///
/// The staged guest writes live here alongside the
/// `InitializedCandidateColorTarget` so the token carries both halves of the
/// same staged fact and they cannot drift.
pub(super) struct PendingFillPublication {
    pub(super) readbacks: Vec<TaskGpuReadback>,
    pub(super) submission: fn64_render_ir::SubmissionIdentity,
    /// Earlier color targets published in the same packet before `color`
    /// (e.g. a Z-buffer clear preceding the main color-buffer clear/draws).
    pub(super) prior_targets: Vec<InitializedCandidateColorTarget>,
    /// Exact count of leading `guest_writes` contributed by each `prior_targets`
    /// entry in order; the remaining `guest_writes` belong to `color`.
    pub(super) prior_target_write_counts: Vec<usize>,
    pub(super) staged_depths: Vec<crate::targets::StagedDepthSurface>,
    pub(super) color: PendingColorPublication,
    /// Sparse publication already sealed from the same final accumulator
    /// that produced `guest_writes`. Present only while an ordered CPU member
    /// is waiting for [`OrderedCpuColorBatch::finish_member`] to retain the
    /// full accumulator as its successor input.
    pub(super) prepared_sparse_checkpoint: Option<SparseInitializedColorCheckpoint>,
    /// The exact N `CompletedWrite`s this fill contributed to the
    /// submission's `BackendEffectReport`, in journal order.
    pub(super) guest_writes: Vec<CompletedWrite>,
    pub(super) cpu_phase_attributed: bool,
    pub(super) exact_physical_coverage: bool,
    pub(super) execution_backend: ColorExecutionBackend,
}

#[derive(Clone, Copy)]
pub(super) enum PublishedVisualTargetMarker {
    Exact(ColorTargetKey),
    NoColorTarget,
    ComputeCoverageUnavailable,
}

pub(super) enum PendingColorPublication {
    Full(InitializedCandidateColorTarget),
    Sparse(SparseInitializedColorCheckpoint),
    DeferredGpuResident(crate::targets::DeferredGpuTargetPublication),
}

impl PendingColorPublication {
    pub(super) fn key(&self) -> ColorTargetKey {
        match self {
            Self::Full(initialized) => initialized.key(),
            Self::Sparse(checkpoint) => checkpoint.key(),
            Self::DeferredGpuResident(deferred) => deferred.key(),
        }
    }

    pub(super) fn full(&self) -> &InitializedCandidateColorTarget {
        match self {
            Self::Full(initialized) => initialized,
            Self::Sparse(_) => panic!("a sparse CPU checkpoint cannot enter a compute segment"),
            Self::DeferredGpuResident(_) => {
                panic!("a deferred GPU-resident color target has no materialized host buffer")
            }
        }
    }
}

impl PendingFillPublication {
    /// Visits each staged guest write with the exact bytes it will copy into
    /// RDRAM, in journal order -- the same slicing
    /// `committed_guest_render_target_bytes` hands the guest commit.
    pub(super) fn for_each_guest_write_payload(
        &self,
        mut visit: impl FnMut(fn64_render_ir::PhysicalRange, &[u8]),
    ) {
        if let PendingColorPublication::Sparse(checkpoint) = &self.color {
            assert!(
                self.prior_targets.is_empty(),
                "a sparse color publication never carries prior target runs"
            );
            for (write, payload) in self.guest_writes.iter().zip(checkpoint.payloads()) {
                let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
                else {
                    unreachable!("a sparse checkpoint seals only RDRAM writes")
                };
                visit(range, payload);
            }
            return;
        }
        let mut writes = self.guest_writes.as_slice();
        for (prior, &count) in self.prior_targets.iter().zip(&self.prior_target_write_counts) {
            let (own, rest) = writes.split_at(count);
            super::color::visit_target_write_payloads(prior, own, &mut visit);
            writes = rest;
        }
        if let PendingColorPublication::Full(full) = &self.color {
            super::color::visit_target_write_payloads(full, writes, &mut visit);
        }
    }

    /// Replays this pending publication's RGBA16 hidden-coverage updates onto
    /// `hidden` in exact execution order so a later aliased target in the same
    /// task batch observes the same partial coverage counts as durable
    /// publication would leave behind.
    pub(super) fn apply_hidden_coverage(&self, hidden: &mut crate::targets::RdramHiddenCoverage) {
        if let PendingColorPublication::Sparse(checkpoint) = &self.color {
            checkpoint.hidden_publication().apply_ref(hidden);
            return;
        }
        for prior in &self.prior_targets {
            let _ = hidden.try_apply_direct(
                prior.key(),
                prior.device_bytes().device_bytes(),
                prior.coverage(),
            );
        }
        if let PendingColorPublication::Full(full) = &self.color {
            let _ = hidden.try_apply_direct(
                full.key(),
                full.device_bytes().device_bytes(),
                full.coverage(),
            );
        }
    }
}

/// Where an ordered CPU member's starting image comes from.
#[derive(Debug)]
pub(super) enum OrderedMemberInput {
    /// The previous member's full image for the same key, moved.
    TailAccumulator((Vec<u8>, ColorCoverageState)),
    /// The registry resident the candidate chains from.
    DurableResident,
    /// No predecessor: guest seed plus the task's earlier writes.
    GuestSeed,
}

/// One move-only full target threaded across compatible adjacent CPU task
/// members. Each completed member yields a separate sparse publication
/// capability; this value retains only the image the next raster consumes.
pub(super) struct OrderedCpuColorBatch {
    pub(super) prefix: Option<Box<prefix::Raster>>,
    pub(super) prefix_reused: bool,
    pub(super) generations: ColorTargetExecutionBatch,
    pub(super) tail: Option<InitializedCandidateColorTarget>,
    pub(super) continuity: Option<OrderedCpuColorContinuity>,
    pub(super) active: Option<OrderedCpuCandidateReservation>,
}

impl OrderedCpuColorBatch {
    pub(super) fn new() -> Self {
        Self {
            generations: ColorTargetExecutionBatch::new(),
            prefix: None,
            prefix_reused: false,
            tail: None,
            continuity: None,
            active: None,
        }
    }

    pub(super) fn flush(&mut self, registry: &mut ColorTargetRegistry) -> Result<(), TargetError> {
        assert!(
            self.active.is_none(),
            "an ordered CPU color batch cannot flush an unfinished member"
        );
        if let Some(tail) = self.tail.take() {
            let segment = self
                .continuity
                .take()
                .expect("an ordered CPU tail has continuity authority")
                .finish(tail)?;
            registry.commit_owned_task_shadow_segment(segment)?;
        }
        self.generations = ColorTargetExecutionBatch::new();
        self.continuity = None;
        Ok(())
    }

    pub(super) fn begin_member(
        &mut self,
        registry: &mut ColorTargetRegistry,
        key: ColorTargetKey,
    ) -> Result<(CandidateColorTarget, OrderedMemberInput), TargetError> {
        assert!(
            self.active.is_none(),
            "an ordered CPU color candidate must complete before its successor begins"
        );
        if self.tail.as_ref().is_some_and(|tail| tail.key() != key) {
            self.flush(registry)?;
        }
        let (candidate, input) = self.generations.begin_candidate(registry, key)?;
        let reservation = OrderedCpuCandidateReservation::new(&candidate);
        let input = match input {
            TaskColorInput::PriorTaskCheckpoint => {
                let tail = self
                    .tail
                    .take()
                    .expect("a prior task checkpoint owns the CPU accumulator");
                assert_eq!(tail.key(), key);
                assert_eq!(Some(tail.generation()), candidate.predecessor());
                OrderedMemberInput::TailAccumulator(tail.into_task_accumulator())
            }
            TaskColorInput::DurableRegistry if candidate.predecessor().is_some() => {
                OrderedMemberInput::DurableResident
            }
            TaskColorInput::DurableRegistry | TaskColorInput::SupersededInTask { .. } => {
                OrderedMemberInput::GuestSeed
            }
        };
        self.active = Some(reservation);
        Ok((candidate, input))
    }

    pub(super) fn finish_member(
        &mut self,
        mut pending: PendingFillPublication,
    ) -> Result<PendingFillPublication, TargetError> {
        let Some(reservation) = self.active.take() else {
            assert!(
                pending.prepared_sparse_checkpoint.is_none(),
                "a prepared sparse checkpoint requires an active ordered CPU reservation"
            );
            return Ok(pending);
        };
        let prepared_sparse_checkpoint = pending.prepared_sparse_checkpoint.take();
        let PendingColorPublication::Full(initialized) = pending.color else {
            panic!("an ordered CPU member must complete with a full accumulator")
        };
        let checkpoint = match prepared_sparse_checkpoint {
            Some(checkpoint) => checkpoint,
            None => initialized.sparse_checkpoint(&pending.guest_writes)?,
        };
        self.continuity = Some(match self.continuity.take() {
            Some(continuity) => continuity.append(reservation, &initialized, &pending.guest_writes)?,
            None => OrderedCpuColorContinuity::start(reservation, &initialized, &pending.guest_writes)?,
        });
        self.tail = Some(initialized);
        pending.color = PendingColorPublication::Sparse(checkpoint);
        Ok(pending)
    }
}

/// Failure constructing a fresh [`WgpuBackend`]. Both sources are the T0
/// sealed session split's own fallible constructor
/// (`fn64_render::new_raw_dpc_roles`) and this crate's physical TMEM state
/// identity authority; neither is expected to fail in ordinary operation.
#[derive(Debug)]
pub enum WgpuBackendConstructionError {
    RawDpcRoles(ValidationError),
    PhysicalTmemState(PhysicalTmemError),
}

impl core::fmt::Display for WgpuBackendConstructionError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::RawDpcRoles(error) => write!(formatter, "raw-DPC role split failed: {error}"),
            Self::PhysicalTmemState(error) => {
                write!(
                    formatter,
                    "physical TMEM state construction failed: {error}"
                )
            }
        }
    }
}

impl std::error::Error for WgpuBackendConstructionError {}

/// Presentation-only shadow HLE capture waiting for the paired LLE raw-DPC
/// task batch to commit exact guest framebuffer bytes in `publish_raw_dpc`.
pub(super) struct PendingShadowHlePresentation {
    pending_provenance: Option<crate::hle::provenance::PendingHlePass>,
    pending_widescreen: Option<crate::hle::widescreen::PendingWidescreenPass>,
    pipeline_obs: crate::interpolation::SceneTransformPipeline,
}

impl WgpuBackend {
    /// Construct a fresh backend and its paired ABI session together. The
    /// session is the caller's (ABI-side, per T0's role split): this
    /// backend keeps only the paired `RawDpcBackendAuthority`, consumed
    /// immediately into its owned coordinator, exactly as
    /// `RawDpcBackendAuthority::into_coordinator`'s doc comment describes
    /// ("a backend obtains one exactly once, at construction").
    ///
    /// This is the measurement constructor: post-VI fields keep every scanned
    /// column, so frame hashes cover the edges a display never shows. A
    /// player host uses [`Self::try_new_with_knobs`], which blanks them.
    pub fn try_new() -> Result<(Self, RawDpcAbiSession), WgpuBackendConstructionError> {
        let (backend, session) = Self::try_new_with_knobs(&crate::WgpuKnobs::default())?;
        backend.geometry.control().set_vi_edge_blanking(false);
        Ok((backend, session))
    }

    /// Construct a backend whose probe/diagnostic policy is the host's,
    /// rather than the documented defaults `try_new` uses.
    ///
    /// This is the seam `fn64-shell` uses: it resolves one process-wide
    /// `Knobs` (flag > `fn64.toml` > `FN64_*` compat > default) and hands the
    /// wgpu slice of it here. Before task 2.2b this crate read those seven
    /// variables itself, at construction, with no way for a caller to state
    /// the policy except by mutating the process environment -- which no test
    /// could do safely in a shared-process test binary.
    ///
    /// Post-VI fields are what a display shows: the VI's horizontal guard
    /// bands are black
    /// ([`crate::PresentationGeometryControl::set_vi_edge_blanking`]).
    pub fn try_new_with_knobs(
        knobs: &crate::WgpuKnobs,
    ) -> Result<(Self, RawDpcAbiSession), WgpuBackendConstructionError> {
        let (session, authority) =
            fn64_render::new_raw_dpc_roles().map_err(WgpuBackendConstructionError::RawDpcRoles)?;
        let initial = PhysicalTmemState::try_new()
            .map_err(WgpuBackendConstructionError::PhysicalTmemState)?;
        let geometry = super::presentation_geometry::LiveGeometry::default();
        geometry.control().set_vi_edge_blanking(true);
        let probes = ProbePolicy::from_knobs(knobs);
        Ok((
            Self {
                coordinator: authority.into_coordinator(initial),
                rdp_state: RdpState::default(),
                raw_dpc_carry_in_before_last_plan: None,
                pending_raw_dpc_task_batch: None,
                private_prefix: None,
                prefix_storage: Vec::new(),
                prefix_policy: prefix::Policy::default(),
                triangle_pipeline: None,
                hle_catalog: crate::hle::GraphicsHleCatalog::new(),
                pending_shadow_hle: None,
                hle_task_seq: 0,
                last_hle_outcome: None,
                last_dp_full_sync: fn64_render::DpFullSyncStatus::Unidentified,
                rdp_raster_session: None,
                rdram_stale_color_targets: HashSet::new(),
                rdram_stale_z_buffers: HashSet::new(),
                hle_raster_session: None,
                triangle_target_extent: None,
                triangle_draw_output: None,
                #[cfg(feature = "host-gpu-tests")]
                collected_geometry_span: None,
                probes,
                compute_raster_checkpoint_probe: None,
                compute_raster_probe_receipt: None,
                compute_raster_replace_receipt: None,
                task_cpu_phase_census: None,
                last_task_batch_execution_mechanism: None,
                last_published_visual_target: None,
                configured_target_extent: None,
                color_targets: None,
                pending_fill_publication: None,
                task_batch_pending_fill_publications: VecDeque::new(),
                presented_field: None,
                presented_source_field: None,
                presented_post_vi_field: None,
                committed_vi: CommittedVi::new(geometry.committed(), probes.dpc_readback_mode),
                geometry,
            },
            session,
        ))
    }

    /// Returns the active [`crate::DpcReadbackMode`] policy governing live
    /// GPU-routed `execute_raw_dpc` packets.
    pub const fn dpc_readback_mode(&self) -> crate::DpcReadbackMode {
        self.probes.dpc_readback_mode
    }

    /// Updates the live [`crate::DpcReadbackMode`] policy.
    ///
    /// When transitioning from `DeferredGpuResident` back to
    /// `MaterializeHostDigest`, all currently dirty GPU-resident color and
    /// depth surfaces are lazily materialized into `ColorTargetRegistry` first
    /// so no subsequent host-digest consumer observes an unmaterialized resident.
    pub fn set_dpc_readback_mode(
        &mut self,
        mode: crate::DpcReadbackMode,
    ) -> Result<(), RenderError> {
        if mode == crate::DpcReadbackMode::MaterializeHostDigest {
            self.materialize_all_dirty_gpu_surfaces_into_registry()?;
        }
        self.probes.dpc_readback_mode = mode;
        self.committed_vi.lock().set_dpc_readback_mode(mode);
        Ok(())
    }

    fn materialize_all_dirty_gpu_surfaces_into_registry(&mut self) -> Result<(), RenderError> {
        let Some(session) = self.rdp_raster_session.as_mut() else {
            return Ok(());
        };
        let dirty_colors = session.all_dirty_color_keys();
        let dirty_depths = session.all_dirty_z_keys();
        if dirty_colors.is_empty() && dirty_depths.is_empty() {
            return Ok(());
        }
        let Some(registry) = self.color_targets.as_mut() else {
            return Ok(());
        };
        let mut vi_host_overlays: Vec<(ColorTargetKey, Vec<u8>, crate::targets::ColorCoverageState)> =
            Vec::new();
        for key in dirty_colors {
            let Some((surface_gen, rb)) = session
                .materialize_or_cached_committed(key)
                .map_err(|err| RenderError::Backend {
                    backend: "render-wgpu/gpu-rdp-sync",
                    reason: err.to_string(),
                })?
            else {
                continue;
            };
            if self.rdram_stale_color_targets.contains(&key) {
                vi_host_overlays.push((key, rb.bytes.clone(), rb.coverage.clone()));
            }
            registry
                .materialize_deferred_resident(key, surface_gen, rb.bytes, rb.coverage)
                .map_err(|err| RenderError::Backend {
                    backend: "render-wgpu/gpu-rdp-sync",
                    reason: err.to_string(),
                })?;
        }
        for z_key in dirty_depths {
            let Some(z_rb) = session
                .materialize_z_or_cached_committed(z_key)
                .map_err(|err| RenderError::Backend {
                    backend: "render-wgpu/gpu-rdp-sync",
                    reason: err.to_string(),
                })?
            else {
                continue;
            };
            registry.publish_depth_surface(&crate::targets::StagedDepthSurface {
                address: z_key.address().get(),
                extent: z_key.extent(),
                cells: std::sync::Arc::new(z_rb.cells),
            });
        }
        let mut committed = self.committed_vi.lock();
        for (key, bytes, cov) in vi_host_overlays {
            committed.publish_host_pending_rdram_sync(key, bytes, cov);
        }
        committed.set_hidden_coverage(registry.hidden_coverage());
        Ok(())
    }

    /// The color and depth keys whose guest bytes are stale in `range`, closed
    /// over aliasing: a color writeback needs the depth drawn over it, and a
    /// depth writeback must land after the color it was drawn over.
    fn guest_stale_keys_reached_from(
        &self,
        range: fn64_render_ir::PhysicalRange,
    ) -> (
        Vec<ColorTargetKey>,
        Vec<crate::targets::rdp_raster::ZBufferKey>,
    ) {
        let mut color_keys: Vec<ColorTargetKey> = Vec::new();
        let mut z_keys: Vec<crate::targets::rdp_raster::ZBufferKey> = Vec::new();
        let mut frontier = vec![range];
        while let Some(reach) = frontier.pop() {
            let session = self.rdp_raster_session.as_ref();
            let colors = self
                .rdram_stale_color_targets
                .iter()
                .copied()
                .filter(|key| crate::targets::physical_ranges_overlap(key.range(), reach))
                .chain(
                    session
                        .into_iter()
                        .flat_map(|s| s.dirty_committed_color_keys_overlapping(reach)),
                );
            for key in colors {
                if !color_keys.contains(&key) {
                    color_keys.push(key);
                    frontier.push(key.range());
                }
            }
            let depths = self
                .rdram_stale_z_buffers
                .iter()
                .copied()
                .filter(|z_key| z_key.overlaps_range(reach))
                .chain(
                    session
                        .into_iter()
                        .flat_map(|s| s.dirty_committed_z_keys_overlapping(reach)),
                );
            for z_key in depths {
                if !z_keys.contains(&z_key) {
                    z_keys.push(z_key);
                    frontier.push(z_key.range());
                }
            }
        }
        (color_keys, z_keys)
    }

    fn sync_all_gpu_resident_to_rdram(&mut self, rdram: &mut [u8]) -> Result<(), RenderError> {
        if self.rdram_stale_color_targets.is_empty()
            && self.rdram_stale_z_buffers.is_empty()
            && self
                .rdp_raster_session
                .as_ref()
                .is_none_or(|s| s.all_dirty_color_keys().is_empty() && s.all_dirty_z_keys().is_empty())
        {
            return Ok(());
        }
        let end = u32::try_from(rdram.len()).unwrap_or(u32::MAX);
        if end == 0 {
            return Ok(());
        }
        let full_range = fn64_render_ir::PhysicalRange::try_new(0, end)
            .map_err(|err| RenderError::Backend {
                backend: "render-wgpu/gpu-rdp-sync",
                reason: err.to_string(),
            })?;
        let _ = self.sync_gpu_resident_rdram_range(full_range, rdram)?;
        Ok(())
    }

    /// Admits one exact 4 KiB IMEM SHA-256 digest for Graphics HLE execution
    /// behind `GraphicsTaskExecutionPolicy::HleOptimized`.
    pub fn admit_hle_ucode(
        &mut self,
        digest: crate::hle::UcodeDigest,
        ucode: crate::hle::KnownGraphicsUcode,
    ) {
        self.hle_catalog.admit_digest(digest, ucode);
    }

    /// Computes and admits the exact SHA-256 digest of a complete 4 KiB IMEM
    /// bank for Graphics HLE execution behind
    /// `GraphicsTaskExecutionPolicy::HleOptimized`.
    pub fn admit_hle_imem_text(
        &mut self,
        imem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
        ucode: crate::hle::KnownGraphicsUcode,
    ) -> crate::hle::UcodeDigest {
        self.hle_catalog.admit_imem_text(imem, ucode)
    }

    /// Most recent `process_task` Graphics HLE disposition, if any.
    pub fn last_hle_outcome(&self) -> Option<&crate::hle::GraphicsHleOutcome> {
        self.last_hle_outcome.as_ref()
    }

    /// Snapshot the retained VI-associated HLE provenance view samples (at most
    /// the newest two distinct scenes per view within the 8 MiB metadata cap).
    #[cfg(test)]
    pub(crate) fn retained_hle_view_samples(
        &self,
    ) -> Vec<Arc<crate::hle::provenance::HleViewSample>> {
        self.committed_vi.lock().geometry.hle_retained_view_samples()
    }

    /// Count of committed HLE provenance passes currently indexed for VI
    /// association.
    #[cfg(test)]
    pub(crate) fn committed_hle_pass_count(&self) -> usize {
        self.committed_vi.lock().geometry.hle_committed_pass_count()
    }

    /// Notify committed HLE provenance of an external raw RDRAM write overlapping
    /// `range` so overlapping target tags are invalidated even when visible
    /// bytes happen to match (§2.1 #4).
    pub fn invalidate_hle_provenance_for_raw_write(&mut self, range: fn64_render_ir::PhysicalRange) {
        self.committed_vi
            .lock()
            .invalidate_gpu_color_overlapping(range);
    }

    /// Fault-injection seam for tests verifying atomic HLE provenance discard
    /// when a later execution run fails or staging budget is exceeded.
    #[cfg(test)]
    pub(crate) fn process_task_with_fault_injection(
        &mut self,
        rdram: &mut [u8],
        rsp_memory: &mut fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
        fail_on_run_index: Option<usize>,
        max_staged_bytes: usize,
    ) -> Result<fn64_render::FrameStatus, RenderError> {
        self.process_task_inner(rdram, rsp_memory, task, fail_on_run_index, max_staged_bytes)
    }

    /// The most recently presented VI field, or `None` before the first
    /// successful `present`.
    ///
    /// Exposed for diagnostics and tests, mirroring `physical_tmem()` and
    /// `color_targets()`'s convention on this struct. This is the retrieval
    /// half of `RenderBackend::present`'s own contract for a headless
    /// backend ("finalize it as retrievable").
    pub fn presented_field(&self) -> Option<&crate::PresentedField> {
        self.presented_field.as_ref()
    }

    /// Headless diagnostics must allow the software adapter's first draw to
    /// compile shaders. Live presentation uses its own deadlines.
    pub fn diagnostic_wait_timeout(&self, hardware_timeout: Duration) -> Duration {
        self.triangle_pipeline
            .as_ref()
            .filter(|pipeline| pipeline.device().adapter_info().device_type == wgpu::DeviceType::Cpu)
            .map_or(hardware_timeout, |pipeline| pipeline.poll_timeout())
    }

    /// A control handle can outlive the trait-object handoff at shell startup.
    pub fn presentation_geometry_control(&self) -> super::PresentationGeometryControl {
        self.geometry.control()
    }

    /// Select move-only shell-compatible source-field delivery. Direct
    /// backend users retain the filtered `presented_field` behavior unless
    /// they explicitly commit to consuming this source receipt.
    pub fn enable_presented_source_field_delivery(&mut self) {
        self.committed_vi
            .lock()
            .select_delivery(PresentedFieldDelivery::Source);
        self.presented_source_field = None;
        self.presented_post_vi_field = None;
        self.presented_field = None;
    }

    /// Consume the most recent game-derived compute-raster probe timing.
    /// `None` means either probing is disabled or the last packet was not
    /// one closed hottest-state batch.
    pub fn take_compute_raster_probe_receipt(&mut self) -> Option<ComputeRasterProbeReceipt> {
        self.compute_raster_probe_receipt.take()
    }

    /// Diagnostic replay control. It changes only whether an additional
    /// CPU/compute differential is collected; production pixels and the CPU
    /// execution path are unchanged.
    pub fn set_compute_raster_probe_enabled(&mut self, enabled: bool) {
        self.probes.compute_raster_probe_enabled = enabled;
        self.compute_raster_probe_receipt = None;
    }

    /// Selects ordered on-device chaining for the diagnostic compute probe.
    /// Enabling this does not enable probing by itself.
    pub fn set_compute_raster_chain_probe_enabled(&mut self, enabled: bool) {
        self.probes.compute_raster_chain_probe_enabled = enabled;
        self.compute_raster_probe_receipt = None;
    }

    /// Begin an offline task-window checkpoint differential. Normal CPU
    /// execution, guest commits, and publication remain packet-local; only
    /// the additional compute fixtures are retained until `finish`.
    pub fn begin_compute_raster_checkpoint_probe(&mut self) {
        assert!(
            self.compute_raster_checkpoint_probe.is_none(),
            "compute-raster checkpoint probe already active"
        );
        let restore_probe_enabled = self.probes.compute_raster_probe_enabled;
        self.probes.compute_raster_probe_enabled = true;
        self.compute_raster_probe_receipt = None;
        self.compute_raster_checkpoint_probe =
            Some(ComputeRasterCheckpointProbe::new(restore_probe_enabled));
    }

    /// Submit the retained task window once and compare the GPU target at
    /// every original packet boundary with that packet's CPU-produced bytes.
    pub fn finish_compute_raster_checkpoint_probe(
        &mut self,
    ) -> Result<ComputeRasterProbeReceipt, RenderError> {
        let retained = self
            .compute_raster_checkpoint_probe
            .take()
            .expect("compute-raster checkpoint probe is not active");
        self.probes.compute_raster_probe_enabled = retained.restore_probe_enabled;
        let first = retained
            .probes
            .first()
            .expect("an active checkpoint probe accepted at least one packet");
        let dispatches: Vec<_> = retained
            .probes
            .iter()
            .map(|probe| ComputeHotColorDispatch {
                triangles: &probe.triangles,
                tmem: &probe.tmem,
                tile: probe.tile,
                first_row: 0,
                row_count: probe.extent.height,
                first_column: 0,
                column_count: probe.extent.width,
            })
            .collect();
        let pipeline = self
            .triangle_pipeline
            .as_mut()
            .ok_or(WgpuRawDpcExecutionError::TriangleDrawBeforeCreate)
            .map_err(RenderError::from)?;
        let started = Instant::now();
        let outputs = pipeline
            .compute_triangle_hot_color_chain_checkpoints(
                first.extent,
                &first.resident_bytes,
                &dispatches,
                &retained.checkpoint_limits,
            )
            .map_err(WgpuRawDpcExecutionError::TriangleDraw)
            .map_err(RenderError::from)?;
        let mut outputs = ExactCheckpointImages::try_new(outputs, retained.checkpoint_limits.len())
            .map_err(RenderError::from)?;
        for &limit in &retained.checkpoint_limits {
            let actual = outputs.take_next();
            let last = &retained.probes[limit - 1];
            validate_compute_probe_output(first, last, &actual).map_err(RenderError::from)?;
        }
        outputs.finish();
        let elapsed = started.elapsed();
        let draw_count = retained.probes.iter().try_fold(0u32, |count, probe| {
            count.checked_add(u32::try_from(probe.batch.draws().len()).ok()?)
        });
        Ok(ComputeRasterProbeReceipt {
            submission_count: 1,
            batch_count: u32::try_from(retained.probes.len())
                .expect("bounded checkpoint batch count fits u32"),
            draw_count: draw_count.expect("bounded checkpoint draw count fits u32"),
            target_pixels: first.extent.width * first.extent.height,
            admission_elapsed: Duration::ZERO,
            elapsed,
            effects_elapsed: Duration::ZERO,
        })
    }

    /// Selects the transaction-integrated compute replacement for eligible
    /// packets. It remains an explicit A/B control until live certification.
    pub fn set_compute_raster_replace_enabled(&mut self, enabled: bool) {
        self.probes.compute_raster_replace_enabled = enabled;
        self.compute_raster_replace_receipt = None;
    }

    pub fn take_compute_raster_replace_receipt(&mut self) -> Option<ComputeRasterProbeReceipt> {
        self.compute_raster_replace_receipt.take()
    }

    pub fn set_task_compute_raster_enabled(&mut self, enabled: bool) {
        self.probes.task_compute_raster_enabled = enabled;
    }

    pub fn set_task_cpu_color_batch_enabled(&mut self, enabled: bool) {
        self.probes.task_cpu_color_batch_enabled = enabled;
    }

    /// The currently-published physical TMEM state. Exposed for diagnostics
    /// and tests; production callers reach committed TMEM content only
    /// through this same coordinator-owned value.
    pub fn physical_tmem(&self) -> &PhysicalTmemState {
        self.coordinator.physical()
    }

    /// The current durable logical RDP state. Exposed for diagnostics and
    /// tests; advances only through a successful `plan_raw_dpc` call.
    pub fn rdp_state(&self) -> &RdpState {
        &self.rdp_state
    }

    /// The resident color targets this backend has published, or `None` if
    /// no admitted `FillRectangle` has ever reached execution (the registry
    /// is built lazily, from the first admitted fill's own capture layout).
    /// Exposed for diagnostics and tests, mirroring `physical_tmem()`'s own
    /// convention on this struct.
    pub fn color_targets(&self) -> Option<&ColorTargetRegistry> {
        self.color_targets.as_ref()
    }

    /// Whether a staged-but-unpublished fill token is currently held.
    /// Exposed for the nonmutation tests, which must be able to prove a
    /// rejected fill left no token behind.
    pub fn has_pending_fill_publication(&self) -> bool {
        self.pending_fill_publication.is_some()
            || !self.task_batch_pending_fill_publications.is_empty()
    }

    /// Whether `create_inner` recorded the host-configured framebuffer extent.
    ///
    /// Exposed for the adapterless harness, which asserts the extent survived
    /// a `NoAdapter` create rather than reaching into the field itself.
    #[cfg(any(test, feature = "conformance-runner"))]
    pub(crate) fn has_configured_target_extent(&self) -> bool {
        self.configured_target_extent.is_some()
    }

    /// Keep adapterless conformance fixtures on the authoritative CPU raster
    /// path after `create_inner` has proved that no diagnostic GPU is
    /// available. Real backend construction still returns `NoAdapter`, and
    /// host-GPU tests still require successful creation before reaching this
    /// test-only seam.
    #[cfg(test)]
    pub(crate) fn disable_adapterless_gpu_diagnostic(&mut self) {
        assert!(
            self.triangle_pipeline.is_none(),
            "an adapterless fallback cannot discard a live triangle pipeline"
        );
        self.probes.gpu_triangle_draw_enabled = false;
    }

    /// Match the production play-path default (`WgpuKnobs::default()` has
    /// `gpu_triangle_draw = false`) in tests that exercise authoritative CPU
    /// raster modes (`IM_RD=1`, `CVG_DST_SAVE`, etc.) that the diagnostic GPU
    /// triangle pipeline intentionally refuses.
    #[cfg(test)]
    pub(crate) fn disable_gpu_triangle_draw_for_test(&mut self) {
        self.probes.gpu_triangle_draw_enabled = false;
        self.probes.project_gpu_tmem = false;
    }

    /// `RenderBackend::create`'s body: block once, synchronously, on
    /// `UninitializedTrianglePipeline::request()`, storing the resulting
    /// renderer or reporting a richly-typed failure. Tests call this to assert
    /// on the exact `WgpuCreateError` variant -- specifically
    /// distinguishing a genuine `NoAdapter` from any other failure --
    /// which `RenderBackend::create`'s own `Result<(), RenderError>`
    /// signature cannot preserve once converted (`RenderError::Backend`'s
    /// `reason` is a plain `String`).
    ///
    /// Also derives and stores `triangle_target_extent` from `cfg`
    /// (§1e: `TriangleTargetExtent { width: cfg.width, height:
    /// cfg.height }`, an identity mapping -- no RDP viewport/scissor
    /// concept exists to derive anything narrower from), so a later
    /// triangle draw knows what render-target size to use without `cfg`
    /// being threaded through every call.
    pub(crate) fn create_inner(&mut self, cfg: &RenderConfig) -> Result<(), WgpuCreateError> {
        // Recorded before the device request, unlike `triangle_target_extent`
        // below: an admitted `FillRectangle` is executed entirely CPU-side
        // and needs only this host-configured height, so a host with no GPU
        // adapter must still be able to execute one. See
        // `configured_target_extent`'s own doc for the nonclaim this carries.
        self.configured_target_extent = Some(TriangleTargetExtent {
            width: cfg.width,
            height: cfg.height,
        });
        // **The same height, given to the DECODER.** `plan_raw_triangle`
        // declares one write per covered scanline and `SetColorImage` carries
        // no height, so without this the decoder's only bound is installed
        // RDRAM -- and a triangle taller than the target declares ranges past
        // its end, which `verify_accesses_inside` then refuses for the whole
        // packet. Set from the SAME `cfg` field as `configured_target_extent`
        // above, on the same line of control flow, so the decoder's bound and
        // the executor's extent cannot drift apart.
        self.rdp_state.set_color_target_height(cfg.height);
        let outcome = pollster::block_on(
            UninitializedTrianglePipeline::new(HeadlessBackend::default()).request(),
        )
        .map_err(WgpuCreateError::Request)?;
        match outcome {
            TrianglePipelineDeviceOutcome::Ready(renderer) => {
                let prewarm_deferred =
                    self.probes.dpc_readback_mode == crate::DpcReadbackMode::DeferredGpuResident;
                let device_for_vi = prewarm_deferred.then(|| {
                    (
                        renderer.device().clone(),
                        renderer.queue().clone(),
                        renderer.device_token(),
                    )
                });
                self.triangle_pipeline = Some(renderer);
                // Reset any prior session tied to an older `wgpu::Device`; the
                // new session is created lazily on first `submit_gpu_rdp_batch`
                // (or prewarmed below in `DeferredGpuResident` mode to keep
                // compute-shader compilation off the first gameplay frame).
                self.rdp_raster_session = None;
                self.rdram_stale_color_targets.clear();
                self.rdram_stale_z_buffers.clear();
                self.color_targets = None;
                self.committed_vi.lock().clear_gpu_color_targets();
                self.hle_raster_session = None;
                self.pending_shadow_hle = None;
                self.triangle_target_extent = Some(TriangleTargetExtent {
                    width: cfg.width,
                    height: cfg.height,
                });
                if let Some((device, queue, device_token)) = device_for_vi {
                    let _ = self.ensure_rdp_raster_session();
                    self.committed_vi
                        .lock()
                        .prewarm_gpu_vi_scanout(&device, &queue, device_token);
                }
                Ok(())
            }
            TrianglePipelineDeviceOutcome::NoAdapter(no_adapter) => {
                Err(WgpuCreateError::NoAdapter(no_adapter))
            }
        }
    }

    /// Ensures the lazily initialized [`crate::targets::rdp_raster::session::GpuRdpRasterSession`]
    /// exists on this backend, sharing `triangle_pipeline`'s device/queue.
    fn ensure_rdp_raster_session(
        &mut self,
    ) -> Result<
        &mut crate::targets::rdp_raster::session::GpuRdpRasterSession,
        crate::targets::rdp_raster::RdpRasterError,
    > {
        if self.rdp_raster_session.is_none() {
            let renderer = self.triangle_pipeline.as_ref().ok_or_else(|| {
                crate::targets::rdp_raster::RdpRasterError::GpuUnsupported(
                    "GPU RDP raster session requires WgpuBackend::create()".into(),
                )
            })?;
            self.rdp_raster_session = Some(
                crate::targets::rdp_raster::session::GpuRdpRasterSession::new(
                    renderer.device().clone(),
                    renderer.queue().clone(),
                ),
            );
        }
        Ok(self
            .rdp_raster_session
            .as_mut()
            .expect("session initialized immediately above"))
    }

    /// Ensures the isolated HLE [`crate::targets::rdp_raster::session::GpuRdpRasterSession`]
    /// exists on this backend, sharing `triangle_pipeline`'s device/queue while
    /// keeping live raw-DPC residency untouched during speculative HLE runs.
    fn ensure_hle_raster_session(
        &mut self,
    ) -> Result<
        &mut crate::targets::rdp_raster::session::GpuRdpRasterSession,
        crate::targets::rdp_raster::RdpRasterError,
    > {
        if self.hle_raster_session.is_none() {
            let renderer = self.triangle_pipeline.as_ref().ok_or_else(|| {
                crate::targets::rdp_raster::RdpRasterError::GpuUnsupported(
                    "GPU HLE raster session requires WgpuBackend::create()".into(),
                )
            })?;
            self.hle_raster_session = Some(
                crate::targets::rdp_raster::session::GpuRdpRasterSession::new(
                    renderer.device().clone(),
                    renderer.queue().clone(),
                ),
            );
        }
        Ok(self
            .hle_raster_session
            .as_mut()
            .expect("session initialized immediately above"))
    }

    #[cfg(test)]
    pub(crate) fn process_task_with_injected_run_failure(
        &mut self,
        rdram: &mut [u8],
        rsp_memory: &mut fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
        fail_on_run_index: Option<usize>,
    ) -> Result<fn64_render::FrameStatus, RenderError> {
        self.process_task_inner(
            rdram,
            rsp_memory,
            task,
            fail_on_run_index,
            crate::hle::execute::MAX_HLE_STAGED_BYTES,
        )
    }

    #[cfg(test)]
    pub(crate) fn process_task_with_staging_budget(
        &mut self,
        rdram: &mut [u8],
        rsp_memory: &mut fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
        max_staged_bytes: usize,
    ) -> Result<fn64_render::FrameStatus, RenderError> {
        self.process_task_inner(rdram, rsp_memory, task, None, max_staged_bytes)
    }

    #[cfg(test)]
    pub(crate) fn color_targets_ref(&self) -> Option<&ColorTargetRegistry> {
        self.color_targets.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn color_targets_mut(&mut self) -> Option<&mut ColorTargetRegistry> {
        self.color_targets.as_mut()
    }

    /// Pure, read-only Presentation-only HLE observation for both `process_task`
    /// fallback and raw MMIO-kicked `M_GFXTASK` (`observe_raw_gfx_task`).
    /// Never mutates guest RDRAM, `rdp_state`, `coordinator`, or RSP memory.
    fn observe_presentation_hle_task(
        &mut self,
        rdram: &[u8],
        rsp_memory: &fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
        digest: crate::hle::UcodeDigest,
    ) {
        self.pending_shadow_hle = None;
        let capture_enabled = self.geometry.control().hle_capture_needed();
        let widescreen_enabled = self.geometry.control().widescreen_mode().is_widened();
        if !capture_enabled {
            self.committed_vi.lock().geometry.sync_capture_generation();
        }
        if !widescreen_enabled && self.geometry.control().has_hle_widescreen_entries() {
            self.committed_vi.lock().geometry.clear_hle_widescreen();
        }
        if (capture_enabled || widescreen_enabled)
            && !self.coordinator.has_unpublished_completion()
        {
            if let Some(configured_extent) = self.configured_target_extent {
                let dmem = rsp_memory.bank(fn64_runtime::RspMemoryBank::Dmem);
                if let Some(profile) =
                    self.hle_catalog
                        .identify_presentation_ucode(dmem, rdram, task)
                {
                    let observer = if capture_enabled {
                        self.hle_task_seq = self.hle_task_seq.wrapping_add(1);
                        Some(crate::hle::provenance::HleProvenanceObserver::new(
                            crate::interpolation::scene::TaskSeq::new(self.hle_task_seq),
                            profile.ucode,
                            digest,
                            task.data_ptr & 0x00ff_ffff,
                        ))
                    } else {
                        None
                    };
                    let widescreen_recorder = widescreen_enabled
                        .then(crate::hle::widescreen::HleWidescreenRecorder::new);
                    match crate::hle::lower_display_list_for_presentation(
                        profile,
                        rdram,
                        task,
                        self.rdp_state.other_mode(),
                        observer,
                        widescreen_recorder,
                    ) {
                        Ok(lowered) => {
                            match crate::hle::execute::extract_presentation_passes_readonly(
                                &lowered,
                                rdram,
                                &self.rdp_state,
                                self.coordinator.physical(),
                                configured_extent,
                            ) {
                                Ok((pending_provenance, pending_widescreen)) => {
                                    let pipeline_obs =
                                        if let Some(pending) = pending_provenance.as_ref() {
                                            pending.pipeline_observation.into_scene_pipeline()
                                        } else {
                                            match std::num::NonZeroU32::new(
                                                lowered.active_3d_matrix_count(),
                                            ) {
                                                Some(active_3d_matrices) => {
                                                    crate::interpolation::SceneTransformPipeline::Hle3d {
                                                        active_3d_matrices,
                                                        cpu_skinned_churn:
                                                            crate::interpolation::VertexChurnPercent::ZERO,
                                                        framebuffer_feedback: false,
                                                        correspondence_unstable: false,
                                                    }
                                                }
                                                None => {
                                                    crate::interpolation::SceneTransformPipeline::HlePure2d
                                                }
                                            }
                                        };
                                    self.pending_shadow_hle = Some(PendingShadowHlePresentation {
                                        pending_provenance,
                                        pending_widescreen,
                                        pipeline_obs,
                                    });
                                    self.last_hle_outcome = Some(
                                        crate::hle::GraphicsHleOutcome::PresentationObserved {
                                            ucode: profile.ucode,
                                            rdp_words_emitted: lowered.rdp_words().len(),
                                        },
                                    );
                                    return;
                                }
                                Err(reason) => {
                                    if capture_enabled {
                                        self.committed_vi
                                            .lock()
                                            .geometry
                                            .record_hle_fallback(true);
                                    }
                                    if widescreen_enabled {
                                        self.committed_vi
                                            .lock()
                                            .geometry
                                            .clear_hle_widescreen();
                                    }
                                    self.geometry.control().interpolation().record_scene_pipeline(
                                        crate::interpolation::SceneTransformPipeline::LleOrCustomMicrocode,
                                    );
                                    self.last_hle_outcome =
                                        Some(crate::hle::GraphicsHleOutcome::FallbackToLle {
                                            digest,
                                            reason,
                                        });
                                    return;
                                }
                            }
                        }
                        Err(reason) => {
                            if capture_enabled {
                                self.committed_vi.lock().geometry.record_hle_fallback(true);
                            }
                            if widescreen_enabled {
                                self.committed_vi.lock().geometry.clear_hle_widescreen();
                            }
                            self.geometry.control().interpolation().record_scene_pipeline(
                                crate::interpolation::SceneTransformPipeline::LleOrCustomMicrocode,
                            );
                            self.last_hle_outcome =
                                Some(crate::hle::GraphicsHleOutcome::FallbackToLle {
                                    digest,
                                    reason,
                                });
                            return;
                        }
                    }
                }
            }
        }
        if capture_enabled {
            self.committed_vi.lock().geometry.record_hle_fallback(true);
        }
        if widescreen_enabled {
            self.committed_vi.lock().geometry.clear_hle_widescreen();
        }
        self.geometry.control().interpolation().record_scene_pipeline(
            crate::interpolation::SceneTransformPipeline::LleOrCustomMicrocode,
        );
        self.last_hle_outcome = Some(crate::hle::GraphicsHleOutcome::FallbackToLle {
            digest,
            reason: crate::hle::HleFallbackReason::UnadmittedDigest,
        });
    }

    fn process_task_inner(
        &mut self,
        rdram: &mut [u8],
        rsp_memory: &mut fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
        fail_on_run_index: Option<usize>,
        max_staged_bytes: usize,
    ) -> Result<fn64_render::FrameStatus, RenderError> {
        self.last_dp_full_sync = fn64_render::DpFullSyncStatus::NotReached;
        self.last_hle_outcome = None;
        self.pending_shadow_hle = None;
        if task.task_type != fn64_render::M_GFXTASK {
            return Err(RenderError::Backend {
                backend: "render-wgpu",
                reason: format!(
                    "graphics task dispatch received task type {}; only M_GFXTASK ({}) reaches \
                     this seam",
                    task.task_type,
                    fn64_render::M_GFXTASK
                ),
            });
        }
        let imem = rsp_memory.bank(fn64_runtime::RspMemoryBank::Imem);
        let (digest, maybe_ucode) = self.hle_catalog.identify_imem(imem);
        let capture_enabled = self.geometry.control().hle_capture_needed();
        let widescreen_enabled = self.geometry.control().widescreen_mode().is_widened();
        if !capture_enabled {
            // Clear any stale HLE provenance immediately when capture toggles off.
            self.committed_vi.lock().geometry.sync_capture_generation();
        }
        if !widescreen_enabled && self.geometry.control().has_hle_widescreen_entries() {
            self.committed_vi.lock().geometry.clear_hle_widescreen();
        }
        let Some(ucode) = maybe_ucode else {
            self.observe_presentation_hle_task(rdram, rsp_memory, task, digest);
            return Ok(fn64_render::FrameStatus::NeedsLle {
                ucode_sha256: digest.as_bytes(),
            });
        };
        let Some(configured_extent) = self.configured_target_extent else {
            if capture_enabled {
                self.committed_vi.lock().geometry.record_hle_fallback(false);
            }
            self.last_hle_outcome = Some(crate::hle::GraphicsHleOutcome::FallbackToLle {
                digest,
                reason: crate::hle::HleFallbackReason::UnconfiguredTargetExtent,
            });
            return Ok(fn64_render::FrameStatus::NeedsLle {
                ucode_sha256: digest.as_bytes(),
            });
        };
        if self.coordinator.has_unpublished_completion() {
            if capture_enabled {
                self.committed_vi.lock().geometry.record_hle_fallback(false);
            }
            self.last_hle_outcome = Some(crate::hle::GraphicsHleOutcome::FallbackToLle {
                digest,
                reason: crate::hle::HleFallbackReason::CoordinatorBusy,
            });
            return Ok(fn64_render::FrameStatus::NeedsLle {
                ucode_sha256: digest.as_bytes(),
            });
        }
        let observer = if capture_enabled {
            self.hle_task_seq = self.hle_task_seq.wrapping_add(1);
            Some(crate::hle::provenance::HleProvenanceObserver::new(
                crate::interpolation::scene::TaskSeq::new(self.hle_task_seq),
                ucode,
                digest,
                task.data_ptr & 0x00ff_ffff,
            ))
        } else {
            None
        };
        let widescreen_recorder = widescreen_enabled
            .then(crate::hle::widescreen::HleWidescreenRecorder::new);
        let lowered = match crate::hle::lower_display_list_with_presentation_hooks(
            ucode,
            rdram,
            task,
            self.rdp_state.other_mode(),
            observer,
            widescreen_recorder,
        ) {
            Ok(lowered) => lowered,
            Err(reason) => {
                if capture_enabled {
                    self.committed_vi.lock().geometry.record_hle_fallback(true);
                }
                if widescreen_enabled {
                    self.committed_vi.lock().geometry.clear_hle_widescreen();
                }
                self.geometry
                    .control()
                    .interpolation()
                    .record_scene_pipeline(
                        crate::interpolation::SceneTransformPipeline::LleOrCustomMicrocode,
                    );
                self.last_hle_outcome =
                    Some(crate::hle::GraphicsHleOutcome::FallbackToLle { digest, reason });
                return Ok(fn64_render::FrameStatus::NeedsLle {
                    ucode_sha256: digest.as_bytes(),
                });
            }
        };
        // Synchronize any prior deferred GPU color/depth surfaces back into
        // guest RDRAM and `ColorTargetRegistry` before HLE seeds color, depth,
        // or textures, so HLE never reads stale RDRAM or strands GPU pixels.
        self.sync_all_gpu_resident_to_rdram(rdram)?;
        if self.triangle_pipeline.is_some() {
            self.ensure_hle_raster_session()
                .expect("triangle_pipeline.is_some() guarantees GPU HLE session creation");
        }
        match crate::hle::execute::execute_lowered_display_list_inner(
            &lowered,
            rdram,
            &self.rdp_state,
            self.coordinator.physical(),
            self.color_targets.as_ref(),
            configured_extent,
            self.hle_raster_session.as_mut(),
            fail_on_run_index,
            max_staged_bytes,
        ) {
            Ok(committed) => {
                // Atomic commit phase (infallible: coordinator precondition
                // checked before execution, TMEM shadow minted from active
                // physical state). Replay `committed.staged_writes` in exact
                // program order so overlapping color/Z aliases commit
                // identically to hardware.
                {
                    let mut rdram_mut = fn64_runtime::RdramViewMut::from_storage(rdram);
                    for write in &committed.staged_writes {
                        match write {
                            crate::hle::execute::StagedHleWrite::Color(w) => {
                                rdram_mut.write_logical_bytes(
                                    fn64_runtime::RdramAddr::from_offset(w.key.address().get()),
                                    &w.bytes,
                                );
                            }
                            crate::hle::execute::StagedHleWrite::Depth(z) => {
                                rdram_mut.write_logical_bytes(
                                    fn64_runtime::RdramAddr::from_offset(z.key.address().get()),
                                    &z.bytes,
                                );
                            }
                        }
                    }
                }
                self.rdp_state = committed.rdp_state;
                self.coordinator.mutate_active_physical(|phys| {
                    phys.commit_hle_shadow(&committed.tmem_shadow);
                });
                for write in &committed.staged_writes {
                    match write {
                        crate::hle::execute::StagedHleWrite::Color(w) => {
                            let range = w.key.range();
                            self.rdp_state.evict_resident_targets_overlapping(range);
                            if let Some(registry) = self.color_targets.as_mut() {
                                registry.commit_hle_target_write(range, &w.hidden_publication);
                            }
                            if let Some(session) = self.rdp_raster_session.as_mut() {
                                session.invalidate_overlapping_range(range);
                            }
                            self.committed_vi
                                .lock()
                                .invalidate_gpu_color_overlapping_for_hle_commit(range);
                        }
                        crate::hle::execute::StagedHleWrite::Depth(z) => {
                            let range = z.range;
                            self.rdp_state.evict_resident_targets_overlapping(range);
                            let registry = self.color_targets.get_or_insert_with(|| {
                                ColorTargetRegistry::try_new(
                                    z.key.address().layout(),
                                    COLOR_TARGET_REGISTRY_CAPACITY,
                                )
                                .expect("COLOR_TARGET_REGISTRY_CAPACITY is nonzero")
                            });
                            registry.commit_hle_depth_write(range, z.key, &z.cells);
                            if let Some(session) = self.rdp_raster_session.as_mut() {
                                session.invalidate_overlapping_range(range);
                            }
                            self.committed_vi
                                .lock()
                                .invalidate_gpu_color_overlapping_for_hle_commit(range);
                        }
                    }
                }
                let dp_full_sync = lowered.dp_full_sync();
                self.last_dp_full_sync = dp_full_sync;
                if let Some(pending_ws) = committed.pending_widescreen {
                    let ws_bytes = committed
                        .staged_writes
                        .iter()
                        .rev()
                        .find_map(|w| match w {
                            crate::hle::execute::StagedHleWrite::Color(c)
                                if c.key == pending_ws.target_key =>
                            {
                                Some(Arc::new(c.bytes.clone()))
                            }
                            _ => None,
                        });
                    if let Some(bytes) = ws_bytes {
                        self.committed_vi
                            .lock()
                            .geometry
                            .publish_hle_widescreen_pass(pending_ws, bytes);
                    }
                }
                let pipeline_obs = if let Some(pending) = committed.pending_provenance {
                    let obs = pending.pipeline_observation.into_scene_pipeline();
                    // Publish provenance atomically ONLY AFTER the entire HLE
                    // commit (RDRAM, RDP state, TMEM, registry, invalidations)
                    // has completed above.
                    let primary_bytes = committed
                        .staged_writes
                        .iter()
                        .rev()
                        .find_map(|w| match w {
                            crate::hle::execute::StagedHleWrite::Color(c)
                                if c.key == pending.target_key =>
                            {
                                Some(Arc::new(c.bytes.clone()))
                            }
                            _ => None,
                        });
                    if let Some(bytes) = primary_bytes {
                        self.committed_vi
                            .lock()
                            .geometry
                            .publish_hle_pass(pending, bytes);
                    }
                    obs
                } else {
                    match std::num::NonZeroU32::new(lowered.active_3d_matrix_count()) {
                        Some(active_3d_matrices) => {
                            crate::interpolation::SceneTransformPipeline::Hle3d {
                                active_3d_matrices,
                                cpu_skinned_churn: crate::interpolation::VertexChurnPercent::ZERO,
                                framebuffer_feedback: false,
                                correspondence_unstable: false,
                            }
                        }
                        None => crate::interpolation::SceneTransformPipeline::HlePure2d,
                    }
                };
                self.geometry
                    .control()
                    .interpolation()
                    .record_scene_pipeline(pipeline_obs);
                self.last_hle_outcome = Some(crate::hle::GraphicsHleOutcome::Executed {
                    ucode,
                    rdp_words_emitted: lowered.rdp_words().len(),
                    dp_full_sync,
                });
                Ok(fn64_render::FrameStatus::Complete)
            }
            Err(reason) => {
                // On any execution failure (including fault injection on a later
                // run or staging budget exhaustion), pending provenance is
                // dropped without publication and overlapping associations are
                // invalidated so stale passes never bridge an LLE handoff.
                if capture_enabled {
                    self.committed_vi.lock().geometry.record_hle_fallback(true);
                }
                if widescreen_enabled {
                    self.committed_vi.lock().geometry.clear_hle_widescreen();
                }
                self.geometry
                    .control()
                    .interpolation()
                    .record_scene_pipeline(
                        crate::interpolation::SceneTransformPipeline::LleOrCustomMicrocode,
                    );
                self.last_hle_outcome =
                    Some(crate::hle::GraphicsHleOutcome::FallbackToLle { digest, reason });
                Ok(fn64_render::FrameStatus::NeedsLle {
                    ucode_sha256: digest.as_bytes(),
                })
            }
        }
    }

    /// Production seam: submits an eligible
    /// [`crate::targets::rdp_raster::RdpDrawBatch`] onto the GPU-resident RDP
    /// tile rasterizer with **0** synchronous `device.poll(Wait)` stalls,
    /// returning typed [`crate::targets::rdp_raster::BatchSubmitFences`].
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn submit_gpu_rdp_batch(
        &mut self,
        seed_if_missing: crate::targets::rdp_raster::SurfaceSeed<'_>,
        depth_attachment: crate::targets::rdp_raster::session::DepthAttachmentSeed<'_>,
        batch: &crate::targets::rdp_raster::RdpDrawBatch,
    ) -> Result<
        crate::targets::rdp_raster::BatchSubmitFences,
        crate::targets::rdp_raster::RdpRasterError,
    > {
        self.ensure_rdp_raster_session()?
            .submit_batch(seed_if_missing, depth_attachment, batch)
    }

    /// Production seam: lazily materializes host bytes and coverage for
    /// `key` if and only if the GPU-resident color surface has un-readback mutations.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn materialize_gpu_rdp_surface_lazy(
        &mut self,
        key: ColorTargetKey,
    ) -> Result<
        Option<crate::targets::rdp_raster::SurfaceReadback>,
        crate::targets::rdp_raster::RdpRasterError,
    > {
        let Some(session) = self.rdp_raster_session.as_mut() else {
            return Ok(None);
        };
        session.materialize_lazy(key)
    }

    /// Production seam: lazily materializes host depth cells for `z_key` if
    /// and only if the shared GPU-resident `SetZImage` buffer is dirty.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn materialize_gpu_rdp_z_lazy(
        &mut self,
        z_key: crate::targets::rdp_raster::ZBufferKey,
    ) -> Result<
        Option<crate::targets::rdp_raster::ZBufferReadback>,
        crate::targets::rdp_raster::RdpRasterError,
    > {
        let Some(session) = self.rdp_raster_session.as_mut() else {
            return Ok(None);
        };
        session.materialize_z_lazy(z_key)
    }

    /// Production seam: invalidates any cached GPU-resident surface for `key`
    /// so a subsequent batch re-seeds from host state.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn invalidate_gpu_rdp_surface(&mut self, key: ColorTargetKey) -> bool {
        self.rdp_raster_session
            .as_mut()
            .is_some_and(|session| session.invalidate(key))
    }

    /// Production seam: exposes the device-resident `u32`-packed color+coverage
    /// storage buffer for zero-readback downstream GPU consumption (e.g. VI scanout).
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn gpu_rdp_surface_buffer(
        &self,
        key: ColorTargetKey,
    ) -> Result<Option<&wgpu::Buffer>, crate::targets::rdp_raster::RdpRasterError> {
        let Some(session) = self.rdp_raster_session.as_ref() else {
            return Ok(None);
        };
        session.gpu_color_cov_buffer(key)
    }

    /// Production seam: exposes the device-resident `u32`-packed shared depth
    /// storage buffer for `z_key`.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn gpu_rdp_z_buffer(
        &self,
        z_key: crate::targets::rdp_raster::ZBufferKey,
    ) -> Result<Option<&wgpu::Buffer>, crate::targets::rdp_raster::RdpRasterError> {
        let Some(session) = self.rdp_raster_session.as_ref() else {
            return Ok(None);
        };
        session.gpu_z_buffer(z_key)
    }

    /// Production seam: current host-synchronization state of the GPU-resident
    /// color surface for `key`.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn gpu_rdp_host_sync_state(
        &self,
        key: ColorTargetKey,
    ) -> Option<crate::targets::rdp_raster::session::GpuHostSyncState> {
        self.rdp_raster_session.as_ref()?.host_sync_state(key)
    }

    /// Production seam: current host-synchronization state of the GPU-resident
    /// `SetZImage` depth buffer for `z_key`.
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn gpu_rdp_z_host_sync_state(
        &self,
        z_key: crate::targets::rdp_raster::ZBufferKey,
    ) -> Option<crate::targets::rdp_raster::session::GpuZHostSyncState> {
        self.rdp_raster_session.as_ref()?.z_host_sync_state(z_key)
    }

    /// Production seam: cumulative synchronous `device.poll(Wait)` count on the
    /// GPU RDP session (or `None` if the session has not been initialized yet).
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn gpu_rdp_sync_wait_total(&self) -> Option<u64> {
        self.rdp_raster_session
            .as_ref()
            .map(|session| session.sync_wait_total())
    }

    /// Production seam: encodes a zero-readback GPU VI scanout pass reading
    /// directly from `GpuRdpRasterSession::gpu_color_cov_buffer(key)` into
    /// `target_view` inside `encoder` with **0** `device.poll(Wait)` stalls.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(all(test, feature = "host-gpu-tests")), allow(dead_code))]
    pub(crate) fn encode_vi_scanout_from_gpu_rdp_surface(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        key: ColorTargetKey,
        vi_origin: crate::vi_scanout::pass::ViRdramOrigin,
        source_dimensions: crate::vi_scanout::pass::ViDimensions,
        source_format: crate::vi_scanout::pass::ViPixelFormat,
        target_view: &wgpu::TextureView,
        output_dimensions: crate::vi_scanout::pass::ViDimensions,
        filters: crate::vi_scanout::pass::ViFilterConfig,
    ) -> Result<(), RenderError> {
        let color_cov_buf = self
            .rdp_raster_session
            .as_ref()
            .ok_or_else(|| RenderError::Backend {
                backend: "render-wgpu/vi-scanout",
                reason: "GPU RDP raster session is not initialized".to_string(),
            })?
            .gpu_color_cov_buffer(key)
            .map_err(|err| RenderError::Backend {
                backend: "render-wgpu/vi-scanout",
                reason: err.to_string(),
            })?
            .ok_or_else(|| RenderError::Backend {
                backend: "render-wgpu/vi-scanout",
                reason: format!("GPU RDP color target {key:?} is not resident"),
            })?
            .clone();
        let pipeline = self
            .triangle_pipeline
            .as_deref_mut()
            .ok_or_else(|| RenderError::Backend {
                backend: "render-wgpu/vi-scanout",
                reason: "GPU triangle pipeline is not initialized".to_string(),
            })?;
        pipeline.encode_vi_scanout_from_rdp_color_cov(
            encoder,
            &color_cov_buf,
            key,
            vi_origin,
            source_dimensions,
            source_format,
            target_view,
            output_dimensions,
            filters,
        )
    }

    /// Test/diagnostic helper: cumulative GPU VI scanout sync waits on `CommittedViState`.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn gpu_vi_sync_wait_total(&self) -> u64 {
        self.committed_vi.lock().gpu_vi_sync_wait_total()
    }

    /// Test/diagnostic helper: whether `key` is committed on GPU at `gen`.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn gpu_rdp_is_color_committed(
        &self,
        key: ColorTargetKey,
        gen: crate::targets::TargetGeneration,
    ) -> bool {
        self.rdp_raster_session
            .as_ref()
            .is_some_and(|session| session.is_color_coherent_with(key, Some(gen)))
    }

    /// Test/diagnostic helper: whether `z_key` holds a committed GPU depth generation.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn gpu_rdp_is_z_committed(&self, z_key: crate::targets::rdp_raster::ZBufferKey) -> bool {
        self.rdp_raster_session
            .as_ref()
            .is_some_and(|session| session.is_z_coherent_committed(z_key))
    }

    /// The most recent triangle draw's real GPU-observed color/depth
    /// output (§1e), or `None` if no triangle-bearing `execute_raw_dpc`
    /// call has succeeded yet. Exposed for diagnostics and tests, mirroring
    /// `physical_tmem()`/`rdp_state()`'s own diagnostic-accessor
    /// convention on this struct. An explicit offline geometry span reads back
    /// the shared attachment after each successful triangle-bearing packet.
    pub fn last_triangle_draw(&self) -> Option<&TriangleDrawOutput> {
        self.triangle_draw_output.as_ref()
    }

    /// Enable the RGBA8 geometry diagnostic on a fresh attachment at the
    /// requested density. Guest memory, the native raster and VI retain
    /// the resolution configured by `create`.
    #[cfg(feature = "host-gpu-tests")]
    pub fn enable_geometry_replay(&mut self, scale: u32) -> Result<(), RenderError> {
        let guest = self.configured_target_extent.ok_or(RenderError::NotReady(
            "create the renderer before enabling geometry replay",
        ))?;
        let attachment = self
            .triangle_target_extent
            .as_mut()
            .ok_or(RenderError::NotReady(
                "geometry replay requires a GPU triangle pipeline",
            ))?;
        let extent_error = || RenderError::Backend {
            backend: "render-wgpu/geometry-replay",
            reason: format!(
                "unsupported diagnostic target {}x{} at {scale}x",
                guest.width, guest.height
            ),
        };
        if !matches!(scale, 1 | 2 | 4) || guest.width == 0 || guest.height == 0 {
            return Err(extent_error());
        }
        let extent = TriangleTargetExtent {
            width: guest.width.checked_mul(scale).ok_or_else(extent_error)?,
            height: guest.height.checked_mul(scale).ok_or_else(extent_error)?,
        };
        if !self
            .triangle_pipeline
            .as_ref()
            .is_some_and(|pipeline| pipeline.supports_geometry_replay_extent(extent))
        {
            return Err(extent_error());
        }
        self.triangle_pipeline
            .as_mut()
            .unwrap()
            .reset_geometry_span();
        self.collected_geometry_span = None;
        *attachment = extent;
        self.triangle_draw_output = None;
        self.probes.gpu_triangle_draw_enabled = true;
        self.probes.project_gpu_tmem = true;
        Ok(())
    }

    /// Replay consecutive raw-triangle packets over the published guest color
    /// image immediately preceding the first packet. Prefix pixels are replicated
    /// once; the window's triangles are rasterized at attachment resolution.
    #[cfg(feature = "host-gpu-tests")]
    pub fn enable_geometry_span(
        &mut self,
        scale: u32,
        memory: fn64_runtime::RdramView<'_>,
    ) -> Result<(), RenderError> {
        let guest = self.configured_target_extent.ok_or(RenderError::NotReady(
            "geometry span requires a configured guest extent",
        ))?;
        let image = self.rdp_state.color_image().ok_or(RenderError::NotReady(
            "geometry span requires a color target established by its prefix",
        ))?;
        if image.width() != guest.width {
            return Err(RenderError::NotReady(
                "geometry span width differs from the guest color image",
            ));
        }
        let key = ColorTargetKey::bind_color_image(image, guest.height).map_err(|e| {
            RenderError::Backend {
                backend: "render-wgpu/geometry-replay",
                reason: e.to_string(),
            }
        })?;
        if key.range().end() as usize > memory.len() {
            return Err(RenderError::NotReady(
                "geometry span color seed exceeds supplied RDRAM",
            ));
        }
        if key.extent().height() != guest.height {
            return Err(RenderError::NotReady(
                "geometry span color target is cut short by the end of installed RDRAM",
            ));
        }
        self.enable_geometry_replay(scale)?;
        let extent = self
            .triangle_target_extent
            .expect("checked by enable_geometry_replay");
        let mut bytes = vec![0; key.range().len() as usize];
        memory.copy_logical_bytes(
            fn64_runtime::RdramAddr::from_offset(key.address().get()),
            &mut bytes,
        );
        let mut seed = Vec::with_capacity((extent.width as usize) * (extent.height as usize) * 4);
        let bpp = key.format().bytes_per_pixel() as usize;
        for row in bytes.chunks_exact(guest.width as usize * bpp) {
            let row_start = seed.len();
            for pixel in row.chunks_exact(bpp) {
                let color = match key.format() {
                    ColorTargetFormat::Index8 => [pixel[0], pixel[0], pixel[0], 255],
                    ColorTargetFormat::Rgba16 => {
                        fn64_render::presented_rgba5551_to_rgba8888(u16::from_be_bytes([
                            pixel[0], pixel[1],
                        ]))
                    }
                    ColorTargetFormat::Rgba32 => [pixel[0], pixel[1], pixel[2], pixel[3]],
                };
                for _ in 0..scale {
                    seed.extend_from_slice(&color);
                }
            }
            let row_end = seed.len();
            for _ in 1..scale {
                seed.extend_from_within(row_start..row_end);
            }
        }
        self.triangle_pipeline
            .as_mut()
            .unwrap()
            .begin_geometry_span(key, extent, crate::targets::GeometrySpanSeed::Pixels(&seed));
        Ok(())
    }

    /// Retain the resolved draws and command-local TMEM from each published
    /// packet and submit once, just as a complete field is rendered.
    #[cfg(feature = "host-gpu-tests")]
    pub fn enable_batched_geometry_span(
        &mut self,
        scale: u32,
        memory: fn64_runtime::RdramView<'_>,
    ) -> Result<(), RenderError> {
        self.enable_geometry_span(scale, memory)?;
        self.collected_geometry_span = Some(Vec::new());
        Ok(())
    }

    #[cfg(feature = "host-gpu-tests")]
    pub fn finish_batched_geometry_span(&mut self) -> Result<(), RenderError> {
        let fixtures = self
            .collected_geometry_span
            .take()
            .expect("batched geometry span must be enabled");
        if fixtures.is_empty() {
            return Err(RenderError::NotReady("geometry span contains no draws"));
        }
        self.triangle_draw_output = Some(
            Self::submit_geometry_checked(
                self.triangle_pipeline
                    .as_mut()
                    .expect("enabled geometry span"),
                &fixtures,
            )
            .map_err(|error| RenderError::Backend {
                backend: "render-wgpu/geometry-span",
                reason: error.to_string(),
            })?,
        );
        Ok(())
    }

    #[cfg(feature = "host-gpu-tests")]
    pub fn geometry_span_draws(&self) -> usize {
        self.triangle_pipeline
            .as_ref()
            .map_or(0, |p| p.geometry_span_draws())
    }

    /// Test-only escape hatch into the real `TrianglePipelineRenderer` this
    /// backend already owns (post-`create_inner`), so the CPU-vs-WGSL
    /// differential (published committed-TMEM textured-draw card §4/§7) can
    /// call `submit_admitted_triangle` directly with literal
    /// `NeutralTriangleVertex` UVs -- avoiding the separate, already-
    /// characterized RT64 fixed-point texcoord wire-decode pipeline
    /// (`raw_dpc::triangle_vertices::decode_texture`), which is not this
    /// slice's own arithmetic and would only add an unrelated correctness
    /// risk to a differential whose entire purpose is validating the WGSL
    /// TMEM-sampling port itself. `production.rs`'s own `RetrievedTriangleDraw`-
    /// literal test fixtures (e.g. `fixture_vertex`) already establish this
    /// same "construct the vertex/tile-state literally, skip wire decode"
    /// convention for host-GPU pipeline tests.
    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn triangle_pipeline_for_test(&mut self) -> &mut TrianglePipelineRenderer {
        self.triangle_pipeline
            .as_mut()
            .expect("create_inner must succeed before this test accessor is used")
    }

    /// Maps every collected triangle, in stream order, into one
    /// `TriangleFixture` each (via `targets::triangle_pipeline`'s
    /// `admitted_triangle_fixture`, the same conversion
    /// `submit_admitted_triangle` uses for its own single-fixture path),
    /// using the identity `TriangleRasterParams` derived once from the
    /// configured guest extent (never recomputed per triangle,
    /// never defaulted) plus each draw's own viewport-derived
    /// `screen_scale`/`screen_offset`. The whole batch then submits through
    /// exactly one `TrianglePipelineRenderer::submit_triangles(&fixtures)`
    /// call, in the same order the fixtures were collected: one shared
    /// render pass, one `LoadOp::Clear`, no reordering or coalescing of
    /// draws. This is required, not incidental -- `submit_triangles` clears
    /// its color+depth target once, before the first draw in the pass, so
    /// a multi-triangle primitive (a `TextureRectangle`/
    /// `TextureRectangleFlip` always admits as exactly two triangles) or an
    /// ordinary sequence of several `RawTriangle` draws in one
    /// `execute_raw_dpc` call must land in the same pass to all survive
    /// into `last_triangle_draw()`'s single output; submitting them one
    /// call at a time would re-clear the target between triangles and
    /// silently discard every draw but the last.
    ///
    /// A batch submission or
    /// shader-status error is only detected after submission -- `complete()`
    /// observes real GPU output -- but `self.triangle_draw_output` is still
    /// never touched until every stage (mapping, submission, readback,
    /// shader-status check) succeeds, so a failure anywhere in the pipeline
    /// leaves the prior successful value in place, unchanged, never cleared:
    /// an old-but-real result outlives a failed attempt to replace it,
    /// matching this file's own "never a silent partial state" convention
    /// elsewhere. Zero triangles is a successful no-op: no fixtures, no
    /// submission, `last_triangle_draw()` untouched.
    pub(super) fn draw_admitted_triangles(
        &mut self,
        triangles: Vec<RetrievedTriangleDraw>,
        pending_tmem: Option<Vec<TmemGpuProjection>>,
        project_gpu_tmem: bool,
    ) -> Result<(), WgpuRawDpcExecutionError> {
        // **The TMEM byte images this draw samples: one per triangle, from
        // this packet's OWN sealed transaction, not the published slot.**
        //
        // Projected once per triangle, at each triangle's own stream
        // position, because within one packet TMEM is not one image: a
        // packet's own loads change it as they run.
        // `project_pending_tmem_per_triangle` builds the list upstream,
        // where the sealed transaction is still alive, selecting each entry
        // with the same `prefix_before` the CPU texel reader uses. This
        // loop only indexes it.
        //
        // What changed is WHICH image, and it had to. Projecting
        // `self.coordinator.physical()` -- the published, already-committed
        // slot -- reads a state that does not contain this packet's own
        // `LoadBlock`/`LoadTile`/`LoadTLUT`, because publication happens
        // strictly after execution. Measured at `87b2f5b0`: a texrect whose
        // latched combine references `TEXEL0` failed with
        // `TmemSampleFailed { status: 2 }`
        // (`TMEM_SAMPLE_STATUS_INVALID_BYTE`) -- the shader read addresses
        // the published projection reported invalid. The same fixture with
        // `set_combine(0, 0)` executed cleanly, because a combine that
        // references no texel makes the shader short-circuit before it ever
        // samples TMEM. The control passing was never evidence the GPU
        // sampled correctly; it was evidence it never sampled at all. That
        // is why the GPU path had never actually fetched a texrect's texels.
        //
        // `None` is not a silent fallback -- it is a different, narrower
        // packet shape with its own correct answer. A packet that staged no
        // TMEM transaction at all (`StagedOutcome::NoPhysicalSuccessor`: raw
        // triangles, zero loads) has nothing pending to project, and the
        // published slot is then the honest image rather than a substitute
        // for one: there is no load in this packet for it to be missing.
        // A texrect in a packet with no load reaches the `None` arm too,
        // and committed TMEM is the correct image for it for the same
        // reason `TexrectTmemSource::Committed` is on the CPU side: the
        // packet staged no proposal, so durable state is not a substitute
        // for one -- it is what the RDP's TMEM holds. Both paths therefore
        // project the SAME image for the same packet, which is what keeps
        // the GPU raster and the CPU texel reader from disagreeing about a
        // load-free texrect. Neither arm is a guess.
        //
        // One image per triangle either way, so the loop below indexes a
        // single list and never re-decides which source an entry came from.
        // The `None` arm repeats the committed projection because that IS
        // one image for every triangle in a load-free packet -- there is no
        // load in it to change TMEM mid-packet -- so materialising the
        // repeat removes the second code path that could disagree with the
        // first, at a clone the pipeline was going to make per fixture
        // regardless.
        let per_triangle = project_gpu_tmem.then(|| match pending_tmem {
            Some(projections) => projections,
            None => vec![project_committed_tmem(self.coordinator.physical()); triangles.len()],
        });
        let extents = self
            .configured_target_extent
            .zip(self.triangle_target_extent);
        // Validate retrieved draw state and projection counts on both paths.
        let fixtures = Self::collect_geometry_fixtures(
            triangles,
            per_triangle,
            extents.filter(|_| self.probes.gpu_triangle_draw_enabled),
        )?;
        if !self.probes.gpu_triangle_draw_enabled {
            return Ok(());
        }
        if fixtures.is_empty() {
            self.triangle_pipeline
                .as_ref()
                .ok_or(WgpuRawDpcExecutionError::TriangleDrawBeforeCreate)?;
            return Ok(());
        }

        #[cfg(feature = "host-gpu-tests")]
        if let Some(span) = &mut self.collected_geometry_span {
            span.extend(fixtures);
            return Ok(());
        }

        let pipeline = self
            .triangle_pipeline
            .as_mut()
            .ok_or(WgpuRawDpcExecutionError::TriangleDrawBeforeCreate)?;
        self.triangle_draw_output = Some(Self::submit_geometry_checked(pipeline, &fixtures)?);
        Ok(())
    }

    pub(super) fn submit_geometry_checked(
        pipeline: &mut TrianglePipelineRenderer,
        fixtures: &[crate::targets::TriangleFixture],
    ) -> Result<TriangleDrawOutput, WgpuRawDpcExecutionError> {
        let in_flight = pipeline
            .submit_triangles(fixtures)
            .map_err(WgpuRawDpcExecutionError::TriangleDraw)?;
        let output = in_flight
            .complete()
            .map_err(WgpuRawDpcExecutionError::TriangleDraw)?;
        Self::check_geometry_status(fixtures, &output.tmem_sample_status)?;
        Ok(output)
    }

    /// Rasterize into the open span, run `append` on the resident color in the
    /// same submission, and refuse the result when any fragment's TMEM sample failed.
    pub(super) fn submit_presentation_geometry_resident(
        pipeline: &mut TrianglePipelineRenderer,
        replay: &crate::targets::HostReplay,
        msaa: crate::PresentationMsaa,
        texture_pack: Option<&crate::texture_pack::TexturePackControl>,
        fidelity: crate::PresentationFidelity,
        append: impl FnOnce(&mut TimedEncoder, &wgpu::Texture),
    ) -> Result<wgpu::Texture, WgpuRawDpcExecutionError> {
        let raster = pipeline
            .draw_host_replay_resident(replay, msaa, texture_pack, fidelity, append)
            .map_err(WgpuRawDpcExecutionError::TriangleDraw)?;
        match raster.status {
            crate::targets::PresentationStatusCheck::Checked(Some(failure)) => {
                Self::report_geometry_status(&replay.fixtures, failure.status)?;
            }
            crate::targets::PresentationStatusCheck::Checked(None) => {}
            crate::targets::PresentationStatusCheck::Unchecked => {
                unreachable!("draw_host_replay_resident always checks TMEM status");
            }
        }
        Ok(raster.color)
    }

    /// Off-render-thread Debug texture dump enqueue for 1x native packets when
    /// presentation geometry is inactive. Never touches guest RDRAM or blocks.
    fn enqueue_native_draws_for_texture_dump(
        pack: &crate::texture_pack::TexturePackControl,
        triangles: &[RetrievedTriangleDraw],
        tmem: Option<&[TmemGpuProjection]>,
        fallback_physical: &crate::PhysicalTmemState,
    ) {
        if triangles.is_empty() || !pack.dump_enabled() {
            return;
        }
        let fallback = tmem.is_none().then(|| project_committed_tmem(fallback_physical));
        let mut last_key: Option<(usize, crate::tmem::TileBindingParams)> = None;
        for (idx, draw) in triangles.iter().enumerate() {
            let uses_texture = draw.other_mode.cycle_type() == crate::CycleType::Copy
                || draw.combine_params.references_texels_in_first_cycle();
            if !uses_texture || draw.tile_binding.bound == 0 {
                continue;
            }
            let tile = draw
                .tile_binding
                .with_lut_mode(draw.other_mode.texture_lut_mode());
            let current_tmem = tmem
                .and_then(|slice| slice.get(idx))
                .or(fallback.as_ref());
            let Some(current_tmem) = current_tmem else {
                continue;
            };
            let same_as_prev = last_key.is_some_and(|(prev_idx, prev_tile)| {
                prev_tile == tile
                    && tmem
                        .and_then(|slice| slice.get(prev_idx))
                        .or(fallback.as_ref())
                        .is_some_and(|prev| prev == current_tmem)
            });
            if same_as_prev {
                continue;
            }
            last_key = Some((idx, tile));
            pack.enqueue_raw_tile_for_dump(current_tmem, tile);
        }
    }

    fn check_geometry_status(
        fixtures: &[crate::targets::TriangleFixture],
        sample_status: &[u32],
    ) -> Result<(), WgpuRawDpcExecutionError> {
        match sample_status
            .iter()
            .find(|&&status| status != TMEM_SAMPLE_STATUS_OK)
        {
            Some(&status) => Self::report_geometry_status(fixtures, status),
            None => Ok(()),
        }
    }

    fn report_geometry_status(
        fixtures: &[crate::targets::TriangleFixture],
        status: u32,
    ) -> Result<(), WgpuRawDpcExecutionError> {
        // Observable shader failure status (card audit repair): propagate
        // any fragment's non-OK `tmem_sample.wgsl` status to a named Rust
        // execution error -- never silently accepted as though the batch's
        // texture sampling succeeded everywhere.
        assert_ne!(
            status, TMEM_SAMPLE_STATUS_OK,
            "an OK status is not a failure"
        );
        // **Measure the tile, do not infer it.** The status attachment
        // is per-pixel over the whole batch, so a status code alone
        // names no triangle. Attribution is exact for the format
        // refusal specifically: `tmem_sample.wgsl` raises
        // `TMEM_SAMPLE_STATUS_UNSUPPORTED_FORMAT` from a pure predicate
        // over `TileBindingParams` alone, before any addressing runs,
        // so re-evaluating that same predicate over this batch's own
        // fixtures identifies exactly the fixtures that could have
        // written it. For the other statuses (which depend on the
        // fragment's UVs, not only its tile) the first bound fixture is
        // reported instead, and the triangle index is the only field
        // that is then approximate.
        let culprit = fixtures
            .iter()
            .position(|fixture| {
                fixture.tile_binding.bound != 0
                    && !fixture.tile_binding.is_supported_direct_format()
            })
            .or_else(|| {
                fixtures
                    .iter()
                    .position(|fixture| fixture.tile_binding.bound != 0)
            })
            .unwrap_or(0);
        let tile = fixtures[culprit].tile_binding;
        Err(WgpuRawDpcExecutionError::TmemSampleFailed {
            status,
            triangle_index: culprit,
            tile_format: tile.format,
            tile_pixel_size: tile.pixel_size,
            tile_lut_mode: tile.lut_mode,
        })
    }

    /// Each projection is the physical TMEM snapshot at that draw's command position.
    /// With no extents, perform renderer-independent admission without constructing GPU resources.
    pub(super) fn collect_geometry_fixtures(
        triangles: Vec<RetrievedTriangleDraw>,
        per_triangle: Option<Vec<TmemGpuProjection>>,
        extents: Option<(TriangleTargetExtent, TriangleTargetExtent)>,
    ) -> Result<Vec<crate::targets::TriangleFixture>, WgpuRawDpcExecutionError> {
        // A list shorter than the draw would leave a triangle with no
        // image, and the only images available to substitute are the two
        // this whole change exists to withhold: another triangle's, or the
        // whole-packet post-image. Refused by name rather than padded.
        // `project_pending_tmem_per_triangle` walks
        // `plan.triangle_commands` while `execute_raw_dpc` draws
        // `plan.triangles`, two vectors pushed at one site, so a mismatch
        // is a structural break rather than a length a caller could
        // legitimately vary.
        if let Some(per_triangle) = &per_triangle {
            if per_triangle.len() != triangles.len() {
                return Err(WgpuRawDpcExecutionError::TmemProjectionCountMismatch {
                    projections: per_triangle.len(),
                    triangles: triangles.len(),
                });
            }
        }

        let mut fixtures = Vec::with_capacity(triangles.len());
        for (triangle_index, draw) in triangles.into_iter().enumerate() {
            let Some((guest, extent)) = extents else {
                continue;
            };
            // **`tlut_en` is a `SetOtherModes` bit, not a `SetTile` field.**
            // Neither `TileBindingParams` constructor can know it, so the
            // TLUT mode is stamped here from the SAME `RetrievedTriangleDraw`
            // snapshot the combiner/blend/coverage state above came from --
            // the `OtherMode` current at THIS triangle's own stream
            // position, never the walk's running final value.
            //
            // Without this the shader saw `lut_mode = Disabled` for every
            // draw and refused the captured IA4-under-`G_TT_RGBA16` tile with
            // `TMEM_SAMPLE_STATUS_UNSUPPORTED_FORMAT`, for a format the
            // hardware ignores while the TLUT is on.
            let lut_mode = draw.other_mode.texture_lut_mode();
            let tile_binding = draw.tile_binding.with_lut_mode(lut_mode);
            let blend_mode = BlendModeState {
                other_mode: draw.other_mode,
                blend_color_register: draw.blend_color.rgba8(),
                fog_color: draw.fog_color.rgba8(),
            };
            let cycle_count = blend_mode.cycle_count();
            let cycle0 = blend_mode.cycle(0);
            let cycle1 = blend_mode.cycle(1);
            let active_cycles = match cycle_count {
                0 => [None, None],
                1 => [Some(cycle0), None],
                _ => [Some(cycle0), Some(cycle1)],
            };
            if draw.other_mode.alpha_compare() == AlphaCompare::Dither {
                return Err(WgpuRawDpcExecutionError::AlphaCompareDither { triangle_index });
            }
            let memory_alpha = active_cycles
                .into_iter()
                .flatten()
                .any(ResolvedBlendCycle::requires_framebuffer_alpha);
            if memory_alpha && draw.other_mode.image_read_enabled() {
                return Err(WgpuRawDpcExecutionError::BlendRequiresFramebuffer { triangle_index });
            }
            let reads_framebuffer_color = active_cycles
                .into_iter()
                .flatten()
                .any(ResolvedBlendCycle::requires_framebuffer_sample);
            let blend_params = ResolvedFragmentBlendParams {
                cycle_count,
                cycle0,
                cycle1,
                blend_color: draw.blend_color,
                fog_color: draw.fog_color,
                reads_framebuffer_color,
            };

            // Per-triangle, not loop-invariant: a `TextureRectangle`-sourced
            // draw's `screen_scale`/`screen_offset` come from its own
            // `viewport` override (RT64's `convertViewportRect`,
            // `rt64_framebuffer_renderer.cpp:1656-1658`); a `RawTriangle`
            // keeps today's hardcoded identity, byte-identical to before
            // this field existed.
            let (screen_scale, screen_offset) = match draw.viewport {
                None => ([1.0, 1.0], [0.0, 0.0]),
                Some(viewport) => {
                    let left = viewport.left as f32;
                    let top = viewport.top as f32;
                    let right = viewport.right as f32;
                    let bottom = viewport.bottom as f32;
                    let width = guest.width as f32;
                    let height = guest.height as f32;
                    (
                        [(right - left) / width, (bottom - top) / height],
                        [
                            (left + (right - left) / 2.0 - width / 2.0) / (width / 2.0),
                            (height / 2.0 - (top + (bottom - top) / 2.0)) / (height / 2.0),
                        ],
                    )
                }
            };
            let raster_params = TriangleRasterParams {
                resolution: [guest.width as f32, guest.height as f32],
                screen_scale,
                screen_offset,
            };
            if let Some(per_triangle) = &per_triangle {
                let mut vertices = draw.vertices;
                // Rectangle vertices are in texels. Raw triangle vertices use
                // (S/W)*1024 for perspective, or the s15.16 affine plane /16.
                // Both TMEM samplers consume signed S10.5 coordinates.
                let to_s10_5 = match draw.source {
                    TriangleSource::RawTriangle if !draw.other_mode.texture_perspective() => 16.0,
                    TriangleSource::RawTriangle | TriangleSource::TextureRectangle => 32.0,
                };
                for vertex in &mut vertices {
                    vertex.texcoord = vertex.texcoord.map(|coord| coord * to_s10_5);
                }
                fixtures.push(admitted_triangle_fixture(
                    vertices,
                    draw.other_mode,
                    draw.combine_params,
                    raster_params,
                    extent,
                    per_triangle[triangle_index],
                    tile_binding,
                    draw.blend_color,
                    draw.env_color,
                    draw.prim_color,
                    blend_params,
                    draw.source == TriangleSource::TextureRectangle,
                ));
            }
        }

        Ok(fixtures)
    }

    /// Pins the planned transaction's written targets, creating the registry
    /// for the first transaction that writes one. Execution installs past
    /// capacity only for keys the transaction pins, as planning projected;
    /// an unpinned first transaction would evict its own earlier targets.
    fn pin_transaction_targets(&mut self, written: &[ColorTargetKey]) {
        let Some(first) = written.first() else {
            if let Some(registry) = self.color_targets.as_mut() {
                registry.pin_transaction_targets(written);
            }
            return;
        };
        self.color_targets
            .get_or_insert_with(|| {
                ColorTargetRegistry::try_new(
                    first.address().layout(),
                    COLOR_TARGET_REGISTRY_CAPACITY,
                )
                .expect("COLOR_TARGET_REGISTRY_CAPACITY is nonzero")
            })
            .pin_transaction_targets(written);
    }

    fn resident_color_target_keys(&self) -> Vec<ColorTargetKey> {
        self.color_targets
            .as_ref()
            .map(|registry| {
                registry
                    .residents()
                    .iter()
                    .map(|resident| resident.key())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Named, loud rejection for one `create_inner` call -- kept distinct
/// from `WgpuRawDpcExecutionError`/`WgpuBackendConstructionError` because
/// this is specifically the triangle-pipeline device-request failure
/// surface. `pub(crate)`, matching `create_inner`'s own visibility (see
/// its doc comment): this exists so this crate's own tests can
/// distinguish `NoAdapter` (no exotic device failure, just no matching
/// adapter on this host) from `Request` (a genuine `TrianglePipelineError`
/// -- adapter/device request rejected, or the pipeline prewarm itself
/// reported a device error) before either is collapsed into
/// `RenderError::Backend`'s plain `String` reason at the trait boundary.
#[derive(Debug)]
pub(crate) enum WgpuCreateError {
    NoAdapter(crate::NoAdapter),
    Request(TrianglePipelineError),
}

impl core::fmt::Display for WgpuCreateError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoAdapter(no_adapter) => write!(
                formatter,
                "no GPU adapter available for the triangle-draw pipeline: {no_adapter:?}"
            ),
            Self::Request(error) => {
                write!(
                    formatter,
                    "triangle-pipeline device request failed: {error}"
                )
            }
        }
    }
}

impl std::error::Error for WgpuCreateError {}

impl From<WgpuCreateError> for RenderError {
    fn from(error: WgpuCreateError) -> Self {
        RenderError::Backend {
            backend: "render-wgpu/create",
            reason: error.to_string(),
        }
    }
}

impl RenderBackend for WgpuBackend {
    /// Requests a real GPU device and derives this backend's triangle
    /// render-target extent from `cfg`, both eagerly and synchronously
    /// (blocks on `UninitializedTrianglePipeline::request()`). A repeated
    /// call is a full reset: `triangle_pipeline`/`triangle_target_extent`
    /// are always replaced together, from a fresh device request, never
    /// partially. Thin wrapper over `Self::create_inner`, which returns
    /// the richly-typed `WgpuCreateError` this crate's own tests need to
    /// distinguish a genuine `NoAdapter` from any other failure --
    /// `RenderError::Backend`'s plain `String` reason cannot preserve
    /// that distinction once converted.
    fn create(&mut self, cfg: &RenderConfig) -> Result<(), RenderError> {
        self.create_inner(cfg).map_err(RenderError::from)
    }

    fn observe_non_rdp_write16(
        &mut self,
        _write: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
    }

    fn deferred_non_rdp_write16_disposition(
        &self,
    ) -> Option<fn64_render::NonRdpWrite16Disposition> {
        Some(fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar)
    }

    /// Exact-digest Graphics HLE (`Fast3D`/`F3DEX`/`F3DEX2`/`S2DEX`/`S2DEX2`)
    /// behind `GraphicsTaskExecutionPolicy::HleOptimized`, with atomic
    /// transactional fallback to [`FrameStatus::NeedsLle`] (cached-IMEM LLE)
    /// for any unadmitted 4 KiB IMEM digest or unsupported GBI/RDP command.
    ///
    /// On `Complete`, guest RDRAM, durable `RdpState`, RGBA16 hidden coverage,
    /// and overlapping live color/depth residency invalidations commit
    /// atomically. On `NeedsLle` (for example, an unadmitted IMEM digest such
    /// as `c50d2949c23baae24e706e8e1a5abf2dd315d00aff4cfdd567a03fe81807d1be`),
    /// guest RDRAM, durable `RdpState`, `ColorTargetRegistry`, and live
    /// `rdp_raster_session` residency are left untouched.
    fn process_task(
        &mut self,
        rdram: &mut [u8],
        rsp_memory: &mut fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
        _output_addr: u32,
    ) -> Result<fn64_render::FrameStatus, RenderError> {
        self.process_task_inner(
            rdram,
            rsp_memory,
            task,
            None,
            crate::hle::execute::MAX_HLE_STAGED_BYTES,
        )
    }

    fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
        self.last_dp_full_sync
    }

    fn enable_presented_post_vi_field_delivery(&mut self) -> Result<(), RenderError> {
        self.committed_vi
            .lock()
            .select_delivery(PresentedFieldDelivery::PostVi);
        self.presented_source_field = None;
        self.presented_post_vi_field = None;
        self.presented_field = None;
        Ok(())
    }

    /// **Shape (a): a real scanout, not a refusal.** This replaces the named
    /// "presentation is out of scope" rejection that made a registered
    /// `WgpuBackend` fatal at the first VI retrace, because
    /// `present_render_backend` -> `with_render_backend` turns any backend
    /// error into a panic by design (`fn64-abi`'s `setup.rs`).
    ///
    /// A VI retrace is not rasterization. The trait's own doc says so:
    /// "`osViSwapBuffer` only selects which rendered buffer a later field
    /// consumes." What present owes is a *scanout* of the buffer the guest's
    /// latched VI registers point at -- and for this backend that buffer is
    /// in guest RDRAM, because an admitted `FillRectangle`'s bytes are copied
    /// back there by `fn64-abi`'s `copy_committed_guest_writes`. So present
    /// reads guest memory; it does not need a resident image and does not
    /// invent one.
    ///
    /// **Both `PresentMemory` variants are handled, and they are not
    /// symmetric.**
    ///
    /// - `Physical` -- implemented. `crate::vi_scanout` reads the programmed
    ///   source rectangle through the retrace-scoped `PhysicalRdramRead`
    ///   capability, which is the same lane-mapped authority (`^2`/`^3`) the
    ///   reference backend's `load_vi_source` reads through and
    ///   `RdramViewMut::write_u16` writes through. Every VI filter it does
    ///   not implement is refused by its own name (`ViScanoutRefusal`),
    ///   never silently skipped.
    /// - `BackendResidentCompatibility` -- **refused, specifically.** This
    ///   backend holds no resident scanout image to present. Its color
    ///   targets are published *to guest RDRAM* (`ColorTargetRegistry` plus
    ///   `copy_committed_guest_writes`), and `triangle_draw_output` is a
    ///   single draw's readback, replaced per submission and never a
    ///   framebuffer the VI would sample. Presenting it would claim the last
    ///   triangle draw was the field the guest programmed, which for a
    ///   double-buffered title is simply a different buffer. The error names
    ///   that, and names the request forms that do work.
    ///
    /// A failed present leaves the previously presented field in place; see
    /// `presented_field`'s own doc for why discarding it would fabricate a
    /// frame.
    fn present(&mut self, request: fn64_render::PresentRequest<'_>) -> Result<(), RenderError> {
        let scanned = self.committed_vi.lock().scan_out(request)?;
        match scanned {
            ScannedField::Source(field) => {
                self.presented_source_field = field;
                self.presented_field = None;
            }
            ScannedField::PostVi(field) => {
                self.presented_post_vi_field = Some(field);
                self.presented_field = None;
            }
            ScannedField::Concrete(field) => self.presented_field = Some(field),
        }
        Ok(())
    }

    fn concurrent_vi_presenter(&self) -> Option<Arc<dyn fn64_render::ConcurrentViPresenter>> {
        Some(Arc::new(WgpuConcurrentViPresenter(
            self.committed_vi.clone(),
        )))
    }

    fn take_presented_source_field(&mut self) -> fn64_render::PresentedSourceFieldAvailability {
        self.presented_source_field.take().map_or(
            fn64_render::PresentedSourceFieldAvailability::Unsupported,
            fn64_render::PresentedSourceFieldAvailability::Ready,
        )
    }

    fn take_presented_post_vi_field(&mut self) -> fn64_render::PresentedPostViFieldAvailability {
        self.presented_post_vi_field.take().map_or(
            fn64_render::PresentedPostViFieldAvailability::Unsupported,
            fn64_render::PresentedPostViFieldAvailability::Ready,
        )
    }

    /// **Shape (a): a real reconfiguration, not a refusal.** This replaces a
    /// silent no-op stub, which AGENTS.md forbids outright.
    ///
    /// A resize here is exactly and only a change of *target geometry*.
    /// That is the whole of it, because this backend owns no device
    /// resource whose size is fixed at `create` time:
    /// `TrianglePipelineRenderer` holds an instance, a device, a queue,
    /// four extent-independent `RenderPipeline`s, a bind-group layout and
    /// one fixed-size dummy buffer -- no swapchain, no persistent color or
    /// depth attachment. Its color+depth textures are created fresh per
    /// submission from the extent handed to `submit_triangles`
    /// (`targets::triangle_pipeline`'s own "fresh per-submission color+depth
    /// texture pair ... not a persistent swapchain"). So there is nothing to
    /// reallocate and no device to re-request: recording the new extent *is*
    /// the recovery, and the next submission builds its attachments at the
    /// new size. Reusing `create_inner` would be actively wrong, not merely
    /// redundant -- it would blow away a live `triangle_pipeline` and
    /// re-request an adapter to reach the identical state.
    ///
    /// Both extents are written, and the pairing invariant
    /// `triangle_pipeline.is_some() == triangle_target_extent.is_some()`
    /// (§1a/§1e) is preserved by construction: `triangle_target_extent` is
    /// updated through `Option::as_mut`, so a resize before any successful
    /// `create` leaves it `None` rather than populating an extent with no
    /// pipeline behind it. `configured_target_extent` is written
    /// unconditionally for the same reason `create_inner` records it before
    /// the device request -- it is the CPU-side fill path's only color-image
    /// height, and an adapterless host must still be able to resize the
    /// target a `FillRectangle` executes into.
    ///
    /// **Zero dimensions are recorded, not clamped and not dropped.** The
    /// trait contract makes `resize` infallible and directs a backend that
    /// cannot honor one to surface it at the next call; both consumers of
    /// these extents already do exactly that, by name --
    /// `ColorTargetExtent::try_new` returns `TargetError::ZeroExtent` and
    /// `validate_triangle_extent` returns `TrianglePipelineError::ZeroExtent`.
    /// Clamping to 1 would fabricate a target geometry the host never asked
    /// for and silently publish a resident of the wrong byte range; ignoring
    /// the call would be the silent no-op this replaces. Recording it routes
    /// a minimized window to a named rejection at the point of use.
    ///
    /// **A pending fill token survives a resize, deliberately.** A staged
    /// `PendingFillPublication` carries an `InitializedCandidateColorTarget`
    /// whose `ColorTargetKey` -- address, extent and byte range -- was
    /// sealed inside the token when the fill executed, and
    /// `ColorTargetRegistry::prepare_publication` reads only that captured
    /// key; it never consults the backend's current
    /// `configured_target_extent`. The invariant is therefore already in the
    /// type system rather than in this method: a resize *cannot* retarget an
    /// executed fill, so there is nothing for this method to guard. Dropping
    /// the token instead would discard the guest-write report of a
    /// submission that completed correctly, and the next
    /// `staged_guest_render_target_writes` would return an empty list --
    /// failing that submission loudly with `EffectCountMismatch` for a
    /// window resize it had nothing to do with. A resize is a statement
    /// about the geometry of *future* targets, never a retroactive
    /// invalidation of a fill that already ran.
    ///
    /// Guest-write nonclaim (module doc): nothing here touches guest RDRAM.
    /// These are host-side extent fields; a resize writes no memory the
    /// guest can observe.
    fn resize(&mut self, w: u32, h: u32) {
        #[cfg(feature = "host-gpu-tests")]
        assert!(
            self.triangle_pipeline
                .as_ref()
                .is_none_or(|p| p.geometry_span_key().is_none()),
            "cannot resize a diagnostic geometry span across its captured target"
        );
        let extent = TriangleTargetExtent {
            width: w,
            height: h,
        };
        self.configured_target_extent = Some(extent);
        // **The decoder's height bound follows the resize too.**
        //
        // `create` sets both from the same `cfg` field and its comment there
        // says the two "cannot drift apart" -- but this method updated only
        // one of them, so every resize left the decoder bounding against the
        // height `create` configured. That was latent while nothing sized
        // anything from it; a partial fill's colour-image seed does, and the
        // drift produced a 256-byte seed for a 128-byte target
        // (`the_adapterless_fill_path_still_works_after_a_resize`, which is
        // how it was found).
        self.rdp_state.set_color_target_height(h);
        if let Some(triangle_target_extent) = self.triangle_target_extent.as_mut() {
            *triangle_target_extent = extent;
        }
    }

    fn observe_raw_gfx_task(
        &mut self,
        rdram: &[u8],
        rsp_memory: &fn64_runtime::RspMemory,
        task: &fn64_render::OsTask,
    ) {
        if task.task_type != fn64_render::M_GFXTASK {
            return;
        }
        let capture_enabled = self.geometry.control().hle_capture_needed();
        let widescreen_enabled = self.geometry.control().widescreen_mode().is_widened();
        if !capture_enabled && !widescreen_enabled {
            self.pending_shadow_hle = None;
            if self.geometry.control().has_hle_widescreen_entries() {
                self.committed_vi.lock().geometry.clear_hle_widescreen();
            }
            return;
        }
        let imem = rsp_memory.bank(fn64_runtime::RspMemoryBank::Imem);
        let digest = crate::hle::UcodeDigest::from_text(imem);
        self.observe_presentation_hle_task(rdram, rsp_memory, task, digest);
    }

    fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
        &[]
    }
}

impl RawDpcBackend for WgpuBackend {
    /// Returned unconditionally, never varying with whether a fill or a
    /// FullSync site has yet been admitted: a capability is a statement about
    /// what this backend *will* admit, not about what it has admitted, and a
    /// value that changes under the caller is worse than a wider constant
    /// one.
    ///
    /// Nonclaim: the `SiteOnly` half of this variant's name is load-bearing.
    /// This backend decodes a `SYNC_FULL` opcode and binds it to the
    /// capture's boundary; it does not observe a DP interrupt and does not
    /// claim the guest did. See `RawDpcIrCapability`'s own doc for why that
    /// distinction cannot be recovered from the capability value alone and
    /// lives in the supplied `FullSyncBoundary` instead.
    fn raw_dpc_ir_capability(&self) -> RawDpcIrCapability {
        RawDpcIrCapability::TransactionalTmemFillFullSyncSiteOnly
    }

    fn raw_dpc_task_batch_capability(&self) -> RawDpcTaskBatchCapability {
        RawDpcTaskBatchCapability::Transactional
    }

    fn prepare_raw_dpc_prefix(
        &mut self,
        prefix: fn64_render::OwnedRawDpcCapture,
        storage: &[u8],
        on_raster_start: Option<Box<dyn FnOnce() + Send>>,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        prefix::prepare(self, prefix, storage, on_raster_start)
    }

    fn discard_raw_dpc_prefix(&mut self) {
        self.private_prefix = None;
    }

    fn plan_raw_dpc(
        &mut self,
        request: RawDpcPlanRequest,
    ) -> Result<PlannedRawDpcSubmission, RenderError> {
        let requested = self.geometry.sync();
        let mut planning_state = self.rdp_state.fork_for_decode();
        planning_state.set_known_resident_targets(self.resident_color_target_keys());
        let (planned, delta, _, geometry, written_targets) = plan_raw_dpc_inner(
            &self.coordinator,
            &planning_state,
            request,
            requested
                .zip(self.configured_target_extent)
                .map(|((stamp, _), e)| (stamp, e.height)),
            #[cfg(feature = "host-gpu-tests")]
            self.triangle_pipeline
                .as_ref()
                .and_then(|p| p.geometry_span_key()),
        )
        .map_err(|reason| RenderError::Backend {
            backend: "render-wgpu/raw-dpc-plan",
            reason,
        })?;
        // This single capture is intentionally adjacent to and before the
        // fold: splitting it by register recreates mixed-time carry-in.
        self.geometry.single = geometry;
        self.pin_transaction_targets(&written_targets);
        let carry_in = RawDpcCarryIn::capture(&self.rdp_state);
        self.rdp_state.apply(&delta);
        self.raw_dpc_carry_in_before_last_plan = Some(carry_in.with_planned_rows(&self.rdp_state));
        Ok(planned)
    }

    fn plan_raw_dpc_task_batch(
        &mut self,
        requests: Vec<RawDpcPlanRequest>,
    ) -> Result<Vec<PlannedRawDpcSubmission>, RenderError> {
        #[cfg(feature = "host-gpu-tests")]
        if self
            .triangle_pipeline
            .as_ref()
            .is_some_and(|p| p.geometry_span_key().is_some())
        {
            return Err(RenderError::NotReady(
                "geometry spans require individual packet publication",
            ));
        }
        if requests.is_empty() {
            return Err(RenderError::Backend {
                backend: "render-wgpu/raw-dpc-task-batch-plan",
                reason: "a production raw-DPC task batch cannot be empty".to_string(),
            });
        }
        assert!(
            self.pending_raw_dpc_task_batch.is_none(),
            "a prior raw-DPC task batch was planned but not executed"
        );
        let requested = self.geometry.sync();
        let mut next_state = self.rdp_state.fork_for_decode();
        next_state.set_known_resident_targets(self.resident_color_target_keys());
        let mut planned = Vec::with_capacity(requests.len());
        let mut members = VecDeque::with_capacity(requests.len());
        let prefix = self
            .prefix_policy
            .start_batch(self.private_prefix.take(), &requests[0]);
        let mut batch_written_targets = Vec::new();
        let mut readback_mode = self.probes.dpc_readback_mode;
        for request in requests {
            let carry_in = RawDpcCarryIn::capture(&next_state);
            let (member, delta, execution, geometry, written_targets) = plan_raw_dpc_inner(
                &self.coordinator,
                &next_state,
                request,
                requested
                    .zip(self.configured_target_extent)
                    .map(|((stamp, _), e)| (stamp, e.height)),
                #[cfg(feature = "host-gpu-tests")]
                None,
            )
            .map_err(|reason| RenderError::Backend {
                backend: "render-wgpu/raw-dpc-task-batch-plan",
                reason,
            })?;
            next_state.apply(&delta);
            let carry_in = carry_in.with_planned_rows(&next_state);
            // All guest reads are captured before any member runs. If a
            // later member supersedes only part of a surface, publish the
            // earlier member's bytes now so the untouched part reaches RDRAM.
            if next_state.record_resident_targets(&written_targets) {
                readback_mode = crate::DpcReadbackMode::MaterializeHostDigest;
            }
            batch_written_targets.extend(written_targets);
            members.push_back(PlannedRawDpcTaskMember {
                carry_in,
                execution,
                geometry,
            });
            planned.push(member);
        }
        next_state.clear_known_resident_targets();
        self.pin_transaction_targets(&batch_written_targets);
        self.rdp_state = next_state;
        self.pending_raw_dpc_task_batch = Some(PlannedRawDpcTaskBatch {
            prefix,
            members,
            readback_mode,
        });
        Ok(planned)
    }

    fn execute_raw_dpc(
        &mut self,
        bound: BoundSubmittedRawDpc,
    ) -> Result<BackendPreparedRawDpc, RenderError> {
        self.geometry
            .control()
            .interpolation()
            .record_scene_pipeline(
                crate::interpolation::SceneTransformPipeline::LleOrCustomMicrocode,
            );
        let mut geometry = self.geometry.single.take();
        if let Some(plan) = &mut geometry {
            plan.capture_backgrounds(|plan, view| {
                execute::PhysicalExecutionCoordinator::execution_view(
                    &self.coordinator,
                    &bound,
                    plan,
                    view,
                );
            });
        }
        let project_geometry = geometry.as_ref().is_some_and(|plan| plan.draws());
        let dump_native_textures = self.geometry.control().texture_dump_enabled();
        let use_gpu_rdp_raster = self.triangle_pipeline.is_some()
            && !self.probes.compute_raster_replace_enabled
            && !self.probes.compute_raster_probe_enabled;
        if use_gpu_rdp_raster {
            self.ensure_rdp_raster_session()
                .expect("triangle_pipeline.is_some() guarantees GPU RDP session creation");
        }
        let replacement_pipeline = if self.probes.compute_raster_replace_enabled {
            self.triangle_pipeline.as_deref_mut()
        } else {
            None
        };
        let rdp_raster_session = if use_gpu_rdp_raster {
            self.rdp_raster_session.as_mut()
        } else {
            None
        };
        let (prepared, triangles, pending, draw_tmem, mut compute_probes, replacement_receipt) =
            execute_raw_dpc_inner(
                &mut self.coordinator,
                bound,
                self.raw_dpc_carry_in_before_last_plan
                    .unwrap_or_else(|| RawDpcCarryIn::capture(&self.rdp_state)),
                &mut self.color_targets,
                self.configured_target_extent,
                self.probes.project_gpu_tmem || project_geometry || dump_native_textures,
                self.probes.compute_raster_probe_enabled,
                self.probes.compute_raster_replace_enabled,
                replacement_pipeline,
                None,
                None,
                None,
                rdp_raster_session,
                self.probes.dpc_readback_mode,
                None,
                None,
            )
            .map_err(RenderError::from)?;

        if dump_native_textures {
            Self::enqueue_native_draws_for_texture_dump(
                &self.geometry.control().texture_pack(),
                &triangles,
                draw_tmem.as_deref(),
                self.coordinator.physical(),
            );
        }
        if geometry.is_some() {
            let fallback = (project_geometry && draw_tmem.is_none()).then(|| {
                vec![project_committed_tmem(self.coordinator.physical()); triangles.len()]
            });
            let member = self.geometry.prepare(
                geometry,
                prepared.submission(),
                Cow::Borrowed(&triangles),
                draw_tmem
                    .as_deref()
                    .map(Cow::Borrowed)
                    .or_else(|| fallback.map(Cow::Owned)),
            );
            self.geometry.accept(member);
        } else if geometry_trace::armed() && self.geometry.requested().is_some() {
            geometry_trace::producer(
                &prepared.submission(),
                GeometryEvent::MissingPlan,
                None,
                geometry_trace::NONE,
                geometry_trace::NONE,
            );
        }
        self.compute_raster_probe_receipt = None;
        self.compute_raster_replace_receipt = replacement_receipt;
        if let Some(checkpoint) = self.compute_raster_checkpoint_probe.as_mut() {
            checkpoint
                .push_packet(core::mem::take(&mut compute_probes), pending.is_some())
                .map_err(RenderError::from)?;
        }
        let mut probe_elapsed = Duration::ZERO;
        let mut probe_draws = 0u32;
        let mut probe_pixels = 0u32;
        let mut probe_batches = 0u32;
        for probe in &compute_probes {
            probe_batches += 1;
            probe_draws += u32::try_from(probe.batch.draws().len())
                .expect("bounded raw-DPC draw count fits u32");
            probe_pixels += probe.extent.width * probe.extent.height;
        }
        if !compute_probes.is_empty() {
            let pipeline = self
                .triangle_pipeline
                .as_mut()
                .ok_or(WgpuRawDpcExecutionError::TriangleDrawBeforeCreate)
                .map_err(RenderError::from)?;
            let started = Instant::now();
            if self.probes.compute_raster_chain_probe_enabled {
                let first = &compute_probes[0];
                for (batch, probe) in compute_probes.iter().enumerate().skip(1) {
                    if probe.ordinal != first.ordinal
                        || probe.extent.width != first.extent.width
                        || probe.extent.height != first.extent.height
                        || probe.batch.target() != first.batch.target()
                        || probe.batch.generation() != first.batch.generation()
                    {
                        return Err(RenderError::from(
                            WgpuRawDpcExecutionError::ComputeRasterProbeChainIncompatible {
                                ordinal: first.ordinal,
                                batch,
                            },
                        ));
                    }
                }
                let dispatches: Vec<_> = compute_probes
                    .iter()
                    .map(|probe| ComputeHotColorDispatch {
                        triangles: &probe.triangles,
                        tmem: &probe.tmem,
                        tile: probe.tile,
                        first_row: 0,
                        row_count: probe.extent.height,
                        first_column: 0,
                        column_count: probe.extent.width,
                    })
                    .collect();
                let actual = pipeline
                    .compute_triangle_hot_color_chain(
                        first.extent,
                        &first.resident_bytes,
                        &dispatches,
                    )
                    .map_err(WgpuRawDpcExecutionError::TriangleDraw)
                    .map_err(RenderError::from)?;
                validate_compute_probe_output(
                    first,
                    compute_probes.last().expect("non-empty probe chain"),
                    &actual,
                )
                .map_err(RenderError::from)?;
            } else {
                let inputs: Vec<_> = compute_probes
                    .iter()
                    .map(|probe| ComputeHotColorBatch {
                        extent: probe.extent,
                        resident_bytes: &probe.resident_bytes,
                        triangles: &probe.triangles,
                        tmem: &probe.tmem,
                        tile: probe.tile,
                    })
                    .collect();
                let outputs = pipeline
                    .compute_triangle_hot_color_batches(&inputs)
                    .map_err(WgpuRawDpcExecutionError::TriangleDraw)
                    .map_err(RenderError::from)?;
                for (probe, actual) in compute_probes.iter().zip(outputs) {
                    validate_compute_probe_output(probe, probe, &actual)
                        .map_err(RenderError::from)?;
                }
            }
            probe_elapsed = started.elapsed();
        }
        if probe_batches != 0 {
            self.compute_raster_probe_receipt = Some(ComputeRasterProbeReceipt {
                submission_count: 1,
                batch_count: probe_batches,
                draw_count: probe_draws,
                target_pixels: probe_pixels,
                admission_elapsed: Duration::ZERO,
                elapsed: probe_elapsed,
                effects_elapsed: Duration::ZERO,
            });
        }

        // **The GPU triangle draw is diagnostic, and it is 65% of this
        // backend's frame time.**
        //
        // `draw_admitted_triangles` fills `self.triangle_draw_output`, which
        // this file documents as "the most recent triangle draw's real
        // GPU-observed color/depth output ... never an accumulated history,
        // never a persistent framebuffer", and which `present` refuses to
        // scan out by name: "one submission's readback, not a VI-sampled
        // framebuffer". Guest-visible pixels come from the CPU rasterizer
        // (`targets::raw_triangle`) writing RDRAM, which VI samples.
        //
        // Measured with rs + wgpu over 1200 pumps,
        // timing each layer directly rather than deriving it:
        //
        //     session census `Execute`      18.18 s
        //       draw_admitted_triangles    ~13    s   <-- THIS, unpresented
        //       execute_raw_dpc_inner        5.29 s
        //         raster_triangle            3.88 s   (94-102 ns/px, normal)
        //
        // So ~65% of `execute` cannot change a presented pixel. Every reader
        // of `last_triangle_draw()` is a `#[cfg(test)]` assertion or a
        // `Debug` impl -- verified by grep, 16 call sites, zero in production
        // code -- so skipping it on the play path loses no guest-visible
        // behaviour and no test coverage.
        //
        // Kept, not deleted: the host-GPU suite drives real WGSL on a live
        // adapter through this path. `FN64_GPU_TRIANGLE_DRAW=1` forces it on
        // for a play run that wants to exercise the pipeline.
        if !triangles.is_empty() {
            // Always called: it validates. Only its GPU submission is gated,
            // inside the function -- see the note there.
            raw_dpc_execute_census::timed(raw_dpc_execute_census::Phase::DrawValidation, || {
                self.draw_admitted_triangles(triangles, draw_tmem, self.probes.project_gpu_tmem)
            })
            .map_err(RenderError::from)?;
        }

        // Stored only after every fallible step of THIS submission has
        // succeeded, and replaced rather than merged.
        //
        // Ordering: a triangle draw that fails (`TriangleDrawBeforeCreate`
        // on an adapterless host, for one) makes this call return `Err`,
        // and a submission that failed must leave no redeemable token
        // behind -- so the store happens after the draw, never before it.
        //
        // Replacement: a token still held from an earlier submission was
        // never redeemed, and carrying it forward would let a later
        // `publish_raw_dpc` publish a fill that belongs to a submission
        // that already retired. Dropping it leaves the registry at its
        // prior generation, which is the correct "nothing published"
        // outcome. On the error path above, the stale token is likewise
        // left untouched rather than replaced -- it was already
        // unredeemable by submission identity, and this submission
        // produced nothing to put in its place.
        self.pending_fill_publication = pending;

        Ok(prepared)
    }

    fn execute_raw_dpc_task_batch(
        &mut self,
        bounds: Vec<BoundSubmittedRawDpc>,
    ) -> Result<Vec<BackendPreparedRawDpc>, RenderError> {
        if self.pending_shadow_hle.is_none() {
            self.geometry
                .control()
                .interpolation()
                .record_scene_pipeline(
                    crate::interpolation::SceneTransformPipeline::LleOrCustomMicrocode,
                );
        }
        assert!(
            self.last_task_batch_execution_mechanism.is_none(),
            "raw-DPC task mechanism must be consumed before the next task batch"
        );
        let task_cpu_phase_started = task_cpu_phase_census::task_started();
        assert!(
            self.task_cpu_phase_census.is_none(),
            "a task CPU phase census must reach its final publication before the next task"
        );
        let planned_batch =
            self.pending_raw_dpc_task_batch
                .take()
                .ok_or_else(|| RenderError::Backend {
                    backend: "render-wgpu/raw-dpc-task-batch-execute",
                    reason: "no planned raw-DPC task batch is pending".to_string(),
                })?;
        if bounds.is_empty() || bounds.len() != planned_batch.members.len() {
            return Err(RenderError::Backend {
                backend: "render-wgpu/raw-dpc-task-batch-execute",
                reason: format!(
                    "bound member count {} does not match planned member count {}",
                    bounds.len(),
                    planned_batch.members.len()
                ),
            });
        }
        assert!(
            self.pending_fill_publication.is_none()
                && self.task_batch_pending_fill_publications.is_empty(),
            "task-batch execution requires no unpublished color completion"
        );

        // Resident bytes and coverage are `Arc`-backed copy-on-write, so
        // cloning the registry for task-private execution copies 0 framebuffer
        // payload bytes.
        let registry_clone_bytes = 0;
        let mut private_color_targets =
            task_compute_census::timed_registry_clone(registry_clone_bytes, || {
                self.color_targets.clone()
            });
        let mut pending_publications = VecDeque::new();
        let mut deferred_draws = Vec::with_capacity(bounds.len());
        let mut prepared_geometry = Vec::new();
        let mut prepared = Vec::with_capacity(bounds.len());
        let mut guest_read_pool = TaskGuestReadCapturePool::default();
        let mut ordered_cpu_color_batch = OrderedCpuColorBatch::new();
        let mut attempted = planned_batch.prefix.is_some();
        if let Some(prefix) = planned_batch.prefix {
            ordered_cpu_color_batch.prefix =
                prefix.receive(planned_batch.members[0].carry_in, &mut self.prefix_storage);
        }
        let mut task_cpu_phase_census =
            task_cpu_phase_census::Task::begin(bounds.len(), task_cpu_phase_started);
        let mut slow_task = super::census::SlowCpuTaskTrace::begin(bounds[0].ordinal());
        let geometry_plans: Option<HashMap<_, _>> = self.geometry.sync().map(|_| {
            bounds
                .iter()
                .zip(&planned_batch.members)
                .filter_map(|(bound, member)| {
                    let Some(mut plan) = member.geometry.clone() else {
                        geometry_trace::producer(
                            &bound.submission(),
                            GeometryEvent::MissingPlan,
                            None,
                            geometry_trace::NONE,
                            geometry_trace::NONE,
                        );
                        return None;
                    };
                    plan.capture_backgrounds(|plan, view| {
                        execute::PhysicalExecutionCoordinator::execution_view(
                            &self.coordinator,
                            bound,
                            plan,
                            view,
                        );
                    });
                    Some((bound.submission(), plan))
                })
                .collect()
        });
        let geometry_for = |submission| geometry_plans.as_ref()?.get(&submission).cloned();
        let mut compute_members = 0usize;
        let mut cpu_members = 0usize;
        {
            let use_gpu_rdp_raster = self.triangle_pipeline.is_some()
                && !self.probes.compute_raster_replace_enabled
                && !self.probes.compute_raster_probe_enabled
                && (self.probes.dpc_readback_mode == crate::DpcReadbackMode::DeferredGpuResident
                    || !self.probes.task_cpu_color_batch_enabled);
            if use_gpu_rdp_raster {
                self.ensure_rdp_raster_session()
                    .expect("triangle_pipeline.is_some() guarantees GPU RDP session creation");
            }
            let mut task_gpu_coherence = TaskBatchGpuCoherence::default();
            let mut batch = self.coordinator.begin_execution_batch();
            let mut members = bounds
                .into_iter()
                .zip(planned_batch.members)
                .map(|(bound, member)| {
                    (
                        bound,
                        member.carry_in,
                        TaskMemberDispatch::Planned(member.execution),
                    )
                })
                .peekable();
            let mut retry_as_cpu = None;
            while let Some((bound, carry_in, dispatch)) =
                retry_as_cpu.take().or_else(|| members.next())
            {
                if dispatch == TaskMemberDispatch::Planned(PlannedTaskExecution::ComputeCandidate)
                    && self.probes.task_compute_raster_enabled
                {
                    if ordered_cpu_color_batch.tail.is_some() {
                        ordered_cpu_color_batch
                            .flush(private_color_targets.as_mut().expect(
                                "an ordered CPU color accumulator implies a private registry",
                            ))
                            .map_err(WgpuRawDpcExecutionError::Target)
                            .map_err(RenderError::from)?;
                    }
                    let segment_started = task_compute_census::segment_started();
                    let mut color_batch = ColorTargetExecutionBatch::new();
                    let mut staged_segment = Vec::new();
                    let mut next = Some((bound, carry_in));
                    loop {
                        let (bound, carry_in) = next.take().expect("compute segment member exists");
                        let physical = staged_segment
                            .iter()
                            .rev()
                            .find_map(|member: &StagedRawDpcMember| match &member.outcome {
                                StagedOutcome::DeferredMixedColorAndTmem { tmem, .. } => {
                                    Some(tmem.physical())
                                }
                                _ => None,
                            })
                            .unwrap_or_else(|| batch.physical());
                        let geometry_plan = geometry_for(bound.submission());
                        let project_geometry =
                            geometry_plan.as_ref().is_some_and(|plan| plan.draws());
                        let dump_native_textures = self.geometry.control().texture_dump_enabled();
                        let disposition = admit_task_compute_member(
                            &batch,
                            Some(physical),
                            bound,
                            carry_in,
                            &mut private_color_targets,
                            self.configured_target_extent,
                            project_geometry || dump_native_textures,
                            &mut color_batch,
                            &mut guest_read_pool,
                            &pending_publications,
                        )
                        .map_err(RenderError::from)?;
                        let staged = match disposition {
                            TaskComputeDisposition::Compute(ComputeEligibleTaskMember(staged)) => {
                                staged
                            }
                            TaskComputeDisposition::Cpu { bound, reason } => {
                                retry_as_cpu =
                                    Some((bound, carry_in, TaskMemberDispatch::Cpu(reason)));
                                break;
                            }
                        };
                        staged_segment.push(staged);
                        next = match members.peek() {
                            Some((
                                _,
                                _,
                                TaskMemberDispatch::Planned(PlannedTaskExecution::ComputeCandidate),
                            )) => {
                                let (bound, carry_in, _) =
                                    members.next().expect("peeked compute member disappeared");
                                Some((bound, carry_in))
                            }
                            _ => None,
                        };
                        if next.is_none() {
                            break;
                        }
                    }
                    if staged_segment.is_empty() {
                        continue;
                    }
                    let pipeline = self
                        .triangle_pipeline
                        .as_deref_mut()
                        .ok_or(WgpuRawDpcExecutionError::TriangleDrawBeforeCreate)
                        .map_err(RenderError::from)?;
                    let segment_members = staged_segment.len();
                    let program_attribution = task_compute_census::wants_program_attribution()
                        .then(|| compute_segment_program_attribution(&staged_segment));
                    let completed_segment =
                        complete_deferred_compute_segment(&mut batch, pipeline, staged_segment)
                            .map_err(RenderError::from)?;
                    let compute_elapsed = task_compute_census::record_segment(
                        segment_members,
                        program_attribution,
                        segment_started,
                    );
                    if let Some(task) = task_cpu_phase_census.as_mut() {
                        task.record_compute_segment(compute_elapsed);
                    }
                    compute_members += segment_members;
                    let mut completed = completed_segment.iter();
                    let first = completed
                        .next()
                        .expect("a staged compute segment completes at least one member");
                    let mut shadow_segment =
                        CompletedTaskColorSegment::new(first.pending.color.full());
                    for member in completed {
                        shadow_segment
                            .append(member.pending.color.full())
                            .map_err(WgpuRawDpcExecutionError::Target)
                            .map_err(RenderError::from)?;
                    }
                    // `shadow_segment` has already validated every generation
                    // edge. Its full tail bytes are copied into the private
                    // registry only when another task member can consume
                    // them. A terminal segment's pending publications own all
                    // checkpoint images through `ExactCheckpointImages`; the
                    // private shadow has no remaining reader.
                    if retry_as_cpu.is_some() || members.peek().is_some() {
                        task_compute_census::timed_shadow_clone(0, || {
                            private_color_targets
                                .as_mut()
                                .expect("a staged color completion built the private registry")
                                .commit_task_shadow_segment(
                                    shadow_segment,
                                    completed_segment.iter().flat_map(|member| {
                                        member.pending.guest_writes.iter().copied()
                                    }),
                                )
                        })
                        .map_err(WgpuRawDpcExecutionError::Target)
                        .map_err(RenderError::from)?;
                    }
                    for completed in completed_segment {
                        let submission = completed.prepared.submission();
                        let geometry_plan = geometry_for(submission);
                        if let Some((triangles, tmem)) = completed.presentation_draws {
                            let project_geometry =
                                geometry_plan.as_ref().is_some_and(|plan| plan.draws());
                            if self.geometry.control().texture_dump_enabled() {
                                Self::enqueue_native_draws_for_texture_dump(
                                    &self.geometry.control().texture_pack(),
                                    &triangles,
                                    Some(&tmem),
                                    batch.physical(),
                                );
                            }
                            if geometry_plan.is_some() {
                                prepared_geometry.extend(self.geometry.prepare(
                                    geometry_plan,
                                    submission,
                                    Cow::Owned(triangles),
                                    project_geometry.then_some(Cow::Owned(tmem)),
                                ));
                            }
                        } else if geometry_plan.as_ref().is_some_and(|plan| !plan.draws()) {
                            // Fill/clear-only compute packets still advance
                            // presentation geometry histories and depth clears.
                            prepared_geometry.extend(self.geometry.prepare(
                                geometry_plan,
                                submission,
                                Cow::Borrowed(&[]),
                                None,
                            ));
                        } else if let Some(plan) = geometry_plan {
                            geometry_trace::producer(
                                &submission,
                                GeometryEvent::MissingInput,
                                None,
                                plan.triangles() as u64,
                                geometry_trace::NONE,
                            );
                        }
                        pending_publications.push_back(completed.pending);
                        // The compute checkpoint already rasterized this member.
                        deferred_draws.push(None);
                        prepared.push(completed.prepared);
                    }
                } else {
                    cpu_members += 1;
                    let reason = match dispatch {
                        TaskMemberDispatch::Planned(PlannedTaskExecution::Cpu(reason)) => {
                            TaskComputeCpuReason::Planned(reason)
                        }
                        TaskMemberDispatch::Planned(PlannedTaskExecution::ComputeCandidate) => {
                            TaskComputeCpuReason::ComputeDisabled
                        }
                        TaskMemberDispatch::Cpu(reason) => reason,
                    };
                    let ordinal = bound.ordinal();
                    let cpu_started = task_compute_census::cpu_started(slow_task.is_some());
                    let ordered_cpu_batch = (self.probes.task_cpu_color_batch_enabled
                        && !use_gpu_rdp_raster)
                        .then_some(&mut ordered_cpu_color_batch);
                    let geometry = geometry_for(bound.submission());
                    let project_geometry = geometry.as_ref().is_some_and(|plan| plan.draws());
                    let dump_native_textures = self.geometry.control().texture_dump_enabled();
                    let rdp_raster_session = if use_gpu_rdp_raster && ordered_cpu_batch.is_none() {
                        self.rdp_raster_session.as_mut()
                    } else {
                        None
                    };
                    let (member, triangles, pending, mut draw_tmem, _, _) = execute_raw_dpc_inner(
                        &mut batch,
                        bound,
                        carry_in,
                        &mut private_color_targets,
                        self.configured_target_extent,
                        self.probes.project_gpu_tmem || project_geometry || dump_native_textures,
                        false,
                        false,
                        None,
                        Some(&mut guest_read_pool),
                        ordered_cpu_batch,
                        task_cpu_phase_census.as_mut(),
                        rdp_raster_session,
                        planned_batch.readback_mode,
                        use_gpu_rdp_raster.then_some(&mut task_gpu_coherence),
                        Some(&pending_publications),
                    )
                    .map_err(RenderError::from)?;
                    if attempted {
                        self.prefix_policy.record(ordered_cpu_color_batch.prefix_reused);
                        attempted = false;
                    }
                    ordered_cpu_color_batch.prefix = None;
                    if dump_native_textures {
                        Self::enqueue_native_draws_for_texture_dump(
                            &self.geometry.control().texture_pack(),
                            &triangles,
                            draw_tmem.as_deref(),
                            batch.physical(),
                        );
                    }
                    if geometry.is_some() {
                        let tmem = if self.probes.project_gpu_tmem {
                            draw_tmem.as_deref().map(Cow::Borrowed)
                        } else {
                            draw_tmem.take().map(Cow::Owned)
                        };
                        let tmem = tmem.or_else(|| {
                            project_geometry.then(|| {
                                Cow::Owned(vec![
                                    project_committed_tmem(batch.physical());
                                    triangles.len()
                                ])
                            })
                        });
                        prepared_geometry.extend(self.geometry.prepare(
                            geometry,
                            member.submission(),
                            Cow::Borrowed(&triangles),
                            tmem,
                        ));
                    }
                    let cpu_phase_attributed = pending
                        .as_ref()
                        .is_some_and(|pending| pending.cpu_phase_attributed);
                    let cpu_elapsed = task_compute_census::record_cpu(reason, cpu_started);
                    if let Some(trace) = &mut slow_task {
                        trace.record(
                            prepared.len(),
                            ordinal,
                            reason,
                            &carry_in,
                            cpu_elapsed.expect("slow-member trace enables the member clock"),
                        );
                    }
                    if let Some(task) = task_cpu_phase_census.as_mut() {
                        task.record_member_total(cpu_phase_attributed, cpu_elapsed);
                    }
                    if let Some(pending) = pending {
                        let mut pending = task_cpu_phase_census::timed(
                            task_cpu_phase_census.as_mut(),
                            pending.cpu_phase_attributed,
                            task_cpu_phase_census::Phase::SparseCheckpoint,
                            || ordered_cpu_color_batch.finish_member(pending),
                        )
                        .map_err(WgpuRawDpcExecutionError::Target)
                        .map_err(RenderError::from)?;
                        pending.readbacks = std::mem::take(&mut task_gpu_coherence.readbacks);
                        if members.peek().is_some() && !matches!(pending.color, PendingColorPublication::Sparse(_)) {
                            let shadow_registry = private_color_targets
                                .as_mut()
                                .expect("a staged color completion built the private registry");
                            let mut writes = pending.guest_writes.as_slice();
                            for (index, prior) in pending.prior_targets.iter().enumerate() {
                                let (own, rest) = writes.split_at(pending.prior_target_write_counts[index]);
                                writes = rest;
                                task_compute_census::timed_shadow_clone(0, || {
                                    shadow_registry.commit_task_shadow_segment(
                                        CompletedTaskColorSegment::new(prior),
                                        own.iter().copied(),
                                    )
                                })
                                .map_err(WgpuRawDpcExecutionError::Target)
                                .map_err(RenderError::from)?;
                                if matches!(pending.color, PendingColorPublication::Full(_)) {
                                    task_gpu_coherence.invalidate_overlapping(prior.key().range());
                                }
                            }
                            match &pending.color {
                                PendingColorPublication::Full(full) => {
                                    task_compute_census::timed_shadow_clone(0, || {
                                        shadow_registry.commit_task_shadow_segment(
                                            CompletedTaskColorSegment::new(full),
                                            writes.iter().copied(),
                                        )
                                    })
                                    .map_err(WgpuRawDpcExecutionError::Target)
                                    .map_err(RenderError::from)?;
                                    if !matches!(pending.execution_backend, ColorExecutionBackend::GpuRdpRaster(_)) {
                                        task_gpu_coherence.invalidate_overlapping(full.key().range());
                                    }
                                }
                                PendingColorPublication::DeferredGpuResident(deferred) => {
                                    shadow_registry
                                        .commit_task_shadow_deferred(deferred, writes)
                                        .map_err(WgpuRawDpcExecutionError::Target)
                                        .map_err(RenderError::from)?;
                                }
                                PendingColorPublication::Sparse(_) => unreachable!("ordered CPU shadows flush separately"),
                            }
                            for depth in &pending.staged_depths {
                                shadow_registry.publish_depth_surface(depth);
                            }
                        }
                        pending_publications.push_back(pending);
                    } else {
                        assert!(
                            ordered_cpu_color_batch.active.is_none(),
                            "an ordered CPU color member must produce publication authority"
                        );
                    }
                    deferred_draws.push(Some((triangles, draw_tmem)));
                    prepared.push(member);
                }
            }
            batch.finish();
        }
        debug_assert_eq!(compute_members + cpu_members, prepared.len());
        if let Some(trace) = slow_task {
            trace.report(prepared.len(), cpu_members, |index| {
                (
                    prepared[index].submission(),
                    deferred_draws[index]
                        .as_ref()
                        .map_or(&[], |(draws, _)| draws.as_slice()),
                )
            });
        }
        task_compute_census::record_task(prepared.len(), cpu_members);

        if self.color_targets.is_none() {
            if let Some(private) = private_color_targets.as_ref() {
                self.color_targets = Some(
                    ColorTargetRegistry::try_new(private.layout(), COLOR_TARGET_REGISTRY_CAPACITY)
                        .map_err(WgpuRawDpcExecutionError::Target)
                        .map_err(RenderError::from)?,
                );
            }
        }
        for (triangles, draw_tmem) in deferred_draws.into_iter().flatten() {
            if !triangles.is_empty() {
                self.draw_admitted_triangles(triangles, draw_tmem, self.probes.project_gpu_tmem)
                    .map_err(RenderError::from)?;
            }
        }
        self.geometry.accept(prepared_geometry);
        self.task_batch_pending_fill_publications = pending_publications;
        self.task_cpu_phase_census = task_cpu_phase_census;
        self.last_task_batch_execution_mechanism = Some(
            fn64_render::RawDpcTaskBatchExecutionMechanism::try_new(cpu_members, compute_members)
                .expect("a successful raw-DPC task batch executes at least one member"),
        );
        Ok(prepared)
    }

    fn take_raw_dpc_task_batch_execution_mechanism(
        &mut self,
    ) -> Option<fn64_render::RawDpcTaskBatchExecutionMechanism> {
        self.last_task_batch_execution_mechanism.take()
    }

    fn staged_guest_render_target_writes(
        &mut self,
        submission: fn64_render_ir::SubmissionIdentity,
    ) -> Vec<CompletedWrite> {
        // A submission mismatch deliberately yields an EMPTY list rather
        // than a panic or the wrong fill's writes: the caller then takes the
        // zero-write commit branch, which fails loudly with
        // `EffectCountMismatch` against the packet's own nonempty
        // guest-write journal. A loud rejection, never a quiet wrong publish.
        self.pending_fill_publication
            .as_ref()
            .filter(|pending| pending.submission == submission)
            .or_else(|| {
                self.task_batch_pending_fill_publications
                    .iter()
                    .find(|pending| pending.submission == submission)
            })
            .map(|pending| pending.guest_writes.clone())
            .unwrap_or_default()
    }

    /// The bytes behind the same pending fill token
    /// [`Self::staged_guest_render_target_writes`] reported ranges for, in
    /// the identical order -- one `Vec<u8>` per `CompletedWrite`, sliced out
    /// of the fill's own full-extent `DeviceColorBytes` buffer at each
    /// write's declared physical range.
    ///
    /// The slicing is the same physical -> buffer-relative arithmetic
    /// `fill_completed_writes` used to build the digests in the first place,
    /// so these bytes are by construction the exact bytes those digests
    /// cover. The caller re-derives each digest anyway (see the trait
    /// method's own doc) rather than trusting that construction argument.
    ///
    /// A submission mismatch yields an EMPTY list, exactly as the sibling
    /// method does and for the same reason: a caller that committed a
    /// nonempty write list and then gets no bytes must fail loudly, never
    /// copy some other submission's pixels into guest memory.
    ///
    /// Nonclaim: this method writes nothing. It hands owned copies to a
    /// caller that owns the RDRAM allocation; whether any guest byte changes
    /// is that caller's decision, made after its own commit succeeded.
    fn committed_guest_render_target_bytes(
        &mut self,
        submission: fn64_render_ir::SubmissionIdentity,
    ) -> Vec<Arc<[u8]>> {
        let Some(pending) = self
            .pending_fill_publication
            .as_ref()
            .filter(|pending| pending.submission == submission)
            .or_else(|| {
                self.task_batch_pending_fill_publications
                    .iter()
                    .find(|pending| pending.submission == submission)
            })
        else {
            return Vec::new();
        };

        if pending.prior_targets.is_empty() {
            match &pending.color {
                PendingColorPublication::Sparse(checkpoint) => {
                    let started = task_cpu_phase_census::started(
                        self.task_cpu_phase_census.as_ref(),
                        pending.cpu_phase_attributed,
                    );
                    let payloads = if shared_copyback_payloads_enabled() {
                        checkpoint.shared_payloads().collect()
                    } else {
                        checkpoint.payloads().map(Arc::<[u8]>::from).collect()
                    };
                    task_cpu_phase_census::record_started(
                        self.task_cpu_phase_census.as_mut(),
                        task_cpu_phase_census::Phase::GuestPayloadMaterialization,
                        started,
                    );
                    return payloads;
                }
                PendingColorPublication::Full(_) | PendingColorPublication::DeferredGpuResident(_) => {}
            }
        }
        let slice_from_target = |target: &InitializedCandidateColorTarget,
                                 range: fn64_render_ir::PhysicalRange|
         -> Option<Arc<[u8]>> {
            let base = target.key().address().get();
            let start = usize::try_from(range.start().get().checked_sub(base)?).ok()?;
            let end = start.checked_add(usize::try_from(range.len()).ok()?)?;
            target
                .device_bytes()
                .device_bytes()
                .get(start..end)
                .map(Arc::<[u8]>::from)
        };
        let slice_write = |target: &InitializedCandidateColorTarget, write: &CompletedWrite| {
            let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
            else {
                panic!(
                    "a staged guest render-target write must name an RDRAM region; \
                     fill_completed_writes rejected every other kind when it built this list"
                );
            };
            slice_from_target(target, range).expect(
                "every staged write's range starts at or after its own color target's \
                 base and lies inside its producing color target -- \
                 fill_completed_writes sliced these same bounds to compute the digests",
            )
        };
        let mut payloads = Vec::with_capacity(pending.guest_writes.len());
        let mut write_iter = pending.guest_writes.iter();
        for (prior, &count) in pending
            .prior_targets
            .iter()
            .zip(&pending.prior_target_write_counts)
        {
            for write in write_iter.by_ref().take(count) {
                payloads.push(slice_write(prior, write));
            }
        }
        if let PendingColorPublication::Full(initialized) = &pending.color {
            for write in write_iter {
                payloads.push(slice_write(initialized, write));
            }
        }
        payloads
    }

    fn materialize_pending_deferred_guest_writes(
        &mut self,
        submission: fn64_render_ir::SubmissionIdentity,
    ) -> Option<Vec<Arc<[u8]>>> {
        let (key, deferred_writes) = {
            let pending = self
                .pending_fill_publication
                .as_ref()
                .filter(|pending| pending.submission == submission)
                .or_else(|| {
                    self.task_batch_pending_fill_publications
                        .iter()
                        .find(|pending| pending.submission == submission)
                })?;
            let PendingColorPublication::DeferredGpuResident(deferred) = &pending.color else {
                return None;
            };
            let writes: Vec<CompletedWrite> = pending
                .guest_writes
                .iter()
                .copied()
                .filter(|w| w.content().is_deferred_gpu_resident())
                .collect();
            (deferred.key(), writes)
        };
        if deferred_writes.is_empty() {
            return Some(Vec::new());
        }
        let session = self.rdp_raster_session.as_mut()?;
        let readback = session.materialize_lazy(key).ok()?.or_else(|| {
            session
                .materialize_or_cached_committed(key)
                .ok()
                .flatten()
                .map(|(_, rb)| rb)
        })?;
        let base = key.address().get();
        let mut payloads = Vec::with_capacity(deferred_writes.len());
        for write in deferred_writes {
            let fn64_render_ir::ResourceRegion::Rdram { range, .. } = write.access().region()
            else {
                return None;
            };
            let start = usize::try_from(range.start().get().checked_sub(base)?).ok()?;
            let end = start.checked_add(usize::try_from(range.len()).ok()?)?;
            payloads.push(Arc::<[u8]>::from(readback.bytes.get(start..end)?));
        }
        Some(payloads)
    }

    fn take_raw_dpc_visual_target_snapshot(
        &mut self,
        submission: fn64_render_ir::SubmissionIdentity,
    ) -> Result<
        fn64_render::RawDpcVisualTargetSnapshotV1,
        fn64_render::RawDpcVisualTargetSnapshotRefusal,
    > {
        let Some((expected, marker)) = self.last_published_visual_target.take() else {
            return Err(fn64_render::RawDpcVisualTargetSnapshotRefusal::NoPublishedColorTarget);
        };
        if expected != submission {
            return Err(fn64_render::RawDpcVisualTargetSnapshotRefusal::SubmissionMismatch);
        }
        let key = match marker {
            PublishedVisualTargetMarker::Exact(key) => key,
            PublishedVisualTargetMarker::NoColorTarget => {
                return Err(fn64_render::RawDpcVisualTargetSnapshotRefusal::NoPublishedColorTarget)
            }
            PublishedVisualTargetMarker::ComputeCoverageUnavailable => {
                return Err(
                    fn64_render::RawDpcVisualTargetSnapshotRefusal::ComputeCoverageUnavailable,
                )
            }
        };
        // If the published target stayed GPU-resident under `DeferredGpuResident`,
        // lazily materialize it via fence-guarded readback before building the snapshot.
        let deferred_sg = self
            .color_targets
            .as_ref()
            .and_then(|registry| {
                registry
                    .residents()
                    .iter()
                    .find(|resident| resident.key() == key)
                    .and_then(|resident| resident.deferred_surface_generation())
            });
        if let Some(expected_sg) = deferred_sg {
            let (Some(session), Some(registry)) = (
                self.rdp_raster_session.as_mut(),
                self.color_targets.as_mut(),
            ) else {
                return Err(fn64_render::RawDpcVisualTargetSnapshotRefusal::Unsupported);
            };
            let (surface_gen, rb) = session
                .materialize_or_cached_committed(key)
                .map_err(|_| fn64_render::RawDpcVisualTargetSnapshotRefusal::Unsupported)?
                .ok_or(fn64_render::RawDpcVisualTargetSnapshotRefusal::Unsupported)?;
            if surface_gen != expected_sg {
                return Err(fn64_render::RawDpcVisualTargetSnapshotRefusal::Unsupported);
            }
            registry
                .materialize_deferred_resident(key, expected_sg, rb.bytes, rb.coverage)
                .map_err(|_| fn64_render::RawDpcVisualTargetSnapshotRefusal::Unsupported)?;
        }
        let resident = self
            .color_targets
            .as_ref()
            .and_then(|registry| {
                registry
                    .residents()
                    .iter()
                    .find(|resident| resident.key() == key)
            })
            .ok_or(fn64_render::RawDpcVisualTargetSnapshotRefusal::NoPublishedColorTarget)?;
        resident.visual_snapshot(submission)
    }

    fn sync_gpu_resident_rdram_range(
        &mut self,
        range: fn64_render_ir::PhysicalRange,
        rdram: &mut [u8],
    ) -> Result<fn64_render::GpuRangeSyncOutcome, RenderError> {
        let (color_keys, z_keys) = self.guest_stale_keys_reached_from(range);
        if color_keys.is_empty() && z_keys.is_empty() {
            return Ok(fn64_render::GpuRangeSyncOutcome::AlreadyCoherent);
        }
        let mut color_targets_synced = 0u32;
        let mut z_buffers_synced = 0u32;
        let mut color_writebacks = Vec::with_capacity(color_keys.len());
        for key in color_keys {
            if (key.range().end() as usize) > rdram.len() {
                return Err(RenderError::Backend {
                    backend: "render-wgpu/gpu-rdp-sync",
                    reason: format!(
                        "GPU color target range [{:#x}, {:#x}) exceeds RDRAM length {:#x}",
                        key.range().start().get(),
                        key.range().end(),
                        rdram.len()
                    ),
                });
            }
            let session_dirty = self
                .rdp_raster_session
                .as_ref()
                .is_some_and(|session| session.is_color_dirty_committed(key));
            let synced_bytes: Option<Vec<u8>> = if session_dirty {
                let session = self
                    .rdp_raster_session
                    .as_mut()
                    .expect("session checked above");
                if let Some((surface_gen, rb)) = session
                    .materialize_or_cached_committed(key)
                    .map_err(|err| RenderError::Backend {
                        backend: "render-wgpu/gpu-rdp-sync",
                        reason: err.to_string(),
                    })?
                {
                    let bytes_for_rdram = rb.bytes.clone();
                    if let Some(registry) = self.color_targets.as_mut() {
                        registry
                            .materialize_deferred_resident(
                                key,
                                surface_gen,
                                rb.bytes,
                                rb.coverage,
                            )
                            .map_err(|err| RenderError::Backend {
                                backend: "render-wgpu/gpu-rdp-sync",
                                reason: err.to_string(),
                            })?;
                    }
                    Some(bytes_for_rdram)
                } else {
                    None
                }
            } else if let Some(host_bytes) = self.color_targets.as_ref().and_then(|registry| {
                registry
                    .residents()
                    .iter()
                    .find(|resident| resident.key() == key)
                    .and_then(|resident| resident.try_device_bytes())
                    .map(|bytes| bytes.device_bytes().to_vec())
            }) {
                Some(host_bytes)
            } else if let Some(session) = self.rdp_raster_session.as_mut() {
                // Covers a committed surface materialized during an aborted
                // speculative batch whose `cached_host` still holds exact bytes.
                if let Some((surface_gen, rb)) = session
                    .materialize_or_cached_committed(key)
                    .map_err(|err| RenderError::Backend {
                        backend: "render-wgpu/gpu-rdp-sync",
                        reason: err.to_string(),
                    })?
                {
                    let bytes_for_rdram = rb.bytes.clone();
                    if let Some(registry) = self.color_targets.as_mut() {
                        registry
                            .materialize_deferred_resident(
                                key,
                                surface_gen,
                                rb.bytes,
                                rb.coverage,
                            )
                            .map_err(|err| RenderError::Backend {
                                backend: "render-wgpu/gpu-rdp-sync",
                                reason: err.to_string(),
                            })?;
                    }
                    Some(bytes_for_rdram)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(bytes) = synced_bytes {
                color_writebacks.push((key, bytes));
            }
        }
        // Every aliased color readback has reset the depth cells it overwrote.
        // Attachments still dirty here were drawn after those color writes.
        for &z_key in &z_keys {
            if (z_key.range().end() as usize) > rdram.len() {
                return Err(RenderError::Backend {
                    backend: "render-wgpu/gpu-rdp-sync",
                    reason: format!(
                        "GPU depth buffer range [{:#x}, {:#x}) exceeds RDRAM length {:#x}",
                        z_key.range().start().get(),
                        z_key.range().end(),
                        rdram.len()
                    ),
                });
            }
            let Some(session) = self.rdp_raster_session.as_mut() else {
                continue;
            };
            let readback = session
                .materialize_z_or_cached_committed(z_key)
                .map_err(|err| RenderError::Backend {
                    backend: "render-wgpu/gpu-rdp-sync",
                    reason: err.to_string(),
                })?;
            if let (Some(z_rb), Some(registry)) = (readback, self.color_targets.as_mut()) {
                registry.publish_depth_surface(&crate::targets::StagedDepthSurface {
                    address: z_key.address().get(),
                    extent: z_key.extent(),
                    cells: std::sync::Arc::new(z_rb.cells),
                });
            }
        }
        for (key, mut bytes) in color_writebacks {
            if let Some(registry) = self.color_targets.as_ref() {
                registry.overlay_drawn_depth(key.range(), &mut bytes);
            }
            fn64_runtime::RdramViewMut::from_storage(rdram).write_logical_bytes(
                fn64_runtime::RdramAddr::from_offset(key.address().get()),
                &bytes,
            );
            self.rdram_stale_color_targets.remove(&key);
            if let Some(registry) = self.color_targets.as_mut() {
                registry.mark_resident_rdram_committed(key);
            }
            self.committed_vi
                .lock()
                .invalidate_gpu_color_overlapping(key.range());
            color_targets_synced = color_targets_synced.saturating_add(1);
        }
        for z_key in z_keys {
            let pending = self
                .color_targets
                .as_mut()
                .map(|registry| registry.take_pending_depth(z_key.range()))
                .unwrap_or_default();
            for (start, bytes) in &pending {
                fn64_runtime::RdramViewMut::from_storage(rdram).write_logical_bytes(
                    fn64_runtime::RdramAddr::from_offset(*start),
                    bytes,
                );
            }
            // The attachment still marks these cells pending. The next draw
            // reseeds from the registry, so a later sync writes only new Z.
            if let Some(session) = self.rdp_raster_session.as_mut() {
                session.invalidate_z(z_key);
            }
            self.rdram_stale_z_buffers.remove(&z_key);
            z_buffers_synced = z_buffers_synced.saturating_add(1);
        }
        if let Some(registry) = self.color_targets.as_ref() {
            self.committed_vi
                .lock()
                .set_hidden_coverage(registry.hidden_coverage());
        }
        if color_targets_synced == 0 && z_buffers_synced == 0 {
            Ok(fn64_render::GpuRangeSyncOutcome::AlreadyCoherent)
        } else {
            Ok(fn64_render::GpuRangeSyncOutcome::Synchronized {
                color_targets_synced,
                z_buffers_synced,
            })
        }
    }

    fn save_coherence_snapshot(&self) -> fn64_render::RendererSaveCoherenceSnapshot {
        self.save_coherence_snapshot_inner()
    }

    fn renderer_state_format(&self) -> Option<u32> {
        Some(save_state::FORMAT)
    }

    fn save_renderer_state(&mut self, rdram: &mut [u8]) -> Result<Vec<u8>, RenderError> {
        self.save_renderer(rdram)
    }

    fn load_renderer_state(&mut self, state: &[u8]) -> Result<(), RenderError> {
        self.load_renderer(state)
    }

    fn invalidate_gpu_resident_rdram_range(
        &mut self,
        range: fn64_render_ir::PhysicalRange,
    ) -> usize {
        let mut invalidated = 0usize;
        if let Some(session) = self.rdp_raster_session.as_mut() {
            invalidated += session.invalidate_overlapping_range(range);
        }
        if let Some(registry) = self.color_targets.as_mut() {
            invalidated += registry.invalidate_overlapping_range(range);
        }
        if let Some(prefix) = self.private_prefix.as_mut() {
            prefix.invalidate(range);
        }
        self.rdp_state.evict_resident_targets_overlapping(range);
        self.rdram_stale_color_targets
            .retain(|key| !crate::targets::physical_ranges_overlap(key.range(), range));
        self.rdram_stale_z_buffers
            .retain(|z_key| !z_key.overlaps_range(range));
        self.committed_vi
            .lock()
            .invalidate_gpu_color_overlapping(range);
        invalidated
    }

    fn publish_raw_dpc(
        &mut self,
        publication: ReadyRawDpcCommitCapsule<'_>,
    ) -> CommittedRawDpcOutcome {
        // Taken unconditionally: a stale token from an earlier submission
        // must never survive into a later one. Its
        // `InitializedCandidateColorTarget` is simply dropped, leaving the
        // registry at its prior generation -- the loud-rejection policy's
        // "nothing published" outcome, reached by construction rather than
        // by a rollback step.
        let submission = publication.submission();
        let pending = if self
            .task_batch_pending_fill_publications
            .front()
            .is_some_and(|pending| pending.submission == submission)
        {
            self.task_batch_pending_fill_publications.pop_front()
        } else {
            self.pending_fill_publication.take()
        };
        // Published after `commit()`, deliberately: `ReadyPublication::commit`
        // is the documented straight-line, infallible body, and
        // `prepare_publication` has already asserted every queue/submission/
        // retirement identity fact. Advancing the registry only after that
        // means a resident generation exists only for a submission that
        // genuinely reached `Published`. The one residual window is a panic
        // between the two; on that path the process is already unwinding and
        // the token has been taken, so the registry stays at its prior
        // generation -- the correct outcome, not a leak.
        let outcome = self.coordinator.prepare_publication(publication).commit();
        let mut task_cpu_phase_census = self.task_cpu_phase_census.take();

        let visual_marker = if let Some(pending) = pending {
            assert_eq!(
                pending.submission, submission,
                "publish_raw_dpc received a capsule for a different submission than the one \
                 execute_raw_dpc staged a color-target write for"
            );
            let registry = self
                .color_targets
                .as_mut()
                .expect("a staged fill publication implies the registry was built");
            for readback in pending.readbacks {
                match readback {
                    TaskGpuReadback::Color(rb) => {
                        registry
                            .materialize_deferred_resident(
                                rb.key,
                                rb.generation,
                                rb.bytes,
                                rb.coverage,
                            )
                            .expect("task shadow already validated the deferred color readback");
                    }
                    TaskGpuReadback::Depth(depth) => registry.publish_depth_surface(&depth),
                }
            }
            let target_key = pending.color.key();
            let is_deferred_gpu = matches!(
                pending.color,
                PendingColorPublication::DeferredGpuResident(_)
            );
            let exact_physical_coverage = pending.exact_physical_coverage;
            let execution_backend = pending.execution_backend;
            let prior_keys: Vec<ColorTargetKey> =
                pending.prior_targets.iter().map(|p| p.key()).collect();
            let mut writes = pending.guest_writes.as_slice();
            for (index, prior) in pending.prior_targets.into_iter().enumerate() {
                let (own, rest) = writes.split_at(pending.prior_target_write_counts[index]);
                writes = rest;
                registry
                    .prepare_publication_for_writes(prior, own)
                    .unwrap_or_else(|error| {
                        panic!("prior color-target publication rejected after guest commit: {error}")
                    })
                    .publish(Some(own));
            }
            let committed_full_gen = match pending.color {
                PendingColorPublication::Full(initialized) => {
                    let gen = initialized.generation();
                    registry
                        .prepare_publication_for_writes(initialized, writes)
                        .unwrap_or_else(|error| {
                            panic!("color-target publication rejected after guest commit: {error}")
                        })
                        .publish(Some(writes));
                    Some(gen)
                }
                PendingColorPublication::DeferredGpuResident(deferred) => {
                    let gen = deferred.generation();
                    registry
                        .prepare_deferred_gpu_publication(deferred)
                        .unwrap_or_else(|error| {
                            panic!("deferred GPU color-target publication rejected after guest commit: {error}")
                        })
                        .publish(writes);
                    Some(gen)
                }
                PendingColorPublication::Sparse(checkpoint) => {
                    let started = task_cpu_phase_census::started(
                        task_cpu_phase_census.as_ref(),
                        pending.cpu_phase_attributed,
                    );
                    registry
                        .commit_sparse_checkpoint(checkpoint)
                        .unwrap_or_else(|error| {
                            panic!("sparse color-target publication rejected after guest commit: {error}")
                        });
                    task_cpu_phase_census::record_started(
                        task_cpu_phase_census.as_mut(),
                        task_cpu_phase_census::Phase::SparsePublication,
                        started,
                    );
                    None
                }
            };
            for depth in &pending.staged_depths {
                registry.publish_depth_surface(depth);
            }
            let mut committed_gpu_vi_surface: Option<(
                wgpu::Buffer,
                crate::targets::rdp_raster::SurfaceGeneration,
                wgpu::Device,
                wgpu::Queue,
            )> = None;
            if let Some(session) = self.rdp_raster_session.as_mut() {
                // A packet can return to a target it left. The final run's
                // surface already holds the earlier runs, and may be the only
                // copy of them.
                for prior_key in &prior_keys {
                    session.evict_committed_color_overlapping(prior_key.range(), Some(target_key));
                }
                // The registry just superseded every overlapping resident of
                // another key; their GPU copies are equally stale.
                session.evict_committed_color_overlapping(target_key.range(), Some(target_key));
                let committed_z_key = match execution_backend {
                    ColorExecutionBackend::GpuRdpRaster(token) => {
                        if let Some(gen) = committed_full_gen {
                            if token.color_key == target_key {
                                session.mark_color_committed(
                                    target_key,
                                    gen,
                                    token.color_surface_gen,
                                );
                                if is_deferred_gpu {
                                    if let Ok(Some((buf, sg))) =
                                        session.committed_color_buffer_clone(target_key)
                                    {
                                        committed_gpu_vi_surface = Some((
                                            buf,
                                            sg,
                                            session.device().clone(),
                                            session.queue().clone(),
                                        ));
                                    }
                                }
                            }
                        }
                        if let Some((z_key, z_surface_gen)) = token.z_commit {
                            session.mark_z_committed(z_key, z_surface_gen);
                            Some(z_key)
                        } else {
                            None
                        }
                    }
                    ColorExecutionBackend::Cpu => {
                        session.evict_committed_color_overlapping(target_key.range(), None);
                        None
                    }
                };
                // A prior clear was already folded into the final run's seed.
                // Evicting that run's new depth attachment here loses its writes.
                for prior_key in &prior_keys {
                    session
                        .invalidate_z_overlapping_range_except(prior_key.range(), committed_z_key);
                }
                // Color write to `target_key` invalidates any overlapping GPU Z-buffer
                // (e.g. a FillRectangle Z-clear targeting `SetZImage` address).
                session.invalidate_z_overlapping_range_except(target_key.range(), None);
                if is_deferred_gpu {
                    self.rdram_stale_color_targets.retain(|existing| {
                        !crate::targets::physical_ranges_overlap(
                            existing.range(),
                            target_key.range(),
                        )
                    });
                    self.rdram_stale_color_targets.insert(target_key);
                    if let ColorExecutionBackend::GpuRdpRaster(token) = execution_backend {
                        // A later member can already have read the attachment
                        // into the task shadow. Guest memory still needs it.
                        if let Some(z_key) = committed_z_key.filter(|_| token.updates_depth) {
                            self.rdram_stale_z_buffers
                                .retain(|existing| !z_key.contains(*existing));
                            self.rdram_stale_z_buffers.insert(z_key);
                        }
                    }
                } else {
                    let full_target_written = pending.guest_writes.iter().any(|w| {
                        !w.content().is_deferred_gpu_resident()
                            && matches!(
                                w.access().region(),
                                fn64_render_ir::ResourceRegion::Rdram { range, .. }
                                if range.start().get() <= target_key.range().start().get()
                                    && range.end() >= target_key.range().end()
                            )
                    });
                    if full_target_written {
                        self.rdram_stale_color_targets.retain(|existing| {
                            !crate::targets::physical_ranges_overlap(
                                existing.range(),
                                target_key.range(),
                            )
                        });
                    } else {
                        let overlapped_stale = self.rdram_stale_color_targets.iter().any(|k| {
                            crate::targets::physical_ranges_overlap(k.range(), target_key.range())
                        });
                        if overlapped_stale {
                            // Keep RDRAM staleness on `target_key` because host
                            // `ColorTargetRegistry` holds the merged full image
                            // while guest RDRAM only received this partial write.
                            self.rdram_stale_color_targets.retain(|existing| {
                                !crate::targets::physical_ranges_overlap(
                                    existing.range(),
                                    target_key.range(),
                                )
                            });
                            self.rdram_stale_color_targets.insert(target_key);
                        }
                    }
                }
                // Every staged depth surface evicts all overlapping GPU Z-buffers
                // (mirroring `ColorTargetRegistry::publish_depth_surface`), keeping
                // only the exact GPU-committed `ZBufferKey` when applicable.
                for depth in &pending.staged_depths {
                    let addr = fn64_render_ir::PhysicalAddress::try_new(depth.address)
                        .expect("staged depth surface carries a validated RDRAM address");
                    let byte_len = depth
                        .extent
                        .pixels()
                        .checked_mul(2)
                        .expect("staged depth surface byte length fits u32");
                    let end = addr
                        .get()
                        .checked_add(byte_len)
                        .expect("staged depth surface end address fits u32");
                    let range = fn64_render_ir::PhysicalRange::try_new(addr.get(), end)
                        .expect("staged depth surface range is valid");
                    let keep = committed_z_key.filter(|zk| {
                        zk.address() == addr && zk.extent() == depth.extent
                    });
                    session.invalidate_z_overlapping_range_except(range, keep);
                }
            }
            // The journal carries no depth writes. In the lazy mode a CPU draw's
            // Z reaches guest RDRAM through the same range sync as a GPU draw's.
            if self.probes.dpc_readback_mode == crate::DpcReadbackMode::DeferredGpuResident {
                for depth in &pending.staged_depths {
                    if !depth.cells.iter().any(|cell| cell.is_pending()) {
                        continue;
                    }
                    let addr = fn64_render_ir::PhysicalAddress::try_new(depth.address)
                        .expect("staged depth surface carries a validated RDRAM address");
                    let z_key = crate::targets::rdp_raster::ZBufferKey::try_new(addr, depth.extent)
                        .expect("a staged depth surface has a validated range");
                    // Another image sharing this memory can hold pending cells
                    // outside it, so its key stays.
                    self.rdram_stale_z_buffers
                        .retain(|old| !z_key.contains(*old));
                    self.rdram_stale_z_buffers.insert(z_key);
                }
            }
            // A published target overlapping any RDRAM-stale key may hold
            // bytes guest RDRAM lacks, so capacity eviction must keep it.
            for &key in prior_keys.iter().chain(core::iter::once(&target_key)) {
                if self
                    .rdram_stale_color_targets
                    .iter()
                    .any(|stale| crate::targets::physical_ranges_overlap(stale.range(), key.range()))
                {
                    registry.mark_resident_ahead_of_rdram(key);
                }
            }
            let mut committed = self.committed_vi.lock();
            let preserve_hle_for_shadow = self.pending_shadow_hle.is_some();
            for prior_key in &prior_keys {
                if preserve_hle_for_shadow {
                    committed.invalidate_gpu_color_overlapping_for_hle_commit(prior_key.range());
                } else {
                    committed.invalidate_gpu_color_overlapping(prior_key.range());
                }
            }
            if let Some((buf, sg, device, queue)) = committed_gpu_vi_surface {
                let device_token = self
                    .triangle_pipeline
                    .as_ref()
                    .map(|p| p.device_token())
                    .unwrap_or_else(crate::GpuDeviceToken::mint);
                committed.publish_gpu_color_target(target_key, buf, sg, &device, &queue, device_token);
            } else if self.rdram_stale_color_targets.contains(&target_key) {
                if let Some(resident) = registry
                    .residents()
                    .iter()
                    .find(|r| r.key() == target_key)
                {
                    if let (Some(bytes), Some(cov)) =
                        (resident.try_device_bytes(), resident.try_coverage())
                    {
                        committed.publish_host_pending_rdram_sync(
                            target_key,
                            bytes.device_bytes().to_vec(),
                            cov.clone(),
                        );
                    }
                }
            } else if preserve_hle_for_shadow {
                committed.invalidate_gpu_color_overlapping_for_hle_commit(target_key.range());
            } else {
                committed.invalidate_gpu_color_overlapping(target_key.range());
            }
            if self.geometry.requested().is_some() {
                // Each target once, final target last, with the generations
                // this packet advanced it.
                let mut published: Vec<(ColorTargetKey, u64)> = Vec::new();
                for key in prior_keys.iter().copied().chain([target_key]) {
                    let advanced = published
                        .iter()
                        .position(|(held, _)| *held == key)
                        .map_or(0, |at| published.remove(at).1);
                    published.push((key, advanced + 1));
                }
                published.retain(|(key, _)| {
                    let resident = registry.residents().iter().any(|r| r.key() == *key);
                    if !resident {
                        geometry_trace::producer(
                            &submission,
                            GeometryEvent::Nonresident,
                            Some(*key),
                            geometry_trace::NONE,
                            geometry_trace::NONE,
                        );
                    }
                    resident
                });
                for &(key, _) in &published {
                    let Some(expected_sg) = registry
                        .residents()
                        .iter()
                        .find(|r| r.key() == key)
                        .and_then(|r| r.deferred_surface_generation())
                    else {
                        continue;
                    };
                    let session = self
                        .rdp_raster_session
                        .as_mut()
                        .expect("deferred GPU resident requires active GpuRdpRasterSession");
                    let (surface_gen, rb) = session
                        .materialize_or_cached_committed(key)
                        .unwrap_or_else(|err| {
                            panic!(
                                "failed to materialize deferred GPU target for presentation geometry: {err}"
                            )
                        })
                        .expect("deferred GPU target missing committed GPU surface");
                    assert_eq!(
                        surface_gen, expected_sg,
                        "deferred GPU target surface generation drifted before geometry publish"
                    );
                    registry
                        .materialize_deferred_resident(key, expected_sg, rb.bytes, rb.coverage)
                        .unwrap_or_else(|err| {
                            panic!(
                                "failed to upgrade deferred resident for presentation geometry: {err}"
                            )
                        });
                }
                let targets: Vec<_> = published
                    .iter()
                    .map(|&(key, advanced)| {
                        let resident = registry
                            .residents()
                            .iter()
                            .find(|r| r.key() == key)
                            .expect("unpublished targets were removed above");
                        (resident, advanced)
                    })
                    .collect();
                committed.geometry.publish(
                    &mut self.geometry,
                    submission,
                    &targets,
                    &pending.guest_writes,
                );
            }
            committed.set_hidden_coverage(registry.hidden_coverage());
            // Attach Presentation-only shadow HLE passes once the LLE task batch
            // finishes committing the exact guest framebuffer bytes.
            if self.task_batch_pending_fill_publications.is_empty()
                && self.pending_fill_publication.is_none()
            {
                if let Some(shadow) = self.pending_shadow_hle.take() {
                    if let Some(pending_ws) = shadow.pending_widescreen {
                        let ws_target_key = pending_ws.target_key;
                        let found = registry
                            .residents()
                            .iter()
                            .find(|r| r.key() == ws_target_key)
                            .and_then(|r| r.try_device_bytes())
                            .map(|b| Arc::new(b.device_bytes().to_vec()));
                        if let Some(bytes) = found {
                            // Only invoke `publish_hle_widescreen_pass` (which
                            // invalidates standard 4:3 HD history on the target)
                            // when this pass either carries genuine 3D
                            // perspective geometry OR is a same-frame
                            // non-clearing Task-2 overlay appending onto an
                            // unpresented 3D pass still held by the widescreen
                            // store. Once presented, pure-2D overwrites drop
                            // the stale 3D pass cleanly while preserving
                            // standard 4x HD 2D history intact.
                            let should_publish_ws = (pending_ws.replay_pass.has_perspective_3d
                                && pending_ws.replay_pass.complete)
                                || committed
                                    .geometry
                                    .can_append_hle_widescreen_overlay(&pending_ws);
                            if should_publish_ws {
                                committed
                                    .geometry
                                    .publish_hle_widescreen_pass(pending_ws, bytes);
                            } else {
                                committed
                                    .geometry
                                    .invalidate_hle_widescreen_overlapping(ws_target_key.range());
                            }
                        } else {
                            committed
                                .geometry
                                .invalidate_hle_widescreen_overlapping(target_key.range());
                        }
                    } else {
                        committed
                            .geometry
                            .invalidate_hle_widescreen_overlapping(target_key.range());
                    }
                    if let Some(pending_prov) = shadow.pending_provenance {
                        if let Some(bytes) = registry
                            .residents()
                            .iter()
                            .find(|r| r.key() == pending_prov.target_key)
                            .and_then(|r| r.try_device_bytes())
                            .map(|b| Arc::new(b.device_bytes().to_vec()))
                        {
                            committed.geometry.publish_hle_pass(pending_prov, bytes);
                        }
                    }
                    self.geometry
                        .control()
                        .interpolation()
                        .record_scene_pipeline(shadow.pipeline_obs);
                }
            }
            if exact_physical_coverage {
                PublishedVisualTargetMarker::Exact(target_key)
            } else {
                PublishedVisualTargetMarker::ComputeCoverageUnavailable
            }
        } else {
            self.committed_vi
                .lock()
                .geometry
                .finish_unpublished(&mut self.geometry, submission);
            PublishedVisualTargetMarker::NoColorTarget
        };
        self.last_published_visual_target = Some((submission, visual_marker));
        self.task_cpu_phase_census =
            task_cpu_phase_census.and_then(task_cpu_phase_census::Task::publication_finished);
        outcome
    }
}

impl SettingsSink for WgpuBackend {}
