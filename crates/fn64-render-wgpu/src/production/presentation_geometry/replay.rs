//! Host-resolution replay plans and the per-target histories they build.
//!
//! Planning walks one decoded packet and names, in command order, which color
//! target each fill and draw reaches and which Z image it tests. Publication
//! folds those steps into one [`Bank`] per color target and one
//! [`DepthLineage`] per Z image. A lineage starts at a Z clear and keeps every
//! later depth write, so a bank whose attachment does not hold that depth is
//! brought up to date by replaying the lineage with color masked. No guest
//! depth is ever read back or resampled.
//!
//! A step the replay cannot represent drops that target's bank. The next
//! packet restarts it from the target's published guest bytes, so a CPU-drawn
//! effect costs resolution, never correctness.

use super::trace::{self, Kind};
use super::DrawInputs;
use crate::state::CycleType;
use crate::tmem::{TileBindingParams, TmemLoadKind};
use crate::{
    ColorTargetFormat, ColorTargetKey, FillColor, PrimitiveClip, RawDpcCommandKind as Cmd,
    RdpState, RetrievedTriangleDraw, TriangleTargetExtent,
};
use fn64_render::{NeutralTriangleVertex, RectViewportPixels, TriangleSource};
use fn64_render_ir::SubmissionIdentity;
use std::{collections::HashMap, sync::Arc};

/// Draws one bank or lineage may hold. A 4x raster of this many draws is still
/// one submission; past it the target restarts from its guest bytes.
pub(super) const MAX_DRAWS: usize = 16_384;
/// A presented bank this long restarts at its next draw even when nothing
/// clears it, so a title that never clears does not replay many frames.
const RESTART_DRAWS: usize = 2_048;
/// Color targets whose histories are kept, the least recently drawn dropped.
const MAX_TARGETS: usize = 8;
/// Any fill may be a Z clear, so color clears occupy this map too.
const MAX_DEPTH_IMAGES: usize = 2 * MAX_TARGETS;

/// Half-open guest pixel rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl Rect {
    pub(super) const fn whole(extent: TriangleTargetExtent) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: extent.width,
            y1: extent.height,
        }
    }
    fn of(key: ColorTargetKey) -> Self {
        Self::whole(TriangleTargetExtent {
            width: key.extent().width(),
            height: key.extent().height(),
        })
    }
    pub(super) const fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }
    const fn contains(self, other: Self) -> bool {
        other.is_empty()
            || self.x0 <= other.x0
                && self.y0 <= other.y0
                && self.x1 >= other.x1
                && self.y1 >= other.y1
    }
    fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }
    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
    /// Returns `Some(self.union(other))` only when the union of two rectangles
    /// forms an exact rectangle with no uncovered gaps (adjacent or overlapping
    /// strips sharing one axis span).
    fn exact_rect_union(self, other: Self) -> Option<Self> {
        if self.is_empty() {
            return Some(other);
        }
        if other.is_empty() {
            return Some(self);
        }
        if self.contains(other) {
            return Some(self);
        }
        if other.contains(self) {
            return Some(other);
        }
        if self.x0 == other.x0
            && self.x1 == other.x1
            && self.y0 <= other.y1
            && other.y0 <= self.y1
        {
            return Some(self.union(other));
        }
        if self.y0 == other.y0
            && self.y1 == other.y1
            && self.x0 <= other.x1
            && other.x0 <= self.x1
        {
            return Some(self.union(other));
        }
        None
    }
    const EMPTY: Self = Self {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };
}

/// The pixels a fill scissor admits. Field-mode scissors admit every line: the
/// skipped lines belong to the other field, which the host image also shows.
pub(super) fn scissor_rect(scissor: Option<crate::targets::RdpScissorRect>, whole: Rect) -> Rect {
    scissor.map_or(whole, |s| {
        whole.intersect(Rect {
            x0: s.first_column(),
            y0: u32::from(s.upper_left_y()).div_ceil(4),
            x1: s.column_limit(),
            y1: u32::from(s.lower_right_y()).div_ceil(4),
        })
    })
}

/// Conservative guest-pixel coverage for a draw clipped by `host_draw::draw_scissor`.
///
/// Because `draw_scissor` scales quarter-pixel `SetScissor` bounds directly
/// into host attachment pixels (`(quarter * scale).div_ceil(4)`), a fractional
/// upper-left like `ulx = 41` (10.25 guest px) writes subpixels inside guest
/// pixel `10` at 2x/4x. Flooring upper-left (`quarter / 4`) and ceiling
/// lower-right (`quarter.div_ceil(4)`) guarantees `covers` / depth `known` /
/// `bank.touched` are always a superset of the host draw scissor at every scale.
fn draw_scissor_covers(scissor: Option<crate::targets::RdpScissorRect>, whole: Rect) -> Rect {
    scissor.map_or(whole, |s| {
        if s.upper_left_x() >= s.lower_right_x() || s.upper_left_y() >= s.lower_right_y() {
            return Rect::EMPTY;
        }
        whole.intersect(Rect {
            x0: u32::from(s.upper_left_x()) / 4,
            y0: u32::from(s.upper_left_y()) / 4,
            x1: u32::from(s.lower_right_x()).div_ceil(4),
            y1: u32::from(s.lower_right_y()).div_ceil(4),
        })
    })
}

/// The tile table and level count one textured draw selects from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DrawTiles {
    pub table: [TileBindingParams; 8],
    pub base: u8,
    pub max_level: u8,
}

/// Why a target's history could not take a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Loss {
    /// An intensity target, a draw in fill mode, or a YUV texture.
    UnsupportedDraw,
    /// A partial fill whose register packs two colors.
    PackedFill,
    /// The target has no published guest bytes to restart from.
    NoGuestBytes,
    /// Depth no Z clear in the history accounts for.
    UnknownDepth,
    TooManyDraws,
    /// An earlier step of the same packet lost this history.
    AlreadyLost,
}

#[derive(Clone, Debug)]
enum StepKind {
    Fill {
        rect: Rect,
        color: FillColor,
    },
    /// `triangles[first..first + tiles.len()]` of the packet.
    Draw {
        first: usize,
        tiles: Vec<Arc<DrawTiles>>,
    },
    /// Rectangles filled through the combiner and blender.
    Shaded(Vec<RetrievedTriangleDraw>),
    Unsupported,
}

