//! Closed RGBA16 programs for measured WM2000 draw keys that otherwise reach
//! the generic combiner and blender.
//!
//! Admission reads the DECODED combiner selectors and the decoded other-mode
//! stages, never raw words, so an equivalent encoding of the same program is
//! admitted and any other selector is not. Each combiner evaluates the
//! operations [`crate::combiner`] performs for exactly those selectors, in the
//! same order and in `f32`, so the two cannot round differently:
//!
//! - Every operand is in `[0, 1]` (texels and colors are `u8 / 255`, shade is
//!   a clamped `u8 / 255`), and each program is a product or a lerp of such
//!   operands, so the cross-cycle `wrapInputABD`/`wrapInputC` carry and the
//!   final `wrapClamp` are identities. A `(x - 0) * y + 0` term is written
//!   `x * y`: subtracting and adding positive zero cannot change a
//!   non-negative finite product.
//! - The final `(v * 255).round() as u8` saturates, which equals clamping
//!   first for every finite `v`.
//!
//! [`SourceOverProgram`] covers the `(Combined * CombinedAlpha) +
//! (Framebuffer * (1 - A))` blender in every active cycle with
//! `CVG_DST_FULL`, image read, `FORCE_BL`, no alpha compare and no coverage
//! to alpha. In two-cycle mode cycle two blends cycle one's unrounded
//! result against the same framebuffer sample. The blender
//! weight is the alpha-dither stage's own output
//! ([`crate::alpha_compare::apply_alpha_dither`] at the executor's proven
//! noise endpoint), so `Disabled`, `Noise` and the ordered `MagicSquare`
//! pattern all take the stage they take on the generic path.
//!
//! [`ShadePassthroughProgram`] covers `Combined * 0 + Combined * 1` in every
//! cycle with image read off and `FORCE_BL`: the blender returns the
//! combined color, and `CVG_DST_CLAMP` stores full coverage because memory
//! coverage reads as 8 without image read.
//!
//! `tests/span_programs.rs` renders every admitted key through these
//! programs and through the generic oracle and requires identical bytes and
//! hidden coverage; `tests/closed_programs.rs` checks the combiners and the
//! weighted terminal against the generic stages directly.

use super::super::fragment::{TexrectCombinerEvaluation, TexrectShading, NOISE_DITHER_THRESHOLD};
use super::super::ColorTargetFormat;
use super::{combine_fog_lerp_parts, write_source_over_weighted_rgba16};
use crate::blend::{BlendAlphaInput, BlendBInput, BlendColorInput, ResolvedBlendCycle};
use crate::combiner::{AlphaInput, AlphaInputSlot, ColorInput, ColorInputSlot};
use crate::state::{AlphaCompare, AlphaDither, CoverageDestination, RgbDither};
use crate::{CombineParams, Coverage, CycleType};

/// One combiner cycle's decoded `(A - B) * C + D` selectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CycleSelectors {
    color: [ColorInput; 4],
    alpha: [AlphaInput; 4],
}

impl CycleSelectors {
    fn decode(combine: CombineParams, second_cycle: bool) -> Self {
        Self {
            color: [
                ColorInputSlot::A,
                ColorInputSlot::B,
                ColorInputSlot::C,
                ColorInputSlot::D,
            ]
            .map(|slot| combine.decode_color(slot, second_cycle)),
            alpha: [
                AlphaInputSlot::A,
                AlphaInputSlot::B,
                AlphaInputSlot::C,
                AlphaInputSlot::D,
            ]
            .map(|slot| combine.decode_alpha(slot, second_cycle)),
        }
    }
}

/// Which interpolated shade components a closed combiner reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClosedShadeReads {
    None,
    AlphaOnly,
    Rgba,
}

/// The closed combiner algebras, named by what they compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClosedCombiner {
    /// Two-cycle `fcffc2a3/f00cfe3f`: Texel0 lerped toward Environment by
    /// Primitive; alpha `ShadeAlpha * Texel0Alpha * PrimitiveAlpha`.
    TexelEnvLerp,
    /// One-cycle `fc30fe61/55fef379`: `(Primitive - Environment) * Texel0 +
    /// Environment`; alpha Texel0Alpha.
    PrimEnvByTexel,
    /// Two-cycle `fc1596a3/f0fffe38`: `Texel0 * ShadeAlpha` lerped toward
    /// Environment by Primitive; alpha `Texel0Alpha * PrimitiveAlpha`.
    FogLerp,
    /// One-cycle `fc15962b/ff2fffff`: `Texel0 * ShadeAlpha`; alpha
    /// `Texel0Alpha * PrimitiveAlpha`.
    TexelTimesShadeAlpha,
    /// One-cycle `fc30b261/ff67ffff`: `Primitive * Texel0` in all four
    /// channels.
    PrimTimesTexel,
    /// Two-cycle `fc45fea3/f00ff83f`: `Shade * ShadeAlpha` lerped toward
    /// Environment by Primitive; alpha `ShadeAlpha * PrimitiveAlpha`.
    ShadeEnvLerp,
}

