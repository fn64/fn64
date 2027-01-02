use fn64_render_ir::PhysicalMemoryLayout;

use super::*;

const RDRAM_BYTES: u32 = 8 * 1024 * 1024;
const FIXTURE_START: u32 = 0x400;

fn layout() -> PhysicalMemoryLayout {
    PhysicalMemoryLayout::try_new(RDRAM_BYTES).unwrap()
}

fn key_at(start: u32, width: u32, height: u32, format: ColorTargetFormat) -> ColorTargetKey {
    let layout = layout();
    ColorTargetKey::try_new(
        layout.address(start).unwrap(),
        ColorTargetExtent::try_new(width, height).unwrap(),
        format,
    )
    .unwrap()
}

fn full_rectangle(key: ColorTargetKey) -> TargetRectangle {
    TargetRectangle::try_new(0, 0, key.extent().width(), key.extent().height()).unwrap()
}

#[test]
fn exact_row_band_retains_its_target_key_and_half_open_rows() {
    let key = key_at(0, 4, 3, ColorTargetFormat::Rgba16);
    let mut bytes = [0u8; 8];
    let mut coverage = [1u8; 4];
    let band = ExactColorRowBandMut::from_exact_parts(key, 1..2, &mut bytes, &mut coverage);
    assert_eq!(band.key(), key);
    assert_eq!(band.rows(), &(1..2));
}

#[test]
#[should_panic(expected = "lies outside target height")]
fn exact_row_band_rejects_out_of_target_rows_instead_of_clamping() {
    let key = key_at(0, 4, 3, ColorTargetFormat::Rgba16);
    let mut bytes = vec![0u8; key.range().len() as usize];
    let mut coverage = ColorCoverageState::unknown(key.extent());
    coverage.reconcile_unknown_visible(key, &bytes);
    let _ = ExactColorRowBandMut::from_full(key, 2..4, &mut bytes, &mut coverage);
}

#[test]
#[should_panic]
fn exact_row_band_rejects_coverage_above_the_physical_eight_sample_limit() {
    let key = key_at(0, 1, 1, ColorTargetFormat::Rgba16);
    let mut bytes = [0u8; 2];
    let mut coverage = [9u8];
    let _ = ExactColorRowBandMut::from_exact_parts(key, 0..1, &mut bytes, &mut coverage);
}

fn initialized(
    registry: &ColorTargetRegistry,
    key: ColorTargetKey,
) -> InitializedCandidateColorTarget {
    let candidate = registry.begin_candidate(key).unwrap();
    let plan = candidate.plan_rows(full_rectangle(key)).unwrap();
    let pixels = vec![Rgba8::new(255, 0, 0, 255); key.extent().pixels() as usize];
    let completion = completed(&candidate, plan, &pixels);
    candidate
        .admit_completed_initialization(completion)
        .unwrap()
}

fn completed(
    candidate: &CandidateColorTarget,
    plan: ExactRowPlan,
    pixels: &[Rgba8],
) -> CompletedColorTargetWrite {
    CompletedColorTargetWrite {
        key: plan.key,
        generation: plan.generation,
        range: plan.key.range(),
        rectangle: plan.rectangle,
        device_bytes: pack_device_pixels(candidate, pixels).unwrap(),
        coverage: ColorCoverageState::unknown(plan.key.extent()),
    }
}

#[test]
fn exact_4x2_rgba16_rows_cover_the_frozen_fixture_once() {
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    assert_eq!(key.range().start().get(), FIXTURE_START);
    assert_eq!(key.range().end(), 0x410);

    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    assert_eq!(candidate.generation(), TargetGeneration::FIRST);
    let plan = candidate.plan_rows(full_rectangle(key)).unwrap();
    let rows = plan.rows().collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].row(), 0);
    assert_eq!(rows[0].first_pixel(), 0);
    assert_eq!(rows[0].pixel_count(), 4);
    assert_eq!(
        (rows[0].bytes().start().get(), rows[0].bytes().end()),
        (0x400, 0x408)
    );
    assert_eq!(
        (rows[1].bytes().start().get(), rows[1].bytes().end()),
        (0x408, 0x410)
    );

    let completion = completed(&candidate, plan, &[Rgba8::new(255, 0, 0, 255); 8]);
    let initialized = candidate
        .admit_completed_initialization(completion)
        .unwrap();
    let proof = initialized.initialized_region();
    assert_eq!(proof.range(), key.range());
    assert_eq!(proof.rows(), 2);
    assert_eq!(proof.generation(), TargetGeneration::FIRST);
}

#[test]
fn rgba16_oracle_packs_solid_red() {
    let red = Rgba8::new(255, 0, 0, 255);
    let pixels = [red; 8];
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let candidate = registry
        .begin_candidate(key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16))
        .unwrap();
    let packed = pack_device_pixels(&candidate, &pixels).unwrap();
    assert_eq!(packed.device_bytes(), [0xf8, 0x01].repeat(8));
}

#[test]
fn an_intermediate_completion_transfers_its_exact_owned_device_bytes() {
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let plan = candidate.plan_rows(full_rectangle(key)).unwrap();
    let completion = completed(&candidate, plan, &[Rgba8::new(255, 0, 0, 255); 8]);

    assert_eq!(
        completion
            .into_device_color_bytes()
            .into_device_bytes()
            .as_ref(),
        [0xf8, 0x01].repeat(8),
        "moving an intermediate completion must retain every byte exactly"
    );
}

/// The generic pixel oracle has no render-mode or sample-mask input, so it
/// explicitly supplies full coverage. RGBA16 bit 0 must therefore remain one
/// across the alpha 0x7f/0x80 boundary: it is stored coverage bit 2, not
/// primitive alpha (Programming Manual §§15.5.3, 15.5.6, 15.7).
#[test]
fn rgba16_oracle_has_exact_quantization_and_full_coverage_semantics() {
    let pixels = [
        Rgba8::new(0, 0, 0, 0),
        Rgba8::new(255, 255, 255, 255),
        Rgba8::new(171, 92, 37, 127),
        Rgba8::new(171, 92, 37, 128),
    ];
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let candidate = registry
        .begin_candidate(key_at(FIXTURE_START, 4, 1, ColorTargetFormat::Rgba16))
        .unwrap();
    let packed = pack_device_pixels(&candidate, &pixels).unwrap();
    assert_eq!(
        packed.device_bytes(),
        [0x00, 0x01, 0xff, 0xff, 0xaa, 0xc9, 0xaa, 0xc9]
    );
    let unpacked = unpack_device_pixels(ColorTargetFormat::Rgba16, packed.device_bytes()).unwrap();
    assert_eq!(unpacked[0], Rgba8::new(0, 0, 0, 255));
    assert_eq!(unpacked[1], Rgba8::new(255, 255, 255, 255));
    assert_eq!(unpacked[2], Rgba8::new(173, 90, 33, 255));
    assert_eq!(unpacked[3], Rgba8::new(173, 90, 33, 255));
}