#[derive(Clone, Debug)]
struct Step {
    key: ColorTargetKey,
    /// The Z image a draw compares or updates.
    depth: Option<DepthUse>,
    covers: Rect,
    kind: StepKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DepthUse {
    address: u32,
    updates: bool,
}

/// One packet's host-resolution replay, in command order.
#[derive(Clone, Debug)]
pub(in crate::production) struct MemberPlan {
    pub(super) stamp: u64,
    steps: Vec<Step>,
    triangles: usize,
    raw_triangles: Vec<Option<crate::raw_dpc::RawTriangle>>,
    /// Each target's guest bytes from before the packet, where it read them.
    backgrounds: Vec<(ColorTargetKey, Arc<Vec<u8>>)>,
}

impl MemberPlan {
    pub(in crate::production) fn from_decode(
        decoded: &crate::raw_dpc::PlanningDecodedRawDpc,
        state: &RdpState,
        layout: fn64_render_ir::PhysicalMemoryLayout,
        stamp: u64,
        rows: impl Fn(crate::ColorImage) -> u32,
    ) -> Self {
        let bind = |image: Option<crate::ColorImage>| {
            image.and_then(|image| {
                ColorTargetKey::bind_packet_image(image, rows(image), layout).ok()
            })
        };
        let mut target = bind(state.color_image());
        let mut z_image = state.z_image().map(|z| z.address().get());
        let mut mode = state.other_mode();
        let mut combine = state.combine();
        let mut scissor = state.scissor();
        let mut fill = state.fill_color();
        let mut env = state.env_color();
        let mut prim = state.prim_color();
        let mut blend = state.blend_color();
        let mut fog = state.fog_color();
        let mut prim_depth = state.prim_depth();
        let mut table: [_; 8] = std::array::from_fn(|index| {
            let tile = state
                .tmem()
                .tile(crate::TileIndex::try_new(index as u8).expect("eight tile slots"));
            (tile.descriptor(), tile.size())
        });
        let mut shared: Option<Arc<DrawTiles>> = None;
        let mut plan = Self {
            stamp,
            steps: Vec::new(),
            triangles: 0,
            raw_triangles: Vec::new(),
            backgrounds: Vec::new(),
        };
        for (index, command) in decoded.commands().iter().enumerate() {
            match command.kind() {
                Cmd::SetColorImage(image) => target = bind(Some(image)),
                Cmd::SetZImage(image) => z_image = Some(image.address().get()),
                Cmd::SetOtherMode(value) => mode = value,
                Cmd::SetCombine(value) => combine = value,
                Cmd::SetFillColor(value) => fill = Some(value),
                Cmd::SetEnvColor(value) => env = value,
                Cmd::SetPrimColor(value) => prim = value,
                Cmd::SetBlendColor(value) => blend = value,
                Cmd::SetFogColor(value) => fog = value,
                Cmd::SetPrimDepth(value) => prim_depth = Some(value),
                Cmd::SetScissor(s) => {
                    scissor = Some(crate::targets::RdpScissorRect::from_wire_quarter_pixels(
                        s.mode,
                        s.ulx as u16,
                        s.uly as u16,
                        s.lrx as u16,
                        s.lry as u16,
                    ))
                }
                Cmd::SetTile { tile, descriptor } => {
                    table[tile.array_index()].0 = Some(descriptor);
                    shared = None;
                }
                Cmd::SetTileSize { tile, size } => {
                    table[tile.array_index()].1 = Some(size);
                    shared = None;
                }
                Cmd::LoadTile(load) | Cmd::LoadTlut(load) => {
                    if let TmemLoadKind::Tile { bounds } | TmemLoadKind::Tlut { bounds, .. } =
                        load.kind()
                    {
                        table[load.tile().array_index()].1 = Some(bounds);
                        shared = None;
                    }
                }
                Cmd::FillRectangle(rect) => {
                    let Some(key) = target else { continue };
                    let PrimitiveClip::Visible(pixels) = crate::resolve_fill_pixel_rectangle(
                        rect.upper_left_x(),
                        rect.upper_left_y(),
                        rect.lower_right_x(),
                        rect.lower_right_y(),
                    ) else {
                        continue;
                    };
                    let whole = Rect::of(key);
                    let clip = scissor_rect(scissor, whole);
                    match (mode.cycle_type(), fill) {
                        (CycleType::Fill, Some(color)) => {
                            let covers = clip.intersect(Rect {
                                x0: pixels.x0(),
                                y0: pixels.y0(),
                                x1: pixels.x1() + 1,
                                y1: pixels.y1() + 1,
                            });
                            if !covers.is_empty() {
                                plan.push(
                                    key,
                                    None,
                                    covers,
                                    StepKind::Fill {
                                        rect: covers,
                                        color,
                                    },
                                );
                            }
                        }
                        (CycleType::OneCycle | CycleType::TwoCycle, _)
                            if (!(mode.depth_compare_enabled() || mode.depth_update_enabled())
                                || mode.primitive_depth_source())
                                && !combine.references_texels_in_first_cycle() =>
                        {
                            // Outside fill mode the lower-right edge is exclusive.
                            let viewport = RectViewportPixels {
                                left: i32::from(rect.upper_left_x()) >> 2,
                                top: i32::from(rect.upper_left_y()) >> 2,
                                right: i32::from(rect.lower_right_x()) >> 2,
                                bottom: i32::from(rect.lower_right_y()) >> 2,
                            };
                            if viewport.left >= viewport.right || viewport.top >= viewport.bottom {
                                continue;
                            }
                            let depth = (mode.depth_compare_enabled()
                                || mode.depth_update_enabled())
                            .then_some(z_image)
                            .flatten()
                            .map(|address| DepthUse {
                                address,
                                updates: mode.depth_update_enabled(),
                            });
                            let draws =
                                rectangle_vertices().map(|vertices| RetrievedTriangleDraw {
                                    vertices,
                                    source: TriangleSource::TextureRectangle,
                                    viewport: Some(viewport),
                                    other_mode: mode,
                                    combine_params: combine,
                                    tile_binding: TileBindingParams::unbound(),
                                    blend_color: blend,
                                    env_color: env,
                                    prim_color: prim,
                                    fog_color: fog,
                                    scissor,
                                    prim_depth,
                                    combiner_constants: Default::default(),
                                });
                            let covers = draw_scissor_covers(scissor, whole);
                            plan.push(key, depth, covers, StepKind::Shaded(draws.to_vec()));
                        }
                        _ => plan.push(key, None, clip, StepKind::Unsupported),
                    }
                }
                Cmd::RawTriangle(_) | Cmd::TextureRectangle(_) => {
                    let (count, tile, level, raw_triangle) = match command.kind() {
                        Cmd::RawTriangle(t) => (1, t.tile().array_index() as u8, t.level(), Some(t)),
                        Cmd::TextureRectangle(rect) => {
                            if crate::raw_dpc::texture_rectangle_vertices(rect, mode.cycle_type())
                                .is_none()
                                || matches!(
                                    decoded.resource_plan().bind_span_footprint(index as u32),
                                    Ok(Some(PrimitiveClip::Empty))
                                )
                            {
                                continue;
                            }
                            (2, rect.tile(), 0, None)
                        }
                        _ => unreachable!(),
                    };
                    let first = plan.triangles;
                    plan.triangles += count;
                    if let Some(raw) = raw_triangle {
                        plan.raw_triangles.push(Some(raw));
                    } else {
                        plan.raw_triangles.extend(std::iter::repeat_n(None, count));
                    }
                    let Some(key) = target else { continue };
                    let covers = draw_scissor_covers(scissor, Rect::of(key));
                    let undecoded_format = matches!(
                        table[usize::from(tile & 7)].0.map(|descriptor| descriptor.format()),
                        Some(crate::ImageFormat::Yuv | crate::ImageFormat::Reserved(_))
                    );
                    let supported = key.format() != ColorTargetFormat::Index8
                        && mode.cycle_type() != CycleType::Fill
                        && !undecoded_format;
                    let depth = (mode.depth_compare_enabled() || mode.depth_update_enabled())
                        .then_some(z_image)
                        .flatten()
                        .map(|address| DepthUse {
                            address,
                            updates: mode.depth_update_enabled(),
                        });
                    if !supported {
                        plan.push(key, depth, covers, StepKind::Unsupported);
                        continue;
                    }
                    let tiles = match &shared {
                        Some(tiles) if tiles.base == tile && tiles.max_level == level => {
                            Arc::clone(tiles)
                        }
                        _ => {
                            let tiles = Arc::new(DrawTiles {
                                table: table.map(|entry| match entry {
                                    (Some(descriptor), Some(size)) => {
                                        TileBindingParams::bound(descriptor, size)
                                    }
                                    _ => TileBindingParams::unbound(),
                                }),
                                base: tile,
                                max_level: level,
                            });
                            shared = Some(Arc::clone(&tiles));
                            tiles
                        }
                    };
                    plan.push_draw(key, depth, covers, first, vec![tiles; count]);
                }
                _ => {}
            }
        }
        plan
    }