impl ClosedCombiner {
    const SOURCE_OVER: [Self; 5] = [
        Self::TexelEnvLerp,
        Self::PrimEnvByTexel,
        Self::FogLerp,
        Self::TexelTimesShadeAlpha,
        Self::PrimTimesTexel,
    ];

    const fn evaluation(self) -> TexrectCombinerEvaluation {
        match self {
            Self::TexelEnvLerp | Self::FogLerp | Self::ShadeEnvLerp => {
                TexrectCombinerEvaluation::TwoCycle
            }
            Self::PrimEnvByTexel | Self::TexelTimesShadeAlpha | Self::PrimTimesTexel => {
                TexrectCombinerEvaluation::OneCycle
            }
        }
    }

    pub(super) const fn shade_reads(self) -> ClosedShadeReads {
        match self {
            Self::PrimEnvByTexel | Self::PrimTimesTexel => ClosedShadeReads::None,
            Self::TexelEnvLerp | Self::FogLerp | Self::TexelTimesShadeAlpha => {
                ClosedShadeReads::AlphaOnly
            }
            Self::ShadeEnvLerp => ClosedShadeReads::Rgba,
        }
    }

    /// The selectors each cycle must decode to. One-cycle mode evaluates
    /// only the second bitfield slice, so only that slice is constrained.
    fn selectors(self) -> (Option<CycleSelectors>, CycleSelectors) {
        use AlphaInput as A;
        use ColorInput as C;
        let cycle = |color, alpha| CycleSelectors { color, alpha };
        let env_lerp = [C::Environment, C::Combined, C::Primitive, C::Combined];
        match self {
            Self::TexelEnvLerp => (
                Some(cycle(
                    [C::Zero, C::Zero, C::Zero, C::Texel0],
                    [A::Shade, A::Zero, A::Texel0, A::Zero],
                )),
                cycle(env_lerp, [A::Combined, A::Zero, A::Primitive, A::Zero]),
            ),
            Self::FogLerp => (
                Some(cycle(
                    [C::Texel0, C::Zero, C::ShadeAlpha, C::Zero],
                    [A::Texel0, A::Zero, A::Primitive, A::Zero],
                )),
                cycle(env_lerp, [A::Zero, A::Zero, A::Zero, A::Combined]),
            ),
            Self::ShadeEnvLerp => (
                Some(cycle(
                    [C::Shade, C::Zero, C::ShadeAlpha, C::Zero],
                    [A::Zero, A::Zero, A::Zero, A::Shade],
                )),
                cycle(env_lerp, [A::Combined, A::Zero, A::Primitive, A::Zero]),
            ),
            Self::PrimEnvByTexel => (
                None,
                cycle(
                    [C::Primitive, C::Environment, C::Texel0, C::Environment],
                    [A::Zero, A::Zero, A::Zero, A::Texel0],
                ),
            ),
            Self::TexelTimesShadeAlpha => (
                None,
                cycle(
                    [C::Texel0, C::Zero, C::ShadeAlpha, C::Zero],
                    [A::Texel0, A::Zero, A::Primitive, A::Zero],
                ),
            ),
            Self::PrimTimesTexel => (
                None,
                cycle(
                    [C::Primitive, C::Zero, C::Texel0, C::Zero],
                    [A::Primitive, A::Zero, A::Texel0, A::Zero],
                ),
            ),
        }
    }

    fn admits(self, combine: CombineParams, evaluation: TexrectCombinerEvaluation) -> bool {
        if evaluation != self.evaluation() {
            return false;
        }
        let (first, second) = self.selectors();
        first.is_none_or(|first| CycleSelectors::decode(combine, false) == first)
            && CycleSelectors::decode(combine, true) == second
    }

