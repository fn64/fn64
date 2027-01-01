//! Lower a replayed history to host-resolution draws.

use super::replay::{DrawTiles, Op, Rect};
use super::{DrawInputs, PresentationFidelity, PresentationGeometryPrecision};
use crate::blend::BlendModeState;
use crate::combiner::{AlphaInput, AlphaInputSlot, ColorInput, ColorInputSlot};
use crate::interpolation::pose::ProjectedVertex;
use crate::interpolation::scene::LocalVertex;
use crate::state::{
    AlphaCompare, Color4, CoverageDestination, CycleType, PrimColor, TextureFilter,
};
use crate::targets::{
    HostDepthCompare, HostDrawState, HostReplay, RasterVertex, ResolvedFragmentBlendParams,
    TriangleFixture, TriangleRasterParams, EMPTY_EXTRA_TRIANGLES, HOST_WORDS,
};
use crate::tmem::TileBindingParams;
use crate::{
    CombineParams, PresentationSpriteFilter, RetrievedTriangleDraw, TmemGpuProjection,
    TriangleTargetExtent,
};
use fn64_render::{RectViewportPixels, TriangleSource};

pub(super) const BLANK_TMEM: TmemGpuProjection = TmemGpuProjection {
    bytes: [0; fn64_render_ir::TMEM_BYTES as usize],
    validity_words: [0; crate::tmem::TMEM_VALIDITY_WORDS],
};

// `presentation_host_fragment.wgsl`'s flag word.
const TWO_CYCLE: u32 = 1;
const COPY: u32 = 1 << 1;
const LOD_TILES: u32 = 1 << 2;
const TEXEL0: u32 = 1 << 3;
const TEXEL1: u32 = 1 << 4;
const FORCE_BLEND: u32 = 1 << 5;
const ALPHA_COMPARE: u32 = 1 << 6;
const ALPHA_NOISE: u32 = 1 << 7;
const SOLID: u32 = 1 << 8;
const KEEP_COLOR: u32 = 1 << 9;
const COVERAGE_TIMES_ALPHA: u32 = 1 << 10;
const ALPHA_IS_COVERAGE: u32 = 1 << 11;
const ANTIALIAS: u32 = 1 << 12;
const LOD: u32 = 1 << 13;
const DETAIL: u32 = 1 << 14;
const FULL_COLOR_PRECISION: u32 = 1 << 15;

const TILE_TABLE: usize = 16;
const TILE_WORDS: usize = 20;

struct Raster {
    guest: TriangleTargetExtent,
    scale: u32,
    sprite_filter: PresentationSpriteFilter,
    fidelity: PresentationFidelity,
    max_anisotropy: u16,
}

/// Shared typed conversion from an `f64`-reprojected 3D [`ProjectedVertex`] +
/// frozen [`LocalVertex`] into a [`RasterVertex`] at the `host_draw.rs`
/// boundary (§2.3).
///
/// Preserves exact unquantized `screen_x`/`screen_y` (never snaps to the Q16.16
/// quarter-pixel grid), `raw_dpc` depth normalization (`screen_z / 32768.0`),
/// triangle-normalized positive projective `w / w_min`, S10.5 `uv`, and RGBA
/// color (with optional flat-shade provoking color override).
pub(super) fn projected_vertex_to_raster_vertex(
    pv: &ProjectedVertex,
    local: &LocalVertex,
    texture_scale: [f32; 2],
    flat_rgba: Option<[f32; 4]>,
    w_min: f64,
) -> Option<RasterVertex> {
    if !pv.screen_x.is_finite()
        || !pv.screen_y.is_finite()
        || !pv.screen_z.is_finite()
        || !pv.inv_w.is_finite()
        || pv.inv_w <= 0.0
        || !w_min.is_finite()
        || w_min <= 0.0
    {
        return None;
    }
    let w_abs = 1.0 / pv.inv_w;
    let w_norm = w_abs / w_min;
    if !w_norm.is_finite() || w_norm <= 0.0 {
        return None;
    }
    let z = (pv.screen_z.clamp(0.0, 32767.0) / 32768.0) as f32;
    let color = flat_rgba.unwrap_or_else(|| {
        [
            f32::from(local.rgba_or_normal[0]) / 255.0,
            f32::from(local.rgba_or_normal[1]) / 255.0,
            f32::from(local.rgba_or_normal[2]) / 255.0,
            f32::from(local.rgba_or_normal[3]) / 255.0,
        ]
    });
    let uv = [
        f32::from(local.st[0]) * texture_scale[0],
        f32::from(local.st[1]) * texture_scale[1],
    ];
    let rv = RasterVertex {
        position: [pv.screen_x as f32, pv.screen_y as f32, z, w_norm as f32],
        uv,
        color,
    };
    if rv
        .position
        .iter()
        .chain(&rv.uv)
        .chain(&rv.color)
        .any(|v| !v.is_finite())
    {
        return None;
    }
    Some(rv)
}

/// Append one solid color or depth-only rectangle to `out`, sharing exact
/// `Raster::solid` conventions for HLE clear/HUD and HUD coverage mask passes.
pub(crate) fn append_solid_rect(
    out: &mut HostReplay,
    guest: TriangleTargetExtent,
    scale: u32,
    rect: Rect,
    rgba: [u8; 4],
    depth: Option<f32>,
) {
    let raster = Raster {
        guest,
        scale,
        sprite_filter: PresentationSpriteFilter::Off,
        fidelity: PresentationFidelity::default(),
        max_anisotropy: 1,
    };
    raster.solid(out, rect, rgba, depth);
}

/// Append one alternating even/odd guest-column RGBA16 packed fill to `out`.
pub(crate) fn append_packed_fill(
    out: &mut HostReplay,
    guest: TriangleTargetExtent,
    scale: u32,
    rect: Rect,
    even_rgba16: u16,
    odd_rgba16: u16,
) {
    let raster = Raster {
        guest,
        scale,
        sprite_filter: PresentationSpriteFilter::Off,
        fidelity: PresentationFidelity::default(),
        max_anisotropy: 1,
    };
    raster.packed_fill(out, rect, even_rgba16, odd_rgba16);
}

/// Append one triangle draw to `out`, optionally substituting validated 3D
/// interpolated [`RasterVertex`]es while reusing exact `HostReplay` draw state,
/// combiner, blender, depth, scissor, tile, and TMEM infrastructure (§2.3).
#[allow(clippy::too_many_arguments)]
pub(crate) fn append_triangle_draw(
    out: &mut HostReplay,
    guest: TriangleTargetExtent,
    scale: u32,
    sprite_filter: PresentationSpriteFilter,
    fidelity: PresentationFidelity,
    max_anisotropy: u16,
    draw: &RetrievedTriangleDraw,
    tmem: TmemGpuProjection,
    tiles: Option<&DrawTiles>,
    vertices_override: Option<[RasterVertex; 3]>,
    solid_mask_rgba: Option<[u8; 4]>,
) {
    let raster = Raster {
        guest,
        scale,
        sprite_filter,
        fidelity,
        max_anisotropy,
    };
    raster.draw_single(
        out,
        draw,
        None,
        tmem,
        tiles,
        false,
        vertices_override,
        solid_mask_rgba,
    );
}