    fn push(&mut self, key: ColorTargetKey, depth: Option<DepthUse>, covers: Rect, kind: StepKind) {
        self.steps.push(Step {
            key,
            depth,
            covers,
            kind,
        });
    }

    /// Extend the preceding draw step when only triangles separate the two.
    fn push_draw(
        &mut self,
        key: ColorTargetKey,
        depth: Option<DepthUse>,
        covers: Rect,
        first: usize,
        mut added: Vec<Arc<DrawTiles>>,
    ) {
        if let Some(Step {
            key: last_key,
            depth: last_depth,
            covers: last_covers,
            kind: StepKind::Draw { tiles, .. },
        }) = self.steps.last_mut()
        {
            if *last_key == key && *last_depth == depth && *last_covers == covers {
                tiles.append(&mut added);
                return;
            }
        }
        self.push(
            key,
            depth,
            covers,
            StepKind::Draw {
                first,
                tiles: added,
            },
        );
    }

    /// Keep the target seeds this packet captured from guest memory. A target
    /// the backend still holds declares no such read.
    pub(in crate::production) fn capture_backgrounds(
        &mut self,
        visit: impl FnOnce(&mut IgnorePlan, &mut Backgrounds),
    ) {
        let mut captured = Backgrounds {
            keys: Vec::new(),
            found: Vec::new(),
        };
        for step in &self.steps {
            if !captured.keys.contains(&step.key) {
                captured.keys.push(step.key);
            }
        }
        visit(&mut IgnorePlan, &mut captured);
        self.backgrounds = captured.found;
    }

    /// Whether the packet's draws and their TMEM images are needed to replay it.
    pub(in crate::production) fn draws(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step.kind, StepKind::Draw { .. }))
    }

    /// For a packet of fills alone, whether one covers all of `key`.
    pub(super) fn clears_only(&self, key: ColorTargetKey) -> Option<bool> {
        let whole = Rect::of(key);
        let mut clears = false;
        for step in &self.steps {
            let StepKind::Fill { rect, .. } = &step.kind else {
                return None;
            };
            clears |= step.key == key && rect.contains(whole);
        }
        Some(clears)
    }

    /// The span of rows the packet can have written in `key`.
    fn written_rows(&self, key: ColorTargetKey) -> std::ops::Range<u32> {
        let covers = self
            .steps
            .iter()
            .filter(|step| step.key == key)
            .fold(Rect::EMPTY, |rows, step| rows.union(step.covers));
        covers.y0..covers.y1
    }

    pub(super) fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub(in crate::production) const fn triangles(&self) -> usize {
        self.triangles
    }

    /// The tiles of every triangle, in packet order.
    pub(super) fn tiles(&self) -> Vec<Option<Arc<DrawTiles>>> {
        let mut all = vec![None; self.triangles];
        for step in &self.steps {
            if let StepKind::Draw { first, tiles, .. } = &step.kind {
                for (slot, tiles) in all[*first..].iter_mut().zip(tiles) {
                    *slot = Some(Arc::clone(tiles));
                }
            }
        }
        all
    }

    /// Raw wire `RawTriangle` payloads parallel to `triangles`, `None` for
    /// `TextureRectangle`-sourced triangles.
    pub(super) fn raw_triangles(&self) -> Vec<Option<crate::raw_dpc::RawTriangle>> {
        self.raw_triangles.clone()
    }
}

/// The execution view needs a plan visitor; backgrounds need only the reads.
pub(in crate::production) struct IgnorePlan;

