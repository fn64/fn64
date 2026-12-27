//! Stage-level checks for `closed_programs`: admission is closed over the
//! measured keys, each closed combiner equals the generic combiner, and each
//! closed terminal equals the generic fragment stages and blender. The
//! walk-level differential against the generic oracle lives in
//! `span_programs.rs`.

use super::super::closed_programs::ClosedCombiner;
use super::*;
use crate::combiner::PreparedTwoCycleCombiner;
use crate::targets::fragment::{
    blend_and_write_pixel, blend_and_write_pixel_with_coverage, combine_one_texel,
    combine_one_texel_prepared_two_cycle, TexrectFragmentStages,
};
use crate::Coverage;

struct Key {
    combine: CombineParams,
    mode: OtherMode,
    expected: Expected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expected {
    SourceOver(ClosedCombiner),
    ShadePassthrough,
}

const fn key(low: u32, high: u32, mode_high: u32, mode_low: u32, expected: Expected) -> Key {
    Key {
        combine: CombineParams::from_wire(low, high),
        mode: OtherMode::from_wire(mode_high, mode_low),
        expected,
    }
}

const KEYS: [Key; 6] = [
    key(
        0xfcff_c2a3,
        0xf00c_fe3f,
        0x0018_acff,
        0x0050_4240,
        Expected::SourceOver(ClosedCombiner::TexelEnvLerp),
    ),
    key(
        0xfc30_fe61,
        0x55fe_f379,
        0x0008_ec8f,
        0x0050_4240,
        Expected::SourceOver(ClosedCombiner::PrimEnvByTexel),
    ),
    key(
        0xfc15_96a3,
        0xf0ff_fe38,
        0x0018_ac8f,
        0x0050_4240,
        Expected::SourceOver(ClosedCombiner::FogLerp),
    ),
    key(
        0xfc15_962b,
        0xff2f_ffff,
        0x0008_acef,
        0x0050_4240,
        Expected::SourceOver(ClosedCombiner::TexelTimesShadeAlpha),
    ),
    key(
        0xfc30_b261,
        0xff67_ffff,
        0x0008_ec8f,
        0x0050_4240,
        Expected::SourceOver(ClosedCombiner::PrimTimesTexel),
    ),
    key(
        0xfc45_fea3,
        0xf00f_f83f,
        0x0018_acff,
        0x0f0a_4000,
        Expected::ShadePassthrough,
    ),
];

fn evaluation(mode: OtherMode) -> TexrectCombinerEvaluation {
    admitted_cycle_evaluation(mode.cycle_type()).unwrap()
}

fn select(combine: CombineParams, mode: OtherMode) -> RawTriangleFragmentProgram {
    select_fragment_program(
        ColorTargetFormat::Rgba16,
        &bench_textured_triangle(8.0, 2),
        TexrectShading::new(
            combine,
            Color4::from_wire(0x3a7c_b5ff),
            PrimColor::from_wire(0, 0x8941_d3a7),
        ),
        TexrectBlendRegisters::default().mode_state(mode),
        evaluation(mode),
        FragmentProgramSelection::AdmitExact,
    )
}

fn classify(program: RawTriangleFragmentProgram) -> Option<Expected> {
    match program {
        RawTriangleFragmentProgram::SourceOverRgba16(program) => {
            Some(Expected::SourceOver(program.combiner))
        }
        RawTriangleFragmentProgram::ShadePassthroughRgba16(_) => Some(Expected::ShadePassthrough),
        _ => None,
    }
}

#[test]
fn closed_admission_selects_each_measured_key_and_rejects_neighbours() {
    if !exact_fragment_programs_enabled() {
        return;
    }
    for key in KEYS {
        assert_eq!(
            classify(select(key.combine, key.mode)),
            Some(key.expected),
            "{:?}",
            key.expected
        );
        let (high, low) = (key.mode.high(), key.mode.low());
        let mutated_modes = [
            ("alpha compare threshold", high, low | 1),
            ("CVG_X_ALPHA", high, low ^ (1 << 12)),
            ("ALPHA_CVG_SEL", high, low ^ (1 << 13)),
            ("CLR_ON_CVG", high, low ^ (1 << 7)),
            ("IM_RD", high, low ^ (1 << 6)),
            ("FORCE_BL", high, low & !(1 << 14)),
            ("CVG_DST", high, low ^ (1 << 8)),
            ("blender cycle one P", high, low ^ (1 << 30)),
            ("blender cycle two P", high, low ^ (1 << 28)),
            ("cycle type", high ^ (1 << 20), low),
        ];
        for (name, mode_high, mode_low) in mutated_modes {
            // One-cycle mode evaluates only blender cycle one.
            if name == "blender cycle two P" && key.mode.cycle_type() == crate::CycleType::OneCycle
            {
                continue;
            }
            let mode = OtherMode::from_wire(mode_high, mode_low);
            if mode.cycle_type() == crate::CycleType::Copy
                || mode.cycle_type() == crate::CycleType::Fill
            {
                continue;
            }
            assert_eq!(
                classify(select(key.combine, mode)),
                None,
                "{:?} with {name} mutated must not admit a closed program",
                key.expected
            );
        }
        // Second-slice alpha D changes the evaluated program in every key.
        let combine = CombineParams::from_wire(key.combine.low(), key.combine.high() ^ 1);
        assert_eq!(
            classify(select(combine, key.mode)),
            None,
            "{:?} with alpha D mutated",
            key.expected
        );
        assert!(
            classify(select_fragment_program(
                ColorTargetFormat::Rgba32,
                &bench_textured_triangle(8.0, 2),
                TexrectShading::new(
                    key.combine,
                    Color4::from_wire(0),
                    PrimColor::from_wire(0, 0)
                ),
                TexrectBlendRegisters::default().mode_state(key.mode),
                evaluation(key.mode),
                FragmentProgramSelection::AdmitExact,
            ))
            .is_none(),
            "{:?} on RGBA32",
            key.expected
        );
    }
}

struct Lcg(u64);

impl Lcg {
    fn byte(&mut self) -> u8 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u8
    }