    /// The combined fragment, bit-identical to the generic combiner for this
    /// program's selectors.
    #[inline(always)]
    pub(super) fn combine(
        self,
        env: [f32; 4],
        prim: [f32; 4],
        shade: [f32; 4],
        texel: [u8; 4],
    ) -> [u8; 4] {
        let quantize = |value: f32| (value * 255.0).round() as u8;
        let t = texel.map(|channel| f32::from(channel) / 255.0);
        match self {
            Self::TexelEnvLerp => {
                let lerp = |c: usize| (env[c] - t[c]) * prim[c] + t[c];
                [
                    quantize(lerp(0)),
                    quantize(lerp(1)),
                    quantize(lerp(2)),
                    quantize(shade[3] * t[3] * prim[3]),
                ]
            }
            Self::PrimEnvByTexel => {
                let lerp = |c: usize| (prim[c] - env[c]) * t[c] + env[c];
                [
                    quantize(lerp(0)),
                    quantize(lerp(1)),
                    quantize(lerp(2)),
                    quantize(t[3]),
                ]
            }
            Self::FogLerp => combine_fog_lerp_parts(env, prim, shade[3], texel),
            Self::TexelTimesShadeAlpha => [
                quantize(t[0] * shade[3]),
                quantize(t[1] * shade[3]),
                quantize(t[2] * shade[3]),
                quantize(t[3] * prim[3]),
            ],
            Self::PrimTimesTexel => [
                quantize(prim[0] * t[0]),
                quantize(prim[1] * t[1]),
                quantize(prim[2] * t[2]),
                quantize(prim[3] * t[3]),
            ],
            Self::ShadeEnvLerp => {
                let lerp = |c: usize| {
                    let first = shade[c] * shade[3];
                    (env[c] - first) * prim[c] + first
                };
                [
                    quantize(lerp(0)),
                    quantize(lerp(1)),
                    quantize(lerp(2)),
                    quantize(shade[3] * prim[3]),
                ]
            }
        }
    }
}

const SOURCE_OVER_CYCLE: ResolvedBlendCycle = ResolvedBlendCycle {
    p: BlendColorInput::Combined,
    a: BlendAlphaInput::Combined,
    m: BlendColorInput::Framebuffer,
    b: BlendBInput::OneMinusA,
};

const PASSTHROUGH_CYCLE: ResolvedBlendCycle = ResolvedBlendCycle {
    p: BlendColorInput::Combined,
    a: BlendAlphaInput::Zero,
    m: BlendColorInput::Combined,
    b: BlendBInput::One,
};

fn every_blend_cycle_is(state: crate::BlendModeState, expected: ResolvedBlendCycle) -> bool {
    let cycles = state.cycle_count();
    cycles > 0 && (0..cycles).all(|cycle| state.cycle(cycle) == expected)
}

fn cycle_type_matches(evaluation: TexrectCombinerEvaluation, cycle_type: CycleType) -> bool {
    match evaluation {
        TexrectCombinerEvaluation::OneCycle => cycle_type == CycleType::OneCycle,
        TexrectCombinerEvaluation::TwoCycle => cycle_type == CycleType::TwoCycle,
        TexrectCombinerEvaluation::BlitsTheTexel => false,
    }
}

/// A closed combiner in front of the source-over terminal.
#[derive(Clone, Copy, Debug)]
pub(super) struct SourceOverProgram {
    pub(super) combiner: ClosedCombiner,
    alpha_dither: AlphaDither,
    rgb_dither: RgbDither,
    two_cycle: bool,
    aa_en: bool,
}

