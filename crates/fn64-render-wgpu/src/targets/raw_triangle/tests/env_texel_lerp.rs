use super::*;

const ENV_TEXEL_LERP_COMBINE: CombineParams = CombineParams::from_wire(0xfc51_96a3, 0x112c_fe7f);
const SOURCE_OVER_WRAP_CLEAR_MODE: OtherMode = OtherMode::from_wire(0x0008_acef, 0x0050_41c8);
const SOURCE_OVER_FULL_MODE: OtherMode = OtherMode::from_wire(0x0008_acef, 0x0050_4240);

#[test]
fn env_texel_lerp_admission_accepts_both_measured_modes_and_rejects_variants() {
    let evaluation = TexrectCombinerEvaluation::OneCycle;
    let shading = TexrectShading::new(
        ENV_TEXEL_LERP_COMBINE,
        Color4::from_wire(0x3a7c_b5ff),
        PrimColor::from_wire(0, 0x8941_d3a7),
    );
    let triangle = opaque_textured_strip(0.5);
    let selected = |format, shading, other_mode, eval, selection| {
        select_fragment_program(
            format,
            &triangle,
            shading,
            TexrectBlendRegisters::default().mode_state(other_mode),
            eval,
            selection,
        )
    };

    for (mode, expected_cov) in [
        (
            SOURCE_OVER_WRAP_CLEAR_MODE,
            SourceOverRgba16Coverage::WrapClearOnCoverage,
        ),
        (SOURCE_OVER_FULL_MODE, SourceOverRgba16Coverage::Full),
    ] {
        let program = selected(
            ColorTargetFormat::Rgba16,
            shading,
            mode,
            evaluation,
            FragmentProgramSelection::AdmitExact,
        );
        assert_eq!(
            matches!(
                program,
                RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(p)
                    if p.coverage == expected_cov
            ),
            exact_fragment_programs_enabled(),
            "mode={mode:?} expected={expected_cov:?}"
        );
        assert!(matches!(
            selected(
                ColorTargetFormat::Rgba16,
                shading,
                mode,
                evaluation,
                FragmentProgramSelection::GenericOracle,
            ),
            RawTriangleFragmentProgram::GenericTerminal(TriangleCombiner::Generic)
        ));
    }

    // Mutating format, cycle type, dither, alpha compare, coverage flags,
    // blender selector, or combiner selector must decline admission.
    let rejected_modes = [
        // RGB dither != Disabled
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high() & !(3 << 6),
            SOURCE_OVER_WRAP_CLEAR_MODE.low(),
        ),
        // Alpha dither != Noise
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high() | (3 << 4),
            SOURCE_OVER_WRAP_CLEAR_MODE.low(),
        ),
        // Alpha compare = Threshold
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high(),
            SOURCE_OVER_WRAP_CLEAR_MODE.low() | 1,
        ),
        // CVG_X_ALPHA set
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high(),
            SOURCE_OVER_WRAP_CLEAR_MODE.low() | (1 << 12),
        ),
        // ALPHA_CVG_SEL set
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high(),
            SOURCE_OVER_WRAP_CLEAR_MODE.low() | (1 << 13),
        ),
        // FORCE_BL clear
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high(),
            SOURCE_OVER_WRAP_CLEAR_MODE.low() & !(1 << 14),
        ),
        // IM_RD clear
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high(),
            SOURCE_OVER_WRAP_CLEAR_MODE.low() & !(1 << 6),
        ),
        // CLR_ON_CVG clear with CVG_DST_WRAP
        OtherMode::from_wire(
            SOURCE_OVER_WRAP_CLEAR_MODE.high(),
            SOURCE_OVER_WRAP_CLEAR_MODE.low() & !(1 << 7),
        ),
        // CLR_ON_CVG set with CVG_DST_FULL
        OtherMode::from_wire(
            SOURCE_OVER_FULL_MODE.high(),
            SOURCE_OVER_FULL_MODE.low() | (1 << 7),
        ),
        // CVG_DST_CLAMP
        OtherMode::from_wire(
            SOURCE_OVER_FULL_MODE.high(),
            SOURCE_OVER_FULL_MODE.low() & !(3 << 8),
        ),
        // Blender cycle 1 P != Combined
        OtherMode::from_wire(
            SOURCE_OVER_FULL_MODE.high(),
            SOURCE_OVER_FULL_MODE.low() | (1 << 30),
        ),
    ];
    for mode in rejected_modes {
        assert!(
            !matches!(
                selected(
                    ColorTargetFormat::Rgba16,
                    shading,
                    mode,
                    evaluation,
                    FragmentProgramSelection::AdmitExact,
                ),
                RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(_)
            ),
            "mode {mode:?} must not admit EnvTexelLerpSourceOverRgba16"
        );
    }

    assert!(!matches!(
        selected(
            ColorTargetFormat::Rgba32,
            shading,
            SOURCE_OVER_FULL_MODE,
            evaluation,
            FragmentProgramSelection::AdmitExact,
        ),
        RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(_)
    ));
    assert!(!matches!(
        selected(
            ColorTargetFormat::Rgba16,
            shading,
            OtherMode::from_wire(0x0018_acef, SOURCE_OVER_FULL_MODE.low()),
            TexrectCombinerEvaluation::TwoCycle,
            FragmentProgramSelection::AdmitExact,
        ),
        RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(_)
    ));
    let wrong_combine = TexrectShading::new(
        CombineParams::from_wire(0xfc51_96a3 ^ 1, 0x112c_fe7f),
        Color4::from_wire(0x3a7c_b5ff),
        PrimColor::from_wire(0, 0x8941_d3a7),
    );
    assert!(!matches!(
        selected(
            ColorTargetFormat::Rgba16,
            wrong_combine,
            SOURCE_OVER_FULL_MODE,
            evaluation,
            FragmentProgramSelection::AdmitExact,
        ),
        RawTriangleFragmentProgram::EnvTexelLerpSourceOverRgba16(_)
    ));
}