    fn quad(&mut self) -> [u8; 4] {
        [self.byte(), self.byte(), self.byte(), self.byte()]
    }
}

fn unit(color: [u8; 4]) -> [f32; 4] {
    color.map(|channel| f32::from(channel) / 255.0)
}

#[test]
fn closed_combiners_equal_the_generic_combiner() {
    let mut rng = Lcg(0x00c0_4b14);
    for key in KEYS {
        let combiner = match key.expected {
            Expected::SourceOver(combiner) => combiner,
            Expected::ShadePassthrough => ShadePassthroughProgram::COMBINER,
        };
        let evaluation = evaluation(key.mode);
        let check = |env: [u8; 4], prim: [u8; 4], shade: [u8; 4], texel: [u8; 4]| {
            let base = TexrectShading::new(
                key.combine,
                Color4::from_wire(u32::from_be_bytes(env)),
                PrimColor::from_wire(0, u32::from_be_bytes(prim)),
            )
            .validate_combiner_program_for(evaluation.validated_cycles().unwrap(), true)
            .unwrap()
            .base_inputs();
            let inputs = crate::CombinerInputs {
                shade_color: unit(shade),
                ..base
            };
            let closed = combiner.combine(
                inputs.env_color,
                inputs.prim_color,
                inputs.shade_color,
                texel,
            );
            let generic = combine_one_texel(key.combine, inputs, texel, evaluation);
            assert_eq!(
                closed, generic,
                "{combiner:?} env={env:?} prim={prim:?} shade={shade:?} texel={texel:?}"
            );
            if evaluation == TexrectCombinerEvaluation::TwoCycle {
                let prepared = combine_one_texel_prepared_two_cycle(
                    PreparedTwoCycleCombiner::new(key.combine),
                    inputs,
                    texel,
                );
                assert_eq!(closed, prepared, "{combiner:?} prepared two-cycle");
            }
        };
        // Every texel value against every env/prim/shade byte along a
        // diagonal, endpoints included.
        for value in 0..=255u8 {
            for other in 0..=255u8 {
                check(
                    [other, !other, other / 2, other],
                    [!other, other, other.wrapping_mul(3), !other],
                    [other ^ value, value, !value, other],
                    [value, other, value ^ 0x5a, other ^ value],
                );
            }
        }
        for _ in 0..100_000 {
            check(rng.quad(), rng.quad(), rng.quad(), rng.quad());
        }
    }
}