impl SourceOverProgram {
    /// The ordered alpha patterns repeat every four columns. Disabled
    /// preserves all eight bits, even when the noise offset is also zero.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(super) fn alpha_offsets(self, x: u32, y: u32) -> Option<[u8; 4]> {
        (self.alpha_dither != AlphaDither::Disabled).then(|| {
            std::array::from_fn(|i| {
                crate::alpha_compare::apply_alpha_dither(
                    0,
                    self.alpha_dither,
                    self.rgb_dither,
                    x as i32 + i as i32,
                    y as i32,
                    NOISE_DITHER_THRESHOLD,
                )
            })
        })
    }

    pub(super) fn try_admit(
        format: ColorTargetFormat,
        shading: TexrectShading,
        blend_state: crate::BlendModeState,
        evaluation: TexrectCombinerEvaluation,
        shaded: bool,
        textured: bool,
    ) -> Option<Self> {
        let other_mode = blend_state.other_mode;
        let mode_matches = format == ColorTargetFormat::Rgba16
            && textured
            && cycle_type_matches(evaluation, other_mode.cycle_type())
            && matches!(
                other_mode.rgb_dither(),
                RgbDither::Disabled | RgbDither::Noise
            )
            && other_mode.alpha_compare() == AlphaCompare::None
            && !other_mode.coverage_times_alpha()
            && !other_mode.alpha_coverage_select()
            && other_mode.image_read_enabled()
            && other_mode.force_blend()
            && !other_mode.clear_on_coverage()
            && other_mode.coverage_destination() == CoverageDestination::Full
            && every_blend_cycle_is(blend_state, SOURCE_OVER_CYCLE);
        if !mode_matches {
            return None;
        }
        let combiner = ClosedCombiner::SOURCE_OVER.into_iter().find(|combiner| {
            combiner.admits(shading.combine(), evaluation)
                && (shaded || combiner.shade_reads() == ClosedShadeReads::None)
        })?;
        Some(Self {
            combiner,
            alpha_dither: other_mode.alpha_dither(),
            rgb_dither: other_mode.rgb_dither(),
            two_cycle: evaluation == TexrectCombinerEvaluation::TwoCycle,
            aa_en: other_mode.antialias_enabled(),
        })
    }

    /// Composites `combined` over the resident pixel with the dithered
    /// combined alpha as the weight, storing full coverage.
    #[inline(always)]
    pub(super) fn write(self, dest: &mut [u8], combined: [u8; 4], column: u32, row: u32) {
        let dithered = crate::alpha_compare::apply_alpha_dither(
            combined[3],
            self.alpha_dither,
            self.rgb_dither,
            column as i32,
            row as i32,
            NOISE_DITHER_THRESHOLD,
        );
        let weight =
            crate::alpha_compare::quantize_dithered_alpha_for_blender(dithered, self.alpha_dither);
        if self.two_cycle {
            super::write_two_cycle_source_over_weighted_rgba16(dest, combined, weight, 1);
        } else {
            write_source_over_weighted_rgba16(dest, combined, weight, 1);
        }
    }

    /// [`Self::write`] for a fragment with exact primitive coverage. A
    /// zero-coverage fragment writes nothing and keeps the memory coverage.
    #[inline(always)]
    pub(super) fn write_with_coverage(
        self,
        dest: &mut [u8],
        combined: [u8; 4],
        column: u32,
        row: u32,
        primitive: Coverage,
        memory: Coverage,
    ) -> Coverage {
        if self.aa_en && primitive.count() == 0 {
            return memory;
        }
        self.write(dest, combined, column, row);
        Coverage::FULL
    }
}

/// The shade-only combiner whose blender passes the combined color through.
#[derive(Clone, Copy, Debug)]
pub(super) struct ShadePassthroughProgram {
    aa_en: bool,
}

impl ShadePassthroughProgram {
    pub(super) const COMBINER: ClosedCombiner = ClosedCombiner::ShadeEnvLerp;

    pub(super) fn try_admit(
        format: ColorTargetFormat,
        shading: TexrectShading,
        blend_state: crate::BlendModeState,
        evaluation: TexrectCombinerEvaluation,
        shaded: bool,
    ) -> Option<Self> {
        let other_mode = blend_state.other_mode;
        (format == ColorTargetFormat::Rgba16
            && shaded
            && cycle_type_matches(evaluation, other_mode.cycle_type())
            && matches!(
                other_mode.rgb_dither(),
                RgbDither::Disabled | RgbDither::Noise
            )
            && Self::COMBINER.admits(shading.combine(), evaluation)
            && other_mode.alpha_compare() == AlphaCompare::None
            && !other_mode.coverage_times_alpha()
            && !other_mode.alpha_coverage_select()
            && !other_mode.image_read_enabled()
            && other_mode.force_blend()
            && !other_mode.clear_on_coverage()
            && other_mode.coverage_destination() == CoverageDestination::Clamp
            && every_blend_cycle_is(blend_state, PASSTHROUGH_CYCLE))
        .then_some(Self {
            aa_en: other_mode.antialias_enabled(),
        })
    }

    #[inline(always)]
    fn pack(dest: &mut [u8], combined: [u8; 4], coverage: Coverage) {
        let packed = (u16::from(combined[0] >> 3) << 11)
            | (u16::from(combined[1] >> 3) << 6)
            | (u16::from(combined[2] >> 3) << 1)
            | u16::from((coverage.stored() >> 2) & 1);
        dest.copy_from_slice(&packed.to_be_bytes());
    }

    /// Writes the combined color with full fragment coverage.
    #[inline(always)]
    pub(super) fn write(self, dest: &mut [u8], combined: [u8; 4]) {
        Self::pack(dest, combined, Coverage::FULL);
    }

    /// Writes the combined color and stores full coverage: with image read
    /// off, memory coverage reads as 8 (`crate::coverage::memory_coverage`),
    /// so `FORCE_BL` with `CVG_DST_CLAMP` saturates.
    #[inline(always)]
    pub(super) fn write_with_coverage(
        self,
        dest: &mut [u8],
        combined: [u8; 4],
        primitive: Coverage,
        memory: Coverage,
    ) -> Coverage {
        if self.aa_en && primitive.count() == 0 {
            return memory;
        }
        Self::pack(dest, combined, Coverage::FULL);
        Coverage::FULL
    }
}