impl fn64_render::ExactRawDpcPlanVisitor for IgnorePlan {
    fn command(&mut self, _: fn64_render::RawDpcSemanticCommandRef<'_>) {}
    fn access(&mut self, _: fn64_render_ir::ResourceAccess) {}
}

pub(in crate::production) struct Backgrounds {
    keys: Vec<ColorTargetKey>,
    found: Vec<(ColorTargetKey, Arc<Vec<u8>>)>,
}

impl fn64_render::RawDpcExecutionView<IgnorePlan> for Backgrounds {
    fn plan_visited(&mut self, _: &mut IgnorePlan) {}
    fn captured_reads(&mut self, reads: &[fn64_render_ir::CapturedGuestRead]) {
        for &key in &self.keys {
            let seed = reads.iter().find(|captured| {
                captured.read().range() == key.range()
                    && captured.read().resource() == fn64_render_ir::RdramResource::ColorFramebuffer
            });
            if let Some(seed) = seed {
                self.found.push((key, Arc::new(seed.bytes().to_vec())));
            }
        }
    }
    fn submitted_packet(&mut self, _: &fn64_render_ir::WorkloadPacket) {}
}

/// Two triangles covering the NDC square their viewport places.
fn rectangle_vertices() -> [[NeutralTriangleVertex; 3]; 2] {
    let at = |x, y| NeutralTriangleVertex {
        x,
        y,
        z: 0.0,
        w: 1.0,
        color: [0.0; 4],
        texcoord: [0.0; 2],
    };
    [
        [at(-1.0, 1.0), at(-1.0, -1.0), at(1.0, 1.0)],
        [at(1.0, 1.0), at(-1.0, -1.0), at(1.0, -1.0)],
    ]
}

/// One replayed operation on a color target's attachments.
#[derive(Clone)]
pub(super) enum Op {
    Draws {
        inputs: Arc<DrawInputs>,
        first: usize,
        count: usize,
        /// Replays a depth lineage: color writes are masked.
        depth_only: bool,
    },
    Fill {
        rect: Rect,
        rgba: [u8; 4],
    },
    DepthFill {
        rect: Rect,
        depth: f32,
    },
}

impl Op {
    const fn draws(&self) -> usize {
        match self {
            Self::Draws { count, .. } => *count,
            Self::Fill { .. } | Self::DepthFill { .. } => 2,
        }
    }
}

/// Every depth write a Z image received since it was last cleared.
struct DepthLineage {
    /// Pixels whose depth the lineage knows: the clear's rectangle.
    known: Rect,
    width: u32,
    ops: Vec<Op>,
    count: usize,
    version: u64,
    /// When a fill or a draw last bound it.
    used: u64,
}

/// Only Bank::push can extend this prefix. Replacing or cutting the bank
/// issues a new identity even when the seed allocation is unchanged.
#[derive(Default)]
pub(super) struct Lineage;

/// One color target's published host-resolution history.
pub(super) struct Bank {
    pub key: ColorTargetKey,
    pub generation: u64,
    seed: Arc<Vec<u8>>,
    lineage: Arc<Lineage>,
    ops: Arc<Vec<Op>>,
    /// A retrace offered this bank since its last draw.
    pub presented: bool,
    count: usize,
    /// Pixels written since the seed.
    touched: Rect,
    /// The Z image and lineage version the depth attachment holds.
    depth: Option<(u32, u64)>,
    scene: Option<Scene>,
}

/// Where the draws after a presentation begin, and the image they began on.
struct Scene {
    seed: Arc<Vec<u8>>,
    first: usize,
    count: usize,
}

/// A target's latest published guest bytes.
pub(super) struct Published {
    pub generation: u64,
    pub bytes: Arc<Vec<u8>>,
    commit: u64,
}

#[derive(Default)]
pub(super) struct Histories {
    banks: Vec<Bank>,
    published: HashMap<ColorTargetKey, Published>,
    depth: HashMap<u32, DepthLineage>,
    versions: u64,
    commits: u64,
}

impl Histories {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn banks_mut(&mut self) -> &mut [Bank] {
        &mut self.banks
    }

    pub(super) fn published(&self, key: ColorTargetKey) -> Option<&Published> {
        self.published.get(&key)
    }

    fn drop_bank(&mut self, key: ColorTargetKey) {
        self.banks.retain(|bank| bank.key != key);
    }

    /// Invalidate raw-DPC banks and depth lineages overlapping `range` when an
    /// HLE pass commits to that target range.
    pub(super) fn invalidate_overlapping(&mut self, range: fn64_render_ir::PhysicalRange) {
        self.banks
            .retain(|bank| !crate::targets::physical_ranges_overlap(bank.key.range(), range));
        self.published
            .retain(|key, _| !crate::targets::physical_ranges_overlap(key.range(), range));
        self.depth.retain(|&addr, lineage| {
            let z_bytes = lineage
                .width
                .saturating_mul(lineage.known.y1)
                .saturating_mul(2);
            let z_end = addr.saturating_add(z_bytes.max(2));
            !(addr < range.end() && range.start().get() < z_end)
        });
    }

    /// Fold one committed packet into the histories. `targets` holds each
    /// color target it published, that target's final guest bytes, and how
    /// many generations the packet advanced it.
    ///
    /// Returns whether every step was represented.
    pub(super) fn commit(
        &mut self,
        submission: &SubmissionIdentity,
        packet: Option<(&MemberPlan, &Arc<DrawInputs>)>,
        targets: Vec<(ColorTargetKey, u64, u64, Arc<Vec<u8>>)>,
    ) -> Result<(), Option<Loss>> {
        for (key, generation, advanced, _) in &targets {
            let continues = |held: u64| held.checked_add(*advanced) == Some(*generation);
            self.banks
                .retain(|bank| bank.key != *key || continues(bank.generation));
            self.published.retain(|held, last| {
                if held == key && !continues(last.generation) {
                    trace::producer(
                        submission,
                        Kind::GenerationGap,
                        Some(*key),
                        last.generation,
                        *generation,
                    );
                    return false;
                }
                true
            });
        }
        // Guest memory that differs from the last publication was written by
        // the guest itself: that image is the target's new background.
        for (key, before) in packet.iter().flat_map(|(plan, _)| &plan.backgrounds) {
            if self
                .published
                .get(key)
                .is_none_or(|last| last.bytes != *before)
            {
                trace::producer(
                    submission,
                    Kind::ChangedBackground,
                    Some(*key),
                    trace::NONE,
                    trace::NONE,
                );
                self.drop_bank(*key);
                self.published.insert(
                    *key,
                    Published {
                        generation: 0,
                        bytes: Arc::clone(before),
                        commit: self.commits,
                    },
                );
            }
        }
        for (key, _, _, bytes) in &targets {
            let rows = match packet {
                Some((plan, _)) => plan.written_rows(*key),
                None => 0..key.extent().height(),
            };
            self.overwrite(*key, rows, bytes, Some(submission));
        }
        let mut last_loss: Option<Option<Loss>> = packet.is_none().then_some(None);
        match packet {
            Some((plan, inputs)) => {
                let mut lost: Vec<ColorTargetKey> = Vec::new();
                for step in &plan.steps {
                    // A step whose target published nothing drew no pixel.
                    if !targets.iter().any(|(key, ..)| *key == step.key) {
                        continue;
                    }
                    let restarts = matches!(
                        &step.kind,
                        StepKind::Fill { rect, .. } if rect.contains(Rect::of(step.key))
                    );
                    if restarts {
                        lost.retain(|key| *key != step.key);
                    }
                    let applied = if lost.contains(&step.key) {
                        Err(Loss::AlreadyLost)
                    } else {
                        self.apply(step, inputs)
                    };
                    if let Err(loss) = applied {
                        trace::producer(
                            submission,
                            Kind::LostStep,
                            Some(step.key),
                            loss as u64,
                            trace::NONE,
                        );
                        super::trace::record(
                            super::trace::Kind::HistoryLost,
                            super::trace::NONE,
                            loss as u64,
                            u64::from(step.key.address().get()),
                        );
                        if last_loss.is_none() || loss != Loss::AlreadyLost {
                            last_loss = Some(Some(loss));
                        }
                        self.drop_bank(step.key);
                        if !lost.contains(&step.key) {
                            lost.push(step.key);
                        }
                        if let Some(depth) = step.depth.filter(|depth| depth.updates) {
                            self.depth.remove(&depth.address);
                        }
                    }
                }
            }
            None => {
                for (key, ..) in &targets {
                    trace::producer(
                        submission,
                        Kind::Unprepared,
                        Some(*key),
                        trace::NONE,
                        trace::NONE,
                    );
                    self.drop_bank(*key);
                    self.depth.remove(&key.address().get());
                }
            }
        }
        for (key, generation, _, bytes) in targets {
            if let Some(bank) = self.banks.iter_mut().find(|bank| bank.key == key) {
                bank.generation = generation;
                trace::producer(
                    submission,
                    Kind::Published,
                    Some(key),
                    generation,
                    bank.ops.len() as u64,
                );
            }
            self.commits += 1;
            let commit = self.commits;
            self.published.insert(
                key,
                Published {
                    generation,
                    bytes,
                    commit,
                },
            );
        }
        while self.published.len() > MAX_TARGETS {
            let oldest = self
                .published
                .iter()
                .min_by_key(|(_, last)| last.commit)
                .map(|(key, _)| *key)
                .expect("more targets than the limit");
            self.published.remove(&oldest);
            self.drop_bank(oldest);
        }
        match last_loss {
            None => Ok(()),
            Some(loss) => Err(loss),
        }
    }