#[test]
fn env_texel_lerp_combiner_matches_generic_across_domain() {
    let evaluation = TexrectCombinerEvaluation::OneCycle;
    let blend_state = TexrectBlendRegisters::default().mode_state(SOURCE_OVER_FULL_MODE);

    // Exhaustive alpha: all 256 x 256 (prim_a, tex_a) pairs.
    for prim_a in 0u8..=255 {
        let shading = TexrectShading::new(
            ENV_TEXEL_LERP_COMBINE,
            Color4::from_wire(0x007f_ff00),
            PrimColor::from_wire(0, u32::from(prim_a)),
        );
        let program = EnvTexelLerpSourceOverRgba16Program::try_admit(
            ColorTargetFormat::Rgba16,
            shading,
            blend_state,
            evaluation,
            true,
        )
        .unwrap();
        let base = shading
            .validate_combiner_program_for(evaluation.validated_cycles().unwrap(), true)
            .unwrap()
            .base_inputs();
        for tex_a in 0u8..=255 {
            let texel = [tex_a, !tex_a, tex_a.wrapping_mul(3), tex_a];
            assert_eq!(
                program.combine(texel)[3],
                combine_one_texel(ENV_TEXEL_LERP_COMBINE, base, texel, evaluation)[3],
                "prim_a={prim_a} tex_a={tex_a}"
            );
        }
    }

    // Broad RGB sweep covering endpoints, midpoints, and odd primes across all 256 texels.
    let samples: [u8; 12] = [0, 1, 2, 7, 63, 127, 128, 129, 191, 253, 254, 255];
    for &env in &samples {
        for &prim in &samples {
            let shading = TexrectShading::new(
                ENV_TEXEL_LERP_COMBINE,
                Color4::from_wire(
                    (u32::from(env) << 24)
                        | (u32::from(env.wrapping_add(17)) << 16)
                        | (u32::from(!env) << 8)
                        | 0xff,
                ),
                PrimColor::from_wire(
                    0,
                    (u32::from(prim) << 24)
                        | (u32::from(prim.wrapping_add(31)) << 16)
                        | (u32::from(!prim) << 8)
                        | u32::from(prim),
                ),
            );
            let program = EnvTexelLerpSourceOverRgba16Program::try_admit(
                ColorTargetFormat::Rgba16,
                shading,
                blend_state,
                evaluation,
                true,
            )
            .unwrap();
            let base = shading
                .validate_combiner_program_for(evaluation.validated_cycles().unwrap(), true)
                .unwrap()
                .base_inputs();
            for tex in 0u8..=255 {
                let texel = [tex, tex.wrapping_mul(5).wrapping_add(1), !tex, tex ^ prim];
                assert_eq!(
                    program.combine(texel),
                    combine_one_texel(ENV_TEXEL_LERP_COMBINE, base, texel, evaluation),
                    "env={env} prim={prim} tex={tex}"
                );
            }
        }
    }
}

