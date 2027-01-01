//! Per-draw specialized span loop for depth-free, census-free
//! RGBA16 raw triangles.
//!
//! [`super::raster_triangle_scalar`] decides the fragment program, the
//! coverage destination, depth, census and texture presence at every pixel.
//! This loop decides them once per draw: each [`SpanProgram`] and each
//! coverage mode is its own monomorphized walk, and only the shade planes the
//! program reads are stepped.
//!
//! Within one scanline, the pixels whose eight checkerboard samples are all
//! inside the triangle form one contiguous interval
//! ([`triangle_span::AttributeSampleRow::full_coverage_span`]). Inside it the
//! mask is [`CoverageMask::FULL`] by construction, so the walk skips the
//! eight interval tests and runs over pre-sliced color and coverage rows.
//! Edge pixels and holes take the per-pixel mask exactly as the scalar loop
//! does.
//!
//! The attribute walk is the scalar loop's: a covered pixel adjacent to the
//! previous covered pixel steps by the masked X slope, every other covered
//! pixel re-evaluates the row latch, and an uncovered pixel breaks the run.
//! Full blocks of selected interiors use the equivalent vector arithmetic
//! in `simd.rs`. Edges, tails and unsupported hosts use the scalar terminals
//! below. See `tests/span_programs.rs` and `tests/simd_spans.rs`.
//!
//! `FN64_RAW_TRIANGLE_SPAN_PROGRAMS=0` keeps every draw on the scalar loop as
//! the same-binary control; absence or exactly `1` enables this loop and any
//! other value traps.

use std::sync::OnceLock;

use super::super::fragment::{
    PreparedFragmentTerminal, TexrectExecutionError, TexrectFragmentStages,
};
use super::super::ColorTargetFormat;
use super::closed_programs::{
    ClosedCombiner, ClosedShadeReads, ShadePassthroughProgram, SourceOverProgram,
};
use super::{
    combine_fog_lerp_parts, combine_full_coverage_parts, combine_texel_rgb_times_shade_alpha_parts,
    write_alpha_weighted_rgba16_with_coverage, write_coverage_fog_rgba16,
    write_source_over_full_coverage_rgba16, EnvTexelLerpSourceOverRgba16Program,
    FogNoiseRgba16Program, RawTriangleFragmentProgram,
};
use crate::raw_dpc::{triangle_span, RawTriangle};
use crate::tmem::{
    PointSampleCoordinates, PointSampleRequest, PreparedTextureSampler, TextureCoordinateS10_5,
    TmemFirstRowParity,
};
use crate::{Coverage, CoverageMask, TmemByteSource};

const RGBA16_BYTES: usize = 2;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[path = "simd.rs"]
mod simd;

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        match crate::diag_env::diag_env("FN64_RAW_TRIANGLE_SPAN_PROGRAMS") {
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(value) => {
                panic!("FN64_RAW_TRIANGLE_SPAN_PROGRAMS must be exactly 0 or 1, got {value:?}")
            }
            None => true,
        }
    });
    enabled && !test_override::scalar_forced()
}

#[cfg(test)]
pub(crate) mod test_override {
    thread_local! {
        static FORCE_SCALAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static FAST_DRAWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        pub(crate) static DISABLE_SIMD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(crate) static VECTOR_ROWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// Runs `body` with every draw on this thread forced onto the scalar loop.
    pub(crate) fn with_scalar<R>(body: impl FnOnce() -> R) -> R {
        let previous = FORCE_SCALAR.with(|cell| cell.replace(true));
        let result = body();
        FORCE_SCALAR.with(|cell| cell.set(previous));
        result
    }

    pub(super) fn scalar_forced() -> bool {
        FORCE_SCALAR.with(std::cell::Cell::get)
    }

    pub(super) fn note_fast_draw() {
        FAST_DRAWS.with(|cell| cell.set(cell.get() + 1));
    }

    /// Draws this thread has run through the span-program loop.
    pub(crate) fn fast_draws() -> u64 {
        FAST_DRAWS.with(std::cell::Cell::get)
    }
}

#[cfg(not(test))]
mod test_override {
    #[inline(always)]
    pub(super) const fn scalar_forced() -> bool {
        false
    }