    /// `rows` of `writer` now hold `bytes`. Declared extents of neighboring
    /// framebuffers can overlap, so only the bytes written count: a history
    /// that drew them is over, and any other sees them as its own background.
    fn overwrite(
        &mut self,
        writer: ColorTargetKey,
        rows: std::ops::Range<u32>,
        bytes: &[u8],
        submission: Option<&SubmissionIdentity>,
    ) {
        let written = byte_rows(writer, rows);
        let base = writer.address().get();
        let patch = |other: ColorTargetKey, held: &mut Arc<Vec<u8>>| {
            let start = written.start.max(other.address().get());
            let end = written.end.min(other.range().end());
            if start < end {
                let own = other.address().get();
                Arc::make_mut(held)[(start - own) as usize..(end - own) as usize]
                    .copy_from_slice(&bytes[(start - base) as usize..(end - base) as usize]);
            }
        };
        self.banks.retain_mut(|bank| {
            if bank.key == writer {
                return true;
            }
            let drawn = byte_rows(bank.key, bank.touched.y0..bank.touched.y1);
            if let Some(id) = submission.filter(|_| {
                trace::armed()
                    && bank.key.address().get() < written.end
                    && written.start < bank.key.range().end()
            }) {
                trace::producer(
                    id,
                    Kind::OverlappingWrite,
                    Some(bank.key),
                    written.start.into(),
                    written.end.into(),
                );
            }
            if drawn.start < written.end && written.start < drawn.end {
                return false;
            }
            patch(bank.key, &mut bank.seed);
            true
        });
        for (key, last) in &mut self.published {
            if *key != writer {
                patch(*key, &mut last.bytes);
            }
        }
    }

    fn apply(&mut self, step: &Step, inputs: &Arc<DrawInputs>) -> Result<(), Loss> {
        match &step.kind {
            StepKind::Unsupported => {
                self.depth.remove(&step.key.address().get());
                Err(Loss::UnsupportedDraw)
            }
            StepKind::Fill { rect, color } => self.fill(step.key, *rect, *color),
            StepKind::Draw { first, tiles } => {
                let op = Op::Draws {
                    inputs: Arc::clone(inputs),
                    first: *first,
                    count: tiles.len(),
                    depth_only: false,
                };
                self.draw(step, op)
            }
            StepKind::Shaded(draws) => {
                let op = Op::Draws {
                    inputs: Arc::new(DrawInputs::untextured(draws.clone())),
                    first: 0,
                    count: draws.len(),
                    depth_only: false,
                };
                self.draw(step, op)
            }
        }
    }

    fn fill(&mut self, key: ColorTargetKey, rect: Rect, color: FillColor) -> Result<(), Loss> {
        self.fill_depth(key, rect, color);
        let whole = Rect::of(key);
        if rect.contains(whole) {
            self.drop_bank(key);
            let seed = clear_seed(key, color).ok_or(Loss::UnsupportedDraw)?;
            self.banks.push(Bank::new(key, Arc::new(seed)));
            return Ok(());
        }
        let rgba = uniform_fill(key.format(), color).ok_or(Loss::PackedFill)?;
        self.begin_scene(key);
        let bank = self.bank(key).ok_or(Loss::NoGuestBytes)?;
        if rect.contains(bank.touched) {
            *bank = Bank::new(key, Arc::clone(&bank.seed));
        }
        bank.push(Op::Fill { rect, rgba });
        bank.touched = bank.touched.union(rect);
        bank.within_limit()
    }

    /// Any fill may be a Z clear: the image it writes names itself a Z image
    /// only when a later draw binds it.
    fn fill_depth(&mut self, key: ColorTargetKey, rect: Rect, color: FillColor) {
        let address = key.address().get();
        let halves = [(color.value() >> 16) as u16, color.value() as u16];
        if key.format() != ColorTargetFormat::Rgba16 || halves[0] != halves[1] {
            self.depth.remove(&address);
            return;
        }
        let working = crate::depth_mode::decode_z(halves[0] >> 2);
        // The clear value is the last one the encoding holds; a host clear to
        // the far plane admits everything it admits.
        let depth = if working >= 0x3_ffff {
            1.0
        } else {
            working as f32 / 262_144.0
        };
        let op = Op::DepthFill { rect, depth };
        self.versions += 1;
        let version = self.versions;
        match self.depth.get_mut(&address) {
            Some(lineage)
                if lineage.width == key.extent().width() && !rect.contains(lineage.known) =>
            {
                if lineage.count + op.draws() > MAX_DRAWS {
                    self.depth.remove(&address);
                    return;
                }
                if let Some(merged) = lineage.known.exact_rect_union(rect) {
                    lineage.known = merged;
                }
                lineage.count += op.draws();
                lineage.ops.push(op);
                lineage.version = version;
                lineage.used = version;
            }
            _ => {
                self.depth.insert(
                    address,
                    DepthLineage {
                        known: rect,
                        width: key.extent().width(),
                        count: op.draws(),
                        ops: vec![op],
                        version,
                        used: version,
                    },
                );
            }
        }
        while self.depth.len() > MAX_DEPTH_IMAGES {
            let oldest = self
                .depth
                .iter()
                .min_by_key(|(_, lineage)| lineage.used)
                .map(|(address, _)| *address)
                .expect("more Z images than the limit");
            self.depth.remove(&oldest);
        }
    }