#[test]
fn rgba32_oracle_is_byte_exact() {
    let pixels = [Rgba8::new(1, 2, 3, 4), Rgba8::new(0xfe, 0xdc, 0xba, 0x98)];
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let candidate = registry
        .begin_candidate(key_at(FIXTURE_START, 2, 1, ColorTargetFormat::Rgba32))
        .unwrap();
    let packed = pack_device_pixels(&candidate, &pixels).unwrap();
    assert_eq!(packed.device_bytes(), [1, 2, 3, 4, 0xfe, 0xdc, 0xba, 0x98]);
    assert_eq!(
        &*unpack_device_pixels(ColorTargetFormat::Rgba32, packed.device_bytes()).unwrap(),
        &pixels
    );
}

#[test]
fn hostile_target_length_and_address_overflow_are_loud() {
    let extent_error = ColorTargetExtent::try_new(u32::MAX, 2).unwrap_err();
    assert!(matches!(extent_error, TargetError::ExtentOverflow { .. }));

    let hardware_layout = PhysicalMemoryLayout::try_new(0x0100_0000).unwrap();
    let address = hardware_layout.address(0x00ff_fffc).unwrap();
    let error = ColorTargetKey::try_new(
        address,
        ColorTargetExtent::try_new(2, 1).unwrap(),
        ColorTargetFormat::Rgba32,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        TargetError::Address(ValidationError::RangeOutOfBounds { .. })
    ));
}

#[test]
fn hostile_rectangle_overflow_and_bounds_are_loud() {
    assert!(matches!(
        TargetRectangle::try_new(u32::MAX, 0, 1, 1),
        Err(TargetError::RectangleCoordinateOverflow { axis: "x", .. })
    ));
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let outside = TargetRectangle::try_new(3, 1, 2, 1).unwrap();
    assert!(matches!(
        candidate.plan_rows(outside),
        Err(TargetError::RectangleOutOfBounds { .. })
    ));
}

#[test]
fn overlapping_candidate_begins_fresh_and_supersedes_only_at_commit() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let first = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    registry
        .commit_initialized(initialized(&registry, first))
        .unwrap();

    let alias = key_at(FIXTURE_START + 8, 2, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(alias).unwrap();
    assert_eq!(candidate.predecessor(), None);
    assert_eq!(candidate.generation(), TargetGeneration::FIRST);
    assert_eq!(
        registry.residents().len(),
        1,
        "beginning a candidate never mutates residents"
    );
    assert_eq!(registry.residents()[0].key(), first);

    registry
        .commit_initialized(initialized(&registry, alias))
        .unwrap();
    assert_eq!(registry.residents().len(), 1);
    assert_eq!(registry.residents()[0].key(), alias);

    let returning = registry.begin_candidate(first).unwrap();
    assert_eq!(
        returning.predecessor(),
        None,
        "a superseded key never chains from its stale bytes"
    );
    assert_eq!(
        returning.generation().get(),
        2,
        "a returning key continues its generation sequence"
    );
}

#[test]
fn same_bytes_with_a_different_format_supersede_rather_than_reinterpret() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let rgba16 = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    registry
        .commit_initialized(initialized(&registry, rgba16))
        .unwrap();
    let rgba32 = key_at(FIXTURE_START, 2, 2, ColorTargetFormat::Rgba32);
    assert_eq!(rgba16.range(), rgba32.range());
    let candidate = registry.begin_candidate(rgba32).unwrap();
    assert_eq!(candidate.predecessor(), None);
    let resident = registry
        .commit_initialized(initialized(&registry, rgba32))
        .unwrap();
    assert_eq!(resident.key(), rgba32);
    assert_eq!(
        resident.device_bytes().device_bytes(),
        [0xff, 0, 0, 0xff].repeat(4)
    );
    assert_eq!(registry.residents().len(), 1);
}

#[test]
fn supersession_counts_toward_capacity_only_once() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let first = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    registry
        .commit_initialized(initialized(&registry, first))
        .unwrap();
    let overlapping = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba32);
    registry
        .commit_initialized(initialized(&registry, overlapping))
        .unwrap();
    assert_eq!(registry.residents().len(), 1);
    let disjoint = key_at(0x8000, 4, 2, ColorTargetFormat::Rgba16);
    registry.pin_transaction_targets(&[overlapping, disjoint]);
    registry
        .commit_initialized(initialized(&registry, disjoint))
        .expect("a transaction holding every resident installs past capacity");
    assert_eq!(resident_keys(&registry), [overlapping, disjoint]);
}

#[test]
fn execution_batch_treats_a_key_superseded_in_task_as_seedless() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let a = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let b = key_at(FIXTURE_START + 8, 4, 2, ColorTargetFormat::Rgba16);
    registry.commit_initialized(initialized(&registry, a)).unwrap();

    let mut batch = ColorTargetExecutionBatch::new();
    let (a1, a1_input) = batch.begin_candidate(&registry, a).unwrap();
    assert_eq!(a1_input, TaskColorInput::DurableRegistry);
    assert_eq!(a1.predecessor(), Some(TargetGeneration::FIRST));
    let (b1, b1_input) = batch.begin_candidate(&registry, b).unwrap();
    assert_eq!(
        b1_input,
        TaskColorInput::SupersededInTask { by: a },
        "b's overlap was written earlier in the task, so its guest seed alone is stale"
    );
    assert_eq!(b1.predecessor(), None);
    assert_eq!(b1.generation(), TargetGeneration::FIRST);
    let (a2, a2_input) = batch.begin_candidate(&registry, a).unwrap();
    assert_eq!(a2_input, TaskColorInput::SupersededInTask { by: b });
    assert_eq!(a2.predecessor(), None);
    assert_eq!(a2.generation().get(), 3);

    for (candidate, colour) in [
        (a1, Rgba8::new(255, 0, 0, 255)),
        (b1, Rgba8::new(0, 255, 0, 255)),
        (a2, Rgba8::new(0, 0, 255, 255)),
    ] {
        let key = candidate.key();
        let plan = candidate.plan_rows(full_rectangle(key)).unwrap();
        let pixels = vec![colour; key.extent().pixels() as usize];
        let completion = completed(&candidate, plan, &pixels);
        registry
            .commit_initialized(candidate.admit_completed_initialization(completion).unwrap())
            .unwrap();
    }
    assert_eq!(registry.residents().len(), 1);
    assert_eq!(registry.residents()[0].key(), a);
    assert_eq!(registry.residents()[0].generation().get(), 3);
}