    #[inline(always)]
    pub(super) const fn note_fast_draw() {}
}

/// Which interpolated shade components a program reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShadeReads {
    None,
    AlphaOnly,
    Rgba,
}

impl ShadeReads {
    const fn of(reads: ClosedShadeReads) -> Self {
        match reads {
            ClosedShadeReads::None => Self::None,
            ClosedShadeReads::AlphaOnly => Self::AlphaOnly,
            ClosedShadeReads::Rgba => Self::Rgba,
        }
    }
}

/// One fragment program's combiner and terminal, exactly as the scalar loop
/// evaluates them for the same program.
trait SpanProgram: Copy {
    const SHADE: ShadeReads;

    const SAMPLES_TEXEL: bool = true;

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn kernel(self) -> Option<simd::Kernel> {
        None
    }

    fn write_plain(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        column: u32,
        row: u32,
    ) -> Result<(), TexrectExecutionError>;

    #[allow(clippy::too_many_arguments)]
    fn write_covered(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        column: u32,
        row: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Result<Coverage, TexrectExecutionError>;
}

#[derive(Clone, Copy)]
struct FullCoverageSpan {
    env: [f32; 4],
    prim: [f32; 4],
}

impl SpanProgram for FullCoverageSpan {
    const SHADE: ShadeReads = ShadeReads::None;

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn kernel(self) -> Option<simd::Kernel> {
        Some(simd::Kernel::OneCycle(self))
    }

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        _: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
    ) -> Result<(), TexrectExecutionError> {
        let combined = combine_full_coverage_parts(self.env, self.prim, texel);
        let _ = write_source_over_full_coverage_rgba16(dest, combined);
        Ok(())
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        _: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
        _: Coverage,
        _: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        let combined = combine_full_coverage_parts(self.env, self.prim, texel);
        Ok(write_source_over_full_coverage_rgba16(dest, combined))
    }
}

#[derive(Clone, Copy)]
struct EnvTexelLerpSpan(EnvTexelLerpSourceOverRgba16Program);

impl SpanProgram for EnvTexelLerpSpan {
    const SHADE: ShadeReads = ShadeReads::None;

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        _: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
    ) -> Result<(), TexrectExecutionError> {
        self.0.write_rgba16(dest, texel);
        Ok(())
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        _: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        Ok(self
            .0
            .write_rgba16_with_coverage(dest, texel, primitive, memory))
    }
}

#[derive(Clone, Copy)]
struct CoverageFogSpan {
    env: [f32; 4],
    prim: [f32; 4],
}

impl SpanProgram for CoverageFogSpan {
    const SHADE: ShadeReads = ShadeReads::AlphaOnly;

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
    ) -> Result<(), TexrectExecutionError> {
        let combined = combine_fog_lerp_parts(self.env, self.prim, shade[3], texel);
        write_coverage_fog_rgba16(dest, combined);
        Ok(())
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        let combined = combine_fog_lerp_parts(self.env, self.prim, shade[3], texel);
        Ok(write_alpha_weighted_rgba16_with_coverage(
            dest, combined, primitive, memory,
        ))
    }
}

#[derive(Clone, Copy)]
struct FogNoiseSpan {
    env: [f32; 4],
    prim: [f32; 4],
}