    /// A presented image ends where the next draw begins. Whether that draw
    /// opens a new scene shows only at its first use of freshly cleared
    /// depth, after any depthless background: remember where to cut.
    fn begin_scene(&mut self, key: ColorTargetKey) {
        let Some(bank) = self.banks.iter_mut().find(|bank| bank.key == key) else {
            return;
        };
        if !std::mem::take(&mut bank.presented) {
            return;
        }
        let Some(last) = self.published.get(&key) else {
            return;
        };
        let scene = Scene {
            seed: Arc::clone(&last.bytes),
            first: bank.ops.len(),
            count: bank.count,
        };
        if bank.count > RESTART_DRAWS {
            bank.cut(scene);
        } else {
            bank.scene = Some(scene);
        }
    }

    /// `key`'s bank, restarted from its published guest bytes if it has none.
    fn bank(&mut self, key: ColorTargetKey) -> Option<&mut Bank> {
        if !self.banks.iter().any(|bank| bank.key == key) {
            let seed = Arc::clone(&self.published.get(&key)?.bytes);
            self.banks.push(Bank::new(key, seed));
        }
        self.banks.iter_mut().find(|bank| bank.key == key)
    }

    fn draw(&mut self, step: &Step, op: Op) -> Result<(), Loss> {
        // Color drawn over a Z image leaves depth no fill describes.
        self.depth.remove(&step.key.address().get());
        if step.covers.is_empty() {
            return Ok(());
        }
        let lineage = match step.depth {
            None => None,
            Some(used) => match self.depth.get_mut(&used.address) {
                Some(lineage)
                    if lineage.width == step.key.extent().width()
                        && lineage.known.contains(step.covers) =>
                {
                    if lineage.count + op.draws() > MAX_DRAWS {
                        return Err(Loss::TooManyDraws);
                    }
                    lineage.used = self.versions + 1;
                    Some((used, lineage.version, lineage.ops.clone()))
                }
                _ => return Err(Loss::UnknownDepth),
            },
        };
        self.begin_scene(step.key);
        if let Some(bank) = self.banks.iter_mut().find(|bank| bank.key == step.key) {
            if let Some((used, version, ops)) = &lineage {
                let new_depth = bank.depth != Some((used.address, *version))
                    && ops.iter().all(|op| matches!(op, Op::DepthFill { .. }));
                match bank.scene.take() {
                    Some(scene) if new_depth => bank.cut(scene),
                    _ => {}
                }
            }
        }
        self.versions += 1;
        let next = self.versions;
        let bank = self.bank(step.key).ok_or(Loss::NoGuestBytes)?;
        if let Some((used, version, ops)) = lineage {
            if bank.depth != Some((used.address, version)) {
                for op in ops {
                    bank.push(op.depth_only());
                }
                bank.depth = Some((used.address, version));
            }
            if used.updates {
                bank.depth = Some((used.address, next));
            }
        }
        bank.push(op.clone());
        bank.touched = bank.touched.union(step.covers);
        let fits = bank.within_limit();
        if let Some(used) = step.depth.filter(|used| used.updates) {
            let lineage = self
                .depth
                .get_mut(&used.address)
                .expect("the lineage admitted this draw");
            lineage.count += op.draws();
            lineage.ops.push(op);
            lineage.version = next;
        }
        fits
    }
}

impl Bank {
    pub(super) fn snapshot(
        &self,
        scale: super::PresentationGeometryScale,
        mode: super::PresentationComposeMode,
    ) -> super::PublishedGeometry {
        super::PublishedGeometry {
            key: self.key,
            generation: self.generation,
            endpoint_key: super::worker::MotionEndpointKey::Bank(self.generation),
            scale,
            mode,
            seed: Arc::clone(&self.seed),
            lineage: Arc::clone(&self.lineage),
            draws: Arc::clone(&self.ops),
            widescreen: None,
        }
    }

    fn new(key: ColorTargetKey, seed: Arc<Vec<u8>>) -> Self {
        Self {
            key,
            generation: 0,
            seed,
            lineage: Arc::default(),
            ops: Arc::default(),
            presented: false,
            count: 0,
            touched: Rect::EMPTY,
            depth: None,
            scene: None,
        }
    }

    /// Forget everything drawn before `scene`.
    fn cut(&mut self, scene: Scene) {
        self.lineage = Arc::default();
        self.seed = scene.seed;
        Arc::make_mut(&mut self.ops).drain(..scene.first);
        self.count -= scene.count;
        self.depth = None;
        self.scene = None;
    }

    const fn within_limit(&self) -> Result<(), Loss> {
        if self.count <= MAX_DRAWS {
            Ok(())
        } else {
            Err(Loss::TooManyDraws)
        }
    }