#[test]
fn eight_bit_color_image_size_selects_intensity_storage() {
    for format in [
        ImageFormat::Rgba,
        ImageFormat::ColorIndex,
        ImageFormat::Intensity,
        ImageFormat::IntensityAlpha,
        ImageFormat::Yuv,
    ] {
        let target = ColorTargetFormat::try_from_rdp(format, PixelSize::Bits8).unwrap();
        assert_eq!(target, ColorTargetFormat::Index8);
        assert_eq!(target.bytes_per_pixel(), 1);
    }
}

#[test]
fn unsupported_rdp_formats_never_enter_target_ownership() {
    for (format, size) in [
        (ImageFormat::Yuv, PixelSize::Bits16),
        (ImageFormat::ColorIndex, PixelSize::Bits4),
        (ImageFormat::IntensityAlpha, PixelSize::Bits16),
        (ImageFormat::Intensity, PixelSize::Bits4),
        (ImageFormat::Rgba, PixelSize::Bits4),
    ] {
        assert!(matches!(
            ColorTargetFormat::try_from_rdp(format, size),
            Err(TargetError::UnsupportedColorTargetFormat { .. })
        ));
    }
}

#[test]
fn a_partial_new_target_completion_is_admitted_and_names_what_it_covered() {
    // **Retargeted, not deleted.** This used to assert
    // `PartialNewTargetInitialization` -- that a brand-new target could not
    // become resident from a partial rectangle. That refusal is gone: the
    // pixels outside the rectangle now come from the guest's own
    // framebuffer (see `targets/fill.rs` and
    // `docs/rt64/RT64-FILL-PARTIAL-SEED.md`), so a partial completion is
    // ordinary rather than unrepresentable.
    //
    // What replaces it is the fact a later reader actually needs, and which
    // the old `rows` count could not express: the proof must name WHICH
    // rectangle this generation covered. `rows` is a height with no origin,
    // so it cannot distinguish "row 0" from "row 1"; `covered` can, and
    // this fixture uses a rectangle at a nonzero origin so the two answers
    // genuinely differ.
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    let rectangle = TargetRectangle::try_new(0, 1, 4, 1).unwrap();
    let partial = candidate.plan_rows(rectangle).unwrap();
    let completion = completed(&candidate, partial, &[Rgba8::new(255, 0, 0, 255); 8]);
    let initialized = candidate
        .admit_completed_initialization(completion)
        .unwrap();
    assert_eq!(
        initialized.initialized_region().covered(),
        rectangle,
        "the proof must name the covered rectangle, origin included"
    );
    assert!(
        !initialized.initialized_region().is_full(key.extent()),
        "a one-row completion of a two-row target is not full"
    );
}

#[test]
fn partial_resident_update_is_admitted_when_the_byte_buffer_still_covers_the_full_target() {
    // A resident (predecessor.is_some()) candidate may complete a partial
    // rectangle, unlike a brand-new target (see
    // partial_new_target_rejection_is_loud_and_non_publishing above) --
    // provided its DeviceColorBytes buffer is still full-extent-sized (the
    // byte-length check earlier in admit_completed_initialization already
    // enforces that). See targets/fill.rs's execute_fill_rectangle for the
    // real read-modify-write producer of such a buffer; this test exercises
    // the lower-level admission API directly.
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    registry
        .commit_initialized(initialized(&registry, key))
        .unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let partial = candidate
        .plan_rows(TargetRectangle::try_new(0, 1, 4, 1).unwrap())
        .unwrap();
    let completion = completed(&candidate, partial, &[Rgba8::new(0, 255, 0, 255); 8]);
    let initialized = candidate
        .admit_completed_initialization(completion)
        .unwrap();
    assert_eq!(initialized.initialized_region().rows(), 1);
    let resident = registry.commit_initialized(initialized).unwrap();
    assert_eq!(resident.generation(), TargetGeneration(2));
    assert_eq!(
        resident.device_bytes().device_bytes(),
        [0x07, 0xC1].repeat(8) // full 8-pixel buffer, all green (from `completed`'s fixed pixels)
    );
}

#[test]
fn device_byte_domain_rejects_short_and_long_pixel_sets() {
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(key).unwrap();
    for actual in [7, 9] {
        assert!(matches!(
            pack_device_pixels(
                &candidate,
                &vec![Rgba8::new(255, 0, 0, 255); actual]
            ),
            Err(TargetError::PixelCountMismatch {
                expected: 8,
                actual: observed,
                ..
            }) if observed == actual
        ));
    }
}

#[test]
fn forged_completion_key_generation_and_range_are_rejected() {
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let other = key_at(0x800, 4, 2, ColorTargetFormat::Rgba16);

    for corruption in 0..3 {
        let candidate = registry.begin_candidate(key).unwrap();
        let plan = candidate.plan_rows(full_rectangle(key)).unwrap();
        let mut completion = completed(&candidate, plan, &[Rgba8::new(255, 0, 0, 255); 8]);
        match corruption {
            0 => completion.key = other,
            1 => completion.generation = TargetGeneration(2),
            2 => completion.range = other.range(),
            _ => unreachable!(),
        }
        assert!(matches!(
            candidate.admit_completed_initialization(completion),
            Err(TargetError::InitializationPlanMismatch { .. })
        ));
    }
}

#[test]
fn forged_completed_byte_format_binding_and_lengths_are_rejected() {
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let other = key_at(0x800, 4, 2, ColorTargetFormat::Rgba16);

    for corruption in 0..5 {
        let candidate = registry.begin_candidate(key).unwrap();
        let plan = candidate.plan_rows(full_rectangle(key)).unwrap();
        let mut completion = completed(&candidate, plan, &[Rgba8::new(255, 0, 0, 255); 8]);
        match corruption {
            0 => completion.device_bytes.key = other,
            1 => completion.device_bytes.generation = TargetGeneration(2),
            2 => completion.device_bytes.format = ColorTargetFormat::Rgba32,
            3 => completion.device_bytes.bytes = Arc::new(vec![0; 15]),
            4 => completion.device_bytes.bytes = Arc::new(vec![0; 17]),
            _ => unreachable!(),
        }
        let result = candidate.admit_completed_initialization(completion);
        if corruption < 3 {
            assert!(matches!(
                result,
                Err(TargetError::CompletedByteDomainMismatch { .. })
            ));
        } else {
            assert!(matches!(
                result,
                Err(TargetError::CompletedByteLengthMismatch { expected: 16, .. })
            ));
        }
    }
}