#[test]
fn env_texel_lerp_terminals_match_generic_for_exact_and_non_exact_coverage() {
    let evaluation = TexrectCombinerEvaluation::OneCycle;
    let registers = TexrectBlendRegisters::default();
    let shading = TexrectShading::new(
        ENV_TEXEL_LERP_COMBINE,
        Color4::from_wire(0xd582_3cff),
        PrimColor::from_wire(0, 0x73c9_41e5),
    );
    let base = shading
        .validate_combiner_program_for(evaluation.validated_cycles().unwrap(), true)
        .unwrap()
        .base_inputs();

    for mode in [SOURCE_OVER_WRAP_CLEAR_MODE, SOURCE_OVER_FULL_MODE] {
        let state = registers.mode_state(mode);
        let stages = TexrectFragmentStages::try_new(mode, registers.blend_color()).unwrap();
        let program = EnvTexelLerpSourceOverRgba16Program::try_admit(
            ColorTargetFormat::Rgba16,
            shading,
            state,
            evaluation,
            true,
        )
        .unwrap();

        for alpha in 0u8..=255 {
            let texel = [
                alpha.wrapping_mul(29).wrapping_add(3),
                alpha.wrapping_mul(73).wrapping_add(5),
                alpha.wrapping_mul(191).wrapping_add(11),
                alpha,
            ];
            let generic_combined =
                combine_one_texel(ENV_TEXEL_LERP_COMBINE, base, texel, evaluation);

            // Exact physical coverage path: all primitive (1..=8) x memory (1..=8).
            for primitive_count in 1..=8 {
                for memory_count in 1..=8 {
                    let primitive = crate::Coverage::new(primitive_count);
                    let memory = crate::Coverage::new(memory_count);
                    let resident_word = (u16::from(alpha) << 8)
                        | u16::from(primitive_count << 4)
                        | u16::from(memory_count);
                    let resident = ((resident_word & !1)
                        | u16::from((memory.stored() >> 2) & 1))
                    .to_be_bytes();
                    let mut actual = resident;
                    let actual_cov =
                        program.write_rgba16_with_coverage(&mut actual, texel, primitive, memory);
                    let mut expected = resident;
                    let expected_cov = blend_and_write_pixel_with_coverage(
                        ColorTargetFormat::Rgba16,
                        &mut expected,
                        generic_combined,
                        state,
                        stages,
                        4,
                        9,
                        primitive,
                        memory,
                    )
                    .unwrap();
                    assert_eq!(
                        (actual, actual_cov),
                        (expected, expected_cov),
                        "mode={mode:?} alpha={alpha} primitive={primitive_count} memory={memory_count}"
                    );
                }
            }

            // Non-exact coverage path (`blend_and_write_pixel`), both resident bit-0 values.
            for resident_bit in [0u16, 1u16] {
                let resident = (((u16::from(alpha) << 8) | 0x52) & !1 | resident_bit).to_be_bytes();
                let mut actual = resident;
                program.write_rgba16(&mut actual, texel);
                let mut expected = resident;
                blend_and_write_pixel(
                    ColorTargetFormat::Rgba16,
                    &mut expected,
                    generic_combined,
                    state,
                    stages,
                    4,
                    9,
                )
                .unwrap();
                assert_eq!(
                    actual, expected,
                    "non-exact mode={mode:?} alpha={alpha} resident_bit={resident_bit}"
                );
            }
        }
    }
}