impl SpanProgram for FogNoiseSpan {
    const SHADE: ShadeReads = ShadeReads::AlphaOnly;

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn kernel(self) -> Option<simd::Kernel> {
        Some(simd::Kernel::Fog(self, None))
    }

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
    ) -> Result<(), TexrectExecutionError> {
        let combined = combine_fog_lerp_parts(self.env, self.prim, shade[3], texel);
        FogNoiseRgba16Program.write_rgba16(dest, combined);
        Ok(())
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
        _: Coverage,
        _: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        let combined = combine_fog_lerp_parts(self.env, self.prim, shade[3], texel);
        Ok(FogNoiseRgba16Program.write_rgba16_with_coverage(dest, combined))
    }
}

/// The closed fog combiners in front of the generic blender terminal
/// (`FN64_EXACT_FRAGMENT_PROGRAMS=0`).
#[derive(Clone, Copy)]
struct FogGenericTerminalSpan {
    env: [f32; 4],
    prim: [f32; 4],
    terminal: PreparedFragmentTerminal,
}

impl SpanProgram for FogGenericTerminalSpan {
    const SHADE: ShadeReads = ShadeReads::AlphaOnly;

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        column: u32,
        row: u32,
    ) -> Result<(), TexrectExecutionError> {
        let combined = combine_fog_lerp_parts(self.env, self.prim, shade[3], texel);
        self.terminal
            .execute_without_coverage(dest, combined, column, row)
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        column: u32,
        row: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        let combined = combine_fog_lerp_parts(self.env, self.prim, shade[3], texel);
        Ok(self
            .terminal
            .execute_exact_coverage_outcome(dest, combined, column, row, primitive, memory)?
            .destination)
    }
}

#[derive(Clone, Copy)]
struct ShadeAlphaSpan {
    terminal: PreparedFragmentTerminal,
}

impl SpanProgram for ShadeAlphaSpan {
    const SHADE: ShadeReads = ShadeReads::AlphaOnly;

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        column: u32,
        row: u32,
    ) -> Result<(), TexrectExecutionError> {
        let combined = combine_texel_rgb_times_shade_alpha_parts(shade[3], texel);
        self.terminal
            .execute_without_coverage(dest, combined, column, row)
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        let combined = combine_texel_rgb_times_shade_alpha_parts(shade[3], texel);
        Ok(write_alpha_weighted_rgba16_with_coverage(
            dest, combined, primitive, memory,
        ))
    }
}

/// One closed combiner fixed at compile time, so each span walk is
/// monomorphized over its algebra.
trait ClosedKind: Copy {
    const COMBINER: ClosedCombiner;
}

macro_rules! closed_kinds {
    ($($kind:ident),* $(,)?) => {$(
        #[derive(Clone, Copy)]
        struct $kind;
        impl ClosedKind for $kind {
            const COMBINER: ClosedCombiner = ClosedCombiner::$kind;
        }
    )*};
}

closed_kinds!(
    TexelEnvLerp,
    PrimEnvByTexel,
    FogLerp,
    TexelTimesShadeAlpha,
    PrimTimesTexel,
    ShadeEnvLerp,
);

#[derive(Clone, Copy)]
struct SourceOverSpan<K: ClosedKind> {
    program: SourceOverProgram,
    env: [f32; 4],
    prim: [f32; 4],
    _kind: K,
}

impl<K: ClosedKind> SpanProgram for SourceOverSpan<K> {
    const SHADE: ShadeReads = ShadeReads::of(K::COMBINER.shade_reads());

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn kernel(self) -> Option<simd::Kernel> {
        (K::COMBINER == ClosedCombiner::FogLerp).then_some(simd::Kernel::Fog(
            FogNoiseSpan {
                env: self.env,
                prim: self.prim,
            },
            Some(self.program),
        ))
    }

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        column: u32,
        row: u32,
    ) -> Result<(), TexrectExecutionError> {
        let combined = K::COMBINER.combine(self.env, self.prim, shade, texel);
        self.program.write(dest, combined, column, row);
        Ok(())
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        column: u32,
        row: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        let combined = K::COMBINER.combine(self.env, self.prim, shade, texel);
        Ok(self
            .program
            .write_with_coverage(dest, combined, column, row, primitive, memory))
    }
}