#[test]
fn candidate_generation_promotes_once_and_stale_peer_is_rejected() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let first = initialized(&registry, key);
    assert_eq!(
        registry
            .commit_initialized(first)
            .unwrap()
            .generation()
            .get(),
        1
    );

    let candidate_a = registry.begin_candidate(key).unwrap();
    let candidate_b = registry.begin_candidate(key).unwrap();
    assert_eq!(candidate_a.generation().get(), 2);
    assert_eq!(candidate_b.generation().get(), 2);
    let plan_a = candidate_a.plan_rows(full_rectangle(key)).unwrap();
    let plan_b = candidate_b.plan_rows(full_rectangle(key)).unwrap();
    let pixels = [Rgba8::new(255, 0, 0, 255); 8];
    let completion_a = completed(&candidate_a, plan_a, &pixels);
    let completion_b = completed(&candidate_b, plan_b, &pixels);
    let initialized_a = candidate_a
        .admit_completed_initialization(completion_a)
        .unwrap();
    let initialized_b = candidate_b
        .admit_completed_initialization(completion_b)
        .unwrap();
    assert_eq!(
        registry
            .commit_initialized(initialized_a)
            .unwrap()
            .generation()
            .get(),
        2
    );
    assert!(matches!(
        registry.commit_initialized(initialized_b),
        Err(TargetError::StaleCandidateGeneration {
            expected_predecessor: Some(TargetGeneration(1)),
            actual_resident: Some(TargetGeneration(2)),
            ..
        })
    ));
    assert_eq!(registry.residents()[0].generation().get(), 2);
}

#[test]
fn execution_batch_reserves_successors_without_publishing_placeholder_bytes() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let (first, second) = {
        let mut batch = ColorTargetExecutionBatch::new();
        let (first, first_input) = batch.begin_candidate(&registry, key).unwrap();
        let (second, second_input) = batch.begin_candidate(&registry, key).unwrap();
        assert_eq!(first_input, TaskColorInput::DurableRegistry);
        assert_eq!(second_input, TaskColorInput::PriorTaskCheckpoint);
        assert_eq!(first.generation().get(), 1);
        assert_eq!(first.predecessor(), None);
        assert_eq!(second.generation().get(), 2);
        assert_eq!(second.predecessor(), Some(first.generation()));
        assert!(registry.residents().is_empty());
        (first, second)
    };

    let first_plan = first.plan_rows(full_rectangle(key)).unwrap();
    let first_completed = completed(&first, first_plan, &[Rgba8::new(255, 0, 0, 255); 8]);
    registry
        .commit_initialized(
            first
                .admit_completed_initialization(first_completed)
                .unwrap(),
        )
        .unwrap();

    let second_plan = second.plan_rows(full_rectangle(key)).unwrap();
    let second_completed = completed(&second, second_plan, &[Rgba8::new(0, 255, 0, 255); 8]);
    registry
        .commit_initialized(
            second
                .admit_completed_initialization(second_completed)
                .unwrap(),
        )
        .unwrap();
    assert_eq!(registry.residents()[0].generation().get(), 2);
}

#[test]
fn task_color_shadow_chains_completed_targets() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let (first, second) = {
        let mut batch = ColorTargetExecutionBatch::new();
        let (first, _) = batch.begin_candidate(&registry, key).unwrap();
        let (second, _) = batch.begin_candidate(&registry, key).unwrap();
        (first, second)
    };
    let first_plan = first.plan_rows(full_rectangle(key)).unwrap();
    let first_completion = completed(&first, first_plan, &[Rgba8::new(255, 0, 0, 255); 8]);
    let first = first
        .admit_completed_initialization(first_completion)
        .unwrap();
    let second_plan = second.plan_rows(full_rectangle(key)).unwrap();
    let second_completion = completed(&second, second_plan, &[Rgba8::new(0, 255, 0, 255); 8]);
    let second = second
        .admit_completed_initialization(second_completion)
        .unwrap();

    let expected_final_bytes = second.device_bytes().device_bytes().to_vec();
    registry
        .commit_task_shadow(&first, std::iter::empty())
        .unwrap();
    let resident = registry
        .commit_task_shadow(&second, std::iter::empty())
        .unwrap();

    assert_eq!(resident.generation().get(), 2);
    assert_eq!(resident.device_bytes().device_bytes(), expected_final_bytes);
}

#[test]
fn task_color_shadow_rejects_a_missing_generation_edge() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let first = initialized(&registry, key);
    let independently_planned = initialized(&registry, key);
    registry
        .commit_task_shadow(&first, std::iter::empty())
        .unwrap();
    assert!(matches!(
        registry.commit_task_shadow(&independently_planned, std::iter::empty()),
        Err(TargetError::StaleCandidateGeneration {
            expected_predecessor: None,
            actual_resident: Some(TargetGeneration(1)),
            ..
        })
    ));
}

#[test]
fn exhausted_generation_rejects_a_successor_candidate() {
    let key = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let proof = InitializedRegionProof {
        covered: TargetRectangle::try_new(0, 0, 1, 1).unwrap(),
        range: key.range(),
        rows: key.extent().height(),
        generation: TargetGeneration(u64::MAX),
    };
    let registry = ColorTargetRegistry {
        layout: layout(),
        capacity: NonZeroUsize::new(1).unwrap(),
        residents: vec![ResidentColorTarget {
            key,
            generation: TargetGeneration(u64::MAX),
            initialized: proof,
            storage: ResidentColorStorage::HostMaterialized {
                device_bytes: DeviceColorBytes {
                    key,
                    generation: TargetGeneration(u64::MAX),
                    format: ColorTargetFormat::Rgba16,
                    bytes: Arc::new(vec![0; key.range().len() as usize]),
                },
                coverage: ColorCoverageState::unknown(key.extent()),
            },
            rdram: ResidentRdram::Committed,
            hidden_fully_published: false,
        }],
        retired_watermark: 0,
        transaction_pins: Vec::new(),
        hidden_coverage: Arc::new(RdramHiddenCoverage::new(layout())),
        depth_buffers: Arc::new(RdramDepthBuffers::default()),
    };
    assert!(matches!(
        registry.begin_candidate(key),
        Err(TargetError::GenerationExhausted {
            current: TargetGeneration(u64::MAX),
            ..
        })
    ));
}

