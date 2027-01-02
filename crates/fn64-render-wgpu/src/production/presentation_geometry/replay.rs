//! Host-resolution replay plans and the per-target histories they build.
//!
//! Planning walks one decoded packet and names, in command order, which color
//! target each fill and draw reaches and which Z image it tests. Publication
//! folds those steps into one [`Bank`] per color target and one
//! [`DepthLineage`] per Z image. A lineage tracks the exact union of cleared
//! depth rectangles and keeps every surviving depth write, pruning ops whose
//! coverage is completely overwritten by subsequent depth fills (or untouched
//! zero-depth borders under non-decal depth compares). A color draw or packed
//! fill over a sub-rectangle of an RGBA16 Z image subtracts only that patch
//! from `known` so untouched regions keep exact depth until the patch is
//! re-cleared. Any depth-updating draw also invalidates other live Z lineages
//! whose byte footprint overlaps the written Z rows, so aliased `SetZImage`
//! writes never leave stale 4x depth behind. A bank whose attachment does not
//! hold that depth is brought up to date by replaying the unseen lineage ops
//! with color masked. No guest depth is ever read back or resampled.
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
/// Maximum disjoint rectangles tracked in one Z image's known-depth region.
/// Split-screen layouts use 1-4 (more with divider borders); bounding this
/// prevents pathological per-pixel Z fills from growing unboundedly while
/// preserving fail-closed behavior.
const MAX_KNOWN_RECTS: usize = 64;
/// Maximum rectangles retained in one batched draw step's depth coverage.
/// Exceeding it merges the pair adding minimal bounding-box area (a strictly
/// more conservative superset, never weakening fail-closed checks).
const MAX_STEP_COVER_RECTS: usize = 16;
/// Maximum disjoint rectangles tracked inside `DepthLineage::prune_overwritten`'s
/// temporary overwritten-area accumulator. Keeping this constant bounds each
/// prune pass to O(ops.len()); a smaller accumulator only prunes less, never
/// affecting fail-closed soundness.
const MAX_PRUNE_OVERWRITTEN_RECTS: usize = 16;
/// Maximum outer margin (in guest pixels per edge) eligible for uniform
/// guest-byte depth-border seeding when a sub-full Z clear omits a 1 px SDK
/// edge or an 8-16 px overscan band. Split-screen viewports leave margins
/// >= 25% of the axis and always stay outside this bound.
const MAX_DEPTH_BORDER_MARGIN: u32 = 16;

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

/// Exact union of non-empty half-open guest pixel rectangles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DepthRegion {
    rects: Vec<Rect>,
}

impl DepthRegion {
    fn single(rect: Rect) -> Self {
        if rect.is_empty() {
            Self::default()
        } else {
            Self { rects: vec![rect] }
        }
    }

    fn max_y1(&self) -> u32 {
        self.rects.iter().map(|r| r.y1).max().unwrap_or(0)
    }

    fn is_contained_by(&self, rect: Rect) -> bool {
        self.rects.iter().all(|&r| rect.contains(r))
    }

    /// Returns `true` iff every guest pixel in `target` is covered by the
    /// union of `self.rects` (exact 2D horizontal-band scanline sweep).
    fn contains_rect(&self, target: Rect) -> bool {
        if target.is_empty() {
            return true;
        }
        if self.rects.is_empty() {
            return false;
        }
        if self.rects.iter().any(|r| r.contains(target)) {
            return true;
        }
        let mut ys = Vec::with_capacity(self.rects.len() * 2 + 2);
        ys.push(target.y0);
        ys.push(target.y1);
        for &r in &self.rects {
            if r.x1 <= target.x0 || r.x0 >= target.x1 || r.y1 <= target.y0 || r.y0 >= target.y1 {
                continue;
            }
            if r.y0 > target.y0 && r.y0 < target.y1 {
                ys.push(r.y0);
            }
            if r.y1 > target.y0 && r.y1 < target.y1 {
                ys.push(r.y1);
            }
        }
        ys.sort_unstable();
        ys.dedup();
        for band in ys.windows(2) {
            let (y0, y1) = (band[0], band[1]);
            let mut x = target.x0;
            while x < target.x1 {
                let mut next_x = x;
                for &r in &self.rects {
                    if r.y0 <= y0 && r.y1 >= y1 && r.x0 <= x && r.x1 > next_x {
                        next_x = r.x1;
                    }
                }
                if next_x == x {
                    return false;
                }
                x = next_x;
            }
        }
        true
    }

    fn contains_region(&self, other: &Self) -> bool {
        other.rects.iter().all(|&r| self.contains_rect(r))
    }

    /// Exact union insertion without over-approximation. Returns `false` if
    /// the compacted rectangle count exceeds `MAX_KNOWN_RECTS`.
    fn insert(&mut self, rect: Rect) -> bool {
        if rect.is_empty() || self.contains_rect(rect) {
            return true;
        }
        self.rects.retain(|&existing| !rect.contains(existing));
        self.rects.push(rect);
        self.compact_exact();
        self.rects.len() <= MAX_KNOWN_RECTS
    }

    /// Bounded exact union insertion: refuses to push a new disjoint rectangle
    /// once `self.rects.len() >= max_rects` (returning `false` without mutating
    /// `self`), while still absorbing rectangles that are already covered,
    /// subsume an existing rectangle, or merge cleanly via `exact_rect_union`.
    fn try_insert_bounded(&mut self, rect: Rect, max_rects: usize) -> bool {
        if rect.is_empty() || self.contains_rect(rect) {
            return true;
        }
        if self.rects.len() >= max_rects {
            let can_shrink_or_merge = self
                .rects
                .iter()
                .any(|&existing| rect.contains(existing) || existing.exact_rect_union(rect).is_some());
            if !can_shrink_or_merge {
                return false;
            }
        }
        self.rects.retain(|&existing| !rect.contains(existing));
        self.rects.push(rect);
        self.compact_exact();
        true
    }

    /// Exact 2D set difference `self \ cut`, splitting each intersecting
    /// rectangle into up to 4 disjoint residual strips and compacting. Returns
    /// `false` without mutating `self` if the compacted result exceeds
    /// `MAX_KNOWN_RECTS`.
    fn subtract_rect(&mut self, cut: Rect) -> bool {
        if cut.is_empty() || self.rects.is_empty() {
            return true;
        }
        if self.rects.iter().all(|r| r.intersect(cut).is_empty()) {
            return true;
        }
        let mut next = Vec::with_capacity(self.rects.len() + 3);
        for &r in &self.rects {
            let inter = r.intersect(cut);
            if inter.is_empty() {
                next.push(r);
                continue;
            }
            if r.y0 < inter.y0 {
                next.push(Rect {
                    x0: r.x0,
                    y0: r.y0,
                    x1: r.x1,
                    y1: inter.y0,
                });
            }
            if inter.y1 < r.y1 {
                next.push(Rect {
                    x0: r.x0,
                    y0: inter.y1,
                    x1: r.x1,
                    y1: r.y1,
                });
            }
            if r.x0 < inter.x0 {
                next.push(Rect {
                    x0: r.x0,
                    y0: inter.y0,
                    x1: inter.x0,
                    y1: inter.y1,
                });
            }
            if inter.x1 < r.x1 {
                next.push(Rect {
                    x0: inter.x1,
                    y0: inter.y0,
                    x1: r.x1,
                    y1: inter.y1,
                });
            }
        }
        let mut compacted = Self { rects: next };
        compacted.compact_exact();
        if compacted.rects.len() > MAX_KNOWN_RECTS {
            return false;
        }
        self.rects = compacted.rects;
        true
    }

    /// Conservative union insertion for batched draw coverage: never drops any
    /// covered pixel, and bounds rectangle count by merging the pair whose
    /// bounding box adds the smallest extra area.
    fn insert_conservative_bounded(&mut self, rect: Rect, max_rects: usize) {
        if rect.is_empty() || self.contains_rect(rect) {
            return;
        }
        self.rects.retain(|&existing| !rect.contains(existing));
        self.rects.push(rect);
        self.compact_exact();
        while self.rects.len() > max_rects {
            let area = |r: Rect| u64::from(r.x1 - r.x0) * u64::from(r.y1 - r.y0);
            let mut best = (0usize, 1usize, u64::MAX);
            for i in 0..self.rects.len() {
                for j in (i + 1)..self.rects.len() {
                    let a = self.rects[i];
                    let b = self.rects[j];
                    let u = a.union(b);
                    let waste = area(u).saturating_sub(area(a).max(area(b)));
                    if waste < best.2 {
                        best = (i, j, waste);
                    }
                }
            }
            let (i, j, _) = best;
            let merged = self.rects[i].union(self.rects[j]);
            self.rects[i] = merged;
            self.rects.swap_remove(j);
            self.compact_exact();
        }
    }

    fn compact_exact(&mut self) {
        loop {
            let mut merged_any = false;
            'outer: for i in 0..self.rects.len() {
                for j in (i + 1)..self.rects.len() {
                    if let Some(merged) = self.rects[i].exact_rect_union(self.rects[j]) {
                        self.rects[i] = merged;
                        self.rects.swap_remove(j);
                        merged_any = true;
                        break 'outer;
                    }
                }
            }
            if !merged_any {
                break;
            }
        }
        let mut idx = 0;
        while idx < self.rects.len() {
            let candidate = self.rects.swap_remove(idx);
            if !self.contains_rect(candidate) {
                self.rects.push(candidate);
                let last = self.rects.len() - 1;
                self.rects.swap(idx, last);
                idx += 1;
            }
        }
        if self.rects.len() > 1 {
            let bbox = self.rects.iter().fold(Rect::EMPTY, |acc, &r| acc.union(r));
            if self.contains_rect(bbox) {
                self.rects.clear();
                self.rects.push(bbox);
            }
        }
    }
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

/// Strictly inner guest-pixel bounds of `draw_scissor`: any fractional
/// quarter-pixel scissor edge is shrunk inward so opaque-overwrite detection
/// never claims coverage of a partially clipped pixel.
fn draw_scissor_inner(scissor: Option<crate::targets::RdpScissorRect>, whole: Rect) -> Rect {
    scissor.map_or(whole, |s| {
        let x0 = u32::from(s.upper_left_x()).div_ceil(4);
        let y0 = u32::from(s.upper_left_y()).div_ceil(4);
        let x1 = u32::from(s.lower_right_x()) / 4;
        let y1 = u32::from(s.lower_right_y()) / 4;
        if x0 >= x1 || y0 >= y1 {
            return Rect::EMPTY;
        }
        whole.intersect(Rect { x0, y0, x1, y1 })
    })
}

/// True iff `mode` overwrites destination color without reading framebuffer
/// color in `presentation_host_fragment.wgsl` (ignoring `HOST_KEEP_COLOR`).
fn host_blend_is_opaque(mode: crate::state::OtherMode) -> bool {
    use crate::blend::{BlendColorInput, BlendModeState};
    let copy = mode.cycle_type() == CycleType::Copy;
    if copy {
        return true;
    }
    if mode.cycle_type() == CycleType::Fill {
        return false;
    }
    if mode.coverage_times_alpha() {
        return false;
    }
    let blend = BlendModeState {
        other_mode: mode,
        blend_color_register: [0; 4],
        fog_color: [0; 4],
    };
    let c0 = blend.cycle(0);
    let force = mode.force_blend();
    if mode.cycle_type() == CycleType::TwoCycle {
        let c1 = blend.cycle(1);
        let mem0 =
            c0.p == BlendColorInput::Framebuffer || c0.m == BlendColorInput::Framebuffer;
        if force {
            c1.p != BlendColorInput::Framebuffer
                && c1.m != BlendColorInput::Framebuffer
                && ((!mem0)
                    || (c1.p != BlendColorInput::Combined && c1.m != BlendColorInput::Combined))
        } else {
            c1.p != BlendColorInput::Framebuffer && ((!mem0) || c1.p != BlendColorInput::Combined)
        }
    } else if force {
        c0.p != BlendColorInput::Framebuffer && c0.m != BlendColorInput::Framebuffer
    } else {
        c0.p != BlendColorInput::Framebuffer
    }
}

/// Strictly inner guest-pixel rectangle unconditionally overwritten by `draw`
/// with zero dependence on prior framebuffer color or depth, or `None` if the
/// draw can discard, blend with destination color, test depth, or is not a
/// `TextureRectangle`.
fn opaque_rect_overwrite_bounds(draw: &RetrievedTriangleDraw, whole: Rect) -> Option<Rect> {
    if draw.source != TriangleSource::TextureRectangle {
        return None;
    }
    let vp = draw.viewport?;
    if vp.left >= vp.right || vp.top >= vp.bottom {
        return None;
    }
    let mode = draw.other_mode;
    let copy = mode.cycle_type() == CycleType::Copy;
    if !copy && mode.depth_compare_enabled() {
        return None;
    }
    if mode.alpha_compare() != crate::state::AlphaCompare::None {
        return None;
    }
    if !host_blend_is_opaque(mode) {
        return None;
    }
    let rect = Rect {
        x0: vp.left.max(0) as u32,
        y0: vp.top.max(0) as u32,
        x1: vp.right.max(0) as u32,
        y1: vp.bottom.max(0) as u32,
    };
    let clipped = draw_scissor_inner(draw.scissor, whole).intersect(rect);
    (!clipped.is_empty()).then_some(clipped)
}

fn draw_conservative_bounds(draw: &RetrievedTriangleDraw, whole: Rect, fallback: Rect) -> Rect {
    if draw.source == TriangleSource::TextureRectangle {
        if let Some(vp) = draw.viewport {
            if vp.left < vp.right && vp.top < vp.bottom {
                let rect = Rect {
                    x0: vp.left.max(0) as u32,
                    y0: vp.top.max(0) as u32,
                    x1: vp.right.max(0) as u32,
                    y1: vp.bottom.max(0) as u32,
                };
                return draw_scissor_covers(draw.scissor, whole).intersect(rect);
            }
            return Rect::EMPTY;
        }
    }
    fallback
}