pub(super) fn collect(
    ops: &[Op],
    guest: TriangleTargetExtent,
    scale: u32,
    sprite_filter: PresentationSpriteFilter,
    fidelity: PresentationFidelity,
    max_anisotropy: u16,
) -> HostReplay {
    let raster = Raster {
        guest,
        scale,
        sprite_filter,
        fidelity,
        max_anisotropy,
    };
    let mut out = HostReplay::default();
    for op in ops {
        match op {
            Op::Draws {
                inputs,
                first,
                count,
                depth_only,
            } => {
                for index in *first..*first + *count {
                    raster.draw(&mut out, inputs, index, *depth_only);
                }
            }
            Op::Fill { rect, rgba } => raster.solid(&mut out, *rect, *rgba, None),
            Op::PackedFill {
                rect,
                even_rgba16,
                odd_rgba16,
            } => raster.packed_fill(&mut out, *rect, *even_rgba16, *odd_rgba16),
            Op::DepthFill { rect, depth } => raster.solid(&mut out, *rect, [0; 4], Some(*depth)),
        }
    }
    out
}

/// Which texel registers a combiner program reads, and whether it reads the
/// LOD fraction. The second cycle sees the two texels exchanged.
fn texel_use(combine: CombineParams, two_cycle: bool) -> (bool, bool, bool) {
    let (mut first, mut second, mut fraction) = (false, false, false);
    let slots = [
        (ColorInputSlot::A, AlphaInputSlot::A),
        (ColorInputSlot::B, AlphaInputSlot::B),
        (ColorInputSlot::C, AlphaInputSlot::C),
        (ColorInputSlot::D, AlphaInputSlot::D),
    ];
    let cycles: &[bool] = if two_cycle { &[false, true] } else { &[true] };
    for &last in cycles {
        let exchanged = two_cycle && last;
        let mut texel = |zero: bool| {
            if zero != exchanged {
                first = true;
            } else {
                second = true;
            }
        };
        for (color, alpha) in slots {
            match combine.decode_color(color, last) {
                ColorInput::Texel0 | ColorInput::Texel0Alpha => texel(true),
                ColorInput::Texel1 | ColorInput::Texel1Alpha => texel(false),
                ColorInput::LodFraction => fraction = true,
                _ => {}
            }
            match combine.decode_alpha(alpha, last) {
                AlphaInput::Texel0 => texel(true),
                AlphaInput::Texel1 => texel(false),
                AlphaInput::LodFraction => fraction = true,
                _ => {}
            }
        }
    }
    (first, second, fraction)
}

impl Raster {
    fn extent(&self) -> TriangleTargetExtent {
        TriangleTargetExtent {
            width: self.guest.width * self.scale,
            height: self.guest.height * self.scale,
        }
    }

    fn scissor(&self, rect: Rect) -> [u32; 4] {
        [
            rect.x0 * self.scale,
            rect.y0 * self.scale,
            (rect.x1 - rect.x0) * self.scale,
            (rect.y1 - rect.y0) * self.scale,
        ]
    }

    /// Map a raw quarter-pixel `SetScissor` directly into host attachment
    /// pixels so adjacent scissored strips meet cleanly at 2x/4x instead of
    /// rounding to whole guest pixels first.
    fn draw_scissor(&self, scissor: Option<crate::targets::RdpScissorRect>) -> Option<[u32; 4]> {
        let whole_w = self.guest.width * self.scale;
        let whole_h = self.guest.height * self.scale;
        let Some(s) = scissor else {
            return (whole_w > 0 && whole_h > 0).then_some([0, 0, whole_w, whole_h]);
        };
        let to_host = |quarter: u16, limit: u32| -> u32 {
            (u32::from(quarter) * self.scale).div_ceil(4).min(limit)
        };
        let x0 = to_host(s.upper_left_x(), whole_w);
        let y0 = to_host(s.upper_left_y(), whole_h);
        let x1 = to_host(s.lower_right_x(), whole_w);
        let y1 = to_host(s.lower_right_y(), whole_h);
        (x0 < x1 && y0 < y1).then_some([x0, y0, x1 - x0, y1 - y0])
    }

    fn placement(&self, viewport: Option<RectViewportPixels>) -> TriangleRasterParams {
        let resolution = [self.guest.width as f32, self.guest.height as f32];
        let Some(v) = viewport else {
            return TriangleRasterParams {
                resolution,
                screen_scale: [1.0, 1.0],
                screen_offset: [0.0, 0.0],
            };
        };
        let [width, height] = resolution;
        let (left, top) = (v.left as f32, v.top as f32);
        let (right, bottom) = (v.right as f32, v.bottom as f32);
        TriangleRasterParams {
            resolution,
            screen_scale: [(right - left) / width, (bottom - top) / height],
            screen_offset: [(left + right) / width - 1.0, 1.0 - (top + bottom) / height],
        }
    }

    /// A rectangle of one color, or of one depth with color kept.
    fn solid(&self, out: &mut HostReplay, rect: Rect, rgba: [u8; 4], depth: Option<f32>) {
        let rect = Rect {
            x1: rect.x1.min(self.guest.width),
            y1: rect.y1.min(self.guest.height),
            ..rect
        };
        if rect.is_empty() {
            return;
        }
        let at = |x, y| RasterVertex {
            position: [x, y, depth.unwrap_or(0.0), 1.0],
            uv: [0.0; 2],
            color: [0.0; 4],
        };
        let raster_params = self.placement(Some(RectViewportPixels {
            left: rect.x0 as i32,
            top: rect.y0 as i32,
            right: rect.x1 as i32,
            bottom: rect.y1 as i32,
        }));
        let mut words = [0; HOST_WORDS];
        words[0] = SOLID | if depth.is_some() { KEEP_COLOR } else { 0 };
        for vertices in [
            [at(-1.0, 1.0), at(-1.0, -1.0), at(1.0, 1.0)],
            [at(1.0, 1.0), at(-1.0, -1.0), at(1.0, -1.0)],
        ] {
            let mut fixture = blank_fixture(vertices, raster_params, self.extent());
            fixture.prim_color = PrimColor::from_wire(0, u32::from_be_bytes(rgba));
            out.fixtures.push(fixture);
            out.states.push(HostDrawState {
                scissor: self.scissor(rect),
                compare: HostDepthCompare::Always,
                depth_write: depth.is_some(),
                extra_triangle_count: 0,
                extra_triangles: EMPTY_EXTRA_TRIANGLES,
                tile_binding_override: None,
                words,
            });
        }
    }