#[test]
fn independently_planned_overlapping_targets_commit_in_order() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let first = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let overlapping = key_at(FIXTURE_START + 8, 2, 2, ColorTargetFormat::Rgba16);
    let first_initialized = initialized(&registry, first);
    let overlapping_initialized = initialized(&registry, overlapping);
    registry.commit_initialized(first_initialized).unwrap();
    registry.commit_initialized(overlapping_initialized).unwrap();
    assert_eq!(registry.residents().len(), 1);
    assert_eq!(registry.residents()[0].key(), overlapping);
}

#[test]
fn initialization_plan_cannot_cross_target_or_generation() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let first = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    registry
        .commit_initialized(initialized(&registry, first))
        .unwrap();
    let second = key_at(0x800, 4, 2, ColorTargetFormat::Rgba16);

    let first_candidate = registry.begin_candidate(first).unwrap();
    let second_candidate = registry.begin_candidate(second).unwrap();
    let alien_plan = second_candidate.plan_rows(full_rectangle(second)).unwrap();
    let alien_completion = completed(
        &second_candidate,
        alien_plan,
        &[Rgba8::new(255, 0, 0, 255); 8],
    );
    assert!(matches!(
        first_candidate.admit_completed_initialization(alien_completion),
        Err(TargetError::InitializationPlanMismatch { .. })
    ));
}

/// #374: two retail buffers sit flush against the top of 8 MiB with fewer
/// rows than the 240-row host target. The key keeps exactly the resident
/// rows; a buffer with room for the whole target keeps the configured
/// height; a base with no complete row left is refused by name, and a zero
/// configured height stays `ZeroExtent`.
#[test]
fn bound_color_image_key_stops_at_the_last_resident_row() {
    let layout = PhysicalMemoryLayout::try_new(0x80_0000).unwrap();
    let bind = |address: u32, height: u32| {
        let image = ColorImage::from_wire(
            ImageFormat::Rgba,
            PixelSize::Bits16,
            320,
            layout.address(address).unwrap(),
        );
        ColorTargetKey::bind_color_image(image, height)
    };
    for (address, rows) in [(0x7d_da00, 220), (0x7d_d000, 224), (0x6b_a000, 240)] {
        let key = bind(address, 240).unwrap();
        assert_eq!(key.extent(), ColorTargetExtent::try_new(320, rows).unwrap());
        assert!(key.range().end() <= 0x80_0000, "{address:#x}");
    }
    assert_eq!(bind(0x7d_da00, 240).unwrap().range().end(), 0x80_0000);
    assert_eq!(
        bind(0x80_0000 - 0x200, 240),
        Err(TargetError::NoRowInInstalledRdram {
            start: 0x80_0000 - 0x200,
            row_bytes: 640,
        })
    );
    assert!(matches!(bind(0x7d_da00, 0), Err(TargetError::ZeroExtent { .. })));
}

#[test]
fn m3_2_color_image_maps_without_losing_its_physical_layout() {
    let image = ColorImage::from_wire(
        ImageFormat::Rgba,
        PixelSize::Bits16,
        4,
        layout().address(FIXTURE_START).unwrap(),
    );
    let key = ColorTargetKey::bind_color_image(image, 2).unwrap();
    assert_eq!(key.address(), image.address());
    assert_eq!(key.extent(), ColorTargetExtent::try_new(4, 2).unwrap());
    assert_eq!(key.format(), ColorTargetFormat::Rgba16);
    assert_eq!(
        (key.range().start().get(), key.range().end()),
        (0x400, 0x410)
    );
}

#[test]
fn malformed_device_byte_lengths_are_rejected() {
    assert!(matches!(
        unpack_device_pixels(ColorTargetFormat::Rgba16, &[0]),
        Err(TargetError::PixelByteLength {
            required_multiple: 2,
            ..
        })
    ));
    assert!(matches!(
        unpack_device_pixels(ColorTargetFormat::Rgba32, &[0, 1, 2]),
        Err(TargetError::PixelByteLength {
            required_multiple: 4,
            ..
        })
    ));
}

#[test]
fn registry_capacity_and_memory_layout_are_explicit() {
    assert!(matches!(
        ColorTargetRegistry::try_new(layout(), 0),
        Err(TargetError::ZeroRegistryCapacity)
    ));
    let registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let other_layout = PhysicalMemoryLayout::try_new(4 * 1024 * 1024).unwrap();
    let key = ColorTargetKey::try_new(
        other_layout.address(FIXTURE_START).unwrap(),
        ColorTargetExtent::try_new(4, 2).unwrap(),
        ColorTargetFormat::Rgba16,
    )
    .unwrap();
    assert!(matches!(
        registry.begin_candidate(key),
        Err(TargetError::MemoryLayoutMismatch { .. })
    ));
}

#[test]
fn adjacent_targets_do_not_alias() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let first = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    registry
        .commit_initialized(initialized(&registry, first))
        .unwrap();
    let adjacent = key_at(first.range().end(), 4, 2, ColorTargetFormat::Rgba16);
    let candidate = registry.begin_candidate(adjacent).unwrap();
    assert_eq!(candidate.generation(), TargetGeneration::FIRST);
}

#[test]
fn retired_generation_cannot_be_reused_by_stale_predecessorless_candidate() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let a = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let b = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba32);

    // Prepare two generation-1 candidates for absent A.
    let first_a = initialized(&registry, a);
    let stale_a = initialized(&registry, a);
    assert_eq!(first_a.generation(), TargetGeneration::FIRST);
    assert_eq!(stale_a.generation(), TargetGeneration::FIRST);

    // Commit first A, then supersede A with B.
    registry.commit_initialized(first_a).unwrap();
    let first_b = initialized(&registry, b);
    registry.commit_initialized(first_b).unwrap();

    // Even though A is absent again, the pre-eviction generation-1 candidate
    // must be rejected as stale instead of reusing a retired generation.
    assert!(matches!(
        registry.commit_initialized(stale_a),
        Err(TargetError::StaleCandidateGeneration {
            key,
            expected_predecessor: None,
            actual_resident: None,
        }) if key == a
    ));

    // A freshly minted candidate for A advances above the retired watermark.
    let fresh_a = registry.begin_candidate(a).unwrap();
    assert!(fresh_a.generation().get() > TargetGeneration::FIRST.get());
    assert_eq!(fresh_a.predecessor(), None);
}