    fn push(&mut self, op: Op) {
        self.count += op.draws();
        Arc::make_mut(&mut self.ops).push(op);
    }
}

impl Op {
    fn depth_only(self) -> Self {
        match self {
            Self::Draws {
                inputs,
                first,
                count,
                ..
            } => Self::Draws {
                inputs,
                first,
                count,
                depth_only: true,
            },
            other => other,
        }
    }
}

fn byte_rows(key: ColorTargetKey, rows: std::ops::Range<u32>) -> std::ops::Range<u32> {
    let stride = key.extent().width() * key.format().bytes_per_pixel();
    let base = key.address().get();
    base + rows.start * stride..base + rows.end * stride
}

/// The one color a fill writes, when both halves of its register agree.
fn uniform_fill(format: ColorTargetFormat, color: FillColor) -> Option<[u8; 4]> {
    let word = color.value();
    match format {
        ColorTargetFormat::Rgba16 => ((word >> 16) == (word & 0xffff))
            .then(|| fn64_render::presented_rgba5551_to_rgba8888(word as u16)),
        ColorTargetFormat::Rgba32 => Some(word.to_be_bytes()),
        ColorTargetFormat::Index8 => None,
    }
}

/// The guest bytes a complete clear leaves.
fn clear_seed(key: ColorTargetKey, color: FillColor) -> Option<Vec<u8>> {
    match key.format() {
        ColorTargetFormat::Rgba16 => Some(super::rgba16_clear_seed(key, color)),
        ColorTargetFormat::Rgba32 => Some(
            color
                .value()
                .to_be_bytes()
                .repeat(key.extent().pixels() as usize),
        ),
        ColorTargetFormat::Index8 => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXTENT: (u32, u32) = (16, 8);

    fn image(address: u32) -> ColorTargetKey {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        ColorTargetKey::try_new(
            layout.address(address).unwrap(),
            crate::ColorTargetExtent::try_new(EXTENT.0, EXTENT.1).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap()
    }

    fn clear(histories: &mut Histories, address: u32, rect: Rect) {
        histories.fill_depth(image(address), rect, FillColor::from_wire(0xfffc_fffc));
    }

    #[test]
    fn doubled_stride_selection_offers_both_fields_of_a_published_bank() {
        use super::super::{LiveGeometry, PresentationGeometryScale};
        use fn64_render::{
            PresentedPostViField, ViPresentation, ViScanoutRegisters, ViScanoutState,
        };
        let live = LiveGeometry::default();
        live.control()
            .set_scale(Some(PresentationGeometryScale::X4));
        let mut committed = live.committed();
        committed.sync().unwrap();
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalAddress::try_new(4096).unwrap(),
            crate::ColorTargetExtent::try_new(640, 480).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let bytes = Arc::new(vec![0; 640 * 480 * 2]);
        let mut bank = Bank::new(key, Arc::clone(&bytes));
        bank.push(Op::Fill {
            rect: Rect::of(key),
            rgba: [12; 4],
        });
        committed.histories.banks.push(bank);
        committed.histories.published.insert(
            key,
            Published {
                generation: 0,
                bytes,
                commit: 0,
            },
        );
        let storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        let memory = fn64_runtime::PhysicalRdramRead::from_storage(&storage);
        for parity in [0, 1] {
            let mut regs = [0; 14];
            regs[0] = 0x42;
            regs[1] = 4096 + (parity + 1) * 1280;
            regs[2] = 1280;
            regs[4] = parity;
            regs[9] = 640;
            regs[10] = 474;
            regs[12] = 1024;
            regs[13] = 1024;
            let field = PresentedPostViField::rgba8888(
                ViPresentation {
                    noise_seed: u64::from(parity),
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(regs)),
                    ..Default::default()
                },
                640,
                237,
                vec![255; 640 * 237 * 4],
            )
            .unwrap();
            let job = committed
                .prepare_field(
                    &field,
                    &memory,
                    crate::interpolation::scene::RetraceOrdinal::new(u64::from(parity) + 1),
                )
                .unwrap();
            assert_eq!(job.geometry.key, key);
            assert!(job.cpu_overlay_dirty.is_none());
        }
        trace::flush();
    }

    #[test]
    fn replay_prefix_expires_on_scene_cut_seed_patch_and_overlapping_draw() {
        use super::super::{PresentationComposeMode, PresentationGeometryScale, RasterPrefix};
        let key = image(0x1000);
        let mut histories = Histories::default();
        let mut bank = Bank::new(key, Arc::new(vec![0; 256]));
        let snapshot = |bank: &Bank| {
            bank.snapshot(
                PresentationGeometryScale::X4,
                PresentationComposeMode::Direct,
            )
        };
        let rect = Rect {
            y1: 1,
            ..Rect::of(key)
        };
        let fill = Op::Fill {
            rect,
            rgba: [13; 4],
        };
        bank.push(fill.clone());
        bank.touched = rect;
        let prefix = RasterPrefix::new(&snapshot(&bank));
        bank.push(fill.clone());
        assert!(prefix.matches(&snapshot(&bank)));
        bank.cut(Scene {
            seed: Arc::clone(&bank.seed),
            first: 1,
            count: 2,
        });
        assert!(!prefix.matches(&snapshot(&bank)));
        let prefix = RasterPrefix::new(&snapshot(&bank));
        histories.banks.push(bank);
        histories.overwrite(image(0x1080), 0..1, &[3; 256], None);
        assert!(!prefix.matches(&snapshot(&histories.banks[0])));
        histories.overwrite(image(0xfe0), 1..2, &[4; 256], None);
        assert!(histories.banks.is_empty());
    }

    #[cfg(feature = "host-gpu-tests")]
    #[test]
    fn required_host_alternating_replay_matches_full_at_every_publication() {
        use super::super::{
            worker, worker_renderer, PresentationComposeMode, PresentationGeometryControl,
            PresentationGeometryScale,
        };
        use fn64_render::{
            PresentedPostViField, ViPresentation, ViScanoutRegisters, ViScanoutState,
        };
        use std::sync::atomic::Ordering;
        let fast = PresentationGeometryControl::default();
        let full = PresentationGeometryControl::default();
        full.disable_raster_reuse();
        let mut incremental = worker_renderer(Arc::clone(&fast.0));
        let mut reference = worker_renderer(Arc::clone(&full.0));
        for (scale, msaa) in [
            (PresentationGeometryScale::X2, crate::PresentationMsaa::Off),
            (PresentationGeometryScale::X4, crate::PresentationMsaa::X4),
        ] {
            for control in [&full, &fast] {
                control.set_scale(Some(scale));
                control.set_msaa(msaa);
            }
            let mut banks =
                [0x1000, 0x2000].map(|base| Bank::new(image(base), Arc::new(vec![0; 256])));
            let mut last = [0; 2];
            for round in 1..=85 {
                for (index, bank) in banks.iter_mut().enumerate() {
                    let key = bank.key;
                    let whole = Rect::of(key);
                    if round == 81 {
                        *bank = Bank::new(
                            key,
                            clear_seed(key, FillColor::from_wire(0xf801_f801))
                                .unwrap()
                                .into(),
                        );
                        last[index] = 0;
                    }
                    if round == 82 {
                        Arc::make_mut(&mut bank.seed)[31] ^= 0xf8;
                        last[index] = 0;
                    }
                    bank.generation += 1;
                    let x = (round + index) % 8;
                    if round % 5 == 1 {
                        bank.push(Op::DepthFill {
                            rect: whole,
                            depth: 1.0,
                        });
                    } else {
                        bank.push(Op::Fill {
                            rect: Rect {
                                x0: x as u32,
                                x1: x as u32 + 1,
                                ..whole
                            },
                            rgba: [round as u8, 0, 127, 255],
                        });
                    }
                    let mut draw =
                        crate::production::tests::half_covering_triangle(0.25, 15.5, 0.75);
                    draw.other_mode = crate::OtherMode::from_wire(0, (1 << 22) | 0x4030);
                    for v in &mut draw.vertices {
                        v.color = [0.35, (round % 9) as f32 / 9., index as f32, 0.5];
                        v.z = if round % 2 == 0 { 0.8 } else { 0.3 };
                    }
                    bank.push(Op::Draws {
                        inputs: Arc::new(DrawInputs::untextured(vec![draw])),
                        first: 0,
                        count: 1,
                        depth_only: false,
                    });
                    // Pending jobs coalesce while the previous submission retires.
                    if round % 13 == 0 {
                        continue;
                    }
                    let overlay = round == 83;
                    let job = |control: &PresentationGeometryControl| {
                        let mut words = [0; 14];
                        words[0] = 2;
                        words[1] = key.address().get();
                        words[2] = 16;
                        words[9] = 16;
                        words[10] = 16;
                        words[12] = 1024;
                        words[13] = 1024;
                        worker::Job {
                            epoch: control.0.epoch(),
                            native: PresentedPostViField::rgba8888(
                                ViPresentation {
                                    scanout: ViScanoutState::Registers(
                                        ViScanoutRegisters::from_words(words),
                                    ),
                                    noise_seed: bank.generation,
                                    ..Default::default()
                                },
                                16,
                                8,
                                vec![231; 512],
                            )
                            .unwrap(),
                            geometry: bank.snapshot(scale, PresentationComposeMode::Direct),
                            cpu_overlay_dirty: overlay.then(|| Arc::new(vec![1, 0, 0, 0])),
                        }
                    };
                    let before = fast.0.replayed_ops.load(Ordering::Relaxed);
                    let (actual_out, submission) =
                        incremental(worker::WorkerTask::Ordinary(job(&fast)));
                    let worker::WorkerOutput::Ordinary(actual) = actual_out else {
                        panic!("expected ordinary output");
                    };
                    submission
                        .expect("incremental submission")
                        .retire()
                        .unwrap();
                    let (expected_out, submission) =
                        reference(worker::WorkerTask::Ordinary(job(&full)));
                    let worker::WorkerOutput::Ordinary(expected) = expected_out else {
                        panic!("expected ordinary output");
                    };
                    submission.expect("full submission").retire().unwrap();
                    let got = actual.presentation_geometry().unwrap().rgba8();
                    let want = expected.presentation_geometry().unwrap().rgba8();
                    assert_eq!(
                        got.iter().zip(want).position(|(a, b)| a != b),
                        None,
                        "{scale:?} round {round} bank {index}"
                    );
                    assert_eq!(got.len(), want.len());
                    if overlay {
                        assert_eq!(&got[..3], &[231; 3]);
                    }
                    let from = if overlay { 0 } else { last[index] };
                    assert_eq!(
                        fast.0.replayed_ops.load(Ordering::Relaxed) - before,
                        (bank.ops.len() - from) as u64
                    );
                    last[index] = if overlay { 0 } else { bank.ops.len() };
                }
            }
        }
    }

    #[test]
    fn repeated_partial_depth_clears_stay_within_the_draw_limit() {
        let mut histories = Histories::default();
        let whole = Rect::of(image(0x1000));
        let half = Rect { x1: 8, ..whole };
        clear(&mut histories, 0x1000, whole);
        let mut longest = 0;
        let mut dropped = false;
        for _ in 0..MAX_DRAWS {
            clear(&mut histories, 0x1000, half);
            match histories.depth.get(&0x1000) {
                Some(lineage) => {
                    let draws: usize = lineage.ops.iter().map(Op::draws).sum();
                    assert_eq!(draws, lineage.count);
                    assert!(draws <= MAX_DRAWS);
                    longest = longest.max(draws);
                    // What survives a drop knows only the pixels cleared since.
                    assert_eq!(lineage.known.contains(whole), !dropped);
                }
                None => dropped = true,
            }
        }
        assert_eq!(longest, MAX_DRAWS);
        assert!(dropped);
        clear(&mut histories, 0x1000, whole);
        assert_eq!(histories.depth[&0x1000].count, 2);
    }

    #[test]
    fn distinct_z_images_evict_the_least_recently_used() {
        let mut histories = Histories::default();
        let whole = Rect::of(image(0x1000));
        let half = Rect { x1: 8, ..whole };
        for index in 0..8 * MAX_DEPTH_IMAGES as u32 {
            clear(&mut histories, 0x2000 + index * 0x100, whole);
            // Kept in use, so never the oldest.
            clear(
                &mut histories,
                0x1000,
                if index == 0 { whole } else { half },
            );
            assert!(histories.depth.len() <= MAX_DEPTH_IMAGES);
            assert!(histories.depth[&0x1000].known.contains(whole));
        }
        assert_eq!(histories.depth.len(), MAX_DEPTH_IMAGES);
        assert!(!histories.depth.contains_key(&0x2000));
    }

    #[test]
    fn adjacent_partial_depth_clears_merge_their_known_rect() {
        let mut histories = Histories::default();
        let whole = Rect::of(image(0x1000));
        let top = Rect {
            y0: 0,
            y1: EXTENT.1 / 2,
            ..whole
        };
        let bottom = Rect {
            y0: EXTENT.1 / 2,
            y1: EXTENT.1,
            ..whole
        };
        clear(&mut histories, 0x1000, top);
        assert!(!histories.depth[&0x1000].known.contains(whole));
        clear(&mut histories, 0x1000, bottom);
        assert!(
            histories.depth[&0x1000].known.contains(whole),
            "contiguous partial Z clears must cover the union rect"
        );
    }

    #[test]
    fn draw_scissor_covers_is_a_superset_of_host_quarter_pixel_scissor_at_every_scale() {
        let whole = Rect {
            x0: 0,
            y0: 0,
            x1: 320,
            y1: 240,
        };
        // Reversed/empty quarter-pixel scissor inside one guest pixel stays empty.
        let empty = crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 42, 10, 41, 20);
        assert!(draw_scissor_covers(Some(empty), whole).is_empty());

        for ul in [0u16, 1, 2, 3, 4, 41, 43] {
            for lr in [ul + 1, ul + 2, ul + 4, ul + 17] {
                let s = crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, ul, ul, lr, lr);
                let covers = draw_scissor_covers(Some(s), whole);
                for scale in [1u32, 2, 4, 8] {
                    let host_x0 = (u32::from(ul) * scale).div_ceil(4).min(whole.x1 * scale);
                    let host_x1 = (u32::from(lr) * scale).div_ceil(4).min(whole.x1 * scale);
                    if host_x0 < host_x1 {
                        assert!(
                            covers.x0 * scale <= host_x0 && host_x1 <= covers.x1 * scale,
                            "ul={ul} lr={lr} scale={scale}: covers={covers:?} did not cover [{host_x0},{host_x1})"
                        );
                    }
                }
            }
        }
    }
}