    /// A rectangle of alternating even/odd guest-column RGBA16 colors from a
    /// packed `SetFillColor`, rendered through a 2x1 point-sampled RGBA16 tile
    /// wrapping on `mask_s = 1` so every host subpixel in guest column `x`
    /// selects `even_rgba16` for even `x` and `odd_rgba16` for odd `x`.
    fn packed_fill(&self, out: &mut HostReplay, rect: Rect, even_rgba16: u16, odd_rgba16: u16) {
        let rect = Rect {
            x1: rect.x1.min(self.guest.width),
            y1: rect.y1.min(self.guest.height),
            ..rect
        };
        if rect.is_empty() {
            return;
        }
        let mut tmem = BLANK_TMEM;
        tmem.bytes[0..2].copy_from_slice(&even_rgba16.to_be_bytes());
        tmem.bytes[2..4].copy_from_slice(&odd_rgba16.to_be_bytes());
        tmem.validity_words[0] = 0b1111;
        let tile = TileBindingParams {
            tmem_word_address: 0,
            line_words: 1,
            mask_s: 1,
            shift_s: 0,
            mode_s_mirror: 0,
            mode_s_clamp: 0,
            mask_t: 0,
            shift_t: 0,
            mode_t_mirror: 0,
            mode_t_clamp: 0,
            low_s: 0,
            low_t: 0,
            high_s: 1 << 2,
            high_t: 0,
            bound: 1,
            format: 0,     // ImageFormat::Rgba
            pixel_size: 2, // PixelSize::Bits16
            palette: 0,
            lut_mode: 0, // TextureLutMode::Disabled
            reserved_zero: 0,
        };
        // Shift S10.5 `u` by half a host pixel (`16 / scale`) to cancel the
        // `is_rect` leading-corner offset (`-0.5 * dpdx(uv)`), centering every
        // host subpixel strictly inside its guest column `[gx, gx + 1)`.
        let subpixel_center = 16.0 / (self.scale as f32);
        let u0 = (rect.x0 as f32) * 32.0 + subpixel_center;
        let u1 = (rect.x1 as f32) * 32.0 + subpixel_center;
        let u_far = u0 + 2.0 * (u1 - u0);
        let at = |x, y, u| RasterVertex {
            position: [x, y, 0.0, 1.0],
            uv: [u, 0.0],
            color: [0.0; 4],
        };
        let raster_params = self.placement(Some(RectViewportPixels {
            left: rect.x0 as i32,
            top: rect.y0 as i32,
            right: rect.x1 as i32,
            bottom: rect.y1 as i32,
        }));
        let mut words = [0; HOST_WORDS];
        words[0] = COPY | TEXEL0;
        words[4] = (self.scale as f32).to_bits();
        // Single oversized triangle clipped by `self.scissor(rect)` eliminates
        // any internal diagonal seam under MSAA 4x so every pixel inside the
        // rectangle has full sample coverage and exact pixel-center `u`.
        let vertices = [
            at(-1.0, 1.0, u0),
            at(-1.0, -3.0, u0),
            at(3.0, 1.0, u_far),
        ];
        let mut fixture = blank_fixture(vertices, raster_params, self.extent());
        fixture.combine_params = COPY_TEXEL;
        fixture.tmem = tmem;
        fixture.tile_binding = tile;
        fixture.point_sampling = true;
        fixture.is_rect = true;
        fixture.sprite_filter = PresentationSpriteFilter::Off;
        out.fixtures.push(fixture);
        out.states.push(HostDrawState {
            scissor: self.scissor(rect),
            compare: HostDepthCompare::Always,
            depth_write: false,
            extra_triangle_count: 0,
            extra_triangles: EMPTY_EXTRA_TRIANGLES,
            tile_binding_override: None,
            words,
        });
    }

