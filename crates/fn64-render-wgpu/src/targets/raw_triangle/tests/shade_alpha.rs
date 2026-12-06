use super::*;

#[test]
fn shade_alpha_combiner_matches_generic_for_every_channel_and_shade_alpha() {
    let evaluation = TexrectCombinerEvaluation::OneCycle;
    let shading = TexrectShading::new(
        SHADE_ALPHA_COMBINE,
        Color4::from_wire(0x172b_93ef),
        PrimColor::from_wire(0, 0xd734_6902),
    );
    let base = shading
        .validate_combiner_program_for(evaluation.validated_cycles().unwrap(), true, true)
        .unwrap()
        .base_inputs();
    let triangle = opaque_textured_strip(0.5);
    let selected = |other_mode, selection| {
        select_fragment_program(
            ColorTargetFormat::Rgba16,
            &triangle,
            shading,
            TexrectBlendRegisters::default().mode_state(other_mode),
            evaluation,
            selection,
        )
    };
    for mode in SHADE_ALPHA_MODES {
        assert_eq!(
            matches!(
                selected(mode, FragmentProgramSelection::AdmitExact),
                RawTriangleFragmentProgram::ShadeAlphaRgba16
            ),
            exact_fragment_programs_enabled()
        );
    }
    // Average and the reserved filter encoding are not admitted.
    for filter in [0x1000, 0x3000] {
        assert!(matches!(
            selected(
                OtherMode::from_wire(
                    (SHADE_ALPHA_MODE.high() & !0x3000) | filter,
                    SHADE_ALPHA_MODE.low()
                ),
                FragmentProgramSelection::AdmitExact,
            ),
            RawTriangleFragmentProgram::GenericTerminal(TriangleCombiner::Generic)
        ));
    }
    assert!(matches!(
        selected(SHADE_ALPHA_MODE, FragmentProgramSelection::GenericOracle),
        RawTriangleFragmentProgram::GenericTerminal(TriangleCombiner::Generic)
    ));
    assert!(matches!(
        selected(
            OtherMode::from_wire(SHADE_ALPHA_MODE.high() ^ 1, SHADE_ALPHA_MODE.low()),
            FragmentProgramSelection::AdmitExact,
        ),
        RawTriangleFragmentProgram::GenericTerminal(TriangleCombiner::Generic)
    ));
    for shade in 0u8..=255 {
        let inputs = crate::CombinerInputs {
            shade_color: [0.125, 0.5, 0.875, f32::from(shade) / 255.0],
            ..base
        };
        for channel in 0u8..=255 {
            let texel = [channel, !channel, channel.rotate_left(3), channel ^ shade];
            assert_eq!(
                combine_texel_rgb_times_shade_alpha(inputs, texel),
                combine_one_texel(SHADE_ALPHA_COMBINE, inputs, texel, evaluation),
                "shade alpha {shade}, texel {texel:?}"
            );
        }
    }
}

/// Bilinear (`0x0008_acff`) and point (`0x0008_8cff`): the filter selects
/// the sampler only, so both share this terminal.
const SHADE_ALPHA_MODES: [OtherMode; 2] = [
    SHADE_ALPHA_MODE,
    OtherMode::from_wire(0x0008_8cff, 0x0f0a_7008),
];

#[test]
fn shade_alpha_terminal_matches_generic_color_and_physical_coverage() {
    for mode in SHADE_ALPHA_MODES {
        shade_alpha_terminal_matches_generic_in(mode);
    }
}

fn shade_alpha_terminal_matches_generic_in(mode: OtherMode) {
    let registers = TexrectBlendRegisters::default();
    let state = registers.mode_state(mode);
    let stages = TexrectFragmentStages::try_new(mode, registers.blend_color()).unwrap();
    for texel_alpha in 0..=u8::MAX {
        let combined = [
            texel_alpha ^ 0x84,
            texel_alpha.rotate_left(3),
            !texel_alpha,
            texel_alpha,
        ];
        for primitive in 0..=8 {
            for stored in 0..=7 {
                let primitive = crate::Coverage::new(primitive);
                let resident = crate::Coverage::from_stored(stored);
                let initial = [0xab, 0xc0 | (stored >> 2)];
                let mut expected = initial;
                let mut actual = initial;
                let generic = blend_and_write_pixel_with_coverage(
                    ColorTargetFormat::Rgba16,
                    &mut expected,
                    combined,
                    state,
                    stages,
                    10,
                    11,
                    primitive,
                    resident,
                    true,
                )
                .unwrap();
                let specialized = write_alpha_weighted_rgba16_with_coverage(
                    &mut actual,
                    combined,
                    primitive,
                    resident,
                );
                assert_eq!(
                    (actual, specialized),
                    (expected, generic),
                    "{mode:?} texel alpha {texel_alpha}, primitive {primitive:?}, resident {resident:?}"
                );
            }
        }
    }
}