/// Exhaustive-sweep witness that distinguishes `(shade * texel) * prim` from
/// either reassociation in `TexelEnvLerp` alpha: shade=142, texel=142,
/// prim=208 yields alpha 64 in cycle order vs 65 if reassociated. Under
/// two-cycle `0x0050_4240` (`G_RM_XLU_SURF; G_RM_XLU_SURF2`), both blender
/// cycles mix against memory (`c5 << 3`), landing on packed red5 = 20 for
/// source red 0 and resident red5 = 22.
#[test]
fn texel_env_lerp_alpha_order_witness_matches_generic_combiner_and_packed_pixel() {
    let key = &KEYS[0]; // TexelEnvLerp (0xfcff_c2a3 / 0xf00c_fe3f)
    assert!(matches!(
        key.expected,
        Expected::SourceOver(ClosedCombiner::TexelEnvLerp)
    ));
    let env = [0u8, 0, 0, 0];
    let prim = [0u8, 0, 0, 208];
    let shade = [0u8, 0, 0, 142];
    let texel = [0u8, 0, 0, 142];
    let base = TexrectShading::new(
        key.combine,
        Color4::from_wire(u32::from_be_bytes(env)),
        PrimColor::from_wire(0, u32::from_be_bytes(prim)),
    )
    .validate_combiner_program_for(
        TexrectCombinerEvaluation::TwoCycle.validated_cycles().unwrap(),
        true,
    )
    .unwrap()
    .base_inputs();
    let inputs = crate::CombinerInputs {
        shade_color: unit(shade),
        ..base
    };

    let closed = ClosedCombiner::TexelEnvLerp.combine(
        inputs.env_color,
        inputs.prim_color,
        inputs.shade_color,
        texel,
    );
    let generic = combine_one_texel(
        key.combine,
        inputs,
        texel,
        TexrectCombinerEvaluation::TwoCycle,
    );
    let prepared = combine_one_texel_prepared_two_cycle(
        PreparedTwoCycleCombiner::new(key.combine),
        inputs,
        texel,
    );
    assert_eq!(closed[3], 64);
    assert_eq!(closed, generic);
    assert_eq!(closed, prepared);

    let mode = OtherMode::from_wire(0x0018_acff, 0x0050_4240);
    let state = TexrectBlendRegisters::default().mode_state(mode);
    let stages = TexrectFragmentStages::try_new(mode, Color4::from_wire(0)).unwrap();
    let resident_word = (22u16 << 11) | 1;
    let mut fast = resident_word.to_be_bytes();
    let mut reference = resident_word.to_be_bytes();
    write_two_cycle_source_over_weighted_rgba16(&mut fast, closed, closed[3], 1);
    blend_and_write_pixel(
        ColorTargetFormat::Rgba16,
        &mut reference,
        generic,
        state,
        stages,
        0,
        0,
    )
    .unwrap();
    assert_eq!(fast, reference);
    assert_eq!(u16::from_be_bytes(fast) >> 11, 20);
}