#[test]
fn env_texel_lerp_raster_matches_generic_oracle_with_partial_edge_coverage() {
    // Exercises both a partial-coverage shaded+textured strip (both wrapping
    // and non-wrapping under CLR_ON_CVG + CVG_DST_WRAP) and a multi-row
    // textured+shaded triangle, verifying skipping dead shade interpolation
    // preserves exact color and physical coverage bytes.
    let width = 32u32;
    let height = 24u32;
    let key = key_at(width, height);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let mut tmem = BenchTmem::new();
    // Give source texels opaque alpha. CLR_ON_CVG can still preserve RGB
    // on a narrow strip when only the hidden coverage bits change.
    for odd in tmem.bytes.iter_mut().skip(1).step_by(2) {
        *odd |= 1;
    }
    let tile = bench_tile_binding();
    let shading = TexrectShading::new(
        ENV_TEXEL_LERP_COMBINE,
        Color4::from_wire(0xe7ef_f7ff),
        PrimColor::from_wire(0, 0x80c0_40d8),
    );
    let registers = TexrectBlendRegisters::default();
    let mut resident = Vec::with_capacity((width * height * 2) as usize);
    let mut initial_coverage = ColorCoverageState::unknown(key.extent());
    for idx in 0..(width * height) as usize {
        let mem_cov = ((idx % 8) + 1) as u8;
        let bit = (crate::Coverage::new(mem_cov).stored() >> 2) & 1;
        let word = ((((idx * 37) as u16) & !1) | u16::from(bit)).to_be_bytes();
        resident.extend_from_slice(&word);
        initial_coverage.set_exact(idx, crate::Coverage::new(mem_cov));
    }

    let triangles = [
        opaque_textured_strip(0.25),
        opaque_textured_strip(0.5),
        bench_textured_triangle(18.5, 16),
    ];

    for triangle in &triangles {
        let declared = declared_accesses(key, triangle, None);
        for mode in [SOURCE_OVER_WRAP_CLEAR_MODE, SOURCE_OVER_FULL_MODE] {
            // 1. Exact coverage path.
            let run_exact = |selection| {
                let out = execute_raw_triangle_selected(
                    &candidate,
                    mode,
                    triangle,
                    shading,
                    registers,
                    resident.clone(),
                    &declared,
                    Some(RawTriangleTexture {
                        tile,
                        tmem: &tmem,
                        lut_mode: TextureLutMode::Disabled,
                    }),
                    None,
                    Some(initial_coverage.clone()),
                    selection,
                )
                .unwrap();
                (
                    out.device_bytes().bytes.clone(),
                    out.coverage().cells().to_vec(),
                )
            };
            let specialized = run_exact(FragmentProgramSelection::AdmitExact);
            let generic = run_exact(FragmentProgramSelection::GenericOracle);
            assert_eq!(specialized, generic, "exact coverage raster mode={mode:?}");

            // 2. A fresh CPU seed has only counts 1 and 8.
            let seeded = ColorCoverageState::for_draw(None, key, &resident);
            let specialized_plain = execute_raw_triangle(
                &candidate,
                mode,
                triangle,
                shading,
                registers,
                resident.clone(),
                &declared,
                Some(RawTriangleTexture {
                    tile,
                    tmem: &tmem,
                    lut_mode: TextureLutMode::Disabled,
                }),
                None,
            )
            .unwrap();
            let generic_plain = execute_raw_triangle_generic_oracle(
                &candidate,
                mode,
                triangle,
                shading,
                registers,
                resident.clone(),
                &declared,
                Some(RawTriangleTexture {
                    tile,
                    tmem: &tmem,
                    lut_mode: TextureLutMode::Disabled,
                }),
                None,
            )
            .unwrap();
            assert_eq!(
                specialized_plain.device_bytes().bytes,
                generic_plain.device_bytes().bytes
            );
            assert_eq!(
                specialized_plain.coverage().cells(),
                generic_plain.coverage().cells()
            );
            assert!(
                specialized_plain.device_bytes().bytes.as_ref() != resident.as_slice()
                    || specialized_plain.coverage().cells() != seeded.cells(),
                "draw must mutate color or coverage"
            );
        }
    }
}