#[derive(Clone, Copy)]
struct ShadePassthroughSpan {
    program: ShadePassthroughProgram,
    env: [f32; 4],
    prim: [f32; 4],
}

impl SpanProgram for ShadePassthroughSpan {
    const SHADE: ShadeReads = ShadeReads::of(ShadePassthroughProgram::COMBINER.shade_reads());
    const SAMPLES_TEXEL: bool = false;

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn kernel(self) -> Option<simd::Kernel> {
        Some(simd::Kernel::Shade(self))
    }

    #[inline(always)]
    fn write_plain(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
    ) -> Result<(), TexrectExecutionError> {
        let combined = ShadeEnvLerp::COMBINER.combine(self.env, self.prim, shade, texel);
        self.program.write(dest, combined);
        Ok(())
    }

    #[inline(always)]
    fn write_covered(
        self,
        dest: &mut [u8],
        shade: [f32; 4],
        texel: [u8; 4],
        _: u32,
        _: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Result<Coverage, TexrectExecutionError> {
        let combined = ShadeEnvLerp::COMBINER.combine(self.env, self.prim, shade, texel);
        Ok(self
            .program
            .write_with_coverage(dest, combined, primitive, memory))
    }
}

/// Texture sampling state carried by a textured [`SpanDraw`].
pub(super) struct SpanTexture<'a, S: TmemByteSource + ?Sized> {
    pub(super) planes: [triangle_span::AttributePlane; 3],
    pub(super) perspective: bool,
    pub(super) sampler: PreparedTextureSampler,
    pub(super) tmem: &'a S,
    pub(super) first_row_parity: TmemFirstRowParity,
}

/// Everything one draw's span walk needs besides its program.
pub(super) struct SpanDraw<'a, S: TmemByteSource + ?Sized> {
    pub(super) antialias: bool,
    pub(super) width: u32,
    pub(super) triangle: &'a RawTriangle,
    pub(super) rows: &'a [triangle_span::CoveredRow],
    pub(super) base_y: u32,
    pub(super) shade: Option<[triangle_span::AttributePlane; 4]>,
    pub(super) texture: Option<SpanTexture<'a, S>>,
}