/// The integer source-over equals the generic blender's `f32` composite for
/// every weight, every source byte and every resident RGB5 value.
#[test]
fn weighted_source_over_equals_the_generic_blender_for_every_weight() {
    // One-cycle source-over, both dither stages disabled: the blender weight
    // is the combined alpha byte itself.
    let mode = OtherMode::from_wire(0x0008_acff, 0x0050_4240);
    let state = TexrectBlendRegisters::default().mode_state(mode);
    let stages = TexrectFragmentStages::try_new(mode, Color4::from_wire(0)).unwrap();
    for weight in 0..=255u8 {
        for source in 0..=255u8 {
            for five in 0..32u16 {
                let resident =
                    (five << 11) | (((five * 7 + 3) & 0x1f) << 6) | ((31 - five) << 1) | 1;
                let combined = [source, source ^ 0x5a, !source, weight];
                let mut closed = resident.to_be_bytes();
                write_source_over_weighted_rgba16(&mut closed, combined, weight, 1);
                let mut generic = resident.to_be_bytes();
                blend_and_write_pixel(
                    ColorTargetFormat::Rgba16,
                    &mut generic,
                    combined,
                    state,
                    stages,
                    0,
                    0,
                )
                .unwrap();
                assert_eq!(
                    closed, generic,
                    "weight={weight} source={source} five={five}"
                );
            }
        }
    }
}

/// Each closed terminal, at its own measured mode, equals the generic
/// fragment stages over every combined alpha, every ordered-dither cell, a
/// spread of resident pixels, and every primitive/memory coverage pair.
#[test]
fn closed_terminals_equal_the_generic_fragment_stages() {
    if !exact_fragment_programs_enabled() {
        return;
    }
    let mut rng = Lcg(0x007e_41a1);
    for key in KEYS {
        let program = select(key.combine, key.mode);
        let state = TexrectBlendRegisters::default().mode_state(key.mode);
        let stages = TexrectFragmentStages::try_new(key.mode, Color4::from_wire(0)).unwrap();
        for alpha in 0..=255u8 {
            for cell in 0..16u32 {
                let (column, row) = (cell % 4 + 4 * (alpha as u32 % 3), cell / 4);
                let rgb = rng.quad();
                let combined = [rgb[0], rgb[1], rgb[2], alpha];
                for memory_count in 1..=8u8 {
                    let memory = Coverage::new(memory_count);
                    let resident = (u16::from_be_bytes([rgb[3], rng.byte()]) & !1)
                        | u16::from((memory.stored() >> 2) & 1);
                    let mut closed = resident.to_be_bytes();
                    let mut generic = resident.to_be_bytes();
                    match program {
                        RawTriangleFragmentProgram::SourceOverRgba16(program) => {
                            program.write(&mut closed, combined, column, row)
                        }
                        RawTriangleFragmentProgram::ShadePassthroughRgba16(program) => {
                            program.write(&mut closed, combined)
                        }
                        _ => unreachable!("every key admits a closed program"),
                    }
                    blend_and_write_pixel(
                        ColorTargetFormat::Rgba16,
                        &mut generic,
                        combined,
                        state,
                        stages,
                        column,
                        row,
                    )
                    .unwrap();
                    assert_eq!(
                        closed, generic,
                        "{:?} plain alpha={alpha} at ({column},{row})",
                        key.expected
                    );
                    for primitive_count in 0..=8u8 {
                        let primitive = Coverage::new(primitive_count);
                        let mut closed = resident.to_be_bytes();
                        let mut generic = resident.to_be_bytes();
                        let closed_coverage = match program {
                            RawTriangleFragmentProgram::SourceOverRgba16(program) => program
                                .write_with_coverage(
                                    &mut closed,
                                    combined,
                                    column,
                                    row,
                                    primitive,
                                    memory,
                                ),
                            RawTriangleFragmentProgram::ShadePassthroughRgba16(program) => program
                                .write_with_coverage(&mut closed, combined, primitive, memory),
                            _ => unreachable!("every key admits a closed program"),
                        };
                        let generic_coverage = blend_and_write_pixel_with_coverage(
                            ColorTargetFormat::Rgba16,
                            &mut generic,
                            combined,
                            state,
                            stages,
                            column,
                            row,
                            primitive,
                            memory,
                            true,
                        )
                        .unwrap();
                        assert_eq!(
                            (closed, closed_coverage),
                            (generic, generic_coverage),
                            "{:?} tracked alpha={alpha} primitive={primitive_count} \
                             memory={memory_count} at ({column},{row})",
                            key.expected
                        );
                    }
                }
            }
        }
    }
}