#[test]
fn task_batch_capacity_accounts_for_earlier_supersession_of_multiple_residents() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let a = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let b = key_at(a.range().end(), 4, 2, ColorTargetFormat::Rgba16);
    // C spans both A and B (8x2 RGBA16 = 32 bytes covering both 16-byte targets).
    let c = key_at(FIXTURE_START, 8, 2, ColorTargetFormat::Rgba16);
    let d = key_at(c.range().end(), 4, 2, ColorTargetFormat::Rgba16);

    registry.commit_initialized(initialized(&registry, a)).unwrap();
    registry.commit_initialized(initialized(&registry, b)).unwrap();
    assert_eq!(registry.residents().len(), 2);

    let mut batch = ColorTargetExecutionBatch::new();
    let (cand_c, _) = batch.begin_candidate(&registry, c).unwrap();
    assert_eq!(cand_c.predecessor(), None);
    // Final resident set is {C, D} (size 2 == capacity), so D must be admitted.
    let (cand_d, _) = batch.begin_candidate(&registry, d).unwrap();
    assert_eq!(cand_d.predecessor(), None);
}

/// Installs `key`'s next generation filled with `colour`, chaining from
/// whatever the registry holds.
fn install_filled(registry: &mut ColorTargetRegistry, key: ColorTargetKey, colour: Rgba8) {
    let candidate = registry.begin_candidate(key).unwrap();
    let plan = candidate.plan_rows(full_rectangle(key)).unwrap();
    let pixels = vec![colour; key.extent().pixels() as usize];
    let completion = completed(&candidate, plan, &pixels);
    let initialized = candidate.admit_completed_initialization(completion).unwrap();
    registry.commit_initialized(initialized).unwrap();
}

fn resident_keys(registry: &ColorTargetRegistry) -> Vec<ColorTargetKey> {
    registry.residents().iter().map(ResidentColorTarget::key).collect()
}

#[test]
fn capacity_eviction_retires_the_least_recently_installed_resident() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let a = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let b = key_at(FIXTURE_START + 0x100, 4, 2, ColorTargetFormat::Rgba16);
    let c = key_at(FIXTURE_START + 0x200, 4, 2, ColorTargetFormat::Rgba16);
    let red = Rgba8::new(255, 0, 0, 255);
    install_filled(&mut registry, a, red);
    install_filled(&mut registry, b, red);
    install_filled(&mut registry, b, red);
    install_filled(&mut registry, a, red);
    let b_last = registry.residents()[0].generation();
    assert_eq!(resident_keys(&registry), [b, a], "install order, oldest first");

    install_filled(&mut registry, c, red);
    assert_eq!(resident_keys(&registry), [a, c]);
    assert_eq!(registry.retired_watermark(), b_last.get());

    let returning = registry.begin_candidate(b).unwrap();
    assert_eq!(returning.predecessor(), None, "an evicted key seeds from guest memory");
    assert!(
        returning.generation() > b_last,
        "a returning key continues past every generation it had"
    );
}

#[test]
fn capacity_eviction_never_picks_a_target_the_transaction_holds() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let a = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let b = key_at(FIXTURE_START + 0x100, 4, 2, ColorTargetFormat::Rgba16);
    let c = key_at(FIXTURE_START + 0x200, 4, 2, ColorTargetFormat::Rgba16);
    let red = Rgba8::new(255, 0, 0, 255);
    install_filled(&mut registry, a, red);
    install_filled(&mut registry, b, red);
    let a_resident = registry.residents()[0].generation();

    // The transaction writes C, then A. A is the least recently installed
    // resident, but its later write was planned against its residency.
    registry.pin_transaction_targets(&[c, a]);
    let mut batch = ColorTargetExecutionBatch::new();
    let (c_candidate, c_input) = batch.begin_candidate(&registry, c).unwrap();
    let (a_candidate, a_input) = batch.begin_candidate(&registry, a).unwrap();
    assert_eq!(c_input, TaskColorInput::DurableRegistry);
    assert_eq!(c_candidate.predecessor(), None);
    assert_eq!(a_input, TaskColorInput::DurableRegistry);
    assert_eq!(a_candidate.predecessor(), Some(a_resident));

    for candidate in [c_candidate, a_candidate] {
        let plan = candidate.plan_rows(full_rectangle(candidate.key())).unwrap();
        let pixels = vec![red; candidate.key().extent().pixels() as usize];
        let completion = completed(&candidate, plan, &pixels);
        let initialized = candidate.admit_completed_initialization(completion).unwrap();
        registry.commit_initialized(initialized).unwrap();
    }
    assert_eq!(resident_keys(&registry), [c, a], "B was the victim");

    // A transaction that alone needs more targets than the registry retains
    // installs past capacity: B evicts C, and D finds A and B held by the
    // transaction, so it grows the registry and A keeps its resident.
    let d = key_at(FIXTURE_START + 0x300, 4, 2, ColorTargetFormat::Rgba16);
    registry.pin_transaction_targets(&[b, d, a]);
    let a_resident = registry.residents()[1].generation();
    let mut batch = ColorTargetExecutionBatch::new();
    let planned = [b, d, a].map(|key| batch.begin_candidate(&registry, key).unwrap());
    let predecessors = planned.each_ref().map(|(candidate, _)| candidate.predecessor());
    assert_eq!(predecessors, [None, None, Some(a_resident)]);
    for (candidate, _) in planned {
        let plan = candidate.plan_rows(full_rectangle(candidate.key())).unwrap();
        let pixels = vec![red; candidate.key().extent().pixels() as usize];
        let completion = completed(&candidate, plan, &pixels);
        let initialized = candidate.admit_completed_initialization(completion).unwrap();
        registry.commit_initialized(initialized).unwrap();
    }
    assert_eq!(resident_keys(&registry), [b, d, a]);

    // The next transaction's new key evicts one unpinned resident again.
    let e = key_at(FIXTURE_START + 0x400, 4, 2, ColorTargetFormat::Rgba16);
    registry.pin_transaction_targets(&[e]);
    install_filled(&mut registry, e, red);
    assert_eq!(resident_keys(&registry), [d, a, e], "B was the victim");
}

#[test]
fn capacity_eviction_refuses_a_resident_ahead_of_rdram() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let a = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let b = key_at(FIXTURE_START + 0x100, 4, 2, ColorTargetFormat::Rgba16);
    install_filled(&mut registry, a, Rgba8::new(255, 0, 0, 255));
    registry.mark_resident_ahead_of_rdram(a);
    assert_eq!(
        registry.begin_candidate(b),
        Err(TargetError::RegistryFull {
            capacity: 1,
            candidate: b,
            cause: RegistryFullCause::ResidentAheadOfRdram { resident: a },
        })
    );
    registry.mark_resident_rdram_committed(a);
    install_filled(&mut registry, b, Rgba8::new(0, 255, 0, 255));
    assert_eq!(resident_keys(&registry), [b]);
}