/// Rasterizes `draw` through its program's specialized walk, or returns
/// `None` without touching any byte when the program has no span form.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_raster<S: TmemByteSource + ?Sized>(
    draw: SpanDraw<'_, S>,
    bytes: &mut [u8],
    coverage: Option<&mut [u8]>,
    program: RawTriangleFragmentProgram,
    base_inputs: crate::CombinerInputs,
    blend_state: crate::BlendModeState,
    stages: TexrectFragmentStages,
) -> Option<Result<(), TexrectExecutionError>> {
    let env = base_inputs.env_color;
    let prim = base_inputs.prim_color;
    let result = match program {
        RawTriangleFragmentProgram::FullCoverageRgba16(_) => {
            walk(draw, bytes, coverage, FullCoverageSpan { env, prim })
        }
        RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(program) => {
            walk(draw, bytes, coverage, EnvTexelLerpSpan(program))
        }
        RawTriangleFragmentProgram::CoverageFogRgba16(_) => {
            walk(draw, bytes, coverage, CoverageFogSpan { env, prim })
        }
        RawTriangleFragmentProgram::FogNoiseRgba16(_) => {
            walk(draw, bytes, coverage, FogNoiseSpan { env, prim })
        }
        RawTriangleFragmentProgram::CoverageFogRgba16GenericTerminal(_)
        | RawTriangleFragmentProgram::FogNoiseRgba16GenericTerminal(_) => walk(
            draw,
            bytes,
            coverage,
            FogGenericTerminalSpan {
                env,
                prim,
                terminal: PreparedFragmentTerminal::new(
                    ColorTargetFormat::Rgba16,
                    blend_state,
                    stages,
                ),
            },
        ),
        RawTriangleFragmentProgram::ShadeAlphaRgba16 => walk(
            draw,
            bytes,
            coverage,
            ShadeAlphaSpan {
                terminal: PreparedFragmentTerminal::new(
                    ColorTargetFormat::Rgba16,
                    blend_state,
                    stages,
                ),
            },
        ),
        RawTriangleFragmentProgram::SourceOverRgba16(program) => {
            macro_rules! source_over {
                ($kind:ident) => {
                    walk(
                        draw,
                        bytes,
                        coverage,
                        SourceOverSpan {
                            program,
                            env,
                            prim,
                            _kind: $kind,
                        },
                    )
                };
            }
            match program.combiner {
                ClosedCombiner::TexelEnvLerp => source_over!(TexelEnvLerp),
                ClosedCombiner::PrimEnvByTexel => source_over!(PrimEnvByTexel),
                ClosedCombiner::FogLerp => source_over!(FogLerp),
                ClosedCombiner::TexelTimesShadeAlpha => source_over!(TexelTimesShadeAlpha),
                ClosedCombiner::PrimTimesTexel => source_over!(PrimTimesTexel),
                ClosedCombiner::ShadeEnvLerp => {
                    unreachable!("ShadeEnvLerp is admitted only by ShadePassthroughProgram")
                }
            }
        }
        RawTriangleFragmentProgram::ShadePassthroughRgba16(program) => walk(
            draw,
            bytes,
            coverage,
            ShadePassthroughSpan { program, env, prim },
        ),
        // Measured 3-4% slower than the scalar loop: the generic combiner
        // and blender dominate, and the walk's savings do not cover them.
        RawTriangleFragmentProgram::GenericTerminal(_) => None,
    }?;
    test_override::note_fast_draw();
    Some(result)
}

fn walk<S: TmemByteSource + ?Sized, P: SpanProgram>(
    draw: SpanDraw<'_, S>,
    bytes: &mut [u8],
    coverage: Option<&mut [u8]>,
    program: P,
) -> Option<Result<(), TexrectExecutionError>> {
    // An unshaded triangle under a Shade-reading program reads the zero
    // shade the scalar loop gives it; that path stays there.
    let shade = match (P::SHADE, draw.shade) {
        (ShadeReads::None, _) => [triangle_span::AttributePlane::default(); 4],
        (_, Some(planes)) => planes,
        (_, None) => return None,
    };
    if P::SAMPLES_TEXEL && draw.texture.is_none() {
        return None;
    }
    Some(match coverage {
        Some(coverage) => walk_rows::<S, P, true>(draw, shade, bytes, coverage, program),
        None => walk_rows::<S, P, false>(draw, shade, bytes, &mut [], program),
    })
}

/// The covered-run state the scalar loop keeps in `previous_x`,
/// `shade_span_values` and `texture_values`: `live` exactly when the previous
/// pixel of this row was covered.
struct Run {
    live: bool,
    shade: [i64; 4],
    texture: [i64; 3],
}

struct RowContext<'a, P: SpanProgram> {
    program: P,
    shade: [triangle_span::AttributePlane; 4],
    texture: [triangle_span::AttributePlane; 3],
    span: triangle_span::AttributeSpanRow,
    perspective: bool,
    parity: TmemFirstRowParity,
    y: u32,
    _marker: core::marker::PhantomData<&'a ()>,
}