    fn draw(&self, out: &mut HostReplay, inputs: &DrawInputs, index: usize, depth_only: bool) {
        let draw = &inputs.triangles[index];
        let raw_triangle = inputs.raw_triangles.get(index).and_then(Option::as_ref);
        let tmem = inputs.images[inputs.image[index] as usize];
        let tiles = inputs.tiles[index].as_deref();
        let vertices_override = if self.fidelity.geometry_precision
            == PresentationGeometryPrecision::FloatVertex32BitZ
            && draw.source != TriangleSource::TextureRectangle
        {
            inputs
                .high_precision_vertices
                .get(index)
                .and_then(|entry| *entry)
        } else {
            None
        };
        self.draw_single(
            out,
            draw,
            raw_triangle,
            tmem,
            tiles,
            depth_only,
            vertices_override,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_single(
        &self,
        out: &mut HostReplay,
        draw: &RetrievedTriangleDraw,
        raw_triangle: Option<&crate::raw_dpc::RawTriangle>,
        tmem: TmemGpuProjection,
        tiles: Option<&DrawTiles>,
        depth_only: bool,
        vertices_override: Option<[RasterVertex; 3]>,
        solid_mask_rgba: Option<[u8; 4]>,
    ) {
        let mode = draw.other_mode;
        let Some(scissor) = self.draw_scissor(draw.scissor) else {
            return;
        };
        let is_rect = draw.source == TriangleSource::TextureRectangle;
        let copy = mode.cycle_type() == CycleType::Copy;
        let two_cycle = mode.cycle_type() == CycleType::TwoCycle;

        // A rectangle has no depth coefficients of its own.
        let primitive_depth = mode
            .primitive_depth_source()
            .then(|| draw.prim_depth.map(|depth| depth.z_normalized()))
            .flatten();
        let tests_depth = !copy && (!is_rect || primitive_depth.is_some());
        let compare = if solid_mask_rgba.is_some() {
            HostDepthCompare::Always
        } else if tests_depth && mode.depth_compare_enabled() {
            HostDepthCompare::of(mode.depth_mode())
        } else {
            HostDepthCompare::Always
        };
        let depth_write = if solid_mask_rgba.is_some() {
            false
        } else {
            tests_depth && mode.depth_update_enabled()
        };
        if depth_only && !depth_write {
            return;
        }

        let (vertices, extra_triangle_count, extra_triangles) = if let Some(mut v) = vertices_override
        {
            if let Some(pd) = primitive_depth {
                for vertex in &mut v {
                    vertex.position[2] = pd.clamp(0.0, 1.0);
                }
            }
            if v.iter().any(|vertex| {
                vertex
                    .position
                    .iter()
                    .chain(&vertex.uv)
                    .chain(&vertex.color)
                    .any(|value| !value.is_finite())
            }) {
                return;
            }
            (v, 0u8, EMPTY_EXTRA_TRIANGLES)
        } else if let Some(raw) = raw_triangle.filter(|_| !is_rect) {
            let to_s10_5 = if !mode.texture_perspective() {
                16.0
            } else {
                32.0
            };
            let tess = crate::raw_dpc::tessellate_raw_triangle(raw, mode.texture_perspective());
            let tris = tess.as_slice();
            if tris.is_empty() {
                return;
            }
            let mut converted = EMPTY_EXTRA_TRIANGLES;
            let to_rv = |v: crate::raw_dpc::TriangleVertex| RasterVertex {
                position: [v.x(), v.y(), v.z(), v.w()],
                uv: v.texcoord(),
                color: v.color(),
            };
            let mut primary = tris[0].map(to_rv);
            for (dst, src) in converted.iter_mut().zip(&tris[1..]) {
                *dst = src.map(to_rv);
            }
            let extra_count = tris.len() - 1;
            let all_iter = primary
                .iter()
                .chain(converted[..extra_count].iter().flatten());
            let mut projective = all_iter
                .clone()
                .all(|v| v.position[3].is_finite() && v.position[3] > 0.0);
            let w_min = if projective {
                let min_w = all_iter
                    .clone()
                    .map(|v| v.position[3])
                    .fold(f32::INFINITY, f32::min);
                if !min_w.is_finite()
                    || min_w <= 0.0
                    || all_iter.clone().any(|v| {
                        let inv = min_w / v.position[3];
                        !inv.is_finite() || inv <= 1.0e-30
                    })
                {
                    projective = false;
                    1.0
                } else {
                    min_w
                }
            } else {
                1.0
            };
            for vertex in primary
                .iter_mut()
                .chain(converted[..extra_count].iter_mut().flatten())
            {
                vertex.uv = vertex.uv.map(|coordinate| coordinate * to_s10_5);
                vertex.position[2] = primitive_depth
                    .unwrap_or(vertex.position[2])
                    .clamp(0.0, 1.0);
                vertex.position[3] = if projective {
                    vertex.position[3] / w_min
                } else {
                    1.0
                };
                if vertex
                    .position
                    .iter()
                    .chain(&vertex.uv)
                    .chain(&vertex.color)
                    .any(|value| !value.is_finite())
                {
                    return;
                }
            }
            (primary, extra_count as u8, converted)
        } else {
            let to_s10_5 = if !is_rect && !mode.texture_perspective() {
                16.0
            } else {
                32.0
            };
            let mut vertices = draw.vertices.map(crate::neutral_vertex_to_raster_vertex);
            if !is_rect {
                // The third vertex can extend far past a shared edge. Use the
                // target's span so identical endpoints always snap identically.
                for vertex in &mut vertices {
                    vertex.position[0] = snap_shared_edge_x(vertex.position[0], self.guest.height);
                }
            }
            // Edge-derived vertices can carry a W no projection produces.
            // Normalize projective W by the triangle's minimum W so `inv_w = 1/w`
            // stays in `(0, 1]` and never overflows `uv * inv_w` in the shader.
            let mut projective = !is_rect
                && vertices
                    .iter()
                    .all(|v| v.position[3].is_finite() && v.position[3] > 0.0);
            let w_min = if projective {
                let min_w = vertices
                    .iter()
                    .map(|v| v.position[3])
                    .fold(f32::INFINITY, f32::min);
                if !min_w.is_finite()
                    || min_w <= 0.0
                    || vertices.iter().any(|v| {
                        let inv = min_w / v.position[3];
                        !inv.is_finite() || inv <= 1.0e-30
                    })
                {
                    projective = false;
                    1.0
                } else {
                    min_w
                }
            } else {
                1.0
            };
            for vertex in &mut vertices {
                vertex.uv = vertex.uv.map(|coordinate| coordinate * to_s10_5);
                vertex.position[2] = primitive_depth
                    .unwrap_or(vertex.position[2])
                    .clamp(0.0, 1.0);
                vertex.position[3] = if projective {
                    vertex.position[3] / w_min
                } else {
                    1.0
                };
                if vertex
                    .position
                    .iter()
                    .chain(&vertex.uv)
                    .chain(&vertex.color)
                    .any(|value| !value.is_finite())
                {
                    return;
                }
            }
            (vertices, 0u8, EMPTY_EXTRA_TRIANGLES)
        };

        if let Some(rgba) = solid_mask_rgba {
            let mut words = [0; HOST_WORDS];
            words[0] = SOLID;
            let mut fixture = blank_fixture(vertices, self.placement(draw.viewport), self.extent());
            fixture.is_rect = is_rect;
            fixture.prim_color = PrimColor::from_wire(0, u32::from_be_bytes(rgba));
            out.fixtures.push(fixture);
            out.states.push(HostDrawState {
                scissor,
                compare: HostDepthCompare::Always,
                depth_write: false,
                extra_triangle_count,
                extra_triangles,
                tile_binding_override: None,
                words,
            });
            return;
        }

        let (reads0, reads1, reads_fraction) = if copy {
            (true, false, false)
        } else {
            texel_use(draw.combine_params, two_cycle)
        };
        // One-cycle TEXEL1 is the next pixel's TEXEL0, the same texture.
        // A tile the guest never described samples as power-on zero.
        let bound = |offset: u8| {
            tiles.is_some_and(|tiles| tiles.table[usize::from(tiles.base + offset) & 7].bound != 0)
        };
        let texel0 = (reads0 || !two_cycle && reads1) && bound(0);
        let texel1 = two_cycle && reads1 && bound(1);
        let lod_tiles = mode.texture_lod() && !copy && !is_rect && (texel0 || texel1);
        let mut words = [0; HOST_WORDS];
        let flag = |set: bool, bit: u32| if set { bit } else { 0 };
        words[0] = flag(two_cycle, TWO_CYCLE)
            | flag(copy, COPY)
            | flag(lod_tiles, LOD_TILES)
            | flag(texel0, TEXEL0)
            | flag(texel1, TEXEL1)
            | flag(mode.force_blend(), FORCE_BLEND)
            | flag(mode.alpha_compare() != AlphaCompare::None, ALPHA_COMPARE)
            | flag(mode.alpha_compare() == AlphaCompare::Dither, ALPHA_NOISE)
            | flag(depth_only, KEEP_COLOR)
            | flag(!copy && mode.coverage_times_alpha(), COVERAGE_TIMES_ALPHA)
            | flag(mode.alpha_coverage_select(), ALPHA_IS_COVERAGE)
            | flag(mode.antialias_enabled(), ANTIALIAS)
            | flag(lod_tiles || reads_fraction, LOD)
            | flag(mode.texture_detail() & 2 != 0, DETAIL)
            | flag(self.fidelity.color_32bit, FULL_COLOR_PRECISION);
        let max_aniso = self
            .fidelity
            .anisotropy
            .effective_shader_taps(self.max_anisotropy, self.fidelity.texture_filter);
        let tex_filter_code = self.fidelity.texture_filter as u32;
        words[14] = if tex_filter_code == 0 && max_aniso <= 1 {
            0
        } else {
            (tex_filter_code & 3) | ((u32::from(max_aniso) & 63) << 2)
        };
        let constants = draw.combiner_constants;
        let floats = [
            draw.prim_color.lod().lod_min_normalized(),
            self.scale as f32,
            draw.blend_color.normalized()[3],
            constants.k4(),
            constants.k5(),
        ];
        let [cr, cg, cb] = constants.key_center();
        let [sr, sg, sb] = constants.key_scale();
        for (slot, value) in floats
            .into_iter()
            .chain([cr, cg, cb, sr, sg, sb])
            .enumerate()
        {
            words[3 + slot] = value.to_bits();
        }
        let point_sampling = copy || mode.texture_filter() == TextureFilter::Point;
        let clamp_context = if self.scale > 1
            && !is_rect
            && !copy
            && !lod_tiles
            && vertices_override.is_none()
        {
            raw_triangle.map(|raw| TrailingEdgeClampContext {
                raw,
                guest: self.guest,
                scissor: draw.scissor,
                texture_perspective: mode.texture_perspective(),
                point_sampling,
                primary: &vertices,
                extra: &extra_triangles[..usize::from(extra_triangle_count)],
            })
        } else {
            None
        };
        if let Some(tiles) = tiles {
            words[1] = u32::from(tiles.base);
            words[2] = u32::from(tiles.max_level);
            if lod_tiles || texel1 {
                self.tile_table(
                    &mut words,
                    tiles,
                    mode.texture_lut_mode(),
                    clamp_context.as_ref(),
                );
            }
        }

        let blend = BlendModeState {
            other_mode: mode,
            blend_color_register: draw.blend_color.rgba8(),
            fog_color: draw.fog_color.rgba8(),
        };
        let mut fixture = blank_fixture(vertices, self.placement(draw.viewport), self.extent());
        fixture.combine_params = if copy {
            COPY_TEXEL
        } else {
            draw.combine_params
        };
        fixture.tmem = tmem;
        let base_tile = draw.tile_binding.with_lut_mode(mode.texture_lut_mode());
        let tile_binding_override = if texel0 {
            clamp_context
                .as_ref()
                .and_then(|ctx| ctx.clamp_tile(base_tile))
        } else {
            None
        };
        fixture.tile_binding = base_tile;
        fixture.point_sampling = point_sampling;
        fixture.blend_color = draw.blend_color;
        fixture.env_color = draw.env_color;
        fixture.prim_color = draw.prim_color;
        fixture.coverage_times_alpha = mode.coverage_times_alpha();
        fixture.is_rect = is_rect;
        fixture.sprite_filter = self.sprite_filter;
        fixture.blend_params.cycle_count = blend.cycle_count();
        fixture.blend_params.cycle0 = blend.cycle(0);
        fixture.blend_params.cycle1 = blend.cycle(1);
        fixture.blend_params.blend_color = draw.blend_color;
        fixture.blend_params.fog_color = draw.fog_color;
        out.fixtures.push(fixture);
        out.states.push(HostDrawState {
            scissor,
            compare,
            depth_write,
            extra_triangle_count,
            extra_triangles,
            tile_binding_override,
            words,
        });
    }

    fn tile_table(
        &self,
        words: &mut [u32; HOST_WORDS],
        tiles: &DrawTiles,
        lut: crate::TextureLutMode,
        clamp_context: Option<&TrailingEdgeClampContext<'_>>,
    ) {
        for (tile, slot) in tiles
            .table
            .iter()
            .zip(words[TILE_TABLE..].chunks_exact_mut(TILE_WORDS))
        {
            let bound_tile = tile.with_lut_mode(lut);
            let clamped = clamp_context
                .and_then(|ctx| ctx.clamp_tile(bound_tile))
                .unwrap_or(bound_tile)
                .with_presentation_row_stride_clamp();
            let bytes = clamped.to_bytes();
            for (word, bytes) in slot.iter_mut().zip(bytes.chunks_exact(4)) {
                *word = u32::from_le_bytes(bytes.try_into().expect("four tile bytes"));
            }
        }
    }
}

struct TrailingEdgeClampContext<'a> {
    raw: &'a crate::raw_dpc::RawTriangle,
    guest: TriangleTargetExtent,
    scissor: Option<crate::targets::RdpScissorRect>,
    texture_perspective: bool,
    point_sampling: bool,
    primary: &'a [RasterVertex; 3],
    extra: &'a [[RasterVertex; 3]],
}

impl TrailingEdgeClampContext<'_> {
    /// Presentation-only guard for upscaled `RawTriangle` draws whose clamped
    /// tile declares one extra trailing texel row/column beyond what any 1x
    /// hardware-covered integer pixel actually weights (for example, a tiled
    /// image grid that loads a 1-texel neighbor overlap on every row so
    /// interior seams filter cleanly, leaving the final row/column holding
    /// out-of-image RDRAM bytes that 1x RDP span evaluation at integer `(x, y)`
    /// never reaches).
    ///
    /// At `scale > 1`, GPU subpixel centers inside the final guest pixel
    /// extrapolate up to `1 - 1/(2*scale)` guest pixels past the last 1x
    /// integer coordinate and bleed into that unreached trailing texel. When
    /// 1x hardware coverage touches at most `high_rel - 1` and the triangle's
    /// continuous vertex UVs never exceed `high_rel`, lowering the clamped
    /// high bound by 1 texel eliminates the subpixel bleed while preserving
    /// interior overlap seams (where 1x touches `high_rel`) and minified
    /// sprites (where vertex UVs exceed `high_rel`).
    fn clamp_tile(&self, tile: TileBindingParams) -> Option<TileBindingParams> {
        let mut clamped = tile.with_presentation_row_stride_clamp();
        if clamped.bound == 0 {
            return None;
        }
        let s_eligible = eligible_clamped_axis(
            clamped.low_s,
            clamped.high_s,
            clamped.mask_s,
            clamped.mode_s_clamp,
        );
        let t_eligible = eligible_clamped_axis(
            clamped.low_t,
            clamped.high_t,
            clamped.mask_t,
            clamped.mode_t_clamp,
        );
        if s_eligible.is_none() && t_eligible.is_none() {
            return None;
        }
        let (max_s_1x, max_t_1x) = self.max_1x_raw_st()?;

        let mut changed = false;
        if let Some((low_s_int, high_s_rel)) = s_eligible {
            let max_touched = max_touched_rel_texel(
                max_s_1x,
                clamped.shift_s,
                clamped.low_s,
                self.point_sampling,
            );
            if max_touched == (high_s_rel as i32) - 1 {
                let max_v = self.max_vertex_rel_texel(0, clamped.shift_s, clamped.low_s);
                if max_v.is_finite() && max_v <= (high_s_rel as f32) + (1.0 / 256.0) {
                    clamped.high_s = ((low_s_int + high_s_rel - 1) << 2) | (clamped.high_s & 3);
                    changed = true;
                }
            }
        }
        if let Some((low_t_int, high_t_rel)) = t_eligible {
            let max_touched = max_touched_rel_texel(
                max_t_1x,
                clamped.shift_t,
                clamped.low_t,
                self.point_sampling,
            );
            if max_touched == (high_t_rel as i32) - 1 {
                let max_v = self.max_vertex_rel_texel(1, clamped.shift_t, clamped.low_t);
                if max_v.is_finite() && max_v <= (high_t_rel as f32) + (1.0 / 256.0) {
                    clamped.high_t = ((low_t_int + high_t_rel - 1) << 2) | (clamped.high_t & 3);
                    changed = true;
                }
            }
        }
        changed.then_some(clamped)
    }