fn is_uniform_seed_bytes(key: ColorTargetKey, seed: &[u8]) -> bool {
    let bpp = key.format().bytes_per_pixel() as usize;
    bpp > 0
        && seed.len() >= bpp
        && seed.len().is_multiple_of(bpp)
        && seed.chunks_exact(bpp).all(|px| px == &seed[..bpp])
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

/// Conservative guest-pixel bounding rectangle of one `RawTriangle` clipped to
/// `clip` (the conservative `SetScissor` cover rect).
///
/// Mirrors `crate::raw_dpc::tessellate_raw_triangle`'s exact upper (`yh..y_mid`)
/// and lower (`y_mid..yl`) trapezoid edge corners, flooring minimums and
/// ceiling maximums on the `f32` vertex coordinates handed to the GPU so the
/// result is always a superset of every rasterized host pixel at every scale.
fn raw_triangle_bounds(triangle: &crate::raw_dpc::RawTriangle, clip: Rect) -> Rect {
    if clip.is_empty() {
        return Rect::EMPTY;
    }
    let yh = f64::from(triangle.yh()) * 0.25;
    let ym = f64::from(triangle.ym()) * 0.25;
    let yl = f64::from(triangle.yl()) * 0.25;
    if yl <= yh {
        return Rect::EMPTY;
    }
    let y_floor = f64::from(triangle.yh() & !3) * 0.25;
    let y_mid = ym.clamp(yh, yl);

    const INV_Q16: f64 = 1.0 / 65536.0;
    let xh = f64::from(triangle.xh()) * INV_Q16;
    let dxhdy = f64::from(triangle.dxhdy()) * INV_Q16;
    let xm = f64::from(triangle.xm()) * INV_Q16;
    let dxmdy = f64::from(triangle.dxmdy()) * INV_Q16;
    let xl = f64::from(triangle.xl()) * INV_Q16;
    let dxldy = f64::from(triangle.dxldy()) * INV_Q16;
    let left_major = crate::raw_dpc::triangle_span::left_major(triangle);

    let x_h = |y: f64| xh + dxhdy * (y - y_floor);
    let x_m = |y: f64| xm + dxmdy * (y - y_floor);
    let x_l = |y: f64| xl + dxldy * (y - ym);
    let signed_width = |hx: f64, mx: f64| if left_major { mx - hx } else { hx - mx };

    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut include = |x: f64, y: f64| {
        let xf = x as f32;
        let yf = y as f32;
        min_x = min_x.min(xf);
        max_x = max_x.max(xf);
        min_y = min_y.min(yf);
        max_y = max_y.max(yf);
    };
    let mut include_band = |y0: f64, y1: f64, hx0: f64, mx0: f64, hx1: f64, mx1: f64| {
        if y1 <= y0 {
            return;
        }
        let w0 = signed_width(hx0, mx0);
        let w1 = signed_width(hx1, mx1);
        if w0 <= 0.0 && w1 <= 0.0 {
            return;
        }
        if w0 > 0.0 && w1 < 0.0 {
            let t = w0 / (w0 - w1);
            let yc = y0 + t * (y1 - y0);
            let xc = hx0 + t * (hx1 - hx0);
            include(hx0, y0);
            include(mx0, y0);
            include(xc, yc);
        } else if w0 < 0.0 && w1 > 0.0 {
            let t = (-w0) / (w1 - w0);
            let yc = y0 + t * (y1 - y0);
            let xc = hx0 + t * (hx1 - hx0);
            include(xc, yc);
            include(hx1, y1);
            include(mx1, y1);
        } else {
            include(hx0, y0);
            include(mx0, y0);
            include(hx1, y1);
            include(mx1, y1);
        }
    };

    include_band(yh, y_mid, x_h(yh), x_m(yh), x_h(y_mid), x_m(y_mid));
    include_band(y_mid, yl, x_h(y_mid), x_l(y_mid), x_h(yl), x_l(yl));

    if min_x > max_x || min_y > max_y {
        return Rect::EMPTY;
    }
    if !min_x.is_finite() || !max_x.is_finite() || !min_y.is_finite() || !max_y.is_finite() {
        return clip;
    }
    let clamp_u32 = |v: f32, limit: u32| -> u32 { v.clamp(0.0, limit as f32) as u32 };
    clip.intersect(Rect {
        x0: clamp_u32(min_x.floor(), clip.x1),
        y0: clamp_u32(min_y.floor(), clip.y1),
        x1: clamp_u32(max_x.ceil(), clip.x1),
        y1: clamp_u32(max_y.ceil(), clip.y1),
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
    /// Bounding box of pixels this step may touch.
    covers: Rect,
    /// Multi-rect region requiring initialized depth (populated when `depth.is_some()`).
    depth_covers: DepthRegion,
    kind: StepKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DepthUse {
    address: u32,
    /// True when the host GPU depth compare/bias state (`Less` or `LessEqual`
    /// with zero bias, excluding `DepthMode::Decal` whose negative bias can
    /// shift floating-point depth below `0.0`) guarantees any pixel already at
    /// `0.0` remains bit-identically `0.0`.
    preserves_zero_depth: bool,
    updates: bool,
}

/// One packet's host-resolution replay, in command order.
#[derive(Clone, Debug)]
pub(in crate::production) struct MemberPlan {
    pub(super) stamp: u64,
    steps: Vec<Step>,
    triangles: usize,
    raw_triangles: Vec<Option<crate::raw_dpc::RawTriangle>>,
    /// Conservative per-target write bounds (using full `draw_scissor_covers`
    /// for draws) so `written_rows` preserves exact overlapping-framebuffer
    /// invalidation even when `step.covers` is tightened to primitive bounds.
    written_rects: Vec<(ColorTargetKey, Rect)>,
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
        let mut last_draw_scissor: Option<Option<crate::targets::RdpScissorRect>> = None;
        let mut plan = Self {
            stamp,
            steps: Vec::new(),
            triangles: 0,
            raw_triangles: Vec::new(),
            written_rects: Vec::new(),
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
                                last_draw_scissor = None;
                                plan.record_written(key, covers);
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
                                preserves_zero_depth: mode.depth_compare_enabled()
                                    && mode.depth_mode() != crate::state::DepthMode::Decal,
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
                            let scissor_covers = draw_scissor_covers(scissor, whole);
                            plan.record_written(key, scissor_covers);
                            let covers = scissor_covers.intersect(Rect {
                                x0: viewport.left as u32,
                                y0: viewport.top as u32,
                                x1: viewport.right as u32,
                                y1: viewport.bottom as u32,
                            });
                            if !covers.is_empty() {
                                last_draw_scissor = None;
                                plan.push(key, depth, covers, StepKind::Shaded(draws.to_vec()));
                            }
                        }
                        _ => {
                            last_draw_scissor = None;
                            plan.record_written(key, clip);
                            plan.push(key, None, clip, StepKind::Unsupported);
                        }
                    }
                }
                Cmd::RawTriangle(_) | Cmd::TextureRectangle(_) => {
                    let (count, tile, level, raw_triangle, texrect_viewport) = match command.kind()
                    {
                        Cmd::RawTriangle(t) => {
                            (1, t.tile().array_index() as u8, t.level(), Some(t), None)
                        }
                        Cmd::TextureRectangle(rect) => {
                            let Some(verts) = crate::raw_dpc::texture_rectangle_vertices(
                                rect,
                                mode.cycle_type(),
                            ) else {
                                continue;
                            };
                            if matches!(
                                decoded.resource_plan().bind_span_footprint(index as u32),
                                Ok(Some(PrimitiveClip::Empty))
                            ) {
                                continue;
                            }
                            (2, rect.tile(), 0, None, Some(verts.viewport))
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
                    let Some(key) = target else {
                        last_draw_scissor = None;
                        continue;
                    };
                    let scissor_covers = draw_scissor_covers(scissor, Rect::of(key));
                    plan.record_written(key, scissor_covers);
                    let covers = if let Some(raw) = raw_triangle {
                        raw_triangle_bounds(&raw, scissor_covers)
                    } else if let Some(vp) = texrect_viewport {
                        scissor_covers.intersect(Rect {
                            x0: vp.left.max(0) as u32,
                            y0: vp.top.max(0) as u32,
                            x1: vp.right.max(0) as u32,
                            y1: vp.bottom.max(0) as u32,
                        })
                    } else {
                        scissor_covers
                    };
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
                            preserves_zero_depth: mode.depth_compare_enabled()
                                && mode.depth_mode() != crate::state::DepthMode::Decal,
                            updates: mode.depth_update_enabled(),
                        });
                    if !supported {
                        last_draw_scissor = None;
                        plan.push(key, depth, covers, StepKind::Unsupported);
                        continue;
                    }
                    if covers.is_empty() {
                        last_draw_scissor = None;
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
                    let same_scissor = last_draw_scissor == Some(scissor);
                    plan.push_draw(key, depth, covers, same_scissor, first, vec![tiles; count]);
                    last_draw_scissor = Some(scissor);
                }
                _ => {}
            }
        }
        plan
    }

    fn record_written(&mut self, key: ColorTargetKey, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        if let Some((_, existing)) = self.written_rects.iter_mut().find(|(k, _)| *k == key) {
            *existing = existing.union(rect);
        } else {
            self.written_rects.push((key, rect));
        }
    }

    fn push(&mut self, key: ColorTargetKey, depth: Option<DepthUse>, covers: Rect, kind: StepKind) {
        let depth_covers = if depth.is_some() {
            DepthRegion::single(covers)
        } else {
            DepthRegion::default()
        };
        self.steps.push(Step {
            key,
            depth,
            covers,
            depth_covers,
            kind,
        });
    }

    /// Extend the preceding draw step when only contiguous triangles separate the two.
    fn push_draw(
        &mut self,
        key: ColorTargetKey,
        depth: Option<DepthUse>,
        covers: Rect,
        same_scissor: bool,
        first: usize,
        mut added: Vec<Arc<DrawTiles>>,
    ) {
        if same_scissor {
            if let Some(Step {
                key: last_key,
                depth: last_depth,
                covers: last_covers,
                depth_covers: last_depth_covers,
                kind:
                    StepKind::Draw {
                        first: last_first,
                        tiles,
                    },
            }) = self.steps.last_mut()
            {
                if *last_key == key
                    && *last_depth == depth
                    && *last_first + tiles.len() == first
                {
                    *last_covers = last_covers.union(covers);
                    if depth.is_some() {
                        last_depth_covers
                            .insert_conservative_bounded(covers, MAX_STEP_COVER_RECTS);
                    }
                    tiles.append(&mut added);
                    return;
                }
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
            .written_rects
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(Rect::EMPTY, |(_, rect)| *rect);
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
    /// Alternating even/odd guest-column RGBA16 fill from a packed `SetFillColor`.
    PackedFill {
        rect: Rect,
        even_rgba16: u16,
        odd_rgba16: u16,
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
            Self::PackedFill { .. } => 1,
            Self::Fill { .. } | Self::DepthFill { .. } => 2,
        }
    }
}

/// One depth-modifying op in a [`DepthLineage`], tagged with its conservative
/// pixel footprint and lineage version for pruning and incremental bank sync.
#[derive(Clone)]
struct DepthOp {
    op: Op,
    covers: DepthRegion,
    version: u64,
}

/// Every surviving depth write a Z image received since its cleared regions
/// were initialized.
struct DepthLineage {
    /// Exact union of guest pixel rectangles whose depth this lineage knows.
    known: DepthRegion,
    /// Conservative subset of `known` whose every host subpixel holds `0.0`
    /// (`Depth32Float` near-plane minimum). Because non-decal host vertex depth
    /// is clamped to `[0.0, 1.0]` with zero bias, any draw with
    /// `DepthUse::preserves_zero_depth` leaves pixels in `zero_depth`
    /// bit-identically `0.0`, so `prune_overwritten` can drop earlier
    /// `Op::Draws` covered by `overwritten ∪ zero_depth` without retaining dead
    /// border triangles across frames.
    zero_depth: DepthRegion,
    width: u32,
    ops: Vec<DepthOp>,
    count: usize,
    /// Version at which this lineage started. A bank holding `(addr, v)` with
    /// `v >= base_version` already has all state up through `v`, so it only
    /// replays surviving ops with `op.version > v`.
    base_version: u64,
    version: u64,
    /// When a fill or a draw last bound it.
    used: u64,
    /// Amortized backoff after low-yield prunes: prevents O(N^2) rescans on
    /// thousands of scattered non-covering partial depth fills while keeping
    /// split-screen frame clears eager.
    prune_cooldown: usize,
    /// Prevents repeated forced prunes from oscillating in O(N^2) right at
    /// `MAX_DRAWS` when fills reclaim < 12.5% of ops.
    limit_prune_low_yield: bool,
    /// Most recent `newly_cleared` rectangle and lineage version completely
    /// pruned by a full pass. When the next clear repeats the exact same
    /// rectangle with no intervening non-subset `DepthFill`, only the tail
    /// ops pushed since `last_pruned_version` need trimming (O(1) per frame).
    last_pruned_rect: Rect,
    last_pruned_version: u64,
}

impl DepthLineage {
    fn trim_op_against_overwritten(
        entry: DepthOp,
        overwritten: &DepthRegion,
        whole: Rect,
        out_rev: &mut Vec<DepthOp>,
    ) {
        if let Op::Draws {
            ref inputs,
            first,
            count,
            depth_only,
        } = entry.op
        {
            if count > 1 {
                let whole = Rect {
                    y1: whole.y1.max(entry.covers.max_y1()),
                    ..whole
                };
                let mut run_start: Option<usize> = None;
                let mut run_bounds = Rect::EMPTY;
                let mut trimmed: Vec<DepthOp> = Vec::new();
                for idx in first..first + count {
                    let tri_bounds = depth_draw_triangle_bounds(inputs, idx, whole);
                    if !tri_bounds.is_empty() && overwritten.contains_rect(tri_bounds) {
                        if let Some(start) = run_start.take() {
                            trimmed.push(DepthOp {
                                op: Op::Draws {
                                    inputs: Arc::clone(inputs),
                                    first: start,
                                    count: idx - start,
                                    depth_only,
                                },
                                covers: DepthRegion::single(run_bounds),
                                version: entry.version,
                            });
                            run_bounds = Rect::EMPTY;
                        }
                    } else {
                        if run_start.is_none() {
                            run_start = Some(idx);
                        }
                        run_bounds = run_bounds.union(tri_bounds);
                    }
                }
                if let Some(start) = run_start {
                    let run_count = first + count - start;
                    if start == first && run_count == count {
                        out_rev.push(entry);
                    } else {
                        trimmed.push(DepthOp {
                            op: Op::Draws {
                                inputs: Arc::clone(inputs),
                                first: start,
                                count: run_count,
                                depth_only,
                            },
                            covers: DepthRegion::single(run_bounds),
                            version: entry.version,
                        });
                        out_rev.extend(trimmed.into_iter().rev());
                    }
                } else if !trimmed.is_empty() {
                    out_rev.extend(trimmed.into_iter().rev());
                }
                return;
            }
        }
        out_rev.push(entry);
    }

    /// Drop earlier ops whose entire coverage is unconditionally overwritten
    /// by `newly_cleared` combined with later surviving `DepthFill`s. For
    /// batched `Op::Draws` that straddle the overwritten boundary (e.g. a
    /// sub-full Z clear leaving a 1 px border strip), trim the batch down to
    /// only the individual triangles whose conservative bounds are not
    /// contained in `overwritten`, preserving 100% exact border depth without
    /// carrying overwritten interior draws forward.
    ///
    /// Bounded to O(ops.len()) per full pass via `MAX_PRUNE_OVERWRITTEN_RECTS`,
    /// O(1) per frame when repeating the same sub-full clear rect, and
    /// amortized to O(N) total across N scattered non-covering fills via
    /// `prune_cooldown`.
    fn prune_overwritten(&mut self, newly_cleared: Rect, whole: Rect, at_limit: bool) {
        let mut overwritten_for_draws = DepthRegion::single(newly_cleared);
        let mut overwritten_for_draws_full = false;
        for &r in &self.zero_depth.rects {
            if !overwritten_for_draws.try_insert_bounded(r, MAX_PRUNE_OVERWRITTEN_RECTS) {
                overwritten_for_draws_full = true;
                break;
            }
        }
        if newly_cleared == self.last_pruned_rect && self.last_pruned_version > 0 {
            let tail_start = self
                .ops
                .partition_point(|entry| entry.version <= self.last_pruned_version);
            let tail_has_other_fill = self.ops[tail_start..].iter().any(|entry| {
                matches!(entry.op, Op::DepthFill { rect, .. } if !newly_cleared.contains(rect))
            });
            if !tail_has_other_fill {
                let overwritten = DepthRegion::single(newly_cleared);
                let mut kept_tail_rev: Vec<DepthOp> =
                    Vec::with_capacity(self.ops.len() - tail_start);
                for entry in self.ops.drain(tail_start..).rev() {
                    if matches!(entry.op, Op::DepthFill { .. }) {
                        if !overwritten.contains_region(&entry.covers) {
                            kept_tail_rev.push(entry);
                        }
                        continue;
                    }
                    if overwritten_for_draws.contains_region(&entry.covers) {
                        continue;
                    }
                    Self::trim_op_against_overwritten(
                        entry,
                        &overwritten_for_draws,
                        whole,
                        &mut kept_tail_rev,
                    );
                }
                kept_tail_rev.reverse();
                self.ops.extend(kept_tail_rev);
                self.count = self.ops.iter().map(|entry| entry.op.draws()).sum();
                self.last_pruned_version = self.version;
                return;
            }
        }
        if self.ops.len() > 64 && self.prune_cooldown > 0 {
            if !at_limit || self.limit_prune_low_yield {
                return;
            }
        }
        let before_ops = self.ops.len();
        let before_draws = self.count;
        let mut overwritten = DepthRegion::single(newly_cleared);
        let mut overwritten_full = false;
        let mut kept_rev: Vec<DepthOp> = Vec::with_capacity(before_ops);
        for entry in self.ops.drain(..).rev() {
            if let Op::DepthFill { rect, .. } = entry.op {
                if overwritten.contains_region(&entry.covers) {
                    continue;
                }
                if !overwritten_full
                    && !overwritten.try_insert_bounded(rect, MAX_PRUNE_OVERWRITTEN_RECTS)
                {
                    overwritten_full = true;
                }
                if !overwritten_for_draws_full
                    && !overwritten_for_draws.try_insert_bounded(rect, MAX_PRUNE_OVERWRITTEN_RECTS)
                {
                    overwritten_for_draws_full = true;
                }
                kept_rev.push(entry);
                continue;
            }
            if overwritten_for_draws.contains_region(&entry.covers) {
                continue;
            }
            Self::trim_op_against_overwritten(
                entry,
                &overwritten_for_draws,
                whole,
                &mut kept_rev,
            );
        }
        kept_rev.reverse();
        self.ops = kept_rev;
        let after_ops = self.ops.len();
        self.count = self.ops.iter().map(|entry| entry.op.draws()).sum();
        self.last_pruned_rect = newly_cleared;
        self.last_pruned_version = self.version;
        let removed_ops = before_ops.saturating_sub(after_ops);
        let removed_draws = before_draws.saturating_sub(self.count);
        if after_ops > 64
            && removed_ops.saturating_mul(8) < before_ops
            && removed_draws.saturating_mul(8) < before_draws
        {
            self.prune_cooldown = (after_ops / 4).max(16);
            self.limit_prune_low_yield = at_limit;
        } else {
            self.prune_cooldown = 0;
            self.limit_prune_low_yield = false;
        }
    }

    fn note_op_pushed(&mut self) {
        if self.prune_cooldown > 0 {
            self.prune_cooldown -= 1;
            if self.prune_cooldown == 0 {
                self.limit_prune_low_yield = false;
            }
        }
    }
}

/// Only Bank::push can extend this prefix. Replacing or cutting the bank
/// issues a new identity even when the seed allocation is unchanged.
#[derive(Default)]
pub(super) struct Lineage;

/// Tracks a depth-free suffix of `Bank::ops` starting at `first` whose opaque,
/// destination-independent fills/rectangles are overwriting the framebuffer.
/// Once `covered` contains `Rect::of(bank.key)` (or `prior_touched`, every
/// pixel ever modified by `ops[..first]`), every earlier op in `..first` is
/// dead and can be truncated without losing any 4x pixel fidelity or depth.
#[derive(Clone, Debug)]
struct OpaqueOverwrite {
    first: usize,
    prior_touched: Rect,
    covered: DepthRegion,
    saturated: bool,
}

/// One color target's published host-resolution history.
pub(super) struct Bank {
    pub key: ColorTargetKey,
    pub generation: u64,
    seed: Arc<Vec<u8>>,
    /// True when `seed` came from an explicit full-target RDP `FillRectangle`
    /// clear, so even an otherwise empty op list represents RDP-drawn pixels.
    cleared_by_rdp: bool,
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
    /// Start-of-commit overflow cut point armed for an unpresented bank.
    /// Never fires while the bank fits within `MAX_DRAWS` (preserving Classic
    /// persistent 4x color), and is disarmed immediately by any draw that
    /// depends on inherited depth from before `scene.first` (preventing any
    /// retained draw from losing prerequisite depth). Only cuts on imminent
    /// `MAX_DRAWS` overflow once the current commit has established a fresh
    /// full depth clear (`fresh_depth_since_boundary`).
    commit_boundary: Option<CommitBoundary>,
    opaque_overwrite: Option<OpaqueOverwrite>,
}

/// Where the draws after a presentation begin, and the image they began on.
struct Scene {
    seed: Arc<Vec<u8>>,
    first: usize,
    count: usize,
}

/// Start-of-commit overflow boundary for an unpresented bank.
struct CommitBoundary {
    scene: Scene,
    /// True once an op at or after `scene.first` performed a full (non-incremental)
    /// replay of an all-`DepthFill` lineage, guaranteeing `bank.depth` and every
    /// subsequent depth-using op in `scene.first..` have zero dependency on ops
    /// before `scene.first`.
    fresh_depth_since_boundary: bool,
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
    /// Union of `step.covers` written by depth-updating draws per Z base
    /// address since its last full clear. `published[Z]` only reflects color
    /// publications (such as fills), not triangle Z writes, so border strips
    /// intersecting this rect cannot trust `published[Z]` as uniform.
    z_drawn: HashMap<u32, Rect>,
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
            let (z_start, z_end) = depth_lineage_byte_span(addr, lineage);
            !(z_start < u64::from(range.end()) && u64::from(range.start().get()) < z_end)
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
        for bank in &mut self.banks {
            bank.commit_boundary = if !bank.presented
                && bank.scene.is_none()
                && bank.generation > 0
                && !bank.ops.is_empty()
            {
                self.published.get(&bank.key).map(|last| CommitBoundary {
                    scene: Scene {
                        seed: Arc::clone(&last.bytes),
                        first: bank.ops.len(),
                        count: bank.count,
                    },
                    fresh_depth_since_boundary: false,
                })
            } else {
                None
            };
        }
        let mut last_loss: Option<Option<Loss>> = packet.is_none().then_some(None);
        match packet {
            Some((plan, inputs)) => {
                if plan.is_empty() {
                    // Validly planned packet with zero visible drawing steps
                    // (e.g. strictly off-scissor triangles). Preserve existing
                    // banks when guest bytes are unchanged; fail closed if any
                    // target's bytes actually changed unexpectedly.
                    for (key, _, _, bytes) in &targets {
                        if self
                            .published
                            .get(key)
                            .is_some_and(|last| last.bytes != *bytes)
                        {
                            self.drop_bank(*key);
                            self.depth.remove(&key.address().get());
                        }
                    }
                }
                let mut lost: Vec<ColorTargetKey> = Vec::new();
                let mut z_modified_this_commit: Vec<u32> = Vec::new();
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
                    let allow_published_border =
                        !z_modified_this_commit.contains(&step.key.address().get());
                    if let Some(depth) = step.depth.filter(|depth| depth.updates) {
                        let z_rect = if matches!(step.kind, StepKind::Unsupported) {
                            Rect::of(step.key)
                        } else {
                            step.covers
                        };
                        for invalidated in self.invalidate_overlapping_depth_writes(
                            depth.address,
                            step.key.extent().width(),
                            z_rect,
                        ) {
                            if !z_modified_this_commit.contains(&invalidated) {
                                z_modified_this_commit.push(invalidated);
                            }
                        }
                    }
                    let applied = if lost.contains(&step.key) {
                        // Even when this target's color bank is lost, hardware
                        // still executes its RDRAM fill, color overwrite, or
                        // depth update, so Z-buffer lineage tracking stays
                        // accurate for targets that bind this address as depth.
                        let depth_preserved = match &step.kind {
                            StepKind::Fill { rect, color } => {
                                self.fill_depth(step.key, *rect, *color, allow_published_border);
                                true
                            }
                            StepKind::Draw { first, tiles } => {
                                self.invalidate_depth_rect(step.key, step.covers);
                                let op = Op::Draws {
                                    inputs: Arc::clone(inputs),
                                    first: *first,
                                    count: tiles.len(),
                                    depth_only: true,
                                };
                                self.record_lost_target_depth_draw(step, op)
                            }
                            StepKind::Shaded(draws) => {
                                self.invalidate_depth_rect(step.key, step.covers);
                                let op = Op::Draws {
                                    inputs: Arc::new(DrawInputs::untextured(draws.clone())),
                                    first: 0,
                                    count: draws.len(),
                                    depth_only: true,
                                };
                                self.record_lost_target_depth_draw(step, op)
                            }
                            StepKind::Unsupported => {
                                let addr = step.key.address().get();
                                self.depth.remove(&addr);
                                self.z_drawn.insert(addr, Rect::of(step.key));
                                self.invalidate_overlapping_depth_targets(
                                    step.key,
                                    Rect::of(step.key),
                                );
                                false
                            }
                        };
                        ApplyOutcome::Lost {
                            loss: Loss::AlreadyLost,
                            depth_preserved,
                        }
                    } else {
                        self.apply(step, inputs, allow_published_border)
                    };
                    if !z_modified_this_commit.contains(&step.key.address().get()) {
                        z_modified_this_commit.push(step.key.address().get());
                    }
                    if let Some(depth) = step.depth.filter(|depth| depth.updates) {
                        let z_rect = if matches!(step.kind, StepKind::Unsupported) {
                            Rect::of(step.key)
                        } else {
                            step.covers
                        };
                        let drawn = self.z_drawn.entry(depth.address).or_insert(Rect::EMPTY);
                        *drawn = drawn.union(z_rect);
                        if !z_rect.is_empty() {
                            let stride = u64::from(step.key.extent().width()) * 2;
                            let write_start =
                                u64::from(depth.address) + u64::from(z_rect.y0) * stride;
                            let write_end =
                                u64::from(depth.address) + u64::from(z_rect.y1) * stride;
                            for pub_key in self.published.keys() {
                                let pub_addr = pub_key.address().get();
                                if pub_addr != depth.address
                                    && write_start < u64::from(pub_key.range().end())
                                    && u64::from(pub_addr) < write_end
                                {
                                    let drawn =
                                        self.z_drawn.entry(pub_addr).or_insert(Rect::EMPTY);
                                    *drawn = drawn.union(Rect::of(*pub_key));
                                    if !z_modified_this_commit.contains(&pub_addr) {
                                        z_modified_this_commit.push(pub_addr);
                                    }
                                }
                            }
                        }
                        if !z_modified_this_commit.contains(&depth.address) {
                            z_modified_this_commit.push(depth.address);
                        }
                    }
                    if let ApplyOutcome::Lost {
                        loss,
                        depth_preserved,
                    } = applied
                    {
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
                        if !depth_preserved {
                            if let Some(depth) = step.depth.filter(|depth| depth.updates) {
                                self.depth.remove(&depth.address);
                            }
                        }
                    }
                }
            }
            None => {
                // An unprepared packet may have updated any active Z buffer;
                // conservatively taint all published targets until a full clear.
                for pub_key in self.published.keys() {
                    self.z_drawn
                        .insert(pub_key.address().get(), Rect::of(*pub_key));
                }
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
        let patch = |other: ColorTargetKey, held: &mut Arc<Vec<u8>>| -> bool {
            let start = written.start.max(other.address().get());
            let end = written.end.min(other.range().end());
            if start < end {
                let own = other.address().get();
                let dst_range = (start - own) as usize..(end - own) as usize;
                let src = &bytes[(start - base) as usize..(end - base) as usize];
                if held[dst_range.clone()] != *src {
                    Arc::make_mut(held)[dst_range].copy_from_slice(src);
                    return true;
                }
            }
            false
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
            if patch(bank.key, &mut bank.seed) {
                // An overlapping target modified pixels inside this bank's seed;
                // a clear-only bank can no longer claim it represents the full
                // guest target on its own.
                bank.cleared_by_rdp = false;
            }
            true
        });
        for (key, last) in &mut self.published {
            if *key != writer {
                let _ = patch(*key, &mut last.bytes);
            }
        }
    }

    fn apply(
        &mut self,
        step: &Step,
        inputs: &Arc<DrawInputs>,
        allow_published_border: bool,
    ) -> ApplyOutcome {
        match &step.kind {
            StepKind::Unsupported => {
                let addr = step.key.address().get();
                self.depth.remove(&addr);
                self.z_drawn.insert(addr, Rect::of(step.key));
                self.invalidate_overlapping_depth_targets(step.key, Rect::of(step.key));
                ApplyOutcome::Lost {
                    loss: Loss::UnsupportedDraw,
                    depth_preserved: false,
                }
            }
            StepKind::Fill { rect, color } => {
                match self.fill(step.key, *rect, *color, allow_published_border) {
                    Ok(()) => ApplyOutcome::Ok,
                    Err(loss) => ApplyOutcome::Lost {
                        loss,
                        depth_preserved: true,
                    },
                }
            }
            StepKind::Draw { first, tiles } => {
                let op = Op::Draws {
                    inputs: Arc::clone(inputs),
                    first: *first,
                    count: tiles.len(),
                    depth_only: false,
                };
                self.draw_step(step, op)
            }
            StepKind::Shaded(draws) => {
                let op = Op::Draws {
                    inputs: Arc::new(DrawInputs::untextured(draws.clone())),
                    first: 0,
                    count: draws.len(),
                    depth_only: false,
                };
                self.draw_step(step, op)
            }
        }
    }

    /// Invalidate any other Z image whose live byte footprint overlaps rows
    /// `[rect.y0, rect.y1)` written into `key`.
    fn invalidate_overlapping_depth_targets(&mut self, key: ColorTargetKey, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        let written = byte_rows(key, rect.y0..rect.y1);
        let base = key.address().get();
        self.depth.retain(|&z_addr, lineage| {
            if z_addr == base {
                return true;
            }
            let (z_start, z_end) = depth_lineage_byte_span(z_addr, lineage);
            !(z_start < u64::from(written.end) && u64::from(written.start) < z_end)
        });
    }

    /// Invalidate any other live Z lineage whose byte footprint overlaps rows
    /// `[covers.y0, covers.y1)` written via `SetZImage(z_addr)` at `width`
    /// pixels per row (2 bytes per pixel on N64 RDP regardless of color target
    /// format). Exact-address lineage `other_addr == z_addr` is left to the
    /// active step's own update or fail-closed removal.
    fn invalidate_overlapping_depth_writes(
        &mut self,
        z_addr: u32,
        width: u32,
        covers: Rect,
    ) -> Vec<u32> {
        if covers.is_empty() {
            return Vec::new();
        }
        let stride = u64::from(width) * 2;
        let write_start = u64::from(z_addr) + u64::from(covers.y0) * stride;
        let write_end = u64::from(z_addr) + u64::from(covers.y1) * stride;
        if write_start >= write_end {
            return Vec::new();
        }
        let mut invalidated = Vec::new();
        self.depth.retain(|&other_addr, lineage| {
            if other_addr == z_addr {
                return true;
            }
            let (other_start, other_end) = depth_lineage_byte_span(other_addr, lineage);
            if other_start < write_end && write_start < other_end {
                let extent = Rect {
                    x0: 0,
                    y0: 0,
                    x1: lineage.width,
                    y1: lineage.known.max_y1(),
                };
                let drawn = self.z_drawn.entry(other_addr).or_insert(Rect::EMPTY);
                *drawn = drawn.union(extent);
                invalidated.push(other_addr);
                return false;
            }
            true
        });
        invalidated
    }

    /// A non-Z color draw or packed RGBA16 fill wrote `rect` into `key`.
    /// When `key` is an RGBA16 target matching a live `DepthLineage`'s width,
    /// subtract only `rect` from `known` (and `zero_depth`) so regions outside
    /// the scratch patch retain exact depth history; fail closed if width or
    /// format mismatches, `known` empties, or the region limit is exceeded.
    fn invalidate_depth_rect(&mut self, key: ColorTargetKey, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        let addr = key.address().get();
        self.invalidate_overlapping_depth_targets(key, rect);
        if key.format() != ColorTargetFormat::Rgba16 {
            self.depth.remove(&addr);
            self.z_drawn.insert(addr, Rect::of(key));
            return;
        }
        let drawn = self.z_drawn.entry(addr).or_insert(Rect::EMPTY);
        *drawn = drawn.union(rect);
        let remove = match self.depth.get_mut(&addr) {
            Some(lineage) if lineage.width == key.extent().width() => {
                if !lineage.zero_depth.subtract_rect(rect) {
                    lineage.zero_depth.rects.clear();
                }
                lineage.last_pruned_version = 0;
                !lineage.known.subtract_rect(rect) || lineage.known.rects.is_empty()
            }
            Some(_) => {
                self.z_drawn.insert(addr, Rect::of(key));
                true
            }
            None => false,
        };
        if remove {
            self.depth.remove(&addr);
        }
    }

    /// Record a depth-updating draw into `self.depth` when its color target
    /// cannot maintain a host color bank (e.g. `NoGuestBytes` or `AlreadyLost`),
    /// returning `true` iff `self.depth` remains accurate after the step.
    fn record_lost_target_depth_draw(&mut self, step: &Step, op: Op) -> bool {
        let Some(used) = step.depth.filter(|depth| depth.updates) else {
            return true;
        };
        if step.covers.is_empty() {
            return true;
        }
        let _ = self.invalidate_overlapping_depth_writes(
            used.address,
            step.key.extent().width(),
            step.covers,
        );
        let Some(lineage) = self.depth.get_mut(&used.address) else {
            return false;
        };
        if lineage.width != step.key.extent().width()
            || !lineage.known.contains_region(&step.depth_covers)
            || lineage.count + op.draws() > MAX_DRAWS
        {
            return false;
        }
        self.versions += 1;
        let next = self.versions;
        lineage.count += op.draws();
        lineage.ops.push(DepthOp {
            op,
            covers: step.depth_covers.clone(),
            version: next,
        });
        if !used.preserves_zero_depth {
            if !lineage.zero_depth.subtract_rect(step.covers) {
                lineage.zero_depth.rects.clear();
            }
            lineage.last_pruned_version = 0;
        }
        lineage.note_op_pushed();
        lineage.version = next;
        lineage.used = next;
        true
    }

    fn fill(
        &mut self,
        key: ColorTargetKey,
        rect: Rect,
        color: FillColor,
        allow_published_border: bool,
    ) -> Result<(), Loss> {
        self.fill_depth(key, rect, color, allow_published_border);
        let whole = Rect::of(key);
        if rect.contains(whole) {
            self.drop_bank(key);
            let seed = clear_seed(key, color).ok_or(Loss::UnsupportedDraw)?;
            self.banks.push(Bank::new_cleared(key, Arc::new(seed)));
            return Ok(());
        }
        let op = match uniform_fill(key.format(), color) {
            Some(rgba) => Op::Fill { rect, rgba },
            None if key.format() == ColorTargetFormat::Rgba16 => {
                let word = color.value();
                let even = (word >> 16) as u16;
                let odd = (word & 0xffff) as u16;
                if rect.x1 - rect.x0 == 1 {
                    let half = if rect.x0 % 2 == 0 { even } else { odd };
                    Op::Fill {
                        rect,
                        rgba: fn64_render::presented_rgba5551_to_rgba8888(half),
                    }
                } else {
                    Op::PackedFill {
                        rect,
                        even_rgba16: even,
                        odd_rgba16: odd,
                    }
                }
            }
            None => return Err(Loss::PackedFill),
        };
        self.begin_scene(key);
        let bank = self.bank(key).ok_or(Loss::NoGuestBytes)?;
        if rect.contains(bank.touched) {
            *bank = Bank::new(key, Arc::clone(&bank.seed));
        }
        if bank.count + op.draws() > MAX_DRAWS
            && bank
                .commit_boundary
                .as_ref()
                .is_some_and(|b| b.fresh_depth_since_boundary)
        {
            if let Some(boundary) = bank.commit_boundary.take() {
                bank.cut_preserving_depth(boundary.scene);
            }
        }
        let op_index = bank.ops.len();
        let prior_touched = bank.touched;
        bank.push(op);
        bank.touched = bank.touched.union(rect);
        bank.note_opaque_fill(op_index, rect, prior_touched);
        bank.within_limit()
    }

    /// Any fill may be a Z clear: the image it writes names itself a Z image
    /// only when a later draw binds it.
    fn fill_depth(
        &mut self,
        key: ColorTargetKey,
        rect: Rect,
        color: FillColor,
        allow_published_border: bool,
    ) {
        if rect.is_empty() {
            return;
        }
        let address = key.address().get();
        let whole = Rect::of(key);
        let halves = [(color.value() >> 16) as u16, color.value() as u16];
        if key.format() != ColorTargetFormat::Rgba16 {
            self.depth.remove(&address);
            self.z_drawn.insert(address, whole);
            self.invalidate_overlapping_depth_targets(key, rect);
            return;
        }
        if halves[0] != halves[1] {
            self.invalidate_depth_rect(key, rect);
            return;
        }
        self.invalidate_overlapping_depth_targets(key, rect);
        let depth = decode_z_normalized(halves[0] >> 2);
        if rect.contains(whole)
            && rect.contains(self.z_drawn.get(&address).copied().unwrap_or(Rect::EMPTY))
        {
            self.z_drawn.remove(&address);
        }
        let drawn = self.z_drawn.get(&address).copied().unwrap_or(Rect::EMPTY);
        if allow_published_border {
            if let Some((strips, strip_count)) = outer_border_strips(whole, rect) {
                // Only trust `published[&key]` on border strips that have never
                // received depth-updating draws since the last full clear.
                if let Some(published) = self.published.get(&key) {
                    let mut border_depths = [0.0f32; 4];
                    let mut all_uniform = true;
                    for (slot, &strip) in border_depths[..strip_count]
                        .iter_mut()
                        .zip(&strips[..strip_count])
                    {
                        if let Some(border_depth) = drawn
                            .intersect(strip)
                            .is_empty()
                            .then(|| uniform_rgba16_depth(key, &published.bytes, strip))
                            .flatten()
                        {
                            *slot = border_depth;
                        } else {
                            all_uniform = false;
                            break;
                        }
                    }
                    if all_uniform {
                        self.versions += 1;
                        let version = self.versions;
                        let mut ops = Vec::with_capacity(strip_count + 1);
                        let mut zero_depth = DepthRegion::default();
                        if border_depths[..strip_count]
                            .iter()
                            .all(|&d| d == depth)
                        {
                            ops.push(DepthOp {
                                op: Op::DepthFill { rect: whole, depth },
                                covers: DepthRegion::single(whole),
                                version,
                            });
                            if depth == 0.0 {
                                zero_depth = DepthRegion::single(whole);
                            }
                        } else {
                            ops.push(DepthOp {
                                op: Op::DepthFill { rect, depth },
                                covers: DepthRegion::single(rect),
                                version,
                            });
                            if depth == 0.0 {
                                let _ = zero_depth.try_insert_bounded(rect, MAX_KNOWN_RECTS);
                            }
                            for (&strip, &border_depth) in strips[..strip_count]
                                .iter()
                                .zip(&border_depths[..strip_count])
                            {
                                ops.push(DepthOp {
                                    op: Op::DepthFill {
                                        rect: strip,
                                        depth: border_depth,
                                    },
                                    covers: DepthRegion::single(strip),
                                    version,
                                });
                                if border_depth == 0.0 {
                                    let _ = zero_depth.try_insert_bounded(strip, MAX_KNOWN_RECTS);
                                }
                            }
                        }
                        let count = ops.iter().map(|entry| entry.op.draws()).sum();
                        self.depth.insert(
                            address,
                            DepthLineage {
                                known: DepthRegion::single(whole),
                                zero_depth,
                                width: key.extent().width(),
                                count,
                                ops,
                                base_version: version,
                                version,
                                used: version,
                                prune_cooldown: 0,
                                limit_prune_low_yield: false,
                                last_pruned_rect: Rect::EMPTY,
                                last_pruned_version: 0,
                            },
                        );
                        while self.depth.len() > MAX_DEPTH_IMAGES {
                            let oldest = self
                                .depth
                                .iter()
                                .min_by_key(|(_, lineage)| lineage.used)
                                .map(|(address, _)| *address)
                                .expect("more Z images than the limit");
                            self.depth.remove(&oldest);
                        }
                        return;
                    }
                }
            }
        }
        let op = Op::DepthFill { rect, depth };
        self.versions += 1;
        let version = self.versions;
        match self.depth.get_mut(&address) {
            Some(lineage)
                if lineage.width == key.extent().width() && !lineage.known.is_contained_by(rect) =>
            {
                lineage.prune_overwritten(rect, whole, lineage.count + op.draws() > MAX_DRAWS);
                if lineage.count + op.draws() > MAX_DRAWS {
                    self.depth.remove(&address);
                    return;
                }
                if !lineage.known.insert(rect) {
                    self.depth.remove(&address);
                    return;
                }
                if depth == 0.0 {
                    let _ = lineage.zero_depth.try_insert_bounded(rect, MAX_KNOWN_RECTS);
                } else if !lineage.zero_depth.subtract_rect(rect) {
                    lineage.zero_depth.rects.clear();
                }
                lineage.count += op.draws();
                lineage.ops.push(DepthOp {
                    op,
                    covers: DepthRegion::single(rect),
                    version,
                });
                lineage.note_op_pushed();
                lineage.version = version;
                lineage.used = version;
            }
            _ => {
                let zero_depth = if depth == 0.0 {
                    DepthRegion::single(rect)
                } else {
                    DepthRegion::default()
                };
                self.depth.insert(
                    address,
                    DepthLineage {
                        known: DepthRegion::single(rect),
                        zero_depth,
                        width: key.extent().width(),
                        count: op.draws(),
                        ops: vec![DepthOp {
                            op,
                            covers: DepthRegion::single(rect),
                            version,
                        }],
                        base_version: version,
                        version,
                        used: version,
                        prune_cooldown: 0,
                        limit_prune_low_yield: false,
                        last_pruned_rect: Rect::EMPTY,
                        last_pruned_version: 0,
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
            bank.opaque_overwrite = Some(OpaqueOverwrite {
                first: bank.ops.len(),
                prior_touched: bank.touched,
                covered: DepthRegion::default(),
                saturated: false,
            });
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

    #[cfg(test)]
    fn draw(&mut self, step: &Step, op: Op) -> Result<(), Loss> {
        match self.draw_step(step, op) {
            ApplyOutcome::Ok => Ok(()),
            ApplyOutcome::Lost { loss, .. } => Err(loss),
        }
    }

    fn draw_step(&mut self, step: &Step, op: Op) -> ApplyOutcome {
        // Color drawn over a Z image leaves only its covered patch unknown,
        // preserving exact depth tracking on untouched regions of that Z image.
        self.invalidate_depth_rect(step.key, step.covers);
        if step.covers.is_empty() {
            return ApplyOutcome::Ok;
        }
        if let Some(used) = step.depth.filter(|depth| depth.updates) {
            let _ = self.invalidate_overlapping_depth_writes(
                used.address,
                step.key.extent().width(),
                step.covers,
            );
        }
        let lineage = match step.depth {
            None => None,
            Some(used) => match self.depth.get_mut(&used.address) {
                Some(lineage)
                    if lineage.width == step.key.extent().width()
                        && lineage.known.contains_region(&step.depth_covers) =>
                {
                    if lineage.count + op.draws() > MAX_DRAWS {
                        return ApplyOutcome::Lost {
                            loss: Loss::TooManyDraws,
                            depth_preserved: false,
                        };
                    }
                    lineage.used = self.versions + 1;
                    let all_depth_fills = lineage
                        .ops
                        .iter()
                        .all(|entry| matches!(entry.op, Op::DepthFill { .. }));
                    Some((used, lineage.base_version, lineage.version, all_depth_fills))
                }
                _ => {
                    return ApplyOutcome::Lost {
                        loss: Loss::UnknownDepth,
                        depth_preserved: false,
                    };
                }
            },
        };
        self.begin_scene(step.key);
        if let Some(bank) = self.banks.iter_mut().find(|bank| bank.key == step.key) {
            if let Some((used, base_version, version, all_depth_fills)) = lineage {
                let new_depth = bank.depth != Some((used.address, version)) && all_depth_fills;
                match bank.scene.take() {
                    Some(scene) if new_depth => bank.cut(scene),
                    _ => {}
                }
                let fresh_full_depth = new_depth
                    && bank
                        .depth
                        .is_none_or(|(addr, bank_ver)| addr != used.address || bank_ver < base_version);
                if fresh_full_depth {
                    let depth_draws = self.depth[&used.address].count;
                    if bank.count + depth_draws + op.draws() > MAX_DRAWS {
                        if let Some(boundary) = bank.commit_boundary.take() {
                            bank.cut(boundary.scene);
                        }
                    } else if let Some(boundary) = bank.commit_boundary.as_mut() {
                        boundary.fresh_depth_since_boundary = true;
                    }
                } else if bank
                    .commit_boundary
                    .as_ref()
                    .is_some_and(|b| !b.fresh_depth_since_boundary)
                {
                    // Retained ops in this packet depend on inherited depth from
                    // before `commit_boundary.scene.first`: disarm immediately so
                    // overflow fails closed instead of losing prerequisite depth.
                    bank.commit_boundary = None;
                } else if bank
                    .commit_boundary
                    .as_ref()
                    .is_some_and(|b| b.fresh_depth_since_boundary)
                {
                    let depth_draws = match bank.depth {
                        Some((addr, bank_ver)) if addr == used.address && bank_ver == version => 0,
                        Some((addr, bank_ver))
                            if addr == used.address
                                && bank_ver >= base_version
                                && bank_ver < version =>
                        {
                            self.depth[&used.address]
                                .ops
                                .iter()
                                .filter(|entry| entry.version > bank_ver)
                                .map(|entry| entry.op.draws())
                                .sum()
                        }
                        _ => self.depth[&used.address].count,
                    };
                    if bank.count + depth_draws + op.draws() > MAX_DRAWS {
                        if let Some(boundary) = bank.commit_boundary.take() {
                            bank.cut_preserving_depth(boundary.scene);
                        }
                    }
                }
            } else if bank.count + op.draws() > MAX_DRAWS
                && bank
                    .commit_boundary
                    .as_ref()
                    .is_some_and(|b| b.fresh_depth_since_boundary)
            {
                if let Some(boundary) = bank.commit_boundary.take() {
                    bank.cut_preserving_depth(boundary.scene);
                }
            }
        }
        let depth_replay: Option<(DepthUse, u64, Vec<Op>)> =
            lineage.map(|(used, base_version, version, _)| {
                let bank_depth = self
                    .banks
                    .iter()
                    .find(|bank| bank.key == step.key)
                    .and_then(|bank| bank.depth);
                let ops = match bank_depth {
                    Some((addr, bank_ver)) if addr == used.address && bank_ver == version => {
                        Vec::new()
                    }
                    Some((addr, bank_ver))
                        if addr == used.address
                            && bank_ver >= base_version
                            && bank_ver < version =>
                    {
                        self.depth[&used.address]
                            .ops
                            .iter()
                            .filter(|entry| entry.version > bank_ver)
                            .map(|entry| entry.op.clone())
                            .collect()
                    }
                    _ => self.depth[&used.address]
                        .ops
                        .iter()
                        .map(|entry| entry.op.clone())
                        .collect(),
                };
                (used, version, ops)
            });
        self.versions += 1;
        let next = self.versions;
        let Some(bank) = self.bank(step.key) else {
            let depth_preserved = self.record_lost_target_depth_draw(step, op.depth_only());
            return ApplyOutcome::Lost {
                loss: Loss::NoGuestBytes,
                depth_preserved,
            };
        };
        if let Some((used, version, ops)) = depth_replay {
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
        let op_index = bank.ops.len();
        let prior_touched = bank.touched;
        bank.push(op.clone());
        bank.touched = bank.touched.union(step.covers);
        if step.depth.is_some() {
            bank.opaque_overwrite = None;
        } else {
            bank.note_depth_free_draw(op_index, &op, step.covers, prior_touched);
        }
        let fits = bank.within_limit();
        if let Some(used) = step.depth.filter(|used| used.updates) {
            let lineage = self
                .depth
                .get_mut(&used.address)
                .expect("the lineage admitted this draw");
            lineage.count += op.draws();
            lineage.ops.push(DepthOp {
                op,
                covers: step.depth_covers.clone(),
                version: next,
            });
            if !used.preserves_zero_depth {
                if !lineage.zero_depth.subtract_rect(step.covers) {
                    lineage.zero_depth.rects.clear();
                }
                lineage.last_pruned_version = 0;
            }
            lineage.note_op_pushed();
            lineage.version = next;
        }
        match fits {
            Ok(()) => ApplyOutcome::Ok,
            Err(loss) => ApplyOutcome::Lost {
                loss,
                depth_preserved: true,
            },
        }
    }
}

enum ApplyOutcome {
    Ok,
    Lost {
        loss: Loss,
        depth_preserved: bool,
    },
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
            cleared_by_rdp: self.cleared_by_rdp,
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
            cleared_by_rdp: false,
            lineage: Arc::default(),
            ops: Arc::default(),
            presented: false,
            count: 0,
            touched: Rect::EMPTY,
            depth: None,
            scene: None,
            commit_boundary: None,
            opaque_overwrite: None,
        }
    }

    fn new_cleared(key: ColorTargetKey, seed: Arc<Vec<u8>>) -> Self {
        Self {
            cleared_by_rdp: true,
            ..Self::new(key, seed)
        }
    }

    /// Forget everything drawn before `scene`.
    fn cut(&mut self, scene: Scene) {
        self.lineage = Arc::default();
        self.seed = scene.seed;
        self.cleared_by_rdp = false;
        Arc::make_mut(&mut self.ops).drain(..scene.first);
        self.count -= scene.count;
        self.depth = None;
        self.scene = None;
        self.commit_boundary = None;
        self.opaque_overwrite = None;
    }

    /// Forget everything drawn before `scene` while preserving `self.depth`,
    /// which was fully initialized by ops inside `scene.first..`.
    fn cut_preserving_depth(&mut self, scene: Scene) {
        let kept_depth = self.depth;
        self.cut(scene);
        self.depth = kept_depth;
    }

    fn note_opaque_fill(&mut self, op_index: usize, rect: Rect, prior_touched: Rect) {
        if rect.is_empty() {
            return;
        }
        let tracker = self.opaque_overwrite.get_or_insert(OpaqueOverwrite {
            first: op_index,
            prior_touched,
            covered: DepthRegion::default(),
            saturated: false,
        });
        if !tracker.saturated && !tracker.covered.try_insert_bounded(rect, MAX_KNOWN_RECTS) {
            tracker.saturated = true;
        }
        self.try_cut_opaque_overwrite();
    }

    fn note_depth_free_draw(
        &mut self,
        op_index: usize,
        op: &Op,
        step_covers: Rect,
        prior_touched: Rect,
    ) {
        let Op::Draws {
            inputs,
            first,
            count,
            depth_only: false,
        } = op
        else {
            self.opaque_overwrite = None;
            return;
        };
        let whole = Rect::of(self.key);
        let mut tracker = self.opaque_overwrite.take();
        for (offset, draw) in inputs.triangles[*first..*first + *count]
            .iter()
            .enumerate()
        {
            if let Some(inner) = opaque_rect_overwrite_bounds(draw, whole) {
                if tracker.is_none() && offset == 0 {
                    tracker = Some(OpaqueOverwrite {
                        first: op_index,
                        prior_touched,
                        covered: DepthRegion::default(),
                        saturated: false,
                    });
                }
                if let Some(t) = tracker.as_mut() {
                    if !t.saturated && !t.covered.try_insert_bounded(inner, MAX_KNOWN_RECTS) {
                        t.saturated = true;
                    }
                }
            } else if let Some(t) = tracker.as_ref() {
                let bounds = draw_conservative_bounds(draw, whole, step_covers);
                if !t.covered.contains_rect(bounds) {
                    tracker = None;
                }
            }
        }
        self.opaque_overwrite = tracker;
        self.try_cut_opaque_overwrite();
    }

    fn try_cut_opaque_overwrite(&mut self) {
        let whole = Rect::of(self.key);
        let Some((first, covers_whole)) = self.opaque_overwrite.as_ref().and_then(|t| {
            if t.covered.contains_rect(whole) {
                Some((t.first, true))
            } else if !t.prior_touched.is_empty() && t.covered.contains_rect(t.prior_touched) {
                Some((t.first, false))
            } else {
                None
            }
        }) else {
            return;
        };
        if first > 0 {
            self.lineage = Arc::default();
            if covers_whole {
                self.seed = Arc::new(vec![0u8; self.seed.len()]);
                self.touched = whole;
            }
            Arc::make_mut(&mut self.ops).drain(..first);
            self.count = self.ops.iter().map(Op::draws).sum();
            self.depth = None;
            self.scene = None;
            self.commit_boundary = None;
        } else if covers_whole && !is_uniform_seed_bytes(self.key, &self.seed) {
            self.lineage = Arc::default();
            self.seed = Arc::new(vec![0u8; self.seed.len()]);
        }
        self.opaque_overwrite = None;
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

fn decode_z_normalized(encoded_z: u16) -> f32 {
    let working = crate::depth_mode::decode_z(encoded_z);
    // The clear value is the last one the encoding holds; a host clear to
    // the far plane admits everything it admits.
    if working >= 0x3_ffff {
        1.0
    } else {
        working as f32 / 262_144.0
    }
}

/// When `rect` is a sub-full clear leaving only narrow outer border margins
/// (`<= MAX_DEPTH_BORDER_MARGIN` and strictly `< 25%` of each axis), return
/// the up to 4 disjoint strips partitioning `whole \ rect`.
fn outer_border_strips(whole: Rect, rect: Rect) -> Option<([Rect; 4], usize)> {
    if rect.is_empty() || rect.contains(whole) || !whole.contains(rect) {
        return None;
    }
    let width = whole.x1 - whole.x0;
    let height = whole.y1 - whole.y0;
    let left_m = rect.x0 - whole.x0;
    let right_m = whole.x1 - rect.x1;
    let top_m = rect.y0 - whole.y0;
    let bottom_m = whole.y1 - rect.y1;
    let ok_x = |m: u32| m <= MAX_DEPTH_BORDER_MARGIN && m.saturating_mul(4) < width;
    let ok_y = |m: u32| m <= MAX_DEPTH_BORDER_MARGIN && m.saturating_mul(4) < height;
    if !ok_x(left_m) || !ok_x(right_m) || !ok_y(top_m) || !ok_y(bottom_m) {
        return None;
    }
    let mut strips = [Rect::EMPTY; 4];
    let mut count = 0usize;
    let candidates = [
        Rect {
            x0: whole.x0,
            y0: whole.y0,
            x1: whole.x1,
            y1: rect.y0,
        },
        Rect {
            x0: whole.x0,
            y0: rect.y1,
            x1: whole.x1,
            y1: whole.y1,
        },
        Rect {
            x0: whole.x0,
            y0: rect.y0,
            x1: rect.x0,
            y1: rect.y1,
        },
        Rect {
            x0: rect.x1,
            y0: rect.y0,
            x1: whole.x1,
            y1: rect.y1,
        },
    ];
    for strip in candidates {
        if !strip.is_empty() {
            strips[count] = strip;
            count += 1;
        }
    }
    (count > 0).then_some((strips, count))
}

/// If every pixel in `strip` of `key`'s RGBA16 Z-buffer bytes holds the exact
/// same 14-bit encoded depth, return its normalized host depth.
fn uniform_rgba16_depth(key: ColorTargetKey, bytes: &[u8], strip: Rect) -> Option<f32> {
    if key.format() != ColorTargetFormat::Rgba16 || strip.is_empty() {
        return None;
    }
    let width = key.extent().width() as usize;
    let height = key.extent().height() as usize;
    if bytes.len() < width * height * 2 || strip.x1 as usize > width || strip.y1 as usize > height {
        return None;
    }
    let mut expected: Option<u16> = None;
    for y in strip.y0 as usize..strip.y1 as usize {
        let row = y * width * 2;
        for x in strip.x0 as usize..strip.x1 as usize {
            let off = row + x * 2;
            let encoded = u16::from_be_bytes([bytes[off], bytes[off + 1]]) >> 2;
            match expected {
                None => expected = Some(encoded),
                Some(prev) if prev == encoded => {}
                Some(_) => return None,
            }
        }
    }
    expected.map(decode_z_normalized)
}

/// Conservative guest-pixel bounds of draw `index` inside `inputs`, used by
/// `DepthLineage::prune_overwritten` to drop individual triangles whose entire
/// footprint was overwritten by a later Z clear.
fn depth_draw_triangle_bounds(inputs: &DrawInputs, index: usize, whole: Rect) -> Rect {
    let Some(draw) = inputs.triangles.get(index) else {
        return whole;
    };
    let clip = draw_scissor_covers(draw.scissor, whole);
    if clip.is_empty() {
        return Rect::EMPTY;
    }
    if let Some(raw) = inputs.raw_triangles.get(index).and_then(Option::as_ref) {
        return raw_triangle_bounds(raw, clip);
    }
    if draw.source == TriangleSource::TextureRectangle {
        if let Some(vp) = draw.viewport {
            if vp.left >= vp.right || vp.top >= vp.bottom {
                return Rect::EMPTY;
            }
            return clip.intersect(Rect {
                x0: vp.left.max(0) as u32,
                y0: vp.top.max(0) as u32,
                x1: vp.right.max(0) as u32,
                y1: vp.bottom.max(0) as u32,
            });
        }
    }
    clip
}

fn byte_rows(key: ColorTargetKey, rows: std::ops::Range<u32>) -> std::ops::Range<u32> {
    let stride = key.extent().width() * key.format().bytes_per_pixel();
    let base = key.address().get();
    base + rows.start * stride..base + rows.end * stride
}

fn depth_lineage_byte_span(addr: u32, lineage: &DepthLineage) -> (u64, u64) {
    let start = u64::from(addr);
    let bytes = (u64::from(lineage.width) * u64::from(lineage.known.max_y1()) * 2).max(2);
    (start, start + bytes)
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
        histories.fill_depth(image(address), rect, FillColor::from_wire(0xfffc_fffc), false);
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
        for _ in 0..MAX_DRAWS {
            clear(&mut histories, 0x1000, half);
            let lineage = histories
                .depth
                .get(&0x1000)
                .expect("repeated identical partial clears compact instead of overflowing");
            let draws: usize = lineage.ops.iter().map(|entry| entry.op.draws()).sum();
            assert_eq!(draws, lineage.count);
            assert!(draws <= MAX_DRAWS);
            // The latest partial clear supersedes all earlier clears of the
            // same half while keeping the whole-frame base clear intact.
            assert_eq!(draws, 4);
            assert!(lineage.known.contains_rect(whole));
        }
        clear(&mut histories, 0x1000, whole);
        assert_eq!(histories.depth[&0x1000].count, 2);
    }

    #[test]
    fn non_superseded_depth_history_drops_past_draw_limit() {
        let mut histories = Histories::default();
        let z_addr = 0x1000;
        let fb = image(0x2000);
        let whole = Rect::of(fb);
        let left = Rect { x1: 8, ..whole };
        let right = Rect { x0: 8, ..whole };
        histories.published.insert(
            fb,
            Published {
                generation: 0,
                bytes: Arc::new(vec![0; 256]),
                commit: 0,
            },
        );
        clear(&mut histories, z_addr, whole);
        // Depth-updating draws spanning `whole` are NOT superseded by clearing
        // only `left`, so accumulating them reaches MAX_DRAWS and fails closed.
        let dummy_inputs = Arc::new(DrawInputs::untextured(Vec::new()));
        let draw_step = Step {
            key: fb,
            depth: Some(DepthUse {
                address: z_addr,
                preserves_zero_depth: true,
                updates: true,
            }),
            covers: whole,
            depth_covers: DepthRegion::single(whole),
            kind: StepKind::Draw {
                first: 0,
                tiles: Vec::new(),
            },
        };
        let draw_op = Op::Draws {
            inputs: dummy_inputs,
            first: 0,
            count: 256,
            depth_only: false,
        };
        let mut hit_limit = false;
        for _ in 0..=(MAX_DRAWS / 256) {
            match histories.draw(&draw_step, draw_op.clone()) {
                Ok(()) => {
                    // Partial clear of `right` cannot prune draws covering `whole`.
                    clear(&mut histories, z_addr, right);
                    assert!(histories.depth[&z_addr].known.contains_rect(left));
                    assert!(histories.depth[&z_addr].count <= MAX_DRAWS);
                }
                Err(Loss::TooManyDraws) => {
                    hit_limit = true;
                    break;
                }
                Err(other) => panic!("unexpected loss: {other:?}"),
            }
        }
        assert!(hit_limit, "non-superseded depth history must enforce MAX_DRAWS");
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
            assert!(histories.depth[&0x1000].known.contains_rect(whole));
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
        assert!(!histories.depth[&0x1000].known.contains_rect(whole));
        clear(&mut histories, 0x1000, bottom);
        assert!(
            histories.depth[&0x1000].known.contains_rect(whole),
            "contiguous partial Z clears must cover the union rect"
        );
        assert_eq!(histories.depth[&0x1000].known.rects.len(), 1);
    }

    #[test]
    fn depth_region_exact_sweep_handles_all_quadrant_orders_and_rejects_holes() {
        let whole = Rect {
            x0: 0,
            y0: 0,
            x1: 16,
            y1: 8,
        };
        let quads = [
            Rect { x0: 0, y0: 0, x1: 8, y1: 4 },
            Rect { x0: 8, y0: 0, x1: 16, y1: 4 },
            Rect { x0: 0, y0: 4, x1: 8, y1: 8 },
            Rect { x0: 8, y0: 4, x1: 16, y1: 8 },
        ];
        // Test all 24 permutations of clearing 4 quadrants.
        let mut orders = Vec::new();
        for a in 0..4 {
            for b in 0..4 {
                if b == a {
                    continue;
                }
                for c in 0..4 {
                    if c == a || c == b {
                        continue;
                    }
                    let d = 6 - a - b - c;
                    orders.push([a, b, c, d]);
                }
            }
        }
        assert_eq!(orders.len(), 24);
        for order in orders {
            let mut region = DepthRegion::default();
            for (step, &idx) in order.iter().enumerate() {
                assert!(region.insert(quads[idx]));
                // Every cleared quadrant is covered; every uncleared one fails closed.
                for &cleared in &order[..=step] {
                    assert!(region.contains_rect(quads[cleared]));
                }
                for &uncleared in &order[step + 1..] {
                    assert!(!region.contains_rect(quads[uncleared]));
                }
                assert_eq!(region.contains_rect(whole), step == 3);
            }
            assert_eq!(region.rects, vec![whole]);
        }

        // Pinwheel with an uncovered interior 2x2 hole at [4,4)..[6,6).
        let mut pinwheel = DepthRegion::default();
        assert!(pinwheel.insert(Rect { x0: 0, y0: 0, x1: 6, y1: 4 }));
        assert!(pinwheel.insert(Rect { x0: 6, y0: 0, x1: 10, y1: 6 }));
        assert!(pinwheel.insert(Rect { x0: 4, y0: 6, x1: 10, y1: 10 }));
        assert!(pinwheel.insert(Rect { x0: 0, y0: 4, x1: 4, y1: 10 }));
        assert!(!pinwheel.contains_rect(Rect { x0: 0, y0: 0, x1: 10, y1: 10 }));
        assert!(!pinwheel.contains_rect(Rect { x0: 4, y0: 4, x1: 6, y1: 6 }));
        assert!(pinwheel.contains_rect(Rect { x0: 0, y0: 0, x1: 10, y1: 4 }));
        assert!(pinwheel.contains_rect(Rect { x0: 6, y0: 0, x1: 10, y1: 10 }));
        assert!(pinwheel.insert(Rect { x0: 4, y0: 4, x1: 6, y1: 6 }));
        assert!(pinwheel.contains_rect(Rect { x0: 0, y0: 0, x1: 10, y1: 10 }));
        assert_eq!(pinwheel.rects, vec![Rect { x0: 0, y0: 0, x1: 10, y1: 10 }]);

        // 1-pixel horizontal and vertical divider gaps must remain fail-closed.
        let mut bordered = DepthRegion::default();
        let tl = Rect { x0: 0, y0: 0, x1: 7, y1: 3 };
        let tr = Rect { x0: 9, y0: 0, x1: 16, y1: 3 };
        let bl = Rect { x0: 0, y0: 5, x1: 7, y1: 8 };
        let br = Rect { x0: 9, y0: 5, x1: 16, y1: 8 };
        for q in [tl, tr, bl, br] {
            assert!(bordered.insert(q));
        }
        for q in [tl, tr, bl, br] {
            assert!(bordered.contains_rect(q));
        }
        assert!(!bordered.contains_rect(Rect { x0: 0, y0: 0, x1: 16, y1: 3 }));
        assert!(!bordered.contains_rect(Rect { x0: 0, y0: 0, x1: 7, y1: 8 }));
        assert!(!bordered.contains_rect(Rect { x0: 7, y0: 0, x1: 9, y1: 3 }));
    }

    #[test]
    fn split_screen_four_quadrant_depth_lineage_prunes_across_frames_and_syncs_incrementally() {
        let mut histories = Histories::default();
        let z_addr = 0x1000;
        let fb = image(0x2000);
        histories.published.insert(
            fb,
            Published {
                generation: 0,
                bytes: Arc::new(vec![0; 256]),
                commit: 0,
            },
        );
        let quads = [
            Rect { x0: 0, y0: 0, x1: 8, y1: 4 },
            Rect { x0: 8, y0: 4, x1: 16, y1: 8 }, // Diagonal second!
            Rect { x0: 8, y0: 0, x1: 16, y1: 4 },
            Rect { x0: 0, y0: 4, x1: 8, y1: 8 },
        ];
        let dummy_inputs = Arc::new(DrawInputs::untextured(Vec::new()));
        let draw_op = Op::Draws {
            inputs: dummy_inputs,
            first: 0,
            count: 10,
            depth_only: false,
        };
        for frame in 0..40u32 {
            // Fresh color clear each frame so bank ops stay small and we can
            // verify incremental delta depth replay within each frame.
            histories
                .fill(fb, Rect::of(fb), FillColor::from_wire(0x0001_0001), true)
                .unwrap();
            let mut prev_bank_ops = 0usize;
            for (q_idx, &quad) in quads.iter().enumerate() {
                clear(&mut histories, z_addr, quad);
                let step = Step {
                    key: fb,
                    depth: Some(DepthUse {
                        address: z_addr,
                        preserves_zero_depth: true,
                        updates: true,
                    }),
                    covers: quad,
                    depth_covers: DepthRegion::single(quad),
                    kind: StepKind::Draw {
                        first: 0,
                        tiles: Vec::new(),
                    },
                };
                histories
                    .draw(&step, draw_op.clone())
                    .unwrap_or_else(|e| panic!("frame {frame} quad {q_idx} failed: {e:?}"));
                let bank = histories.banks.iter().find(|b| b.key == fb).unwrap();
                if q_idx > 0 {
                    // Incremental delta replay pushes only the new DepthFill +
                    // the color/depth draw itself (2 ops), never re-replaying
                    // earlier quadrants' depth-only triangles.
                    assert_eq!(
                        bank.ops.len() - prev_bank_ops,
                        2,
                        "frame {frame} quad {q_idx} should delta-replay only the new DepthFill"
                    );
                }
                prev_bank_ops = bank.ops.len();
            }
            // After all 4 quadrants clear and draw, lineage holds exactly one
            // frame of ops (4 DepthFills * 2 + 4 Draws * 10 = 48), never growing.
            let lineage = &histories.depth[&z_addr];
            assert_eq!(lineage.count, 48, "frame {frame} lineage leaked stale ops");
            assert!(lineage.known.contains_rect(Rect::of(fb)));
        }
    }

    #[test]
    fn split_screen_two_player_horizontal_and_vertical_and_fail_closed_partial_depth() {
        let z_addr = 0x1000;
        let fb = image(0x2000);
        let whole = Rect::of(fb);
        let dummy_inputs = Arc::new(DrawInputs::untextured(Vec::new()));
        let draw_op = Op::Draws {
            inputs: dummy_inputs,
            first: 0,
            count: 2,
            depth_only: false,
        };
        let make_step = |covers: Rect| Step {
            key: fb,
            depth: Some(DepthUse {
                address: z_addr,
                preserves_zero_depth: true,
                updates: true,
            }),
            covers,
            depth_covers: DepthRegion::single(covers),
            kind: StepKind::Draw {
                first: 0,
                tiles: Vec::new(),
            },
        };

        // 2-player horizontal (top/bottom) and vertical (left/right), both
        // contiguous and with an uninitialized divider strip.
        let layouts = [
            (
                Rect { x0: 0, y0: 0, x1: 16, y1: 4 },
                Rect { x0: 0, y0: 4, x1: 16, y1: 8 },
                None,
            ),
            (
                Rect { x0: 0, y0: 0, x1: 8, y1: 8 },
                Rect { x0: 8, y0: 0, x1: 16, y1: 8 },
                None,
            ),
            (
                Rect { x0: 0, y0: 0, x1: 16, y1: 3 },
                Rect { x0: 0, y0: 5, x1: 16, y1: 8 },
                Some(Rect { x0: 0, y0: 3, x1: 16, y1: 5 }),
            ),
            (
                Rect { x0: 0, y0: 0, x1: 7, y1: 8 },
                Rect { x0: 9, y0: 0, x1: 16, y1: 8 },
                Some(Rect { x0: 7, y0: 0, x1: 9, y1: 8 }),
            ),
        ];
        for (first, second, gap) in layouts {
            let mut histories = Histories::default();
            histories.published.insert(
                fb,
                Published {
                    generation: 0,
                    bytes: Arc::new(vec![0; 256]),
                    commit: 0,
                },
            );
            // Drawing before any clear fails closed.
            assert_eq!(
                histories.draw(&make_step(first), draw_op.clone()),
                Err(Loss::UnknownDepth)
            );
            clear(&mut histories, z_addr, first);
            // Drawing into the still-uninitialized second half fails closed.
            assert_eq!(
                histories.draw(&make_step(second), draw_op.clone()),
                Err(Loss::UnknownDepth)
            );
            assert_eq!(
                histories.draw(&make_step(whole), draw_op.clone()),
                Err(Loss::UnknownDepth)
            );
            // Drawing into the cleared first half succeeds.
            histories.draw(&make_step(first), draw_op.clone()).unwrap();
            // Clear and draw second half.
            clear(&mut histories, z_addr, second);
            histories.draw(&make_step(second), draw_op.clone()).unwrap();
            if let Some(divider) = gap {
                assert_eq!(
                    histories.draw(&make_step(divider), draw_op.clone()),
                    Err(Loss::UnknownDepth)
                );
                assert_eq!(
                    histories.draw(&make_step(whole), draw_op.clone()),
                    Err(Loss::UnknownDepth)
                );
            } else {
                histories.draw(&make_step(whole), draw_op.clone()).unwrap();
            }
        }
    }

    #[test]
    fn lost_z_target_color_bank_still_tracks_subsequent_quadrant_depth_clears() {
        let mut histories = Histories::default();
        let z_key = image(0x1000);
        let fb_key = image(0x2000);
        let quads = [
            Rect { x0: 0, y0: 0, x1: 8, y1: 4 },
            Rect { x0: 8, y0: 0, x1: 16, y1: 4 },
            Rect { x0: 0, y0: 4, x1: 8, y1: 8 },
            Rect { x0: 8, y0: 4, x1: 16, y1: 8 },
        ];
        let mut plan = MemberPlan {
            stamp: 1,
            steps: Vec::new(),
            triangles: 0,
            raw_triangles: Vec::new(),
            written_rects: Vec::new(),
            backgrounds: Vec::new(),
        };
        // Full color clear of FB so FB starts a valid bank; Z has NO prior
        // published bytes, so its first partial fill returns Loss::NoGuestBytes
        // and puts z_key into `lost`. Subsequent quadrant Z fills in the same
        // packet must still update DepthLineage so all 4 FB draws succeed.
        plan.push(
            fb_key,
            None,
            Rect::of(fb_key),
            StepKind::Fill {
                rect: Rect::of(fb_key),
                color: FillColor::from_wire(0x0001_0001),
            },
        );
        for &quad in &quads {
            plan.push(
                z_key,
                None,
                quad,
                StepKind::Fill {
                    rect: quad,
                    color: FillColor::from_wire(0xfffc_fffc),
                },
            );
        }
        for &quad in &quads {
            plan.push(
                fb_key,
                Some(DepthUse {
                    address: z_key.address().get(),
                    preserves_zero_depth: true,
                    updates: true,
                }),
                quad,
                StepKind::Shaded(Vec::new()),
            );
        }
        let inputs = Arc::new(DrawInputs::untextured(Vec::new()));
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        let (mut backend, mut session) = crate::production::WgpuBackend::try_new().unwrap();
        let raw_sub = fn64_render::OwnedRawDpcSubmission::from_rdram_words(
            0x1000,
            0x1008,
            vec![0x2700_0000, 0],
        )
        .unwrap();
        let cap = fn64_render::OwnedRawDpcCapture::new(
            raw_sub,
            layout,
            1,
            fn64_render_ir::TemporalBoundary::new(1, fn64_render_ir::DpInterruptState::Clear),
        );
        let planned = fn64_render::RawDpcBackend::plan_raw_dpc(
            &mut backend,
            session.plan_request(cap),
        )
        .unwrap();
        let submission = session
            .finalize_and_submit(
                planned,
                fn64_render_ir::DeferredGuestReadCapture::new(Vec::new()),
            )
            .unwrap()
            .submission();
        let bytes = Arc::new(vec![0u8; 256]);
        let result = histories.commit(
            &submission,
            Some((&plan, &inputs)),
            vec![
                (z_key, 1, 1, Arc::clone(&bytes)),
                (fb_key, 1, 1, Arc::clone(&bytes)),
            ],
        );
        // Z's color bank reported NoGuestBytes, never UnknownDepth; FB's bank
        // stayed intact across all 4 quadrants.
        assert_eq!(result, Err(Some(Loss::NoGuestBytes)));
        assert!(
            histories.banks.iter().any(|b| b.key == fb_key),
            "FB bank must survive all 4 quadrant draws when Z color bank had NoGuestBytes"
        );
        assert!(histories.depth[&z_key.address().get()]
            .known
            .contains_rect(Rect::of(fb_key)));
    }

    #[test]
    fn raw_triangle_bounds_contains_all_tessellated_vertices_and_tightens_wide_scissor() {
        let clip_wide = Rect {
            x0: 0,
            y0: 0,
            x1: 320,
            y1: 120,
        };
        let to_q16 = |px: i32| px << 16;
        let encode_tri = |left_major: bool,
                          yh: i16,
                          ym: i16,
                          yl: i16,
                          xh: i32,
                          dxhdy: i32,
                          xm: i32,
                          dxmdy: i32,
                          xl: i32,
                          dxldy: i32|
         -> crate::raw_dpc::RawTriangle {
            let mut words = [0u32; 8];
            let lft = if left_major { 1u32 << 23 } else { 0 };
            words[0] = (0x08u32 << 24) | lft | (u32::from(yl as u16));
            words[1] = (u32::from(ym as u16) << 16) | u32::from(yh as u16);
            words[2] = xl as u32;
            words[3] = dxldy as u32;
            words[4] = xh as u32;
            words[5] = dxhdy as u32;
            words[6] = xm as u32;
            words[7] = dxmdy as u32;
            crate::raw_dpc::RawTriangle::decode_u32_words(0x08, &words).unwrap()
        };

        // Top-right quadrant triangle [160..320, 0..120] drawn under a wide
        // scissor [0..320, 0..120]: bounds must tighten strictly into [160..320, 0..120].
        let tr_tri = encode_tri(
            true,
            0,
            480,
            480,
            to_q16(160),
            0,
            to_q16(320),
            0,
            to_q16(160),
            0,
        );
        let bounds = raw_triangle_bounds(&tr_tri, clip_wide);
        assert_eq!(
            bounds,
            Rect {
                x0: 160,
                y0: 0,
                x1: 320,
                y1: 120
            }
        );

        // Property check across left-major, right-major, crossing, fractional,
        // and off-screen triangles: bounds must always enclose every clipped
        // tessellated vertex.
        let cases = [
            tr_tri,
            encode_tri(
                false,
                40,
                200,
                360,
                to_q16(290),
                -to_q16(1) / 2,
                to_q16(185),
                to_q16(1) / 4,
                to_q16(210),
                to_q16(1) / 2,
            ),
            encode_tri(
                true,
                13,
                57,
                101,
                to_q16(50) + 0x4000,
                to_q16(2),
                to_q16(120) + 0xC000,
                -to_q16(2),
                to_q16(80),
                to_q16(1),
            ),
            encode_tri(
                true,
                -20,
                200,
                600,
                -to_q16(40),
                to_q16(1) / 4,
                to_q16(400),
                -to_q16(1) / 4,
                to_q16(100),
                0,
            ),
        ];
        let full = Rect {
            x0: 0,
            y0: 0,
            x1: 320,
            y1: 240,
        };
        for tri in cases {
            let b = raw_triangle_bounds(&tri, full);
            let tess = crate::raw_dpc::tessellate_raw_triangle(&tri, false);
            for verts in tess.as_slice() {
                for v in verts {
                    let cx = v.x().clamp(0.0, full.x1 as f32);
                    let cy = v.y().clamp(0.0, full.y1 as f32);
                    assert!(
                        (b.x0 as f32) <= cx && cx <= (b.x1 as f32),
                        "vertex x={cx} outside bounds {b:?}"
                    );
                    assert!(
                        (b.y0 as f32) <= cy && cy <= (b.y1 as f32),
                        "vertex y={cy} outside bounds {b:?}"
                    );
                }
            }
        }
    }

    #[cfg(feature = "host-gpu-tests")]
    mod splitscreen_host_tests {
        use super::*;
        use crate::production::presentation_geometry::PresentationGeometryScale;
        use crate::production::{RawDpcAbiSession, WgpuBackend};
        use crate::PresentationMsaa;
        use fn64_render::{
            OwnedRawDpcCapture, OwnedRawDpcSubmission, PresentRequest,
            PresentationGeometryUnavailable, PresentedPostViFieldAvailability, RawDpcBackend,
            RenderBackend, RenderConfig, ViPresentation, ViScanoutRegisters, ViScanoutState,
        };
        use fn64_render_ir::{
            CapturedGuestRead, DeferredGuestReadCapture, DpInterruptState, PhysicalMemoryLayout,
            ResourceRegion, TemporalBoundary,
        };
        use std::time::Duration;

        const W: u32 = 16;
        const H: u32 = 8;
        const LAYOUT_BYTES: u32 = 0x10_0000;
        const CMD_START: u32 = 0x0010_0000 - 0x4000;
        const FB_ADDR: u32 = 0x1000;
        const Z_ADDR: u32 = 0x3000;
        const Z_CMP_UPD: u32 = 0x30;
        const RED: u32 = 0xff00_00ff;
        const GREEN: u32 = 0x00ff_00ff;
        const BLUE: u32 = 0x0000_ffff;
        const YELLOW: u32 = 0xffff_00ff;
        const CYAN: u32 = 0x00ff_ffff;

        fn w(opcode: u8, low: u32) -> u32 {
            (u32::from(opcode) << 24) | (low & 0x00ff_ffff)
        }

        fn set_scissor(x0: u32, y0: u32, x1: u32, y1: u32) -> [u32; 2] {
            [
                w(0x2d, ((x0 << 2) << 12) | (y0 << 2)),
                ((x1 << 2) << 12) | (y1 << 2),
            ]
        }

        fn fill_rect_cmd(address: u32, halfword: u32, rect: Rect) -> Vec<u32> {
            [
                [w(0x3f, (2 << 19) | (W - 1)), address],
                [w(0x2f, 3 << 20), 0],
                [w(0x37, 0), (halfword << 16) | halfword],
                [
                    w(0x36, (((rect.x1 - 1) << 2) << 12) | ((rect.y1 - 1) << 2)),
                    ((rect.x0 << 2) << 12) | (rect.y0 << 2),
                ],
            ]
            .concat()
        }

        fn solid_depth(color: u32) -> Vec<u32> {
            [
                [w(0x3e, 0), Z_ADDR],
                [w(0x3f, (2 << 19) | (W - 1)), FB_ADDR],
                [w(0x2f, 0), Z_CMP_UPD],
                [w(0x3c, 0x00ff_ffff), 0xfffd_f6db],
                [w(0x3a, 0), color],
            ]
            .concat()
        }

        /// Axis-aligned rectangle `[rect.x0..rect.x1, rect.y0..rect.y1]` as
        /// two Z-buffered `RawTriangle`s with constant depth `z_raw`.
        fn depth_rect_triangles(rect: Rect, z_raw: i32) -> Vec<u32> {
            let top = crate::wire_words::line(rect.y0 as i16);
            let bottom = crate::wire_words::line(rect.y1 as i16);
            let left = rect.x0 as i32;
            let right = rect.x1 as i32;
            let diagonal = -((right - left) << 16) / (rect.y1 - rect.y0) as i32;
            [(true, left, top), (false, right, bottom)]
                .into_iter()
                .flat_map(|(left_major, major, ym)| {
                    let edges = crate::wire_words::EdgeWords {
                        lft: left_major,
                        yl: bottom,
                        ym,
                        yh: top,
                        xh: crate::wire_words::px(major),
                        xm: crate::wire_words::px(right),
                        dxmdy: diagonal,
                        xl: crate::wire_words::px(if left_major { right } else { left }),
                        dxldy: diagonal,
                        ..crate::wire_words::EdgeWords::zeroed()
                    };
                    let mut words = edges.words(0, 0x09).to_vec();
                    words.extend([z_raw, 0, 0, 0].map(|value| (value << 16) as u32));
                    words
                })
                .collect()
        }

        struct SplitScreenHost {
            backend: WgpuBackend,
            session: RawDpcAbiSession,
            memory: Vec<u8>,
        }

        impl SplitScreenHost {
            fn new() -> Self {
                let (mut backend, session) = WgpuBackend::try_new().unwrap();
                backend
                    .create_inner(&RenderConfig {
                        width: W,
                        height: H,
                        tv_type: fn64_runtime::TvType::default(),
                    })
                    .unwrap();
                backend.enable_presented_post_vi_field_delivery().unwrap();
                let control = backend.presentation_geometry_control();
                control.set_msaa(PresentationMsaa::Off);
                control.set_scale(Some(PresentationGeometryScale::X4));
                Self {
                    backend,
                    session,
                    memory: vec![0; LAYOUT_BYTES as usize],
                }
            }

            fn submit(&mut self, words: Vec<u32>) {
                let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
                let end = CMD_START + u32::try_from(words.len() * 4).unwrap();
                let submission =
                    OwnedRawDpcSubmission::from_rdram_words(CMD_START, end, words).unwrap();
                let cap = OwnedRawDpcCapture::new(
                    submission,
                    layout,
                    7,
                    TemporalBoundary::new(1, DpInterruptState::Clear),
                );
                let planned = self
                    .backend
                    .plan_raw_dpc(self.session.plan_request(cap))
                    .unwrap();
                let reads = DeferredGuestReadCapture::new(
                    planned
                        .guest_read_plan()
                        .reads()
                        .iter()
                        .map(|read| {
                            let start = read.range().start().get() as usize;
                            let end = start + read.range().len() as usize;
                            CapturedGuestRead::try_new(*read, self.memory[start..end].to_vec())
                                .unwrap()
                        })
                        .collect(),
                );
                let bound = self.session.finalize_and_submit(planned, reads).unwrap();
                let sub = bound.submission();
                let prepared = self.backend.execute_raw_dpc(bound).unwrap();
                let writes = self.backend.staged_guest_render_target_writes(sub);
                let committed = self
                    .session
                    .commit_guest_render_target_writes(prepared, writes.clone())
                    .unwrap();
                let payloads = self.backend.committed_guest_render_target_bytes(sub);
                for (write, bytes) in writes.iter().zip(&payloads) {
                    let ResourceRegion::Rdram { range, .. } = write.access().region() else {
                        panic!("render target lives in RDRAM");
                    };
                    let start = range.start().get() as usize;
                    self.memory[start..start + bytes.len()].copy_from_slice(bytes);
                }
                let mut fabric = fn64_runtime::DeviceFabric::new(
                    fn64_runtime::rom::PiDma::new(fn64_runtime::rom::InMemoryRom::new(Vec::new())),
                    fn64_runtime::FixedPiTiming(fn64_runtime::Cycles::new(0)),
                );
                fabric
                    .request_dpc_submission(
                        fn64_runtime::DpcSubmissionSource::Rdram,
                        0x100,
                        0x108,
                    )
                    .unwrap()
                    .unwrap();
                let token = fabric.pending_dpc_submission().unwrap().token;
                let ready = fabric.prepare_dpc_commit(token).unwrap();
                self.backend
                    .publish_raw_dpc(self.session.seal_publication(committed, ready).unwrap());
            }

            fn present_4x(
                &mut self,
            ) -> Result<(u32, u32, Vec<u8>), PresentationGeometryUnavailable> {
                let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
                fn64_runtime::RdramViewMut::from_storage(&mut storage)
                    .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &self.memory);
                let mut regs = [0; ViScanoutRegisters::WORD_COUNT];
                regs[0] = 0x0202;
                regs[1] = FB_ADDR;
                regs[2] = W;
                regs[9] = W;
                regs[10] = H * 2;
                regs[12] = 1024;
                regs[13] = 1024;
                self.backend
                    .present(PresentRequest::live(
                        ViPresentation {
                            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(
                                regs,
                            )),
                            ..Default::default()
                        },
                        fn64_runtime::PhysicalRdramRead::from_storage(&storage),
                    ))
                    .unwrap();
                let PresentedPostViFieldAvailability::Ready(native) =
                    self.backend.take_presented_post_vi_field()
                else {
                    panic!("native field always delivered");
                };
                let field = self
                    .backend
                    .presentation_geometry_control()
                    .wait_for_field(
                        &native,
                        self.backend.diagnostic_wait_timeout(Duration::from_secs(10)),
                    )?;
                field
                    .presentation_geometry()
                    .map(|g| (g.width(), g.height(), g.rgba8().to_vec()))
            }

            fn sample_rgb(img: &(u32, u32, Vec<u8>), x: u32, y: u32) -> [u8; 3] {
                let idx = ((y * img.0 + x) * 4) as usize;
                img.2[idx..idx + 3].try_into().unwrap()
            }
        }

        #[test]
        fn host_4x_four_player_quadrant_splitscreen_preserves_4x_hd() {
            let mut host = SplitScreenHost::new();
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let quads = [
                (Rect { x0: 0, y0: 0, x1: 8, y1: 4 }, RED, [255, 0, 0]),
                (Rect { x0: 8, y0: 0, x1: 16, y1: 4 }, GREEN, [0, 255, 0]),
                (Rect { x0: 0, y0: 4, x1: 8, y1: 8 }, BLUE, [0, 0, 255]),
                (Rect { x0: 8, y0: 4, x1: 16, y1: 8 }, YELLOW, [255, 255, 0]),
            ];
            // Test 3 frames:
            // - Frame 0: row-major quadrants with tight per-quadrant SetScissor.
            // - Frame 1: wide origin-anchored SetScissor(0, 0, q.x1, q.y1)
            //   (hardware pattern where RSP viewport clips to the quadrant while
            //   SetScissor leaves ulx=0, uly=0).
            // - Frame 2: diagonal clear/draw order (TL -> BR -> TR -> BL).
            let frame_modes = [
                ([0, 1, 2, 3], false),
                ([1, 2, 0, 3], true),
                ([0, 3, 1, 2], false),
            ];
            for (frame, (order, wide_origin_scissor)) in frame_modes.into_iter().enumerate() {
                let mut words = Vec::new();
                words.extend(set_scissor(0, 0, W, H));
                words.extend(fill_rect_cmd(FB_ADDR, 1, whole));
                for idx in order {
                    let (q, color, _) = quads[idx];
                    if wide_origin_scissor {
                        words.extend(set_scissor(0, 0, q.x1, q.y1));
                    } else {
                        words.extend(set_scissor(q.x0, q.y0, q.x1, q.y1));
                    }
                    words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, q));
                    // Closer surface (0x2000) drawn first, then farther (0x6000)
                    // cyan surface: depth test must keep the closer quadrant color.
                    words.extend(solid_depth(color));
                    words.extend(depth_rect_triangles(q, 0x2000));
                    words.extend(solid_depth(CYAN));
                    words.extend(depth_rect_triangles(q, 0x6000));
                }
                host.submit(words);
                let img = host
                    .present_4x()
                    .unwrap_or_else(|e| panic!("frame {frame} dropped from 4x HD: {e:?}"));
                assert_eq!((img.0, img.1), (W * 4, H * 4));
                for (q, _, expected) in quads {
                    let cx = (q.x0 + q.x1) * 2;
                    let cy = (q.y0 + q.y1) * 2;
                    assert_eq!(
                        SplitScreenHost::sample_rgb(&img, cx, cy),
                        expected,
                        "frame {frame} quadrant {q:?} depth occlusion mismatch"
                    );
                }
            }
        }

        #[test]
        fn host_4x_two_player_horizontal_and_vertical_splitscreen_preserves_4x_hd() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let splits = [
                // 2P horizontal (top / bottom)
                [
                    (Rect { x0: 0, y0: 0, x1: W, y1: H / 2 }, RED, [255, 0, 0]),
                    (Rect { x0: 0, y0: H / 2, x1: W, y1: H }, BLUE, [0, 0, 255]),
                ],
                // 2P vertical (left / right)
                [
                    (Rect { x0: 0, y0: 0, x1: W / 2, y1: H }, GREEN, [0, 255, 0]),
                    (Rect { x0: W / 2, y0: 0, x1: W, y1: H }, YELLOW, [255, 255, 0]),
                ],
                // 2P horizontal with uninitialized 2px center divider
                [
                    (Rect { x0: 0, y0: 0, x1: W, y1: 3 }, RED, [255, 0, 0]),
                    (Rect { x0: 0, y0: 5, x1: W, y1: H }, BLUE, [0, 0, 255]),
                ],
            ];
            for (layout_idx, halves) in splits.into_iter().enumerate() {
                let mut host = SplitScreenHost::new();
                for frame in 0..3 {
                    let mut words = Vec::new();
                    words.extend(set_scissor(0, 0, W, H));
                    words.extend(fill_rect_cmd(FB_ADDR, 1, whole));
                    for (half, color, _) in halves {
                        words.extend(set_scissor(half.x0, half.y0, half.x1, half.y1));
                        words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, half));
                        words.extend(solid_depth(color));
                        words.extend(depth_rect_triangles(half, 0x2000));
                        words.extend(solid_depth(CYAN));
                        words.extend(depth_rect_triangles(half, 0x6000));
                    }
                    host.submit(words);
                    let img = host.present_4x().unwrap_or_else(|e| {
                        panic!("layout {layout_idx} frame {frame} dropped from 4x HD: {e:?}")
                    });
                    assert_eq!((img.0, img.1), (W * 4, H * 4));
                    for (half, _, expected) in halves {
                        let cx = (half.x0 + half.x1) * 2;
                        let cy = (half.y0 + half.y1) * 2;
                        assert_eq!(
                            SplitScreenHost::sample_rgb(&img, cx, cy),
                            expected,
                            "layout {layout_idx} frame {frame} half {half:?}"
                        );
                    }
                }
            }
        }

        #[test]
        fn host_4x_uninitialized_depth_region_fails_closed_with_unknown_depth() {
            let mut host = SplitScreenHost::new();
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let tl = Rect { x0: 0, y0: 0, x1: 8, y1: 4 };
            // Clear ONLY top-left Z quadrant, then draw a depth-tested rect
            // spanning the whole framebuffer (crossing into uncleared depth).
            let mut words = Vec::new();
            words.extend(set_scissor(0, 0, W, H));
            words.extend(fill_rect_cmd(FB_ADDR, 1, whole));
            words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, tl));
            words.extend(solid_depth(RED));
            words.extend(depth_rect_triangles(whole, 0x2000));
            host.submit(words);
            assert_eq!(
                host.present_4x(),
                Err(PresentationGeometryUnavailable::UnsupportedTask),
                "draw covering uninitialized depth must fail closed and drop 4x HD"
            );
        }

        #[test]
        fn host_4x_single_viewport_depth_unchanged() {
            let mut host = SplitScreenHost::new();
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let left = Rect { x0: 0, y0: 0, x1: 8, y1: H };
            let mut words = Vec::new();
            words.extend(set_scissor(0, 0, W, H));
            words.extend(fill_rect_cmd(FB_ADDR, 1, whole));
            words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
            words.extend(solid_depth(RED));
            words.extend(depth_rect_triangles(left, 0x1000));
            words.extend(solid_depth(GREEN));
            words.extend(depth_rect_triangles(whole, 0x4000));
            host.submit(words);
            let img = host.present_4x().expect("single-viewport 4x HD must stay active");
            assert_eq!((img.0, img.1), (W * 4, H * 4));
            assert_eq!(SplitScreenHost::sample_rgb(&img, 16, 16), [255, 0, 0]);
            assert_eq!(SplitScreenHost::sample_rgb(&img, 48, 16), [0, 255, 0]);
        }

        #[test]
        fn host_4x_off_scissor_triangle_between_visible_triangles_keeps_exact_colors() {
            let mut host = SplitScreenHost::new();
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let left = Rect { x0: 0, y0: 0, x1: 6, y1: H };
            let right = Rect { x0: 6, y0: 0, x1: 12, y1: H };
            // Off-scissor rect strictly past x1=12 of SetScissor(0, 0, 12, H).
            let off_scissor = Rect { x0: 13, y0: 0, x1: 16, y1: H };
            let mut words = Vec::new();
            words.extend(set_scissor(0, 0, W, H));
            words.extend(fill_rect_cmd(FB_ADDR, 1, whole));
            words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
            words.extend(set_scissor(0, 0, 12, H));
            // Same color target, depth state, and SetScissor across all three:
            // Tri 0..1 (left, RED), Tri 2..3 (off-scissor, skipped), Tri 4..5 (right, GREEN).
            words.extend(solid_depth(RED));
            words.extend(depth_rect_triangles(left, 0x2000));
            words.extend([w(0x3a, 0), BLUE]);
            words.extend(depth_rect_triangles(off_scissor, 0x2000));
            words.extend([w(0x3a, 0), GREEN]);
            words.extend(depth_rect_triangles(right, 0x2000));
            host.submit(words);
            let img = host
                .present_4x()
                .expect("off-scissor triangle must stay 4x HD without shifting draw indices");
            assert_eq!((img.0, img.1), (W * 4, H * 4));
            assert_eq!(SplitScreenHost::sample_rgb(&img, 12, 16), [255, 0, 0]);
            assert_eq!(SplitScreenHost::sample_rgb(&img, 36, 16), [0, 255, 0]);
            assert_eq!(SplitScreenHost::sample_rgb(&img, 56, 16), [0, 0, 0]);
        }

        fn fill_rect_word_cmd(address: u32, word: u32, rect: Rect) -> Vec<u32> {
            [
                [w(0x3f, (2 << 19) | (W - 1)), address],
                [w(0x2f, 3 << 20), 0],
                [w(0x37, 0), word],
                [
                    w(0x36, (((rect.x1 - 1) << 2) << 12) | ((rect.y1 - 1) << 2)),
                    ((rect.x0 << 2) << 12) | (rect.y0 << 2),
                ],
            ]
            .concat()
        }

        #[test]
        fn host_4x_partial_packed_rgba16_fill_matches_exact_even_odd_columns() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            // Even column: RGBA5551 red (0xf801), odd column: RGBA5551 blue (0x003f).
            let packed_word = (0xf801u32 << 16) | 0x003fu32;
            let expected_even = fn64_render::presented_rgba5551_to_rgba8888(0xf801);
            let expected_odd = fn64_render::presented_rgba5551_to_rgba8888(0x003f);
            let rects = [
                Rect { x0: 2, y0: 1, x1: 10, y1: 3 }, // even start, multi-col
                Rect { x0: 3, y0: 4, x1: 9, y1: 6 },  // odd start, multi-col
                Rect { x0: 12, y0: 1, x1: 13, y1: 3 }, // 1-px wide even col
                Rect { x0: 13, y0: 4, x1: 14, y1: 6 }, // 1-px wide odd col
            ];
            for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
                let mut host = SplitScreenHost::new();
                host.backend.presentation_geometry_control().set_msaa(msaa);
                let mut words = Vec::new();
                words.extend(set_scissor(0, 0, W, H));
                words.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                for rect in rects {
                    words.extend(fill_rect_word_cmd(FB_ADDR, packed_word, rect));
                }
                host.submit(words);
                let img = host
                    .present_4x()
                    .unwrap_or_else(|e| panic!("packed fill dropped from 4x ({msaa:?}): {e:?}"));
                assert_eq!((img.0, img.1), (W * 4, H * 4));
                // Compare every 4x subpixel against exact 1x guest RDRAM RGBA5551 bytes.
                for gy in 0..H {
                    for gx in 0..W {
                        let off = (FB_ADDR + (gy * W + gx) * 2) as usize;
                        let guest_half =
                            u16::from_be_bytes([host.memory[off], host.memory[off + 1]]);
                        let expected = fn64_render::presented_rgba5551_to_rgba8888(guest_half);
                        let in_rect = rects.iter().any(|r| {
                            gx >= r.x0 && gx < r.x1 && gy >= r.y0 && gy < r.y1
                        });
                        if in_rect {
                            let parity_expected = if gx % 2 == 0 {
                                expected_even
                            } else {
                                expected_odd
                            };
                            assert_eq!(expected, parity_expected, "guest parity at ({gx},{gy})");
                        }
                        for sy in 0..4 {
                            for sx in 0..4 {
                                assert_eq!(
                                    SplitScreenHost::sample_rgb(&img, gx * 4 + sx, gy * 4 + sy),
                                    [expected[0], expected[1], expected[2]],
                                    "msaa={msaa:?} mismatch at guest ({gx},{gy}) sub ({sx},{sy})"
                                );
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn host_4x_subfull_depth_clear_with_uniform_outer_border_stays_4x_and_nonuniform_fails_closed() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            // 1) 1 px right + 1 px bottom margin left at uniform far plane (0xfffc)
            //    from an initial boot clear: crossing triangles stay 4x across
            //    repeated frames and depth-occlude identically to reference.
            for (border_z_half, border_admits_draw, msaa) in [
                (0xfffcu16, true, PresentationMsaa::Off),
                (0xfffcu16, true, PresentationMsaa::X4),
                (0x0000u16, false, PresentationMsaa::Off),
                (0x0000u16, false, PresentationMsaa::X4),
            ] {
                let mut host = SplitScreenHost::new();
                host.backend.presentation_geometry_control().set_msaa(msaa);
                // Seed entire guest Z buffer to `border_z_half` (representing boot/init state).
                let z_bytes = border_z_half.to_be_bytes();
                for px in 0..(W * H) as usize {
                    let off = Z_ADDR as usize + px * 2;
                    host.memory[off..off + 2].copy_from_slice(&z_bytes);
                }
                let inner_z = Rect { x0: 0, y0: 0, x1: W - 1, y1: H - 1 };
                for frame in 0..4 {
                    let mut words = Vec::new();
                    words.extend(set_scissor(0, 0, W, H));
                    words.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                    words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, inner_z));
                    words.extend(solid_depth(RED));
                    words.extend(depth_rect_triangles(whole, 0x2000));
                    words.extend(solid_depth(CYAN));
                    words.extend(depth_rect_triangles(whole, 0x6000));
                    host.submit(words);
                    let img = host.present_4x().unwrap_or_else(|e| {
                        panic!("border_z={border_z_half:#06x} msaa={msaa:?} frame {frame} dropped 4x: {e:?}")
                    });
                    // Interior pixel must show closer RED (not farther CYAN).
                    assert_eq!(SplitScreenHost::sample_rgb(&img, 20, 12), [255, 0, 0]);
                    // Rightmost border column x=W-1 must match exact hardware depth test:
                    // admitted (RED) when border Z was far plane, rejected (black) when 0x0000.
                    let expected_border = if border_admits_draw {
                        [255, 0, 0]
                    } else {
                        [0, 0, 0]
                    };
                    assert_eq!(
                        SplitScreenHost::sample_rgb(&img, (W - 1) * 4 + 2, 12),
                        expected_border,
                        "border_z={border_z_half:#06x} msaa={msaa:?} frame {frame}"
                    );
                }
            }

            // 2) Non-uniform guest depth in the uncleared outer border must still
            //    fail closed with UnsupportedTask.
            let mut host = SplitScreenHost::new();
            let inner_z = Rect { x0: 0, y0: 0, x1: W - 1, y1: H };
            for y in 0..H {
                let off = (Z_ADDR + (y * W + (W - 1)) * 2) as usize;
                let half: u16 = if y % 2 == 0 { 0x0000 } else { 0xfffc };
                host.memory[off..off + 2].copy_from_slice(&half.to_be_bytes());
            }
            let mut words = Vec::new();
            words.extend(set_scissor(0, 0, W, H));
            words.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
            words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, inner_z));
            words.extend(solid_depth(RED));
            words.extend(depth_rect_triangles(whole, 0x2000));
            host.submit(words);
            assert_eq!(
                host.present_4x(),
                Err(PresentationGeometryUnavailable::UnsupportedTask),
                "non-uniform uncleared border depth must fail closed"
            );
        }

        #[test]
        fn host_4x_empty_off_scissor_packet_preserves_published_bank() {
            let mut host = SplitScreenHost::new();
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            // Packet 1: clear + draw visible RED geometry.
            let mut p1 = Vec::new();
            p1.extend(set_scissor(0, 0, W, H));
            p1.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
            p1.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
            p1.extend(solid_depth(RED));
            p1.extend(depth_rect_triangles(whole, 0x2000));
            host.submit(p1);
            let first = host.present_4x().expect("first frame must be 4x");
            assert_eq!(SplitScreenHost::sample_rgb(&first, 20, 12), [255, 0, 0]);

            // Packet 2: strictly off-scissor triangles (EmptyPlan) targeting same FB.
            let mut p2 = Vec::new();
            p2.extend(set_scissor(0, 0, W, H));
            p2.extend(solid_depth(BLUE));
            let off_rect = Rect { x0: 0, y0: H + 2, x1: W, y1: H + 6 };
            p2.extend(depth_rect_triangles(off_rect, 0x1000));
            host.submit(p2);
            let second = host
                .present_4x()
                .expect("off-scissor empty-plan packet must preserve 4x bank");
            assert_eq!(SplitScreenHost::sample_rgb(&second, 20, 12), [255, 0, 0]);
        }

        #[test]
        fn host_4x_full_screen_rdp_clear_only_frame_stays_4x_and_reuses_cache() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            // 1) Uniform clear-only frame (e.g. black transition screen).
            let mut host = SplitScreenHost::new();
            let mut words = Vec::new();
            words.extend(set_scissor(0, 0, W, H));
            words.extend(fill_rect_cmd(FB_ADDR, 0x07c1, whole)); // RGBA5551 pure green
            host.submit(words);
            for present_idx in 0..2 {
                let img = host.present_4x().unwrap_or_else(|e| {
                    panic!("clear-only present {present_idx} dropped 4x: {e:?}")
                });
                assert_eq!((img.0, img.1), (W * 4, H * 4));
                assert_eq!(SplitScreenHost::sample_rgb(&img, 12, 12), [0, 255, 0]);
            }

            // 2) Packed two-color full-screen clear-only frame.
            let packed_word = (0xf801u32 << 16) | 0x003fu32;
            let mut words = Vec::new();
            words.extend(set_scissor(0, 0, W, H));
            words.extend(fill_rect_word_cmd(FB_ADDR, packed_word, whole));
            host.submit(words);
            let img = host
                .present_4x()
                .expect("packed full-screen clear-only frame must stay 4x");
            assert_eq!(SplitScreenHost::sample_rgb(&img, 0, 0), [255, 0, 0]);
            assert_eq!(SplitScreenHost::sample_rgb(&img, 4, 0), [0, 0, 255]);
        }

        #[test]
        fn host_4x_clear_only_bank_does_not_hide_overlapping_offset_target() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            for same_packet in [false, true] {
                let mut host = SplitScreenHost::new();
                let mut words = Vec::new();
                words.extend(set_scissor(0, 0, W, H));
                words.extend(fill_rect_cmd(FB_ADDR, 0x07c1, whole));
                if !same_packet {
                    host.submit(std::mem::take(&mut words));
                    words.extend(set_scissor(0, 0, W, H));
                }
                words.extend(fill_rect_cmd(
                    FB_ADDR + W * 2 * 2,
                    0xf801,
                    Rect { x0: 2, y0: 0, x1: 12, y1: 4 },
                ));
                host.submit(words);
                match host.present_4x() {
                    Err(PresentationGeometryUnavailable::AwaitingPublishedTarget) => {}
                    Ok(img) => {
                        let s = img.0 / W;
                        for gy in 0..H {
                            for gx in 0..W {
                                let off = (FB_ADDR + (gy * W + gx) * 2) as usize;
                                let g = u16::from_be_bytes([
                                    host.memory[off],
                                    host.memory[off + 1],
                                ]);
                                let e = fn64_render::presented_rgba5551_to_rgba8888(g);
                                let got = SplitScreenHost::sample_rgb(
                                    &img,
                                    gx * s + s / 2,
                                    gy * s + s / 2,
                                );
                                assert_eq!(
                                    got,
                                    [e[0], e[1], e[2]],
                                    "same_packet={same_packet} mismatch at ({gx},{gy})"
                                );
                            }
                        }
                    }
                    Err(other) => panic!(
                        "unexpected refusal for overlapping clear-only bank (same_packet={same_packet}): {other:?}"
                    ),
                }
            }
        }

        #[test]
        fn host_4x_subfull_depth_clear_preserves_triangle_depth_in_border_column() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let inner = Rect { x0: 0, y0: 0, x1: W - 1, y1: H };
            let mut host = SplitScreenHost::new();
            // Frame 0: full Z clear, then draw near (0x2000) RED across the full
            // target including the rightmost border column x = W - 1.
            let mut words = Vec::new();
            words.extend(set_scissor(0, 0, W, H));
            words.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
            words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
            words.extend(solid_depth(RED));
            words.extend(depth_rect_triangles(whole, 0x2000));
            host.submit(words);
            let f0 = host.present_4x().expect("frame 0 must be 4x");
            assert_eq!(
                SplitScreenHost::sample_rgb(&f0, (W - 1) * 4 + 2, 12),
                [255, 0, 0]
            );

            // Frames 1..6: sub-full Z clear leaves border column x = W - 1
            // holding frame 0's near depth (0x2000), so a farther (0x6000) CYAN
            // draw must FAIL depth test in column x = W - 1 (stay black) and
            // PASS in columns 0..W - 1 (cyan), including after live border RLE
            // resets and across back-to-back packets without intervening present.
            for frame in 1..6u32 {
                let mut words = Vec::new();
                words.extend(set_scissor(0, 0, W, H));
                words.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, inner));
                words.extend(solid_depth(CYAN));
                words.extend(depth_rect_triangles(whole, 0x6000));
                host.submit(words);
                if frame == 3 {
                    // Back-to-back packet updating only the bottom half of the
                    // border column with an even nearer encoded Z (0x0800 ->
                    // screen_z = 0x1000) before any `present_4x` runs.
                    let mut extra = Vec::new();
                    extra.extend(set_scissor(0, 0, W, H));
                    extra.extend(fill_rect_cmd(
                        Z_ADDR,
                        0x0800,
                        Rect { x0: W - 1, y0: H / 2, x1: W, y1: H },
                    ));
                    host.submit(extra);
                    continue;
                }
                let img = host
                    .present_4x()
                    .unwrap_or_else(|e| panic!("frame {frame} dropped from 4x: {e:?}"));
                let s = img.0 / W;
                for gy in 0..H {
                    for gx in 0..W {
                        let off = (FB_ADDR + (gy * W + gx) * 2) as usize;
                        let g = u16::from_be_bytes([host.memory[off], host.memory[off + 1]]);
                        let e = fn64_render::presented_rgba5551_to_rgba8888(g);
                        let got =
                            SplitScreenHost::sample_rgb(&img, gx * s + s / 2, gy * s + s / 2);
                        assert_eq!(
                            got,
                            [e[0], e[1], e[2]],
                            "frame {frame} mismatch at ({gx},{gy})"
                        );
                    }
                }
            }
            // Frame 6: draw at depth 0x1800 (nearer than top-half 0x2000,
            // farther than bottom-half 0x1000) to verify exact per-row mixed
            // border depth after live RLE reset!
            let mut mixed = Vec::new();
            mixed.extend(set_scissor(0, 0, W, H));
            mixed.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
            mixed.extend(fill_rect_cmd(Z_ADDR, 0xfffc, inner));
            mixed.extend(solid_depth(GREEN));
            mixed.extend(depth_rect_triangles(whole, 0x1800));
            host.submit(mixed);
            let img = host.present_4x().expect("mixed border frame must stay 4x");
            assert_eq!(
                SplitScreenHost::sample_rgb(&img, (W - 1) * 4 + 2, 1 * 4 + 2),
                [0, 255, 0],
                "top half of border (0x2000) must admit 0x1800 GREEN"
            );
            assert_eq!(
                SplitScreenHost::sample_rgb(&img, (W - 1) * 4 + 2, (H - 1) * 4 + 2),
                [0, 0, 0],
                "bottom half of border (0x1000) must reject 0x1800 GREEN"
            );
        }

        #[test]
        fn host_4x_evicted_tall_z_cleared_at_shorter_height_preserves_lower_rows() {
            let tall = Rect { x0: 0, y0: 0, x1: W, y1: 2 * H };
            let top = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let sub_tall = Rect { x0: 0, y0: 0, x1: W, y1: 2 * H - 1 };
            let present_at = |host: &mut SplitScreenHost, row: u32| {
                let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
                fn64_runtime::RdramViewMut::from_storage(&mut storage)
                    .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(0), &host.memory);
                let mut regs = [0; ViScanoutRegisters::WORD_COUNT];
                regs[0] = 0x0202;
                regs[1] = FB_ADDR + row * W * 2;
                regs[2] = W;
                regs[9] = W;
                regs[10] = H * 2;
                regs[12] = 1024;
                regs[13] = 1024;
                host.backend
                    .present(PresentRequest::live(
                        ViPresentation {
                            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(
                                regs,
                            )),
                            ..Default::default()
                        },
                        fn64_runtime::PhysicalRdramRead::from_storage(&storage),
                    ))
                    .unwrap();
                let PresentedPostViFieldAvailability::Ready(native) =
                    host.backend.take_presented_post_vi_field()
                else {
                    panic!("expected presented post-VI field");
                };
                let field = host.backend.presentation_geometry_control().wait_for_field(
                    &native,
                    host.backend.diagnostic_wait_timeout(Duration::from_secs(10)),
                )?;
                field
                    .presentation_geometry()
                    .map(|g| (g.width(), g.height(), g.rgba8().to_vec()))
            };

            // Case 1: Tall 16-row Z is drawn with near red (0x2000), evicted from
            // `ColorImageRows` by 7+ other tall targets, cleared at shorter
            // configured height (rows 0..8), then drawn with far cyan (0x6000).
            // Lower rows 8..16 must retain near depth (stay black matching guest).
            for evictors in [0u32, 7, 8] {
                let mut host = SplitScreenHost::new();
                let mut p = Vec::new();
                p.extend(set_scissor(0, 0, W, 2 * H));
                p.extend(fill_rect_cmd(FB_ADDR, 1, tall));
                p.extend(fill_rect_cmd(Z_ADDR, 0xfffc, tall));
                p.extend(solid_depth(RED));
                p.extend(depth_rect_triangles(tall, 0x2000));
                host.submit(p);
                for k in 0..evictors {
                    let mut ev = Vec::new();
                    ev.extend(set_scissor(0, 0, W, 2 * H));
                    ev.extend(fill_rect_cmd(0x8000 + k * 0x1000, 1, tall));
                    host.submit(ev);
                }
                let mut short_clear = Vec::new();
                short_clear.extend(set_scissor(0, 0, W, H));
                short_clear.extend(fill_rect_cmd(Z_ADDR, 0xfffc, top));
                host.submit(short_clear);

                let mut far_draw = Vec::new();
                far_draw.extend(set_scissor(0, 0, W, 2 * H));
                far_draw.extend(fill_rect_cmd(FB_ADDR, 1, tall));
                far_draw.extend(solid_depth(CYAN));
                far_draw.extend(depth_rect_triangles(tall, 0x6000));
                host.submit(far_draw);

                for row in [0, H] {
                    let img = present_at(&mut host, row).unwrap_or_else(|e| {
                        panic!("evictors={evictors} row={row} dropped 4x: {e:?}")
                    });
                    for dy in 0..H {
                        for gx in 0..W {
                            let off = (FB_ADDR + ((row + dy) * W + gx) * 2) as usize;
                            let g = u16::from_be_bytes([host.memory[off], host.memory[off + 1]]);
                            let e = fn64_render::presented_rgba5551_to_rgba8888(g);
                            let got = SplitScreenHost::sample_rgb(&img, gx * 4 + 2, dy * 4 + 2);
                            assert_eq!(
                                got,
                                [e[0], e[1], e[2]],
                                "evictors={evictors} row={row} mismatch at ({gx},{dy})"
                            );
                        }
                    }
                    if row == H {
                        assert_eq!(
                            SplitScreenHost::sample_rgb(&img, 34, 18),
                            [0, 0, 0],
                            "lower rows 8..16 must stay black under far cyan draw"
                        );
                    }
                }
            }

            // Case 2: A short clear after `ColorImageRows` eviction must not wipe
            // `z_drawn` taint on rows 8..16 before a subsequent sub-full 15-row clear.
            for evictors in [7u32, 8] {
                let mut host = SplitScreenHost::new();
                let mut p = set_scissor(0, 0, W, 2 * H).to_vec();
                p.extend(fill_rect_cmd(FB_ADDR, 1, tall));
                p.extend(fill_rect_cmd(Z_ADDR, 0xfffc, tall));
                p.extend(solid_depth(RED));
                p.extend(depth_rect_triangles(tall, 0x2000));
                host.submit(p);
                for k in 0..evictors {
                    let mut ev = set_scissor(0, 0, W, 2 * H).to_vec();
                    ev.extend(fill_rect_cmd(0x8000 + k * 0x1000, 1, tall));
                    host.submit(ev);
                }
                let mut short_clear = set_scissor(0, 0, W, H).to_vec();
                short_clear.extend(fill_rect_cmd(Z_ADDR, 0xfffc, top));
                host.submit(short_clear);
                let mut sub_clear = set_scissor(0, 0, W, 2 * H).to_vec();
                sub_clear.extend(fill_rect_cmd(Z_ADDR, 0xfffc, sub_tall));
                host.submit(sub_clear);
                let mut far_draw = set_scissor(0, 0, W, 2 * H).to_vec();
                far_draw.extend(fill_rect_cmd(FB_ADDR, 1, tall));
                far_draw.extend(solid_depth(CYAN));
                far_draw.extend(depth_rect_triangles(tall, 0x6000));
                host.submit(far_draw);

                if let Ok(img) = present_at(&mut host, H) {
                    let off = (FB_ADDR + (2 * H - 1) * W * 2 + 16) as usize;
                    let g = u16::from_be_bytes([host.memory[off], host.memory[off + 1]]);
                    let e = fn64_render::presented_rgba5551_to_rgba8888(g);
                    let got = SplitScreenHost::sample_rgb(&img, 34, (H - 1) * 4 + 2);
                    assert_eq!(
                        got,
                        [e[0], e[1], e[2]],
                        "taint evictors={evictors} row15 must match guest"
                    );
                }
            }
        }

        #[test]
        fn host_4x_subfull_zero_border_z_clear_sustains_many_frames_and_tracks_always_write() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let inner = Rect { x0: 0, y0: 0, x1: W - 1, y1: H - 1 };
            for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
                let mut host = SplitScreenHost::new();
                host.backend.presentation_geometry_control().set_msaa(msaa);
                // Guest Z starts zero-initialized (`0x0000` = depth `0.0`).
                // Repeatedly clear only `[0..W-1, 0..H-1)` and draw full-screen
                // depth-comparing geometry for 80 frames (with 4 triangles per
                // frame touching both border edges) — depth lineage must stay
                // bounded without ever dropping to 1x SD.
                for frame in 0..80u32 {
                    let mut words = Vec::new();
                    words.extend(set_scissor(0, 0, W, H));
                    words.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                    words.extend(fill_rect_cmd(Z_ADDR, 0xfffc, inner));
                    let near_color = if frame % 2 == 0 { RED } else { GREEN };
                    words.extend(solid_depth(near_color));
                    words.extend(depth_rect_triangles(whole, 0x2000));
                    words.extend(solid_depth(CYAN));
                    words.extend(depth_rect_triangles(whole, 0x6000));
                    host.submit(words);
                    if frame == 0 || frame == 40 || frame == 79 {
                        let img = host.present_4x().unwrap_or_else(|e| {
                            panic!("msaa={msaa:?} frame {frame} dropped 4x: {e:?}")
                        });
                        let expected_inner = if frame % 2 == 0 {
                            [255, 0, 0]
                        } else {
                            [0, 255, 0]
                        };
                        assert_eq!(
                            SplitScreenHost::sample_rgb(&img, 4 * 4 + 2, 2 * 4 + 2),
                            expected_inner,
                            "msaa={msaa:?} frame {frame} interior parity"
                        );
                        // Right and bottom 1px borders stay at 0.0 (rejecting 0x2000/0x6000).
                        assert_eq!(
                            SplitScreenHost::sample_rgb(&img, (W - 1) * 4 + 2, 2 * 4 + 2),
                            [0, 0, 0],
                            "msaa={msaa:?} frame {frame} right 0.0 border must reject draw"
                        );
                        assert_eq!(
                            SplitScreenHost::sample_rgb(&img, 4 * 4 + 2, (H - 1) * 4 + 2),
                            [0, 0, 0],
                            "msaa={msaa:?} frame {frame} bottom 0.0 border must reject draw"
                        );
                    }
                }

                // Now issue a `!Z_CMP && Z_UPD` (`CompareFunction::Always`) draw
                // writing depth 0x4000 over the 0.0 border. That must invalidate
                // `zero_depth` on the border so a subsequent closer (`0x2000`)
                // YELLOW draw passes on the border while a farther (`0x6000`)
                // CYAN draw fails, matching guest RDRAM pixel-for-pixel.
                let mut always_write = Vec::new();
                always_write.extend(set_scissor(0, 0, W, H));
                always_write.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                always_write.extend(fill_rect_cmd(Z_ADDR, 0xfffc, inner));
                always_write.extend([w(0x3e, 0), Z_ADDR]);
                always_write.extend([w(0x3f, (2 << 19) | (W - 1)), FB_ADDR]);
                always_write.extend([w(0x2f, 0), 0x20]); // Z_UPD only (!Z_CMP)
                always_write.extend([w(0x3c, 0x00ff_ffff), 0xfffd_f6db]);
                always_write.extend([w(0x3a, 0), BLUE]);
                always_write.extend(depth_rect_triangles(whole, 0x4000));
                host.submit(always_write);

                let mut verify = Vec::new();
                verify.extend(set_scissor(0, 0, W, H));
                verify.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                verify.extend(fill_rect_cmd(Z_ADDR, 0xfffc, inner));
                verify.extend(solid_depth(CYAN));
                verify.extend(depth_rect_triangles(whole, 0x6000));
                verify.extend(solid_depth(YELLOW));
                verify.extend(depth_rect_triangles(
                    Rect { x0: 0, y0: 0, x1: W, y1: H / 2 },
                    0x2000,
                ));
                host.submit(verify);
                let img = host
                    .present_4x()
                    .unwrap_or_else(|e| panic!("msaa={msaa:?} post-always dropped 4x: {e:?}"));
                let s = img.0 / W;
                for gy in 0..H {
                    for gx in 0..W {
                        let off = (FB_ADDR + (gy * W + gx) * 2) as usize;
                        let g = u16::from_be_bytes([host.memory[off], host.memory[off + 1]]);
                        let e = fn64_render::presented_rgba5551_to_rgba8888(g);
                        let got =
                            SplitScreenHost::sample_rgb(&img, gx * s + s / 2, gy * s + s / 2);
                        assert_eq!(
                            got,
                            [e[0], e[1], e[2]],
                            "msaa={msaa:?} post-always parity mismatch at ({gx},{gy})"
                        );
                    }
                }
                // Top-right border (0x4000) admitted nearer 0x2000 YELLOW;
                // bottom-right border (0x4000) rejected farther 0x6000 CYAN.
                assert_eq!(
                    SplitScreenHost::sample_rgb(&img, (W - 1) * 4 + 2, 1 * 4 + 2),
                    [255, 255, 0]
                );
                assert_eq!(
                    SplitScreenHost::sample_rgb(&img, (W - 1) * 4 + 2, (H - 1) * 4 + 2),
                    [0, 0, 0]
                );
            }
        }

        #[test]
        fn host_4x_partial_color_and_packed_fill_over_z_preserves_exterior_depth_and_recovers() {
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            // Sub-full clear leaving 1px bottom border (uniform 0xfffc from seed).
            let main_z = Rect { x0: 0, y0: 0, x1: W, y1: H - 1 };
            let scratch = Rect { x0: 0, y0: 0, x1: 4, y1: 3 };
            let exterior = Rect { x0: 6, y0: 0, x1: W, y1: H - 1 };
            let draw_color_over_z = |rect: Rect, color: u32| -> Vec<u32> {
                let mut v = Vec::new();
                v.extend([w(0x3f, (2 << 19) | (W - 1)), Z_ADDR]);
                v.extend([w(0x2f, 0), 0]); // OneCycle, depth compare/update disabled
                v.extend([w(0x3c, 0x00ff_ffff), 0xfffd_f6db]);
                v.extend([w(0x3a, 0), color]);
                v.extend(depth_rect_triangles(rect, 0));
                v
            };

            for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
                let mut host = SplitScreenHost::new();
                host.backend.presentation_geometry_control().set_msaa(msaa);
                // Seed entire guest Z buffer to uniform far plane (0xfffc).
                let far = 0xfffcu16.to_be_bytes();
                for px in 0..(W * H) as usize {
                    let off = Z_ADDR as usize + px * 2;
                    host.memory[off..off + 2].copy_from_slice(&far);
                }

                // Frame 0: packed fill + color draw into scratch corner [0..4, 0..3)
                // of Z mid-frame, followed by depth-tested draws ONLY outside scratch.
                let mut f0 = Vec::new();
                f0.extend(set_scissor(0, 0, W, H));
                f0.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                f0.extend(fill_rect_cmd(Z_ADDR, 0xfffc, main_z));
                f0.extend(solid_depth(RED));
                f0.extend(depth_rect_triangles(main_z, 0x2000));
                // Borrow top-left corner of Z with packed fill (0x0000_0001) + color draw.
                f0.extend(fill_rect_word_cmd(Z_ADDR, 0x0000_0001, scratch));
                f0.extend(draw_color_over_z(scratch, BLUE));
                // Exterior depth draw: farther CYAN (0x6000) must be rejected by
                // preserved 0x2000 depth; nearer GREEN (0x1000) on right half passes.
                f0.extend(solid_depth(CYAN));
                f0.extend(depth_rect_triangles(exterior, 0x6000));
                f0.extend(solid_depth(GREEN));
                f0.extend(depth_rect_triangles(
                    Rect { x0: 10, y0: 0, x1: W, y1: H - 1 },
                    0x1000,
                ));
                host.submit(f0);
                let img0 = host.present_4x().unwrap_or_else(|e| {
                    panic!("msaa={msaa:?} frame 0 exterior draw after Z scratch dropped 4x: {e:?}")
                });
                assert_eq!(SplitScreenHost::sample_rgb(&img0, 7 * 4 + 2, 2 * 4 + 2), [255, 0, 0]);
                assert_eq!(SplitScreenHost::sample_rgb(&img0, 12 * 4 + 2, 2 * 4 + 2), [0, 255, 0]);

                // Frame 1: borrow scratch corner with packed fill + color draw, then
                // re-clear ONLY the scratch corner to far plane (0xfffc), then draw
                // full-screen farther CYAN (0x6000). Scratch corner must accept CYAN
                // (freshly re-cleared), while exterior must reject CYAN (retains RED).
                let mut f1 = Vec::new();
                f1.extend(set_scissor(0, 0, W, H));
                f1.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                f1.extend(fill_rect_cmd(Z_ADDR, 0xfffc, main_z));
                f1.extend(solid_depth(RED));
                f1.extend(depth_rect_triangles(main_z, 0x2000));
                f1.extend(fill_rect_word_cmd(Z_ADDR, 0x0000_0001, scratch));
                f1.extend(draw_color_over_z(scratch, BLUE));
                f1.extend(fill_rect_cmd(Z_ADDR, 0xfffc, scratch));
                f1.extend(solid_depth(CYAN));
                f1.extend(depth_rect_triangles(main_z, 0x6000));
                host.submit(f1);
                let img1 = host.present_4x().unwrap_or_else(|e| {
                    panic!("msaa={msaa:?} frame 1 re-cleared Z scratch dropped 4x: {e:?}")
                });
                let s = img1.0 / W;
                for gy in 0..H {
                    for gx in 0..W {
                        let off = (FB_ADDR + (gy * W + gx) * 2) as usize;
                        let g = u16::from_be_bytes([host.memory[off], host.memory[off + 1]]);
                        let e = fn64_render::presented_rgba5551_to_rgba8888(g);
                        let got =
                            SplitScreenHost::sample_rgb(&img1, gx * s + s / 2, gy * s + s / 2);
                        assert_eq!(
                            got,
                            [e[0], e[1], e[2]],
                            "msaa={msaa:?} frame 1 mismatch at ({gx},{gy})"
                        );
                    }
                }
                assert_eq!(
                    SplitScreenHost::sample_rgb(&img1, 1 * 4 + 2, 1 * 4 + 2),
                    [0, 255, 255],
                    "re-cleared scratch corner must accept farther CYAN"
                );
                assert_eq!(
                    SplitScreenHost::sample_rgb(&img1, 8 * 4 + 2, 4 * 4 + 2),
                    [255, 0, 0],
                    "untouched exterior must keep near RED depth and reject CYAN"
                );

                // Frame 2: next-frame sub-full Z clear must STILL succeed at 4x
                // (proving frame 1's packed fill over [0..4, 0..3) did not falsely
                // taint the bottom border row y = H - 1).
                let mut f2 = Vec::new();
                f2.extend(set_scissor(0, 0, W, H));
                f2.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                f2.extend(fill_rect_cmd(Z_ADDR, 0xfffc, main_z));
                f2.extend(solid_depth(YELLOW));
                f2.extend(depth_rect_triangles(whole, 0x2000));
                host.submit(f2);
                let img2 = host.present_4x().unwrap_or_else(|e| {
                    panic!("msaa={msaa:?} frame 2 after packed fill dropped 4x: {e:?}")
                });
                assert_eq!(SplitScreenHost::sample_rgb(&img2, 8 * 4 + 2, 4 * 4 + 2), [255, 255, 0]);
                assert_eq!(
                    SplitScreenHost::sample_rgb(&img2, 8 * 4 + 2, (H - 1) * 4 + 2),
                    [255, 255, 0]
                );

                // Frame 3 (fail-closed negative test): drawing with depth test INTO
                // the un-recleared scratch corner MUST fail closed (`UnsupportedTask`).
                let mut f3 = Vec::new();
                f3.extend(set_scissor(0, 0, W, H));
                f3.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                f3.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
                f3.extend(draw_color_over_z(scratch, BLUE));
                f3.extend(solid_depth(RED));
                f3.extend(depth_rect_triangles(scratch, 0x2000));
                host.submit(f3);
                assert_eq!(
                    host.present_4x(),
                    Err(PresentationGeometryUnavailable::UnsupportedTask),
                    "msaa={msaa:?} depth draw into un-recleared Z scratch must fail closed"
                );
            }
        }

        #[test]
        fn host_4x_aliased_depth_write_invalidates_overlapping_depth_lineage() {
            const OFFSCREEN_FB: u32 = 0x5000;
            const ALIASED_Z_ADDR: u32 = Z_ADDR + W * 2;
            const DISJOINT_Z_ADDR: u32 = 0x6000;
            let whole = Rect { x0: 0, y0: 0, x1: W, y1: H };
            let patch = Rect { x0: 1, y0: 0, x1: 4, y1: 1 };
            let guest_rgb = |memory: &[u8], gx: u32, gy: u32| -> [u8; 3] {
                let off = (FB_ADDR + (gy * W + gx) * 2) as usize;
                let half = u16::from_be_bytes([memory[off], memory[off + 1]]);
                let rgba = fn64_render::presented_rgba5551_to_rgba8888(half);
                [rgba[0], rgba[1], rgba[2]]
            };
            let draw_on_target =
                |fb: u32, z: Option<u32>, color: u32, rect: Rect, z_raw: i32| -> Vec<u32> {
                    let mut v = Vec::new();
                    if let Some(z_addr) = z {
                        v.extend([w(0x3e, 0), z_addr]);
                    }
                    v.extend([w(0x3f, (2 << 19) | (W - 1)), fb]);
                    v.extend([w(0x2f, 0), if z.is_some() { Z_CMP_UPD } else { 0 }]);
                    v.extend([w(0x3c, 0x00ff_ffff), 0xfffd_f6db]);
                    v.extend([w(0x3a, 0), color]);
                    v.extend(depth_rect_triangles(rect, z_raw));
                    v
                };

            for msaa in [PresentationMsaa::Off, PresentationMsaa::X4] {
                // Case 1 (normal offscreen color bank): aliased SetZImage(0x3020)
                // writes near depth (0x2000) into rows 1..8 of Z_ADDR (0x3000).
                // Subsequent SetZImage(0x3000) farther RED (0x6000) is rejected
                // on guest hardware (pixel (8,4) stays black [0,0,0]), so 4x MUST
                // fail closed instead of replaying stale 0x3000 depth.
                {
                    let mut host = SplitScreenHost::new();
                    host.backend.presentation_geometry_control().set_msaa(msaa);
                    let mut cmds = Vec::new();
                    cmds.extend(set_scissor(0, 0, W, H));
                    cmds.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                    cmds.extend(fill_rect_cmd(OFFSCREEN_FB, 0x0001, whole));
                    cmds.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
                    cmds.extend(fill_rect_word_cmd(Z_ADDR, 0x0000_0001, patch));
                    cmds.extend(fill_rect_cmd(Z_ADDR, 0xfffc, patch));
                    cmds.extend(draw_on_target(
                        OFFSCREEN_FB,
                        Some(ALIASED_Z_ADDR),
                        BLUE,
                        whole,
                        0x2000,
                    ));
                    cmds.extend(solid_depth(RED));
                    cmds.extend(depth_rect_triangles(whole, 0x6000));
                    host.submit(cmds);

                    assert_eq!(
                        guest_rgb(&host.memory, 8, 4),
                        [0, 0, 0],
                        "guest hardware must reject farther 0x6000 RED at (8,4) after aliased 0x2000 Z write"
                    );
                    let res = host.present_4x();
                    assert_eq!(
                        res.as_ref()
                            .map(|img| SplitScreenHost::sample_rgb(img, 8 * 4 + 2, 4 * 4 + 2)),
                        Err(&PresentationGeometryUnavailable::UnsupportedTask),
                        "msaa={msaa:?} normal-bank aliased depth write must invalidate overlapping 0x3000 lineage"
                    );
                }

                // Case 2 (lost offscreen color bank -> `record_lost_target_depth_draw` path):
                // OFFSCREEN_FB is never cleared, so a depthless partial draw marks it lost
                // (`NoGuestBytes`); the aliased depth write then runs through the lost-target
                // depth path and must still invalidate overlapping Z_ADDR (0x3000).
                {
                    let mut host = SplitScreenHost::new();
                    host.backend.presentation_geometry_control().set_msaa(msaa);
                    let mut cmds = Vec::new();
                    cmds.extend(set_scissor(0, 0, W, H));
                    cmds.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                    cmds.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
                    cmds.extend(fill_rect_word_cmd(Z_ADDR, 0x0000_0001, patch));
                    cmds.extend(fill_rect_cmd(Z_ADDR, 0xfffc, patch));
                    cmds.extend(draw_on_target(
                        OFFSCREEN_FB,
                        None,
                        GREEN,
                        Rect { x0: 0, y0: 0, x1: 4, y1: 4 },
                        0,
                    ));
                    cmds.extend(draw_on_target(
                        OFFSCREEN_FB,
                        Some(ALIASED_Z_ADDR),
                        BLUE,
                        whole,
                        0x2000,
                    ));
                    cmds.extend(solid_depth(RED));
                    cmds.extend(depth_rect_triangles(whole, 0x6000));
                    host.submit(cmds);

                    assert_eq!(
                        guest_rgb(&host.memory, 8, 4),
                        [0, 0, 0],
                        "guest hardware must reject farther 0x6000 RED at (8,4) on lost-bank aliased Z write"
                    );
                    let res = host.present_4x();
                    assert_eq!(
                        res.as_ref()
                            .map(|img| SplitScreenHost::sample_rgb(img, 8 * 4 + 2, 4 * 4 + 2)),
                        Err(&PresentationGeometryUnavailable::UnsupportedTask),
                        "msaa={msaa:?} lost-bank aliased depth write must invalidate overlapping 0x3000 lineage"
                    );
                }

                // Case 3 (disjoint Z buffer control): depth write to a non-overlapping
                // Z buffer (0x6000) must preserve Z_ADDR (0x3000) at 4x HD.
                {
                    let mut host = SplitScreenHost::new();
                    host.backend.presentation_geometry_control().set_msaa(msaa);
                    let mut cmds = Vec::new();
                    cmds.extend(set_scissor(0, 0, W, H));
                    cmds.extend(fill_rect_cmd(FB_ADDR, 0x0001, whole));
                    cmds.extend(fill_rect_cmd(OFFSCREEN_FB, 0x0001, whole));
                    cmds.extend(fill_rect_cmd(Z_ADDR, 0xfffc, whole));
                    cmds.extend(fill_rect_cmd(DISJOINT_Z_ADDR, 0xfffc, whole));
                    cmds.extend(fill_rect_word_cmd(Z_ADDR, 0x0000_0001, patch));
                    cmds.extend(fill_rect_cmd(Z_ADDR, 0xfffc, patch));
                    cmds.extend(draw_on_target(
                        OFFSCREEN_FB,
                        Some(DISJOINT_Z_ADDR),
                        BLUE,
                        whole,
                        0x2000,
                    ));
                    cmds.extend(solid_depth(RED));
                    cmds.extend(depth_rect_triangles(whole, 0x6000));
                    host.submit(cmds);

                    assert_eq!(guest_rgb(&host.memory, 8, 4), [255, 0, 0]);
                    let img = host.present_4x().unwrap_or_else(|e| {
                        panic!("msaa={msaa:?} disjoint Z buffer write must preserve 4x HD: {e:?}")
                    });
                    assert_eq!(
                        SplitScreenHost::sample_rgb(&img, 8 * 4 + 2, 4 * 4 + 2),
                        [255, 0, 0]
                    );
                }
            }
        }
    }

    fn decode_words_for_plan(
        words: Vec<u32>,
        layout: fn64_render_ir::PhysicalMemoryLayout,
        state: &RdpState,
    ) -> crate::raw_dpc::PlanningDecodedRawDpc {
        let end = 0x4000 + u32::try_from(words.len() * 4).unwrap();
        let sub =
            fn64_render::OwnedRawDpcSubmission::from_rdram_words(0x4000, end, words).unwrap();
        let cap = fn64_render::OwnedRawDpcCapture::new(
            sub.clone(),
            layout,
            1,
            fn64_render_ir::TemporalBoundary::new(1, fn64_render_ir::DpInterruptState::Clear),
        );
        let seed = crate::production::plan::planning_seed_journal(&sub, layout).unwrap();
        let decoded_ticket =
            crate::production::plan::finalize_capture_with_zero_reads(&cap, seed).unwrap();
        let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
            .unwrap()
            .into_roles();
        let ticket = queue.submit(decoded_ticket).unwrap();
        crate::raw_dpc::decode_raw_dpc_for_planning(ticket, state).unwrap()
    }

    #[test]
    fn skipped_empty_bounds_triangle_preserves_draw_indices_and_tiles() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        let w = |opcode: u8, low: u32| (u32::from(opcode) << 24) | (low & 0x00ff_ffff);
        let tri_words = |tile: u32, x0: i32, x1: i32| -> Vec<u32> {
            let edges = crate::wire_words::EdgeWords {
                lft: true,
                tile,
                yl: crate::wire_words::line(8),
                ym: crate::wire_words::line(0),
                yh: crate::wire_words::line(0),
                xh: crate::wire_words::px(x0),
                xm: crate::wire_words::px(x1),
                xl: crate::wire_words::px(x1),
                ..crate::wire_words::EdgeWords::zeroed()
            };
            edges.words(0, 0x08).to_vec()
        };
        let mut words = Vec::new();
        // SetColorImage 16px RGBA16 at 0x1000, SetZImage 0x3000, SetScissor [0..10, 0..8)
        words.extend([w(0x3f, (2 << 19) | (EXTENT.0 - 1)), 0x1000]);
        words.extend([w(0x3e, 0), 0x3000]);
        words.extend([w(0x2d, 0), ((10u32 << 2) << 12) | (EXTENT.1 << 2)]);
        words.extend([w(0x2f, 0), 0x30]);
        // Tri 0: visible [0..4), tile 1
        words.extend(tri_words(1, 0, 4));
        // Tri 1: completely off-scissor [12..16), tile 2 (must be skipped without corrupting Tri 2)
        words.extend(tri_words(2, 12, 16));
        // Tri 2: visible [4..8), tile 3
        words.extend(tri_words(3, 4, 8));

        let state = RdpState::default();
        let decoded = decode_words_for_plan(words, layout, &state);
        let plan = MemberPlan::from_decode(&decoded, &state, layout, 1, |_| EXTENT.1);

        assert_eq!(plan.triangles(), 3);
        let draw_steps: Vec<(usize, Vec<u8>)> = plan
            .steps
            .iter()
            .filter_map(|step| match &step.kind {
                StepKind::Draw { first, tiles } => {
                    Some((*first, tiles.iter().map(|t| t.base).collect()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            draw_steps,
            vec![(0, vec![1]), (2, vec![3])],
            "skipped empty-bounds triangle must break draw merging and preserve exact indices"
        );
        let tiles = plan.tiles();
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles[0].as_ref().map(|t| t.base), Some(1));
        assert!(tiles[1].is_none());
        assert_eq!(tiles[2].as_ref().map(|t| t.base), Some(3));

        // Direct push_draw guard: non-contiguous `first` never merges even if `same_scissor == true`.
        let key = image(0x1000);
        let mut direct = MemberPlan {
            stamp: 1,
            steps: Vec::new(),
            triangles: 3,
            raw_triangles: Vec::new(),
            written_rects: Vec::new(),
            backgrounds: Vec::new(),
        };
        let t1 = Arc::new(DrawTiles {
            table: [TileBindingParams::unbound(); 8],
            base: 1,
            max_level: 0,
        });
        let t3 = Arc::new(DrawTiles {
            table: [TileBindingParams::unbound(); 8],
            base: 3,
            max_level: 0,
        });
        let r = Rect { x0: 0, y0: 0, x1: 4, y1: 4 };
        direct.push_draw(key, None, r, true, 0, vec![Arc::clone(&t1)]);
        direct.push_draw(key, None, r, true, 2, vec![Arc::clone(&t3)]);
        assert_eq!(direct.steps.len(), 2);
        assert_eq!(direct.tiles()[0].as_ref().map(|t| t.base), Some(1));
        assert!(direct.tiles()[1].is_none());
        assert_eq!(direct.tiles()[2].as_ref().map(|t| t.base), Some(3));
    }

    #[test]
    fn scattered_non_covering_depth_fills_stay_fast_and_bounded() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        let z_key = ColorTargetKey::try_new(
            layout.address(0x1000).unwrap(),
            crate::ColorTargetExtent::try_new(320, 240).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let whole = Rect::of(z_key);
        let mut histories = Histories::default();
        histories.fill_depth(z_key, whole, FillColor::from_wire(0xfffc_fffc), true);

        let start = std::time::Instant::now();
        // 2,500 scattered non-adjacent 1x1 partial Z fills inside `whole`.
        for i in 0..2_500u32 {
            let x = (i * 2) % 320;
            let y = ((i * 2) / 320) * 2;
            let pixel = Rect {
                x0: x,
                y0: y,
                x1: x + 1,
                y1: y + 1,
            };
            histories.fill_depth(z_key, pixel, FillColor::from_wire(0xfffc_fffc), true);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "2,500 scattered depth fills took {elapsed:?} (must stay O(N) amortized)"
        );
        let lineage = &histories.depth[&0x1000];
        assert!(lineage.count <= MAX_DRAWS);
        assert!(lineage.known.contains_rect(whole));
        assert_eq!(lineage.known.rects, vec![whole]);

        // A full-frame clear still resets immediately back to 1 op (count == 2).
        histories.fill_depth(z_key, whole, FillColor::from_wire(0xfffc_fffc), true);
        assert_eq!(histories.depth[&0x1000].count, 2);
        assert_eq!(histories.depth[&0x1000].ops.len(), 1);
    }

    #[test]
    fn written_rows_preserves_full_scissor_span_for_tight_and_hairline_draws() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        let w = |opcode: u8, low: u32| (u32::from(opcode) << 24) | (low & 0x00ff_ffff);
        // Zero-width hairline triangle at x = 4 spanning y = 2..4, under
        // SetScissor [0..16, 0..8), plus a small visible triangle at y = 2..4.
        let hairline = crate::wire_words::EdgeWords {
            lft: true,
            yl: crate::wire_words::line(4),
            ym: crate::wire_words::line(2),
            yh: crate::wire_words::line(2),
            xh: crate::wire_words::px(4),
            xm: crate::wire_words::px(4),
            xl: crate::wire_words::px(4),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, 0x08);
        let small = crate::wire_words::EdgeWords {
            lft: true,
            yl: crate::wire_words::line(4),
            ym: crate::wire_words::line(2),
            yh: crate::wire_words::line(2),
            xh: crate::wire_words::px(8),
            xm: crate::wire_words::px(12),
            xl: crate::wire_words::px(12),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, 0x08);
        let mut words = Vec::new();
        words.extend([w(0x3f, (2 << 19) | (EXTENT.0 - 1)), 0x1000]);
        words.extend([w(0x3e, 0), 0x3000]);
        words.extend([w(0x2d, 0), ((EXTENT.0 << 2) << 12) | (EXTENT.1 << 2)]);
        words.extend([w(0x2f, 0), 0x30]);
        words.extend(hairline);
        words.extend(small);

        let state = RdpState::default();
        let decoded = decode_words_for_plan(words, layout, &state);
        let plan = MemberPlan::from_decode(&decoded, &state, layout, 1, |_| EXTENT.1);

        let key = image(0x1000);
        // `written_rows` preserves full SetScissor span (0..8) for conservative
        // overlapping-framebuffer invalidation, while `depth_covers` stays
        // tight to the visible triangle's [8..12, 2..4) bounds.
        assert_eq!(plan.written_rows(key), 0..EXTENT.1);
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(
            plan.steps[0].covers,
            Rect {
                x0: 8,
                y0: 2,
                x1: 12,
                y1: 4
            }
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

    #[test]
    fn opaque_texrect_full_overwrite_truncates_prior_frames_and_uses_uniform_seed() {
        let key = image(0x1000);
        let non_uniform_seed: Vec<u8> = (0..(EXTENT.0 * EXTENT.1 * 2))
            .map(|i| (i & 0xff) as u8)
            .collect();
        let mut bank = Bank::new(key, Arc::new(non_uniform_seed));

        let push_rect = |draws: &mut Vec<RetrievedTriangleDraw>,
                         left: i32,
                         top: i32,
                         right: i32,
                         bottom: i32,
                         mode: crate::state::OtherMode,
                         scissor: Option<crate::targets::RdpScissorRect>| {
            for vertices in rectangle_vertices() {
                draws.push(RetrievedTriangleDraw {
                    vertices,
                    source: TriangleSource::TextureRectangle,
                    viewport: Some(RectViewportPixels {
                        left,
                        top,
                        right,
                        bottom,
                    }),
                    other_mode: mode,
                    combine_params: crate::CombineParams::from_wire(0, 0),
                    tile_binding: TileBindingParams::unbound(),
                    blend_color: crate::state::Color4::from_wire(0),
                    env_color: crate::state::Color4::from_wire(0),
                    prim_color: crate::state::PrimColor::from_wire(0, 0),
                    fog_color: crate::state::Color4::from_wire(0),
                    scissor,
                    prim_depth: None,
                    combiner_constants: Default::default(),
                });
            }
        };
        // COPY mode without alpha compare: unconditionally overwrites destination pixels.
        let copy_opaque = crate::state::OtherMode::from_wire(2 << 20, 0);
        // COPY mode with alpha compare: can discard, must NOT count as full overwrite.
        let copy_cutout = crate::state::OtherMode::from_wire(2 << 20, 1);
        // 1-cycle translucent framebuffer blend (`force_blend = 1`, `cycle0_m = Framebuffer`).
        let one_cycle_fb_blend =
            crate::state::OtherMode::from_wire(0, (1 << 14) | (1 << 22));
        // 1-cycle coverage-times-alpha discard (`CVG_X_ALPHA`).
        let one_cycle_cvg_x_alpha = crate::state::OtherMode::from_wire(0, 1 << 12);
        // 1-cycle depth-bearing draw (`Z_CMP | Z_UPD`).
        let one_cycle_depth = crate::state::OtherMode::from_wire(0, (1 << 4) | (1 << 5));

        // Frame 0: push an opaque strip + a cutout sprite touching uncovered
        // pixels (non-full coverage -> no cut, and candidate aborts).
        let mut frame0_draws = Vec::new();
        push_rect(&mut frame0_draws, 0, 0, 8, 8, copy_opaque, None);
        push_rect(&mut frame0_draws, 10, 2, 14, 6, copy_cutout, None);
        let op0 = Op::Draws {
            inputs: Arc::new(DrawInputs::untextured(frame0_draws)),
            first: 0,
            count: 4,
            depth_only: false,
        };
        bank.push(op0.clone());
        bank.note_depth_free_draw(0, &op0, Rect::of(key), Rect::EMPTY);
        assert_eq!(bank.ops.len(), 1);
        assert!(!is_uniform_seed_bytes(key, &bank.seed));

        // Frame 1: two paired-triangle opaque COPY halves cover the entire 16x8
        // target, followed by a cutout sprite on top. Prior frame 0 must be
        // truncated, the non-uniform guest seed replaced with a uniform zero
        // seed, and the completed overwrite tracker cleared.
        let mut frame1_draws = Vec::new();
        push_rect(&mut frame1_draws, 0, 0, 8, 8, copy_opaque, None);
        push_rect(&mut frame1_draws, 8, 0, 16, 8, copy_opaque, None);
        push_rect(&mut frame1_draws, 1, 1, 14, 7, copy_cutout, None);
        let op1 = Op::Draws {
            inputs: Arc::new(DrawInputs::untextured(frame1_draws)),
            first: 0,
            count: 6,
            depth_only: false,
        };
        let op1_idx = bank.ops.len();
        bank.push(op1.clone());
        bank.note_depth_free_draw(op1_idx, &op1, Rect::of(key), Rect::of(key));
        assert_eq!(
            bank.ops.len(),
            1,
            "full-target opaque TextureRectangle overwrite must truncate dead prior frames"
        );
        assert_eq!(bank.count, 6);
        assert!(
            is_uniform_seed_bytes(key, &bank.seed),
            "full-target opaque overwrite must switch bank seed to uniform for folded clear"
        );
        assert!(bank.opaque_overwrite.is_none());

        // When `first == 0` and the seed is already uniform, completing a
        // full-target overwrite still clears the completed tracker.
        let mut uniform_bank = Bank::new(key, Arc::new(vec![0u8; (EXTENT.0 * EXTENT.1 * 2) as usize]));
        let mut full_draws = Vec::new();
        push_rect(&mut full_draws, 0, 0, 16, 8, copy_opaque, None);
        let full_op = Op::Draws {
            inputs: Arc::new(DrawInputs::untextured(full_draws)),
            first: 0,
            count: 2,
            depth_only: false,
        };
        uniform_bank.push(full_op.clone());
        uniform_bank.note_depth_free_draw(0, &full_op, Rect::of(key), Rect::EMPTY);
        assert!(
            uniform_bank.opaque_overwrite.is_none(),
            "completed first == 0 overwrite on an already-uniform seed must clear the tracker"
        );

        // Negative cases: none of these may truncate frame 1's history.
        let fractional_scissor = Some(
            crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 1, 0, 16 * 4, 8 * 4),
        );
        for (label, draws) in [
            ("cutout before overwrite", {
                let mut d = Vec::new();
                push_rect(&mut d, 0, 0, 16, 8, copy_cutout, None);
                push_rect(&mut d, 0, 0, 16, 8, copy_opaque, None);
                d
            }),
            ("fractional quarter-pixel scissor", {
                let mut d = Vec::new();
                push_rect(&mut d, 0, 0, 16, 8, copy_opaque, fractional_scissor);
                d
            }),
            ("depth-bearing draw", {
                let mut d = Vec::new();
                push_rect(&mut d, 0, 0, 16, 8, one_cycle_depth, None);
                d
            }),
            ("framebuffer blend selector", {
                let mut d = Vec::new();
                push_rect(&mut d, 0, 0, 16, 8, one_cycle_fb_blend, None);
                d
            }),
            ("coverage-times-alpha discard", {
                let mut d = Vec::new();
                push_rect(&mut d, 0, 0, 16, 8, one_cycle_cvg_x_alpha, None);
                d
            }),
        ] {
            let mut probe = Bank::new(key, Arc::clone(&bank.seed));
            probe.push(op1.clone());
            let count = draws.len();
            let neg_op = Op::Draws {
                inputs: Arc::new(DrawInputs::untextured(draws)),
                first: 0,
                count,
                depth_only: false,
            };
            let idx = probe.ops.len();
            probe.push(neg_op.clone());
            probe.note_depth_free_draw(idx, &neg_op, Rect::of(key), Rect::of(key));
            assert_eq!(
                probe.ops.len(),
                2,
                "{label} must NOT truncate prior frame history"
            );
        }
    }

    #[test]
    fn depth_region_subtract_rect_handles_corner_hole_edge_and_limit() {
        // Corner scratch patch subtraction and exact re-insertion recovery.
        let full = Rect { x0: 0, y0: 0, x1: 384, y1: 240 };
        let scratch = Rect { x0: 0, y0: 0, x1: 21, y1: 17 };
        let mut r = DepthRegion::single(full);
        assert!(r.subtract_rect(scratch));
        assert!(!r.contains_rect(scratch));
        assert!(!r.contains_rect(Rect { x0: 20, y0: 16, x1: 30, y1: 30 }));
        assert!(r.contains_rect(Rect { x0: 21, y0: 0, x1: 384, y1: 240 }));
        assert!(r.contains_rect(Rect { x0: 0, y0: 17, x1: 384, y1: 240 }));
        assert!(r.insert(scratch));
        assert_eq!(r.rects, vec![full]);

        // Interior hole splits into 4 disjoint strips and compacts cleanly on refill.
        let box_rect = Rect { x0: 0, y0: 0, x1: 16, y1: 8 };
        let hole = Rect { x0: 4, y0: 2, x1: 12, y1: 6 };
        let mut h = DepthRegion::single(box_rect);
        assert!(h.subtract_rect(hole));
        assert!(!h.contains_rect(hole));
        assert!(!h.contains_rect(box_rect));
        assert!(h.contains_rect(Rect { x0: 0, y0: 0, x1: 16, y1: 2 }));
        assert!(h.contains_rect(Rect { x0: 0, y0: 6, x1: 16, y1: 8 }));
        assert!(h.contains_rect(Rect { x0: 0, y0: 0, x1: 4, y1: 8 }));
        assert!(h.contains_rect(Rect { x0: 12, y0: 0, x1: 16, y1: 8 }));
        assert!(h.insert(hole));
        assert_eq!(h.rects, vec![box_rect]);

        // Subtracting the entire region empties `rects`.
        assert!(h.subtract_rect(box_rect));
        assert!(h.rects.is_empty());

        // Pathological fragmentation exceeding `MAX_KNOWN_RECTS` fails closed
        // without leaving a corrupted partial state.
        let mut grid = DepthRegion::single(Rect { x0: 0, y0: 0, x1: 256, y1: 256 });
        let mut overflowed = false;
        for gy in 0..16u32 {
            for gx in 0..16u32 {
                let cell = Rect {
                    x0: gx * 4 + 1,
                    y0: gy * 4 + 1,
                    x1: gx * 4 + 3,
                    y1: gy * 4 + 3,
                };
                if !grid.subtract_rect(cell) {
                    overflowed = true;
                    break;
                }
            }
            if overflowed {
                break;
            }
        }
        assert!(overflowed, "exceeding MAX_KNOWN_RECTS must fail closed");
        assert!(grid.rects.len() <= MAX_KNOWN_RECTS);
    }

    #[test]
    fn zero_depth_border_prunes_comparing_draws_across_many_frames_and_respects_always_or_decal() {
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x20_0000).unwrap();
        let z_key = ColorTargetKey::try_new(
            layout.address(0x1000).unwrap(),
            crate::ColorTargetExtent::try_new(320, 240).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let fb_key = ColorTargetKey::try_new(
            layout.address(0x4_0000).unwrap(),
            crate::ColorTargetExtent::try_new(320, 240).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let whole = Rect::of(z_key);
        let inner = Rect { x0: 0, y0: 0, x1: 319, y1: 239 };

        let mut histories = Histories::default();
        // Zero-initialized guest Z buffer (`0x0000` on outer 1px borders).
        histories.published.insert(
            z_key,
            Published {
                generation: 0,
                bytes: Arc::new(vec![0u8; (320 * 240 * 2) as usize]),
                commit: 0,
            },
        );
        histories.published.insert(
            fb_key,
            Published {
                generation: 0,
                bytes: Arc::new(vec![0u8; (320 * 240 * 2) as usize]),
                commit: 0,
            },
        );
        let dummy_inputs = Arc::new(DrawInputs::untextured(Vec::new()));
        let draw_op = Op::Draws {
            inputs: Arc::clone(&dummy_inputs),
            first: 0,
            count: 30,
            depth_only: false,
        };
        let comparing_step = Step {
            key: fb_key,
            depth: Some(DepthUse {
                address: z_key.address().get(),
                preserves_zero_depth: true,
                updates: true,
            }),
            covers: whole,
            depth_covers: DepthRegion::single(whole),
            kind: StepKind::Draw {
                first: 0,
                tiles: Vec::new(),
            },
        };

        // 2,000 frames (60,000 total draws >> MAX_DRAWS) touching the full
        // 320x240 extent with sub-full [0..319, 0..239) Z clears every frame:
        // depth lineage stays pinned at 3 DepthFills (count == 6) after each clear.
        for frame in 0..2_000u32 {
            histories
                .fill(fb_key, whole, FillColor::from_wire(0x0001_0001), true)
                .unwrap();
            histories.fill_depth(z_key, inner, FillColor::from_wire(0xfffc_fffc), true);
            {
                let lineage = &histories.depth[&z_key.address().get()];
                assert_eq!(
                    lineage.count, 6,
                    "frame {frame} leaked border draws into DepthLineage"
                );
                assert!(lineage.known.contains_rect(whole));
                assert!(lineage
                    .ops
                    .iter()
                    .all(|e| matches!(e.op, Op::DepthFill { .. })));
            }
            histories
                .draw(&comparing_step, draw_op.clone())
                .unwrap_or_else(|e| panic!("frame {frame} failed: {e:?}"));
            // Simulate conservative z_drawn taint across whole after frame 0.
            histories.z_drawn.insert(z_key.address().get(), whole);
        }

        // A draw with `preserves_zero_depth == false` (CompareFunction::Always
        // or Decal with Z_UPD) touching the border MUST drop the border from
        // `zero_depth` so subsequent sub-full clears retain that border write.
        let non_preserving_step = Step {
            key: fb_key,
            depth: Some(DepthUse {
                address: z_key.address().get(),
                preserves_zero_depth: false,
                updates: true,
            }),
            covers: whole,
            depth_covers: DepthRegion::single(whole),
            kind: StepKind::Draw {
                first: 0,
                tiles: Vec::new(),
            },
        };
        histories
            .draw(&non_preserving_step, draw_op.clone())
            .unwrap();
        histories.fill_depth(z_key, inner, FillColor::from_wire(0xfffc_fffc), true);
        let lineage = &histories.depth[&z_key.address().get()];
        assert!(
            lineage.zero_depth.rects.is_empty(),
            "non-zero-preserving depth update must clear zero_depth on touched pixels"
        );
        assert!(
            lineage.ops.iter().any(|e| matches!(e.op, Op::Draws { .. })),
            "non-zero-preserving border draw must be retained across sub-full clear"
        );
    }

    #[test]
    fn color_bank_too_many_draws_preserves_valid_depth_lineage_and_recovers() {
        let mut histories = Histories::default();
        let z_key = image(0x1000);
        let fb_a = image(0x2000);
        let fb_b = image(0x3000);
        let whole = Rect::of(fb_a);
        let bytes = Arc::new(vec![0u8; 256]);
        for key in [z_key, fb_a, fb_b] {
            histories.published.insert(
                key,
                Published {
                    generation: 0,
                    bytes: Arc::clone(&bytes),
                    commit: 0,
                },
            );
        }
        // Seed Z with a valid DepthLineage, and pre-fill fb_a's color bank right
        // up to MAX_DRAWS so one more depth-updating draw overflows ONLY fb_a's
        // color bank while Z's DepthLineage remains far below MAX_DRAWS.
        histories.fill_depth(z_key, whole, FillColor::from_wire(0xfffc_fffc), true);
        let mut bank_a = Bank::new(fb_a, Arc::clone(&bytes));
        bank_a.count = MAX_DRAWS - 1;
        histories.banks.push(bank_a);

        let mut plan = MemberPlan {
            stamp: 1,
            steps: Vec::new(),
            triangles: 4,
            raw_triangles: vec![None; 4],
            written_rects: Vec::new(),
            backgrounds: Vec::new(),
        };
        let t = Arc::new(DrawTiles {
            table: [TileBindingParams::unbound(); 8],
            base: 0,
            max_level: 0,
        });
        // Step 0: overflows fb_a's color bank (+2 > MAX_DRAWS) while updating Z.
        plan.push(
            fb_a,
            Some(DepthUse {
                address: z_key.address().get(),
                preserves_zero_depth: true,
                updates: true,
            }),
            whole,
            StepKind::Draw {
                first: 0,
                tiles: vec![Arc::clone(&t); 2],
            },
        );
        // Step 1: fb_a is now `AlreadyLost`, yet still updates Z.
        plan.push(
            fb_a,
            Some(DepthUse {
                address: z_key.address().get(),
                preserves_zero_depth: true,
                updates: true,
            }),
            whole,
            StepKind::Draw {
                first: 2,
                tiles: vec![Arc::clone(&t); 2],
            },
        );
        // Step 2: sibling target fb_b uses the same Z buffer in the same packet.
        plan.push(
            fb_b,
            Some(DepthUse {
                address: z_key.address().get(),
                preserves_zero_depth: true,
                updates: false,
            }),
            whole,
            StepKind::Shaded(Vec::new()),
        );
        let inputs = Arc::new(DrawInputs::untextured(Vec::new()));
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        let (mut backend, mut session) = crate::production::WgpuBackend::try_new().unwrap();
        let raw_sub = fn64_render::OwnedRawDpcSubmission::from_rdram_words(
            0x1000,
            0x1008,
            vec![0x2700_0000, 0],
        )
        .unwrap();
        let cap = fn64_render::OwnedRawDpcCapture::new(
            raw_sub,
            layout,
            1,
            fn64_render_ir::TemporalBoundary::new(1, fn64_render_ir::DpInterruptState::Clear),
        );
        let planned = fn64_render::RawDpcBackend::plan_raw_dpc(
            &mut backend,
            session.plan_request(cap),
        )
        .unwrap();
        let submission = session
            .finalize_and_submit(
                planned,
                fn64_render_ir::DeferredGuestReadCapture::new(Vec::new()),
            )
            .unwrap()
            .submission();

        let res = histories.commit(
            &submission,
            Some((&plan, &inputs)),
            vec![
                (fb_a, 1, 1, Arc::clone(&bytes)),
                (fb_b, 1, 1, Arc::clone(&bytes)),
            ],
        );
        assert_eq!(res, Err(Some(Loss::TooManyDraws)));
        // fb_a dropped cleanly, fb_b succeeded, and Z's DepthLineage survived
        // with both depth-updating steps intact (never wedging in UnknownDepth).
        assert!(!histories.banks.iter().any(|b| b.key == fb_a));
        assert!(histories.banks.iter().any(|b| b.key == fb_b));
        let lineage = histories
            .depth
            .get(&z_key.address().get())
            .expect("color-bank TooManyDraws must preserve valid DepthLineage");
        assert!(lineage.known.contains_rect(whole));
        assert_eq!(lineage.count, 2 + 2 + 2);
    }

    #[test]
    fn aliased_depth_writes_invalidate_overlapping_lineages_and_preserve_disjoint() {
        let fb = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalAddress::try_new(0x1000).unwrap(),
            crate::ColorTargetExtent::try_new(16, 8).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let z_addr = 0x3000u32;
        let z_key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalAddress::try_new(z_addr).unwrap(),
            crate::ColorTargetExtent::try_new(16, 8).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let whole = Rect::of(z_key);
        let dummy_op = || Op::Draws {
            inputs: Arc::new(DrawInputs::untextured(Vec::new())),
            first: 0,
            count: 2,
            depth_only: false,
        };
        let seed_histories = || {
            let mut h = Histories::default();
            let far_bytes = Arc::new(vec![0xffu8; 256]);
            h.published.insert(
                fb,
                Published {
                    generation: 1,
                    bytes: Arc::clone(&far_bytes),
                    commit: 1,
                },
            );
            h.published.insert(
                z_key,
                Published {
                    generation: 1,
                    bytes: far_bytes,
                    commit: 1,
                },
            );
            h.fill_depth(z_key, whole, FillColor::from_wire(0xfffc_fffc), false);
            assert!(h.depth.contains_key(&z_addr));
            h
        };
        let make_step = |depth_addr: u32, updates: bool, covers: Rect| Step {
            key: fb,
            depth: Some(DepthUse {
                address: depth_addr,
                preserves_zero_depth: true,
                updates,
            }),
            covers,
            depth_covers: DepthRegion::single(covers),
            kind: StepKind::Shaded(Vec::new()),
        };

        // 1. Adjacent non-overlapping Z writes (one row before, immediately after)
        //    and compare-only aliased reads (`updates: false`) keep `z_addr` intact.
        let mut h = seed_histories();
        let _ = h.draw(&make_step(z_addr - 32, true, Rect { x0: 0, y0: 0, x1: 16, y1: 1 }), dummy_op());
        let _ = h.draw(&make_step(z_addr + 256, true, whole), dummy_op());
        let _ = h.draw(&make_step(z_addr + 32, false, whole), dummy_op());
        assert!(h.depth.contains_key(&z_addr));
        assert!(!h.z_drawn.contains_key(&z_addr));

        // 2. Direct `draw` with aliased Z write overlapping `z_addr` removes `z_addr`
        //    and taints `z_drawn[z_addr]` (both positive and negative base offsets).
        for (alias_addr, covers) in [
            (z_addr + 32, Rect { x0: 0, y0: 0, x1: 16, y1: 2 }),
            (z_addr - 32, Rect { x0: 0, y0: 0, x1: 16, y1: 2 }),
        ] {
            let mut h = seed_histories();
            assert_eq!(
                h.draw(&make_step(alias_addr, true, covers), dummy_op()),
                Err(Loss::UnknownDepth)
            );
            assert!(!h.depth.contains_key(&z_addr));
            assert_eq!(h.z_drawn.get(&z_addr), Some(&whole));
        }

        // 3. `record_lost_target_depth_draw` with aliased Z write invalidates `z_addr`
        //    while exact-address `z_addr` preserves and records into `z_addr`.
        let mut h = seed_histories();
        assert!(h.record_lost_target_depth_draw(
            &make_step(z_addr, true, whole),
            dummy_op().depth_only()
        ));
        assert!(h.depth.contains_key(&z_addr));
        assert!(!h.record_lost_target_depth_draw(
            &make_step(z_addr + 32, true, Rect { x0: 0, y0: 0, x1: 16, y1: 1 }),
            dummy_op().depth_only(),
        ));
        assert!(!h.depth.contains_key(&z_addr));
        assert_eq!(h.z_drawn.get(&z_addr), Some(&whole));

        // 4. `commit` with `StepKind::Unsupported` + `depth.updates == true` at an
        //    aliased Z address invalidates `z_addr`, taints `z_drawn[z_addr]`, and
        //    blocks same-packet `allow_published_border` on a subsequent sub-full clear.
        let mut h = seed_histories();
        let mut plan = MemberPlan {
            stamp: 1,
            steps: Vec::new(),
            triangles: 0,
            raw_triangles: Vec::new(),
            written_rects: Vec::new(),
            backgrounds: Vec::new(),
        };
        plan.push(
            fb,
            Some(DepthUse {
                address: z_addr + 32,
                preserves_zero_depth: true,
                updates: true,
            }),
            Rect { x0: 0, y0: 0, x1: 16, y1: 1 },
            StepKind::Unsupported,
        );
        // Subsequent sub-full Z clear in the same packet must NOT resurrect the
        // untrusted border from `published[z_key]`.
        let inner = Rect { x0: 1, y0: 1, x1: 15, y1: 7 };
        plan.push(
            z_key,
            None,
            inner,
            StepKind::Fill {
                rect: inner,
                color: FillColor::from_wire(0xfffc_fffc),
            },
        );
        let inputs = Arc::new(DrawInputs::untextured(Vec::new()));
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        let (mut backend, mut session) = crate::production::WgpuBackend::try_new().unwrap();
        let raw_sub = fn64_render::OwnedRawDpcSubmission::from_rdram_words(
            0x1000,
            0x1008,
            vec![0x2700_0000, 0],
        )
        .unwrap();
        let cap = fn64_render::OwnedRawDpcCapture::new(
            raw_sub,
            layout,
            1,
            fn64_render_ir::TemporalBoundary::new(1, fn64_render_ir::DpInterruptState::Clear),
        );
        let planned = fn64_render::RawDpcBackend::plan_raw_dpc(
            &mut backend,
            session.plan_request(cap),
        )
        .unwrap();
        let submission = session
            .finalize_and_submit(
                planned,
                fn64_render_ir::DeferredGuestReadCapture::new(Vec::new()),
            )
            .unwrap()
            .submission();
        let bytes = Arc::new(vec![0xffu8; 256]);
        let res = h.commit(
            &submission,
            Some((&plan, &inputs)),
            vec![(fb, 2, 1, Arc::clone(&bytes)), (z_key, 2, 1, Arc::clone(&bytes))],
        );
        assert_eq!(res, Err(Some(Loss::UnsupportedDraw)));
        assert_eq!(h.z_drawn.get(&z_addr), Some(&whole));
        let lineage = h
            .depth
            .get(&z_addr)
            .expect("inner clear seeded inner known rect");
        assert!(lineage.known.contains_rect(inner));
        assert!(
            !lineage.known.contains_rect(whole),
            "aliased unsupported depth write must block border seeding on subsequent sub-full clear"
        );
    }

    #[test]
    fn unpresented_multi_commit_bank_prunes_proven_overwrites_and_fails_closed_otherwise() {
        let mut histories = Histories::default();
        let z_key = image(0x1000);
        let fb = image(0x2000);
        let whole = Rect::of(fb);
        let inner = Rect {
            x0: 0,
            y0: 0,
            x1: whole.x1,
            y1: whole.y1 - 1,
        };
        let top_half = Rect {
            x0: 0,
            y0: 0,
            x1: whole.x1,
            y1: inner.y1 / 2,
        };
        let bot_half = Rect {
            x0: 0,
            y0: inner.y1 / 2,
            x1: whole.x1,
            y1: inner.y1,
        };
        let bytes = Arc::new(vec![0u8; 256]);
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x10_0000).unwrap();
        let (mut backend, mut session) = crate::production::WgpuBackend::try_new().unwrap();
        let raw_sub = fn64_render::OwnedRawDpcSubmission::from_rdram_words(
            0x1000,
            0x1008,
            vec![0x2700_0000, 0],
        )
        .unwrap();
        let cap = fn64_render::OwnedRawDpcCapture::new(
            raw_sub,
            layout,
            1,
            fn64_render_ir::TemporalBoundary::new(1, fn64_render_ir::DpInterruptState::Clear),
        );
        let planned = fn64_render::RawDpcBackend::plan_raw_dpc(
            &mut backend,
            session.plan_request(cap),
        )
        .unwrap();
        let submission = session
            .finalize_and_submit(
                planned,
                fn64_render_ir::DeferredGuestReadCapture::new(Vec::new()),
            )
            .unwrap()
            .submission();

        let t = Arc::new(DrawTiles {
            table: [TileBindingParams::unbound(); 8],
            base: 0,
            max_level: 0,
        });
        let inputs = Arc::new(DrawInputs::untextured(Vec::new()));

        for key in [z_key, fb] {
            histories.published.insert(
                key,
                Published {
                    generation: 0,
                    bytes: Arc::clone(&bytes),
                    commit: 0,
                },
            );
        }

        // 1. Multi-strip opaque overwrite of `prior_touched` (`inner`, strictly
        //    smaller than `whole`) across 14 unpresented commits x 2,000 draws
        //    prunes prior ops cleanly with zero loss of 4x fidelity or depth.
        for frame in 1u64..=14 {
            let mut plan = MemberPlan {
                stamp: frame,
                steps: Vec::new(),
                triangles: 2_000,
                raw_triangles: vec![None; 2_000],
                written_rects: Vec::new(),
                backgrounds: Vec::new(),
            };
            plan.push(
                z_key,
                None,
                whole,
                StepKind::Fill {
                    rect: whole,
                    color: FillColor::from_wire(0xfffc_fffc),
                },
            );
            plan.push(
                fb,
                None,
                top_half,
                StepKind::Fill {
                    rect: top_half,
                    color: FillColor::from_wire(0x0001_0001),
                },
            );
            plan.push(
                fb,
                None,
                bot_half,
                StepKind::Fill {
                    rect: bot_half,
                    color: FillColor::from_wire(0x0001_0001),
                },
            );
            plan.push(
                fb,
                Some(DepthUse {
                    address: z_key.address().get(),
                    preserves_zero_depth: true,
                    updates: true,
                }),
                inner,
                StepKind::Draw {
                    first: 0,
                    tiles: vec![Arc::clone(&t); 2_000],
                },
            );
            let res = histories.commit(
                &submission,
                Some((&plan, &inputs)),
                vec![
                    (z_key, frame, 1, Arc::clone(&bytes)),
                    (fb, frame, 1, Arc::clone(&bytes)),
                ],
            );
            assert_eq!(
                res,
                Ok(()),
                "proven opaque overwrite of prior_touched must prune cleanly on frame {frame}"
            );
        }
        let bank = histories
            .banks
            .iter()
            .find(|b| b.key == fb)
            .expect("color bank must stay alive after proven opaque overwrite");
        assert!(bank.count <= MAX_DRAWS);
        assert!(bank.count >= 2_004);

        // 2. Without proven overwrite (unpresented partial writes + fresh Z clear),
        //    persistent 4x color MUST NOT be silently cut while fitting inside
        //    MAX_DRAWS, and once a fresh-Z-clear frame actually hits MAX_DRAWS
        //    overflow it prunes cleanly at commit_boundary instead of dropping to
        //    1x SD, while inherited-depth overflow MUST still fail closed!
        let mut gen = 14u64;
        for _ in 0..12 {
            gen += 1;
            let mut plan = MemberPlan {
                stamp: gen,
                steps: Vec::new(),
                triangles: 2_000,
                raw_triangles: vec![None; 2_000],
                written_rects: Vec::new(),
                backgrounds: Vec::new(),
            };
            plan.push(
                z_key,
                None,
                whole,
                StepKind::Fill {
                    rect: whole,
                    color: FillColor::from_wire(0xfffc_fffc),
                },
            );
            plan.push(
                fb,
                Some(DepthUse {
                    address: z_key.address().get(),
                    preserves_zero_depth: true,
                    updates: true,
                }),
                top_half,
                StepKind::Draw {
                    first: 0,
                    tiles: vec![Arc::clone(&t); 2_000],
                },
            );
            let res = histories.commit(
                &submission,
                Some((&plan, &inputs)),
                vec![
                    (z_key, gen, 1, Arc::clone(&bytes)),
                    (fb, gen, 1, Arc::clone(&bytes)),
                ],
            );
            assert_eq!(
                res,
                Ok(()),
                "fresh-Z-clear unpresented overflow must prune safely at commit_boundary"
            );
        }

        // 3. Inherited-depth overflow (no fresh Z clear in the overflowing commit)
        //    MUST disarm commit_boundary and fail closed with `Loss::TooManyDraws`!
        let mut hit_inherited_overflow = false;
        for _ in 0..12 {
            gen += 1;
            let mut plan = MemberPlan {
                stamp: gen,
                steps: Vec::new(),
                triangles: 2_000,
                raw_triangles: vec![None; 2_000],
                written_rects: Vec::new(),
                backgrounds: Vec::new(),
            };
            plan.push(
                fb,
                Some(DepthUse {
                    address: z_key.address().get(),
                    preserves_zero_depth: true,
                    updates: false,
                }),
                top_half,
                StepKind::Draw {
                    first: 0,
                    tiles: vec![Arc::clone(&t); 2_000],
                },
            );
            let res = histories.commit(
                &submission,
                Some((&plan, &inputs)),
                vec![(fb, gen, 1, Arc::clone(&bytes))],
            );
            if res == Err(Some(Loss::TooManyDraws)) {
                hit_inherited_overflow = true;
                break;
            }
            assert_eq!(res, Ok(()));
        }
        assert!(
            hit_inherited_overflow,
            "inherited-depth overflow without fresh Z clear must fail closed with TooManyDraws"
        );
    }
}