impl<P: SpanProgram> RowContext<'_, P> {
    /// Advances or restarts the run at `x`, then returns the fragment's
    /// shade operands and S10.5 sample request.
    #[inline(always)]
    fn fragment(
        &self,
        run: &mut Run,
        x: u32,
        mask: CoverageMask,
    ) -> ([f32; 4], Option<PointSampleRequest>) {
        if run.live {
            match P::SHADE {
                ShadeReads::None => {}
                ShadeReads::AlphaOnly => {
                    run.shade[3] =
                        triangle_span::AttributeSpanRow::step(self.shade[3], run.shade[3]);
                }
                ShadeReads::Rgba => {
                    for component in 0..4 {
                        run.shade[component] = triangle_span::AttributeSpanRow::step(
                            self.shade[component],
                            run.shade[component],
                        );
                    }
                }
            }
            if P::SAMPLES_TEXEL {
                for component in 0..3 {
                    run.texture[component] = triangle_span::AttributeSpanRow::step(
                        self.texture[component],
                        run.texture[component],
                    );
                }
            }
        } else {
            match P::SHADE {
                ShadeReads::None => {}
                ShadeReads::AlphaOnly => {
                    run.shade[3] = self.span.interpolate(self.shade[3], x as i32);
                }
                ShadeReads::Rgba => {
                    for component in 0..4 {
                        run.shade[component] =
                            self.span.interpolate(self.shade[component], x as i32);
                    }
                }
            }
            if P::SAMPLES_TEXEL {
                for component in 0..3 {
                    run.texture[component] =
                        self.span.interpolate(self.texture[component], x as i32);
                }
            }
            run.live = true;
        }
        let shade_value = |component: usize| {
            crate::combiner::combiner_u8_norm_f32(triangle_span::AttributeSpanRow::shade_component(
                self.shade[component],
                run.shade[component],
                mask.0.trailing_zeros(),
            ))
        };
        let shade = match P::SHADE {
            ShadeReads::None => [0.0; 4],
            ShadeReads::AlphaOnly => [0.0, 0.0, 0.0, shade_value(3)],
            ShadeReads::Rgba => [
                shade_value(0),
                shade_value(1),
                shade_value(2),
                shade_value(3),
            ],
        };
        let request = if P::SAMPLES_TEXEL {
            let (s, t) = triangle_span::texture_coordinates_s10_5(run.texture, self.perspective);
            Some(PointSampleRequest::new(
                PointSampleCoordinates::new(
                    TextureCoordinateS10_5::from_raw(s),
                    TextureCoordinateS10_5::from_raw(t),
                ),
                self.parity,
            ))
        } else {
            None
        };
        (shade, request)
    }
}