    fn max_1x_raw_st(&self) -> Option<(i32, i32)> {
        use crate::raw_dpc::triangle_span::{
            row_range, scissored_row_x_range, texture_coordinates_s10_5, texture_planes,
            AttributeSpanRow,
        };

        let tex_words = self.raw.texture()?;

        let (min_y, max_y) = row_range(self.raw, self.guest.height);
        if max_y <= min_y {
            return None;
        }
        let y_lo = min_y.max(0) as u32;
        let y_hi = max_y.max(0) as u32;
        let first = (y_lo..y_hi).find_map(|y| {
            scissored_row_x_range(self.raw, y, self.guest.width, self.scissor)
                .map(|(x0, x1)| (y, x0, x1))
        })?;
        let last = (first.0..y_hi).rev().find_map(|y| {
            scissored_row_x_range(self.raw, y, self.guest.width, self.scissor)
                .map(|(x0, x1)| (y, x0, x1))
        })?;

        let mut rows = [Some(first), None, None, None];
        let mut count = 1usize;
        if last.0 != first.0 {
            rows[count] = Some(last);
            count += 1;
        }
        let ym_floor = i32::from(self.raw.ym()) >> 2;
        for cand in [ym_floor, ym_floor + 1] {
            if cand > first.0 as i32 && cand < last.0 as i32 {
                let y = cand as u32;
                if let Some((x0, x1)) =
                    scissored_row_x_range(self.raw, y, self.guest.width, self.scissor)
                {
                    if count < rows.len() {
                        rows[count] = Some((y, x0, x1));
                        count += 1;
                    }
                }
            }
        }

        let planes = texture_planes(tex_words);
        let mut max_s = i32::MIN;
        let mut max_t = i32::MIN;
        for (y, x0, x1) in rows[..count].iter().flatten().copied() {
            let span = AttributeSpanRow::new(self.raw, y as i32);
            let xs = if x1 > x0 + 1 {
                [Some(x0), Some(x1 - 1)]
            } else {
                [Some(x0), None]
            };
            for x in xs.into_iter().flatten() {
                let stw = [
                    span.interpolate(planes[0], x as i32),
                    span.interpolate(planes[1], x as i32),
                    span.interpolate(planes[2], x as i32),
                ];
                if self.texture_perspective && stw[2] <= 0 {
                    return None;
                }
                let (s, t) = texture_coordinates_s10_5(stw, self.texture_perspective);
                max_s = max_s.max(i32::from(s));
                max_t = max_t.max(i32::from(t));
            }
        }
        (max_s != i32::MIN && max_t != i32::MIN).then_some((max_s, max_t))
    }