#[test]
fn capacity_eviction_keeps_depth_source_and_hidden_coverage() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 1).unwrap();
    let a = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let b = key_at(FIXTURE_START + 0x100, 4, 2, ColorTargetFormat::Rgba16);
    install_filled(&mut registry, a, Rgba8::new(255, 255, 255, 255));
    let a_bytes = registry.residents()[0]
        .device_bytes()
        .device_bytes()
        .to_vec();
    let coverage_before = registry.project_coverage(a, &a_bytes);

    install_filled(&mut registry, b, Rgba8::new(0, 255, 0, 255));
    assert_eq!(resident_keys(&registry), [b]);
    assert_eq!(
        registry.depth_surface(a.address().get(), a.extent()),
        Some(unpack_fill_depth_bytes(&a_bytes).as_slice()),
        "an evicted RGBA16 resident stays its footprint's depth source"
    );
    assert_eq!(registry.project_coverage(a, &a_bytes), coverage_before);
}

#[test]
fn linear_depth_clear_in_a_different_color_view_preserves_unwritten_cells() {
    let narrow = key_at(FIXTURE_START, 2, 2, ColorTargetFormat::Rgba16);
    let wide = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let mut buffers = RdramDepthBuffers::default();
    let drawn = DepthCell::image(123, 5);
    buffers.surfaces.insert(
        FIXTURE_START,
        DepthSurface {
            extent: narrow.extent(),
            cells: Arc::new(vec![drawn; 4]),
        },
    );
    let far = unpack_fill_depth_halfword(0xfffc);
    let bytes = [0xff, 0xfc].repeat(8);
    buffers.sync_on_color_write_rect(wide, &bytes, TargetRectangle::try_new(1, 0, 1, 2).unwrap());
    let surface = &buffers.surfaces[&FIXTURE_START];
    assert_eq!(surface.extent, wide.extent());
    assert_eq!(
        surface.cells.as_slice(),
        &[drawn, far, drawn, drawn, far, far, far, far]
    );
    buffers.sync_on_color_write_rect(
        narrow,
        &[0; 8],
        TargetRectangle::try_new(0, 0, 2, 2).unwrap(),
    );
    let surface = &buffers.surfaces[&FIXTURE_START];
    assert_eq!(&surface.cells[..4], &[unpack_fill_depth_halfword(0); 4]);
    assert_eq!(&surface.cells[4..], &[far; 4]);
}

#[test]
fn linear_depth_clear_past_a_short_prefix_extends_the_surface() {
    let short = key_at(FIXTURE_START, 4, 1, ColorTargetFormat::Rgba16);
    let wide = key_at(FIXTURE_START, 4, 2, ColorTargetFormat::Rgba16);
    let mut buffers = RdramDepthBuffers::default();
    let drawn = DepthCell::image(123, 5);
    buffers.surfaces.insert(
        FIXTURE_START,
        DepthSurface {
            extent: short.extent(),
            cells: Arc::new(vec![drawn; 4]),
        },
    );
    let bytes = [0xff, 0xfc].repeat(8);
    buffers.sync_on_color_write_rect(wide, &bytes, TargetRectangle::try_new(0, 1, 4, 1).unwrap());
    let surface = &buffers.surfaces[&FIXTURE_START];
    assert_eq!(surface.extent, wide.extent());
    assert_eq!(&surface.cells[..4], &[drawn; 4]);
    assert_eq!(
        &surface.cells[4..],
        &[unpack_fill_depth_halfword(0xfffc); 4]
    );
}

#[test]
fn a_covered_depth_surface_is_dropped_without_its_pending_cells() {
    let mut registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let extent = ColorTargetExtent::try_new(4, 1).unwrap();
    let mut publish = |address: u32, drawn: Option<usize>| {
        let mut cells = vec![DepthCell::ZERO; 4];
        registry.seed_shared_depth(address, &mut cells);
        if let Some(index) = drawn {
            cells[index] = DepthCell::drawn(0x8000 * index as u32, 0);
        }
        registry.publish_depth_surface(&StagedDepthSurface {
            address,
            extent,
            cells: Arc::new(cells),
        });
    };
    publish(FIXTURE_START + 4, Some(1));
    publish(FIXTURE_START, None);
    publish(FIXTURE_START + 8, Some(3));
    assert_eq!(
        registry.depth_buffers.surfaces.keys().copied().collect::<Vec<_>>(),
        [FIXTURE_START, FIXTURE_START + 8],
        "its neighbours hold every cell of the middle image"
    );
    let all = PhysicalRange::try_new(FIXTURE_START, FIXTURE_START + 16).unwrap();
    let pending = registry.take_pending_depth(all);
    let at: Vec<_> = pending.iter().map(|(at, bytes)| (*at, bytes.len())).collect();
    assert_eq!(at, [(FIXTURE_START + 6, 2), (FIXTURE_START + 14, 2)]);
    assert!(registry.take_pending_depth(all).is_empty());
}

