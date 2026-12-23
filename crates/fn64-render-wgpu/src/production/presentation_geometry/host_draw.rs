//! Lower a replayed history to host-resolution draws.

use super::replay::{scissor_rect, DrawTiles, Op, Rect};
use super::DrawInputs;
use crate::blend::BlendModeState;
use crate::combiner::{AlphaInput, AlphaInputSlot, ColorInput, ColorInputSlot};
use crate::state::{
    AlphaCompare, Color4, CoverageDestination, CycleType, PrimColor, TextureFilter,
};
use crate::targets::{
    HostDepthCompare, HostDrawState, HostReplay, RasterVertex, ResolvedFragmentBlendParams,
    TriangleFixture, TriangleRasterParams, HOST_WORDS,
};
use crate::tmem::TileBindingParams;
use crate::{CombineParams, PresentationSpriteFilter, TmemGpuProjection, TriangleTargetExtent};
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

const TILE_TABLE: usize = 16;
const TILE_WORDS: usize = 20;

struct Raster {
    guest: TriangleTargetExtent,
    scale: u32,
    sprite_filter: PresentationSpriteFilter,
}

pub(super) fn collect(
    ops: &[Op],
    guest: TriangleTargetExtent,
    scale: u32,
    sprite_filter: PresentationSpriteFilter,
) -> HostReplay {
    let raster = Raster {
        guest,
        scale,
        sprite_filter,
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
                words,
            });
        }
    }

    fn draw(&self, out: &mut HostReplay, inputs: &DrawInputs, index: usize, depth_only: bool) {
        let draw = &inputs.triangles[index];
        let mode = draw.other_mode;
        let scissor = scissor_rect(draw.scissor, Rect::whole(self.guest));
        if scissor.is_empty() {
            return;
        }
        let is_rect = draw.source == TriangleSource::TextureRectangle;
        let copy = mode.cycle_type() == CycleType::Copy;
        let two_cycle = mode.cycle_type() == CycleType::TwoCycle;

        // A rectangle has no depth coefficients of its own.
        let primitive_depth = mode
            .primitive_depth_source()
            .then(|| draw.prim_depth.map(|depth| depth.z_normalized()))
            .flatten();
        let tests_depth = !copy && (!is_rect || primitive_depth.is_some());
        let compare = if tests_depth && mode.depth_compare_enabled() {
            HostDepthCompare::of(mode.depth_mode())
        } else {
            HostDepthCompare::Always
        };
        let depth_write = tests_depth && mode.depth_update_enabled();
        if depth_only && !depth_write {
            return;
        }

        let to_s10_5 = if !is_rect && !mode.texture_perspective() {
            16.0
        } else {
            32.0
        };
        let mut vertices = draw.vertices.map(crate::neutral_vertex_to_raster_vertex);
        // Edge-derived vertices can carry a W no projection produces.
        let projective = vertices
            .iter()
            .all(|v| v.position[3].is_finite() && v.position[3] > 0.0);
        for vertex in &mut vertices {
            vertex.uv = vertex.uv.map(|coordinate| coordinate * to_s10_5);
            vertex.position[2] = primitive_depth
                .unwrap_or(vertex.position[2])
                .clamp(0.0, 1.0);
            if !projective {
                vertex.position[3] = 1.0;
            }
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

        let (reads0, reads1, reads_fraction) = if copy {
            (true, false, false)
        } else {
            texel_use(draw.combine_params, two_cycle)
        };
        // One-cycle TEXEL1 is the next pixel's TEXEL0, the same texture.
        // A tile the guest never described samples as power-on zero.
        let bound = |offset: u8| {
            inputs.tiles[index]
                .as_ref()
                .is_some_and(|tiles| tiles.table[usize::from(tiles.base + offset) & 7].bound != 0)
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
            | flag(mode.texture_detail() & 2 != 0, DETAIL);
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
        if let Some(tiles) = &inputs.tiles[index] {
            words[1] = u32::from(tiles.base);
            words[2] = u32::from(tiles.max_level);
            if lod_tiles || texel1 {
                self.tile_table(&mut words, tiles, mode.texture_lut_mode());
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
        fixture.tmem = inputs.images[inputs.image[index] as usize];
        fixture.tile_binding = draw.tile_binding.with_lut_mode(mode.texture_lut_mode());
        fixture.point_sampling = copy || mode.texture_filter() == TextureFilter::Point;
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
            scissor: self.scissor(scissor),
            compare,
            depth_write,
            words,
        });
    }

    fn tile_table(
        &self,
        words: &mut [u32; HOST_WORDS],
        tiles: &DrawTiles,
        lut: crate::TextureLutMode,
    ) {
        for (tile, slot) in tiles
            .table
            .iter()
            .zip(words[TILE_TABLE..].chunks_exact_mut(TILE_WORDS))
        {
            let bytes = tile
                .with_lut_mode(lut)
                .with_presentation_row_stride_clamp()
                .to_bytes();
            for (word, bytes) in slot.iter_mut().zip(bytes.chunks_exact(4)) {
                *word = u32::from_le_bytes(bytes.try_into().expect("four tile bytes"));
            }
        }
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