    fn max_vertex_rel_texel(&self, axis: usize, shift: u32, low_raw: u32) -> f32 {
        let origin = (low_raw as f32) * 8.0;
        let mut max_texel = f32::NEG_INFINITY;
        for vertex in self
            .primary
            .iter()
            .chain(self.extra.iter().flat_map(|tri| tri.iter()))
        {
            let coord = vertex.uv[axis];
            if !coord.is_finite() {
                return f32::NAN;
            }
            let shifted = if shift == 0 {
                coord
            } else if shift <= 10 {
                coord / (1u32 << shift) as f32
            } else if shift <= 15 {
                coord * (1u32 << (16 - shift)) as f32
            } else {
                coord
            };
            max_texel = max_texel.max((shifted - origin) / 32.0);
        }
        max_texel
    }
}

const fn eligible_clamped_axis(
    low_raw: u32,
    high_raw: u32,
    mask: u32,
    mode_clamp: u32,
) -> Option<(u32, u32)> {
    let low_int = low_raw >> 2;
    let high_int = high_raw >> 2;
    if high_int <= low_int {
        return None;
    }
    let high_rel = high_int - low_int;
    let non_wrapping = mask == 0 || (mode_clamp != 0 && mask < 10 && high_rel < (1u32 << mask));
    if non_wrapping {
        Some((low_int, high_rel))
    } else {
        None
    }
}

const fn max_touched_rel_texel(
    raw_s10_5: i32,
    shift: u32,
    low_raw: u32,
    point_sampling: bool,
) -> i32 {
    let shifted = if shift == 0 {
        raw_s10_5
    } else if shift <= 10 {
        raw_s10_5 >> shift
    } else if shift <= 15 {
        raw_s10_5.wrapping_mul(1i32 << (16 - shift))
    } else {
        raw_s10_5
    };
    let rel = shifted - (low_raw as i32) * 8;
    let base = rel.div_euclid(32);
    let frac = rel.rem_euclid(32);
    if point_sampling || frac == 0 {
        base
    } else {
        base + 1
    }
}

/// Copy mode bypasses the combiner. This program states its one input, so the
/// texture-pack lookup sees the texel read.
const COPY_TEXEL: CombineParams = CombineParams::from_wire(0xfcff_ffff, 0xfffc_f279);

/// A fixture whose guest-only coverage state is inert: the host shader reads
/// its own words instead.
fn blank_fixture(
    vertices: [RasterVertex; 3],
    raster_params: TriangleRasterParams,
    extent: TriangleTargetExtent,
) -> TriangleFixture {
    let bypass = crate::blend::ResolvedBlendCycle {
        p: crate::blend::BlendColorInput::Combined,
        a: crate::blend::BlendAlphaInput::Combined,
        m: crate::blend::BlendColorInput::Combined,
        b: crate::blend::BlendBInput::Zero,
    };
    TriangleFixture {
        vertices,
        raster_params,
        combine_params: CombineParams::from_wire(0, 0),
        extent,
        tmem: BLANK_TMEM,
        tile_binding: TileBindingParams::unbound(),
        point_sampling: true,
        alpha_compare_mode: AlphaCompare::None,
        blend_color: Color4::from_wire(0),
        env_color: Color4::from_wire(0),
        prim_color: PrimColor::from_wire(0, 0),
        blend_params: ResolvedFragmentBlendParams {
            cycle_count: 0,
            cycle0: bypass,
            cycle1: bypass,
            blend_color: Color4::from_wire(0),
            fog_color: Color4::from_wire(0),
            reads_framebuffer_color: false,
        },
        depth_compare_enabled: false,
        depth_update_enabled: false,
        coverage_destination: CoverageDestination::Full,
        image_read_enabled: false,
        force_blend: false,
        antialias_enabled: false,
        coverage_times_alpha: false,
        alpha_coverage_select: false,
        is_rect: true,
        sprite_filter: PresentationSpriteFilter::Off,
    }
}