#[test]
fn slice05b_prepare_publication_for_writes_handles_repeated_overlapping_empty_and_cow_registry_clones()
{
    let key_a = key_at(FIXTURE_START, 16, 8, ColorTargetFormat::Rgba16);
    let make_write = |op: u32, start: u32, slice: &[u8]| {
        let range = layout().range(start, start + slice.len() as u32).unwrap();
        let access = fn64_render_ir::ResourceAccess::try_new(
            fn64_render_ir::OperationId::new(op),
            fn64_render_ir::AccessMode::Write,
            fn64_render_ir::AccessPurpose::RenderTarget,
            fn64_render_ir::ResourceRegion::Rdram {
                resource: fn64_render_ir::RdramResource::ColorFramebuffer,
                range,
            },
        )
        .unwrap();
        CompletedWrite::try_from_bytes(access, slice).unwrap()
    };

    let mut reg_opt = ColorTargetRegistry::try_new(layout(), 4).unwrap();
    let mut reg_oracle = ColorTargetRegistry::try_new(layout(), 4).unwrap();

    // Gen 1: full initial target.
    let gen1_pixels = vec![Rgba8::new(0x10, 0x20, 0x30, 0xff); 16 * 8];
    let cand1_opt = reg_opt.begin_candidate(key_a).unwrap();
    let plan1 = cand1_opt.plan_rows(full_rectangle(key_a)).unwrap();
    let comp1 = completed(&cand1_opt, plan1, &gen1_pixels);
    let mut init1_opt = cand1_opt.admit_completed_initialization(comp1).unwrap();
    let full_write = make_write(0, FIXTURE_START, init1_opt.device_bytes().device_bytes());
    init1_opt.prevalidate_hidden_for_writes(&[full_write]).unwrap();
    reg_opt
        .prepare_publication_for_writes(init1_opt, &[full_write])
        .unwrap()
        .publish(Some(&[full_write]));

    let cand1_oracle = reg_oracle.begin_candidate(key_a).unwrap();
    let plan1_o = cand1_oracle.plan_rows(full_rectangle(key_a)).unwrap();
    let comp1_o = completed(&cand1_oracle, plan1_o, &gen1_pixels);
    let init1_oracle = cand1_oracle.admit_completed_initialization(comp1_o).unwrap();
    reg_oracle
        .prepare_publication(init1_oracle)
        .unwrap()
        .publish(Some(&[full_write]));
    assert_eq!(reg_opt.hidden_coverage_ref(), reg_oracle.hidden_coverage_ref());

    // CoW registry clone shares DeviceColorBytes and ColorCoverageState buffers.
    let cloned = reg_opt.clone();
    assert!(Arc::ptr_eq(
        &reg_opt.residents()[0].try_device_bytes().unwrap().bytes,
        &cloned.residents()[0].try_device_bytes().unwrap().bytes
    ));
    assert!(Arc::ptr_eq(
        &reg_opt.residents()[0].try_coverage().unwrap().cells,
        &cloned.residents()[0].try_coverage().unwrap().cells
    ));
    drop(cloned);

    // Gen 2: successor with out-of-order and overlapping partial writes.
    let mut gen2_pixels = gen1_pixels.clone();
    for x in 2..10 {
        gen2_pixels[16 + x] = Rgba8::new(0xf8, 0x00, 0x00, 0xff);
    }
    for x in 6..14 {
        gen2_pixels[16 + x] = Rgba8::new(0x00, 0xf8, 0x00, 0xff);
    }
    gen2_pixels[5 * 16 + 3] = Rgba8::new(0x00, 0x00, 0xf8, 0xff);

    let cand2_opt = reg_opt.begin_candidate(key_a).unwrap();
    let plan2 = cand2_opt.plan_rows(full_rectangle(key_a)).unwrap();
    let comp2 = completed(&cand2_opt, plan2, &gen2_pixels);
    let mut init2_opt = cand2_opt.admit_completed_initialization(comp2).unwrap();
    let buf2 = init2_opt.device_bytes().device_bytes().to_vec();
    let writes2 = [
        // Deliberately out-of-order + overlapping to exercise coalescing sort.
        make_write(0, FIXTURE_START + (5 * 16 + 3) * 2, &buf2[(5 * 16 + 3) * 2..(5 * 16 + 4) * 2]),
        make_write(1, FIXTURE_START + (16 + 6) * 2, &buf2[(16 + 6) * 2..(16 + 14) * 2]),
        make_write(2, FIXTURE_START + (16 + 2) * 2, &buf2[(16 + 2) * 2..(16 + 10) * 2]),
    ];
    init2_opt.prevalidate_hidden_for_writes(&writes2).unwrap();
    reg_opt
        .prepare_publication_for_writes(init2_opt, &writes2)
        .unwrap()
        .publish(Some(&writes2));

    let cand2_oracle = reg_oracle.begin_candidate(key_a).unwrap();
    let plan2_o = cand2_oracle.plan_rows(full_rectangle(key_a)).unwrap();
    let comp2_o = completed(&cand2_oracle, plan2_o, &gen2_pixels);
    let init2_oracle = cand2_oracle.admit_completed_initialization(comp2_o).unwrap();
    reg_oracle
        .prepare_publication(init2_oracle)
        .unwrap()
        .publish(Some(&writes2));
    assert_eq!(reg_opt.hidden_coverage_ref(), reg_oracle.hidden_coverage_ref());

    // Gen 3: successor with empty writes preserves hidden_coverage Arc pointer.
    let hidden_before_empty = reg_opt.hidden_coverage();
    let cand3_opt = reg_opt.begin_candidate(key_a).unwrap();
    let plan3 = cand3_opt.plan_rows(full_rectangle(key_a)).unwrap();
    let comp3 = completed(&cand3_opt, plan3, &gen2_pixels);
    let mut init3_opt = cand3_opt.admit_completed_initialization(comp3).unwrap();
    init3_opt.prevalidate_hidden_for_writes(&[]).unwrap();
    reg_opt
        .prepare_publication_for_writes(init3_opt, &[])
        .unwrap()
        .publish(Some(&[]));
    assert!(Arc::ptr_eq(&hidden_before_empty, &reg_opt.hidden_coverage()));

    // Overlapping target B supersedes target A and publishes its full footprint.
    let key_b = key_at(FIXTURE_START + 32, 8, 8, ColorTargetFormat::Rgba16);
    let b_pixels = vec![Rgba8::new(0x80, 0x80, 0x80, 0xff); 8 * 8];
    let cand_b_opt = reg_opt.begin_candidate(key_b).unwrap();
    let plan_b = cand_b_opt.plan_rows(full_rectangle(key_b)).unwrap();
    let comp_b = completed(&cand_b_opt, plan_b, &b_pixels);
    let mut init_b_opt = cand_b_opt.admit_completed_initialization(comp_b).unwrap();
    let write_b = make_write(0, FIXTURE_START + 32, init_b_opt.device_bytes().device_bytes());
    init_b_opt.prevalidate_hidden_for_writes(&[write_b]).unwrap();
    reg_opt
        .prepare_publication_for_writes(init_b_opt, &[write_b])
        .unwrap()
        .publish(Some(&[write_b]));

    let cand_b_oracle = reg_oracle.begin_candidate(key_b).unwrap();
    let plan_b_o = cand_b_oracle.plan_rows(full_rectangle(key_b)).unwrap();
    let comp_b_o = completed(&cand_b_oracle, plan_b_o, &b_pixels);
    let init_b_oracle = cand_b_oracle.admit_completed_initialization(comp_b_o).unwrap();
    reg_oracle
        .prepare_publication(init_b_oracle)
        .unwrap()
        .publish(Some(&[write_b]));
    assert_eq!(reg_opt.residents().len(), 1);
    assert_eq!(reg_opt.residents()[0].key(), key_b);
    assert_eq!(reg_opt.hidden_coverage_ref(), reg_oracle.hidden_coverage_ref());
}