fn walk_rows<S: TmemByteSource + ?Sized, P: SpanProgram, const TRACK: bool>(
    draw: SpanDraw<'_, S>,
    shade: [triangle_span::AttributePlane; 4],
    bytes: &mut [u8],
    coverage: &mut [u8],
    program: P,
) -> Result<(), TexrectExecutionError> {
    let (texture_planes, perspective, parity, mut sampler) = match (P::SAMPLES_TEXEL, draw.texture)
    {
        (true, Some(tex)) => (
            tex.planes,
            tex.perspective,
            tex.first_row_parity,
            Some(tex.sampler.bind(tex.tmem)),
        ),
        _ => (
            [triangle_span::AttributePlane::default(); 3],
            false,
            TmemFirstRowParity::Even,
            None,
        ),
    };
    let width = draw.width as usize;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    let kernel = program.kernel().and_then(simd::detect);
    for row in draw.rows {
        let samples = row.samples(draw.triangle);
        let context = RowContext {
            program,
            shade,
            texture: texture_planes,
            span: triangle_span::AttributeSpanRow::new(draw.triangle, row.y as i32),
            perspective,
            parity,
            y: row.y,
            _marker: core::marker::PhantomData,
        };
        let (x0, x1) = (row.x0, row.x1);
        let (full_start, full_end) = match samples.full_coverage_span() {
            Some((start, end)) => {
                let start = (start.max(x0 as i32) as u32).min(x1);
                let end = (end.min(x1 as i32).max(start as i32) as u32).max(start);
                (start, end)
            }
            None => (x1, x1),
        };
        let row_pixel = (row.y - draw.base_y) as usize * width;
        let row_color = &mut bytes
            [(row_pixel + x0 as usize) * RGBA16_BYTES..(row_pixel + x1 as usize) * RGBA16_BYTES];
        let row_coverage: &mut [u8] = if TRACK {
            &mut coverage[row_pixel + x0 as usize..row_pixel + x1 as usize]
        } else {
            &mut []
        };
        let mut run = Run {
            live: false,
            shade: [0; 4],
            texture: [0; 3],
        };
        // One fragment: identical for edge and interior pixels except for
        // where the mask comes from and how the destination is addressed.
        macro_rules! fragment {
            ($x:expr, $mask:expr) => {{
                let x: u32 = $x;
                let (shade, request) = context.fragment(&mut run, x, $mask);
                let texel = match (sampler.as_mut(), request) {
                    (Some(sampler), Some(request)) => {
                        sampler
                            .sample(request)
                            .map_err(|source| TexrectExecutionError::Sample {
                                column: x,
                                row: context.y,
                                source,
                            })?
                    }
                    _ => [0; 4],
                };
                (x, shade, texel)
            }};
        }
        macro_rules! write_plain {
            ($x:expr, $mask:expr, $dest:expr) => {{
                let (x, shade, texel) = fragment!($x, $mask);
                context
                    .program
                    .write_plain($dest, shade, texel, x, context.y)?;
            }};
        }
        macro_rules! write_covered {
            ($x:expr, $mask:expr, $primitive:expr, $dest:expr, $cell:expr) => {{
                let (x, shade, texel) = fragment!($x, $mask);
                let cell: &mut u8 = $cell;
                let destination = context.program.write_covered(
                    $dest,
                    shade,
                    texel,
                    x,
                    context.y,
                    $primitive,
                    Coverage::new(*cell),
                )?;
                *cell = destination.count();
            }};
        }
        macro_rules! edge_pixel {
            ($x:expr) => {{
                let x: u32 = $x;
                match samples.fragment_mask(x as i32, draw.antialias) {
                    None => run.live = false,
                    Some(mask) => {
                        let index = (x - x0) as usize;
                        let dest = &mut row_color[index * RGBA16_BYTES..(index + 1) * RGBA16_BYTES];
                        if TRACK {
                            write_covered!(
                                x,
                                mask,
                                mask.coverage(),
                                dest,
                                &mut row_coverage[index]
                            );
                        } else {
                            write_plain!(x, mask, dest);
                        }
                    }
                }
            }};
        }
        for x in x0..full_start {
            edge_pixel!(x);
        }
        if full_start < full_end {
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            let full_start = if let Some(kernel) = kernel {
                let start = (full_start - x0) as usize;
                let end = (full_end - x0) as usize;
                let count = simd::write(
                    kernel,
                    &context,
                    full_start,
                    &mut row_color[start * RGBA16_BYTES..end * RGBA16_BYTES],
                    TRACK.then(|| &mut row_coverage[start..end]),
                    sampler.as_mut(),
                )?;
                // Re-latch the first scalar column after the vector prefix.
                // interpolate(x) and x successive masked steps wrap identically.
                if count != 0 {
                    run.live = false;
                }
                full_start + count
            } else {
                full_start
            };
            let start = (full_start - x0) as usize;
            let end = (full_end - x0) as usize;
            let colors =
                row_color[start * RGBA16_BYTES..end * RGBA16_BYTES].chunks_exact_mut(RGBA16_BYTES);
            if TRACK {
                for ((x, dest), cell) in (full_start..full_end)
                    .zip(colors)
                    .zip(row_coverage[start..end].iter_mut())
                {
                    write_covered!(x, CoverageMask::FULL, Coverage::FULL, dest, cell);
                }
            } else {
                for (x, dest) in (full_start..full_end).zip(colors) {
                    write_plain!(x, CoverageMask::FULL, dest);
                }
            }
        }
        for x in full_end..x1 {
            edge_pixel!(x);
        }
    }
    Ok(())
}