/// Snap an edge-reconstructed `RawTriangle` X coordinate back onto the N64
/// S13.2 quarter-pixel grid when it sits within the Q16.16 `dxhdy`
/// quantization and `h_intercept` float-cancellation envelope.
///
/// Adjacent RSP triangles sharing a vertex often reconstruct that vertex
/// along different edges (`x2 = xh + dxhdy * dy` on one vs exact `x1`/`x3` on
/// its neighbor). Without snapping, Q16.16 truncation of `dxhdy` separates
/// shared endpoints by ~0.001–0.004 guest pixels, opening hairline gaps or
/// double-blended diagonal seams at 2x/4x (especially under 4x MSAA).
fn snap_shared_edge_x(x: f32, target_height: u32) -> f32 {
    if !x.is_finite() {
        return x;
    }
    let tol = ((target_height as f32 + 4.0) / 32_768.0).clamp(1.0 / 512.0, 1.0 / 32.0);
    let quarter = (x * 4.0).round() * 0.25;
    if (x - quarter).abs() <= tol {
        quarter
    } else {
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_shared_edge_x_closes_q16_diagonal_drift_without_snapping_subquarter_vertices() {
        // 320x240 full-screen diagonal with Q16.16-truncated dxhdy = -87381:
        // x2 = 320.0 + (-87381 / 65536) * 240 = 0.0012207031.
        let drifted = 320.0 + (-87_381.0f32 / 65_536.0) * 240.0;
        assert!(drifted > 0.001 && drifted < 0.002);
        assert_eq!(snap_shared_edge_x(drifted, 240), 0.0);

        // Quarter-pixel vertex with small negative drift snaps back to 117.75.
        assert_eq!(snap_shared_edge_x(117.7491, 180), 117.75);

        // Intentional eighth-pixel (0.125) and sixteenth-pixel (0.0625)
        // coordinates lie well outside the Q16.16 envelope and remain exact.
        assert_eq!(snap_shared_edge_x(10.125, 240), 10.125);
        assert_eq!(snap_shared_edge_x(10.0625, 240), 10.0625);
    }

    #[test]
    fn shared_diagonal_probe_preserves_stw_depth_blend_and_scissor() {
        let mut a = crate::production::tests::half_covering_triangle(0., 320., 0.5);
        a.other_mode = crate::OtherMode::from_wire(1 << 19, (1 << 22) | 0x4030);
        a.scissor = Some(crate::targets::RdpScissorRect::from_wire_quarter_pixels(
            0, 1, 2, 1279, 958,
        ));
        let vertex = |x, y, w| fn64_render::NeutralTriangleVertex {
            x,
            y,
            z: 0.375,
            w,
            texcoord: [x, y],
            color: [0.5; 4],
        };
        let top = vertex(320., 0., 2.);
        let bottom = vertex(0., 240., 4.);
        a.vertices = [vertex(0., 0., 1.), bottom, top];
        let mut b = a.clone();
        b.vertices = [top, bottom, vertex(320., 240., 1.)];
        b.vertices[1].x = 320. - (87_381. / 65_536.) * 240.;
        assert_ne!(a.vertices[1].x, b.vertices[1].x);
        let inputs = DrawInputs::untextured(vec![a, b]);
        for scale in [2, 4] {
            let raster = Raster {
                guest: TriangleTargetExtent {
                    width: 320,
                    height: 240,
                },
                scale,
                sprite_filter: PresentationSpriteFilter::Off,
                fidelity: PresentationFidelity::default(),
                max_anisotropy: 1,
            };
            let mut output = HostReplay::default();
            for i in 0..2 {
                raster.draw(&mut output, &inputs, i, false);
                let state = &output.states[i];
                let fixture = &output.fixtures[i];
                assert_eq!(
                    Some(state.scissor),
                    raster.draw_scissor(inputs.triangles[i].scissor)
                );
                assert!(state.depth_write);
                assert_eq!(state.compare, HostDepthCompare::Nearer);
                assert_ne!(state.words[0] & FORCE_BLEND, 0);
                assert_eq!(
                    fixture.blend_params.cycle0.m,
                    crate::BlendColorInput::Framebuffer
                );
                for (pre, post) in inputs.triangles[i].vertices.iter().zip(&fixture.vertices) {
                    assert_eq!(post.position, [pre.x.round(), pre.y, pre.z, pre.w]);
                    assert_eq!(post.uv, pre.texcoord.map(|v| v * 32.));
                }
            }
            for (left, right) in [(1, 1), (2, 0)] {
                let a = output.fixtures[0].vertices[left];
                let b = output.fixtures[1].vertices[right];
                assert_eq!(a.position, b.position);
                assert_eq!(a.uv, b.uv);
            }
        }
    }

    #[test]
    fn draw_scissor_preserves_quarter_pixel_boundaries_at_2x_and_4x() {
        let raster_4x = Raster {
            guest: TriangleTargetExtent {
                width: 320,
                height: 240,
            },
            scale: 4,
            sprite_filter: PresentationSpriteFilter::Off,
            fidelity: PresentationFidelity::default(),
            max_anisotropy: 1,
        };
        let left = crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 41, 80);
        let right = crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 41, 0, 120, 80);
        let s_left = raster_4x.draw_scissor(Some(left)).unwrap();
        let s_right = raster_4x.draw_scissor(Some(right)).unwrap();
        assert_eq!(s_left, [0, 0, 41, 80]);
        assert_eq!(s_right, [41, 0, 79, 80]);
        // Adjacent quarter-pixel scissors meet with zero gap and zero overlap.
        assert_eq!(s_left[0] + s_left[2], s_right[0]);

        let raster_2x = Raster {
            scale: 2,
            ..raster_4x
        };
        let s_left_2 = raster_2x.draw_scissor(Some(left)).unwrap();
        let s_right_2 = raster_2x.draw_scissor(Some(right)).unwrap();
        assert_eq!(s_left_2[0] + s_left_2[2], s_right_2[0]);
    }

    #[test]
    fn trailing_edge_clamp_bounds_unreached_row_while_preserving_seams_and_minification() {
        use crate::wire_words::{coefficient_halves, line, px, EdgeWords};

        let make_raw_tri = |yh_q: i16, yl_q: i16, x0: i32, x1: i32, s_base: i32, t_base: i32, ds_dx: i32, dt_de: i32| {
            let edges = EdgeWords {
                lft: true,
                yh: yh_q,
                ym: yh_q,
                yl: yl_q,
                xh: px(x0),
                dxhdy: 0,
                xm: px(x1),
                dxmdy: 0,
                xl: px(x1),
                dxldy: 0,
                ..EdgeWords::zeroed()
            };
            let mut words = edges.words(0, 0x0a).to_vec();
            words.extend(coefficient_halves(
                [s_base, t_base, 16_384 << 16, 0],
                [ds_dx, 0, 0, 0],
                [0, dt_de, 0, 0],
                [0, dt_de, 0, 0],
            ));
            let bytes: Vec<u8> = words.into_iter().flat_map(u32::to_be_bytes).collect();
            crate::raw_dpc::RawTriangle::decode(0x0a, &bytes).expect("valid textured RawTriangle")
        };

        let base_tile = |low_s: u32, high_s: u32, low_t: u32, high_t: u32, mask_t: u32| TileBindingParams {
            tmem_word_address: 0,
            line_words: 5,
            mask_s: 0,
            shift_s: 0,
            mode_s_mirror: 0,
            mode_s_clamp: 0,
            mask_t,
            shift_t: 0,
            mode_t_mirror: 0,
            mode_t_clamp: 0,
            low_s: low_s << 2,
            low_t: low_t << 2,
            high_s: high_s << 2,
            high_t: high_t << 2,
            bound: 1,
            format: 2,
            pixel_size: 1,
            palette: 0,
            lut_mode: 2,
            reserved_zero: 0,
        };

        let guest = TriangleTargetExtent {
            width: 480,
            height: 240,
        };

        let eval_ctx = |raw: &crate::raw_dpc::RawTriangle, tile: TileBindingParams| {
            let tess = crate::raw_dpc::tessellate_raw_triangle(raw, true);
            let primary = tess.as_slice()[0].map(|v| RasterVertex {
                position: [v.x(), v.y(), v.z(), v.w()],
                uv: v.texcoord().map(|c| c * 32.0),
                color: v.color(),
            });
            let ctx = TrailingEdgeClampContext {
                raw,
                guest,
                scissor: None,
                texture_perspective: true,
                point_sampling: false,
                primary: &primary,
                extra: &[],
            };
            ctx.clamp_tile(tile)
        };

        // 1) Bottom tile row (yh=186.25, yl=232.0) with 49-row tile (192..=240):
        //    dt/dy = 48/45.75 (~1.0492 texels/px). At 1x y=231, t_rel=46.93
        //    (max weighted row 47 < 48), and vertex t_rel at y=232 is 47.98 <= 48.
        //    Meanwhile S spans 32 texels into x=56.25 (so 1x covers x=56 with
        //    s_rel=31.65, touching col 32). Clamps high_t from 240<<2 to 239<<2
        //    while leaving high_s at 32<<2.
        let bottom_edges = EdgeWords {
            lft: true,
            yh: 186 * 4 + 1,
            ym: 186 * 4 + 1,
            yl: 232 * 4,
            xh: px(10),
            dxhdy: 0,
            xm: px(56) + (px(1) / 4),
            dxmdy: 0,
            xl: px(56) + (px(1) / 4),
            dxldy: 0,
            ..EdgeWords::zeroed()
        };
        let mut bottom_words = bottom_edges.words(0, 0x0a).to_vec();
        bottom_words.extend(coefficient_halves(
            [0, (191.7123 * 16.0 * 65536.0) as i32, 16_384 << 16, 0],
            [(0.688 * 16.0 * 65536.0) as i32, 0, 0, 0],
            [0, (1.0492 * 16.0 * 65536.0) as i32, 0, 0],
            [0, (1.0492 * 16.0 * 65536.0) as i32, 0, 0],
        ));
        let bottom_bytes: Vec<u8> = bottom_words.into_iter().flat_map(u32::to_be_bytes).collect();
        let bottom_raw = crate::raw_dpc::RawTriangle::decode(0x0a, &bottom_bytes)
            .expect("valid bottom RawTriangle");
        let bottom_tile = base_tile(0, 32, 192, 240, 0);
        let clamped_bottom = eval_ctx(&bottom_raw, bottom_tile).expect("bottom trailing row clamps");
        assert_eq!(clamped_bottom.high_t, 239 << 2);
        assert_eq!(clamped_bottom.high_s, 32 << 2);

        // 2) Interior seam row (yh=140.25, yl=186.25) with 49-row tile (144..=192):
        //    1x covers y=186 where t_rel=47.71 -> row 48 IS weighted at 1x.
        //    Must stay unclamped so the interior overlap seam filters cleanly.
        let seam_raw = make_raw_tri(
            140 * 4 + 1,
            186 * 4 + 1,
            10,
            56,
            0,
            (143.713 * 16.0 * 65536.0) as i32,
            (0.688 * 16.0 * 65536.0) as i32,
            (1.0435 * 16.0 * 65536.0) as i32,
        );
        let seam_tile = base_tile(0, 31, 144, 192, 0);
        assert_eq!(eval_ctx(&seam_raw, seam_tile), None);

        // 3) 2x minified 32-row sprite (y=10..26, t=0..32, high_t=31<<2):
        //    1x y=25 lands at t=30.0 (max weighted row 30 == 31-1), but vertex
        //    t at y=26 is 32.0 > 31.0 -> must stay unclamped to keep row 31.
        let minified_raw = make_raw_tri(
            line(10),
            line(26),
            10,
            42,
            0,
            0,
            16 << 16,
            32 << 16,
        );
        let sprite_tile = base_tile(0, 31, 0, 31, 0);
        assert_eq!(eval_ctx(&minified_raw, sprite_tile), None);

        // 4) Wrapping tile (mask_t != 0, clamp == 0): must stay unclamped.
        let wrapping_tile = base_tile(0, 31, 192, 240, 6);
        assert_eq!(eval_ctx(&bottom_raw, wrapping_tile), None);

        // 5) Symmetric S-axis 1:1 quad (x=0..32, s=0..32, high_s=32<<2):
        //    1x x=31 lands at s=31.0 (frac=0 -> max weighted col 31 == 32-1),
        //    vertex s at x=32 is 32.0 <= 32.0 -> clamps high_s to 31<<2.
        let s_over_raw = make_raw_tri(
            line(0),
            line(32),
            0,
            32,
            0,
            0,
            16 << 16,
            16 << 16,
        );
        let s_over_tile = base_tile(0, 32, 0, 31, 0);
        let clamped_s = eval_ctx(&s_over_raw, s_over_tile).expect("S trailing col clamps");
        assert_eq!(clamped_s.high_s, 31 << 2);
        assert_eq!(clamped_s.high_t, 31 << 2);
    }
}
