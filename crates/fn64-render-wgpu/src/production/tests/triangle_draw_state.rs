use super::*;
use crate::raw_dpc::neutral_vertex_to_raster_vertex;
use fn64_render::{NeutralTriangleVertex, RdpStateCommand};

fn vertex(seed: f32) -> NeutralTriangleVertex {
    NeutralTriangleVertex {
        x: seed,
        y: seed + 1.0,
        z: seed + 2.0,
        w: seed + 3.0,
        color: [seed + 4.0, seed + 5.0, seed + 6.0, seed + 7.0],
        texcoord: [seed + 8.0, seed + 9.0],
    }
}

#[test]
fn vertex_adapter_round_trips_every_field_unchanged() {
    let source = vertex(1.0);
    let raster = neutral_vertex_to_raster_vertex(source);
    assert_eq!(raster.position, [source.x, source.y, source.z, source.w]);
    assert_eq!(raster.uv, source.texcoord);
    assert_eq!(raster.color, source.color);
}

fn location(index: u32) -> fn64_render::RawDpcCommandLocation {
    fn64_render::RawDpcCommandLocation {
        command_index: index,
        stream_index: 0,
        chunk_index: 0,
        source_address: fn64_render_ir::PhysicalMemoryLayout::try_new(0x1000)
            .unwrap()
            .address(0)
            .unwrap(),
        source_byte_offset: 0,
        source_byte_len: 8,
        wire_opcode: 0,
    }
}

fn other_mode_command(index: u32, high: u32, low: u32) -> RdpStateCommand {
    RdpStateCommand::SetOtherMode {
        location: location(index),
        raw_words: Box::new([0, 0]),
        other_mode: fn64_render::NeutralOtherMode { high, low },
        before: None,
        after: fn64_render::RdpStateIdentity::of_other_mode(fn64_render::NeutralOtherMode {
            high,
            low,
        }),
    }
}

fn combine_command(index: u32, low: u32, high: u32) -> RdpStateCommand {
    RdpStateCommand::SetCombine {
        location: location(index),
        raw_words: Box::new([0, 0]),
        combine: fn64_render::NeutralCombineParams { low, high },
        before: None,
        after: fn64_render::RdpStateIdentity::of_combine(fn64_render::NeutralCombineParams {
            low,
            high,
        }),
    }
}

fn triangle_command(vertices: [NeutralTriangleVertex; 3]) -> RdpTriangleCommand {
    RdpTriangleCommand {
        location: fn64_render::RawDpcCommandLocation {
            source_byte_len: 32,
            wire_opcode: 0x08,
            ..location(0)
        },
        raw_words: Box::new([0; 8]),
        vertices,
        source: TriangleSource::RawTriangle,
        viewport: None,
        texrect_accesses: None,
    }
}

#[test]
fn a_triangle_snapshots_the_state_current_at_its_own_stream_position_not_a_later_one() {
    // Interleaved: SetOtherMode(A)/SetCombine(A) -> triangle A ->
    // SetOtherMode(B)/SetCombine(B) -> triangle B. Triangle A must keep
    // state A even though the collector later observes state B.
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode_a = other_mode_command(0, 0, 0);
    let combine_a = combine_command(1, 1, 2);
    let triangle_a = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);
    let other_mode_b = other_mode_command(3, 0x00c0_0000, 0);
    let combine_b = combine_command(4, 3, 4);
    let triangle_b = triangle_command([vertex(10.0), vertex(11.0), vertex(12.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode_a));
    collector.command(RawDpcSemanticCommandRef::State(&combine_a));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle_a));
    collector.command(RawDpcSemanticCommandRef::State(&other_mode_b));
    collector.command(RawDpcSemanticCommandRef::State(&combine_b));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle_b));

    let draws = triangle_draws(collector).expect("both triangles have state");
    assert_eq!(draws.len(), 2);
    assert_eq!(draws[0].vertices, triangle_a.vertices);
    assert_eq!(draws[0].other_mode, OtherMode::from_wire(0, 0));
    assert_eq!(draws[0].combine_params, CombineParams::from_wire(1, 2));
    assert_eq!(draws[1].vertices, triangle_b.vertices);
    assert_eq!(draws[1].other_mode, OtherMode::from_wire(0x00c0_0000, 0));
    assert_eq!(draws[1].combine_params, CombineParams::from_wire(3, 4));
    assert_ne!(
        draws[0].other_mode, draws[1].other_mode,
        "the two OtherMode values must actually differ, or this test cannot distinguish \
         correct per-triangle snapshotting from an incorrect shared final value"
    );
}

#[test]
fn a_triangle_before_any_state_is_a_loud_named_error_naming_that_triangles_index() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));
    let error = triangle_draws(collector).unwrap_err();
    assert_eq!(
        error,
        MissingTriangleDrawState::NoOtherMode { triangle_index: 0 }
    );
}

#[test]
fn a_triangle_with_other_mode_but_no_combine_is_a_loud_named_error() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = other_mode_command(0, 0, 0);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);
    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));
    let error = triangle_draws(collector).unwrap_err();
    assert_eq!(
        error,
        MissingTriangleDrawState::NoCombine { triangle_index: 0 }
    );
}

#[test]
fn missing_state_display_names_the_command_and_the_triangle_index() {
    assert_eq!(
        MissingTriangleDrawState::NoOtherMode { triangle_index: 2 }.to_string(),
        "triangle #2 (plan order) was visited before this plan's own first SetOtherMode \
         command; a triangle draw cannot retrieve real state that was never admitted at \
         its own stream position"
    );
    assert_eq!(
        MissingTriangleDrawState::NoCombine { triangle_index: 0 }.to_string(),
        "triangle #0 (plan order) was visited before this plan's own first SetCombine \
         command; a triangle draw cannot retrieve real state that was never admitted at \
         its own stream position"
    );
}

fn blend_color_command(index: u32, value: u32) -> RdpStateCommand {
    RdpStateCommand::SetBlendColor {
        location: location(index),
        raw_words: Box::new([0]),
        color: fn64_render::NeutralColor4 { value },
        before: None,
        after: fn64_render::RdpStateIdentity::of_blend_color(fn64_render::NeutralColor4 { value }),
    }
}

/// Wire encoding `(0, 1)` decodes `AlphaCompare::Threshold`
/// (`state.rs`'s `alpha_compare()` table: bits 0:1 == 1).
fn threshold_other_mode_command(index: u32) -> RdpStateCommand {
    other_mode_command(index, 0, 1)
}

#[test]
fn a_threshold_triangle_snapshots_blend_color_at_its_own_stream_position() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = threshold_other_mode_command(0);
    let combine = combine_command(1, 1, 2);
    let blend_color = blend_color_command(2, 0x1122_3344);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::State(&blend_color));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));

    let draws = triangle_draws(collector).expect("threshold triangle has blend_color");
    assert_eq!(draws[0].blend_color, Color4::from_wire(0x1122_3344));
}

#[test]
fn a_none_mode_triangle_never_requires_blend_color() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = other_mode_command(0, 0, 0); // None mode
    let combine = combine_command(1, 1, 2);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));

    let draws = triangle_draws(collector).expect("None-mode triangle needs no blend_color at all");
    assert_eq!(draws[0].blend_color, Color4::from_wire(0));
}

/// **Wall 6.** A `Threshold` triangle with no `SetBlendColor` anywhere
/// in the plan is admitted, carrying the blend register's power-on
/// zero.
///
/// This replaces a test that asserted the opposite. `Threshold`
/// compares the fragment alpha against `G_SETBLENDCOLOR.a`, and that
/// register always holds a value -- zero until the guest writes one.
/// `fn64-render-reference` models it as a zero-initialized `[u8; 4]`
/// (`gbi/state.rs:227`, `:387`) and RT64's C++ zero-initializes
/// `blendColor` at `src/hle/rt64_state.cpp:131`. The refusal invented an
/// "unset" state the RDP cannot be in, and it aborted WM2000's plan.
#[test]
fn a_threshold_triangle_before_any_blend_color_reads_the_power_on_zero() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = threshold_other_mode_command(0);
    let combine = combine_command(1, 1, 2);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));

    let draws = triangle_draws(collector)
        .expect("a Threshold triangle with no SetBlendColor is admissible");
    // Derived by hand: an RDP color register powers up holding four
    // zero bytes, so the packed wire word is 0x0000_0000.
    assert_eq!(draws[0].blend_color, Color4::from_wire(0));
}

/// The companion to the test above: an in-plan `SetBlendColor` must
/// still reach the snapshot. Without this, the power-on assertion could
/// hold against a field hardcoded to zero that ignores every write.
#[test]
fn a_threshold_triangle_after_a_blend_color_carries_that_written_value() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = threshold_other_mode_command(0);
    let combine = combine_command(1, 1, 2);
    let written = blend_color_command(2, 0x1122_3344);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::State(&written));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));

    let draws = triangle_draws(collector).expect("written blend color is admissible");
    assert_eq!(draws[0].blend_color, Color4::from_wire(0x1122_3344));
    assert_ne!(
        draws[0].blend_color,
        Color4::from_wire(0),
        "the written value must differ from the power-on zero, or neither test can \
         distinguish real tracking from a hardcoded constant"
    );
}

/// Two Threshold triangles separated by an intervening `SetBlendColor`
/// change must collect two different snapshots, not one collapsed
/// whole-plan-final value -- the same regression shape §4c documents for
/// `SetCombine`/`production.rs`'s `plan_collector_snapshots_each_
/// triangle_at_its_own_stream_position_not_the_final_value`.
#[test]
fn a_and_b_triangles_snapshot_distinct_blend_colors_not_a_collapsed_final_value() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = threshold_other_mode_command(0);
    let combine = combine_command(1, 1, 2);
    let blend_color_x = blend_color_command(2, 0x0000_00AA);
    let triangle_a = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);
    let blend_color_y = blend_color_command(4, 0x0000_00BB);
    let triangle_b = triangle_command([vertex(10.0), vertex(11.0), vertex(12.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::State(&blend_color_x));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle_a));
    collector.command(RawDpcSemanticCommandRef::State(&blend_color_y));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle_b));

    let draws = triangle_draws(collector).expect("both triangles have blend_color");
    assert_eq!(draws[0].blend_color, Color4::from_wire(0x0000_00AA));
    assert_eq!(draws[1].blend_color, Color4::from_wire(0x0000_00BB));
    assert_ne!(
        draws[0].blend_color, draws[1].blend_color,
        "triangle A must NOT be retroactively affected by a SetBlendColor that comes after \
         it in plan order"
    );
}

/// **A raw triangle binds ITS OWN tile, not tile 0.**
///
/// A triangle names its tile in wire word 0 bits 18:16 -- the field
/// `RawTriangle::decode` reads at `triangle.rs:183` -- and RT64 honours
/// it: `drawTris` takes the draw's tile and assigns
/// `drawCall.textureTile = tile` (`rt64_rdp.cpp:1088-1097`).
///
/// This collector previously froze the index to 0 on the claim that
/// "`RdpTriangleCommand` carries no tile index of its own", which is
/// false, and tracked only `SetTile{tile_index: 0}` so tiles 1-7 were
/// discarded outright. The consequence was silent: a triangle naming
/// another tile sampled tile 0's descriptor -- wrong TMEM base, format,
/// size and palette.
///
/// WM2000 cannot catch this: measured, all 1,000,001 of its raw
/// triangles name tile 0. So the regression guard has to be a fixture
/// that names a NON-zero tile, and it must distinguish the two tiles by
/// a field the binding actually carries.
#[test]
fn a_raw_triangle_binds_the_tile_its_own_wire_word_names() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = other_mode_command(0, 0, 2);
    let combine = combine_command(1, 1, 2);

    // Two tiles that differ in a field the binding carries through.
    let descriptor = |tmem_word_address: u16| fn64_render::NeutralTileDescriptor {
        format: fn64_render::NeutralImageFormat::Rgba,
        size: fn64_render::NeutralPixelSize::Bits16,
        line_words: 1,
        tmem_word_address,
        palette: 0,
        s_mode: fn64_render::NeutralTileAddressMode {
            mirror: false,
            clamp: true,
        },
        mask_s: 0,
        shift_s: 0,
        t_mode: fn64_render::NeutralTileAddressMode {
            mirror: false,
            clamp: true,
        },
        mask_t: 0,
        shift_t: 0,
    };
    let size = fn64_render::NeutralTileSize {
        low_s: 0,
        low_t: 0,
        high_s: 4,
        high_t: 4,
    };
    let tile_state = |index: u32, tile_index: u8, tmem: u16| {
        (
            RdpStateCommand::SetTile {
                location: location(index),
                raw_words: Box::new([0, 0]),
                tile_index,
                descriptor: descriptor(tmem),
                before: None,
                after: fn64_render::RdpStateIdentity::of_tile_descriptor(
                    tile_index,
                    descriptor(tmem),
                ),
            },
            RdpStateCommand::SetTileSize {
                location: location(index + 1),
                raw_words: Box::new([0, 0]),
                tile_index,
                size,
                before: None,
                after: fn64_render::RdpStateIdentity::of_tile_size(tile_index, size),
            },
        )
    };
    // Tile 0 at TMEM word 0; tile 5 at TMEM word 256.
    let (tile0, tile0_size) = tile_state(2, 0, 0);
    let (tile5, tile5_size) = tile_state(4, 5, 256);

    // A triangle whose word 0 names tile 5 (bits 18:16).
    let mut triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);
    let mut words = triangle.raw_words.to_vec();
    words[0] = 0x0800_0000 | (5 << 16);
    triangle.raw_words = words.into_boxed_slice();

    for command in [
        &other_mode,
        &combine,
        &tile0,
        &tile0_size,
        &tile5,
        &tile5_size,
    ] {
        collector.command(RawDpcSemanticCommandRef::State(command));
    }
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));

    let draws = triangle_draws(collector).expect("the triangle is admitted");
    let draw = draws.into_iter().next().expect("one triangle was staged");
    assert_eq!(
        draw.tile_binding.tmem_word_address, 256,
        "a triangle naming tile 5 must bind tile 5's descriptor, not tile 0's"
    );
}

/// Retargeted from `a_reserved_alpha_compare_triangle_panics_loudly_at_
/// retrieval_time`. Pinned RT64's shader branches only for
/// `G_AC_DITHER` and `G_AC_THRESHOLD`, so wire 2 falls through and the
/// triangle is ordinary no-compare content, not a refusal
/// (`src/shaders/RasterPS.hlsl:203-213`, commit `f0728a2`).
/// See `docs/rt64/RT64-GUARD-AUDIT.md` finding A3.
#[test]
fn an_alpha_compare_wire_two_triangle_is_retrieved_as_no_compare() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = other_mode_command(0, 0, 2);
    let combine = combine_command(1, 1, 2);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));

    let draws = triangle_draws(collector).expect("wire encoding 2 is admitted, not refused");
    let draw = draws.into_iter().next().expect("one triangle was staged");
    assert_eq!(draw.other_mode.alpha_compare(), AlphaCompare::None);
    // Distinguishing check: wire 3 still panics, so the retrieval above
    // cannot be produced by a collector that stopped gating entirely.
    // (`a_dither_alpha_compare_triangle_panics_loudly_naming_the_frame_
    // count_gap` below is that assertion.)
}

#[test]
#[should_panic(expected = "selected G_AC_DITHER alpha-compare")]
fn a_dither_alpha_compare_triangle_panics_loudly_naming_the_frame_count_gap() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = other_mode_command(0, 0, 3); // Dither
    let combine = combine_command(1, 1, 2);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));
}

fn env_color_command(index: u32, value: u32) -> RdpStateCommand {
    RdpStateCommand::SetEnvColor {
        location: location(index),
        raw_words: Box::new([0]),
        color: fn64_render::NeutralColor4 { value },
        before: None,
        after: fn64_render::RdpStateIdentity::of_env_color(fn64_render::NeutralColor4 { value }),
    }
}

fn prim_color_command(index: u32, lod_frac: u8, lod_min: u8, color: u32) -> RdpStateCommand {
    let neutral = fn64_render::NeutralPrimColor {
        lod_frac,
        lod_min,
        color,
    };
    RdpStateCommand::SetPrimColor {
        location: location(index),
        raw_words: Box::new([0, 0]),
        color: neutral,
        before: None,
        after: fn64_render::RdpStateIdentity::of_prim_color(neutral),
    }
}

/// Command-time capture seam (card): `SetEnvColor(A)`/`SetPrimColor(A)`
/// -> triangle A -> `SetEnvColor(B)`/`SetPrimColor(B)` -> triangle B
/// must collect two distinct snapshots, exactly mirroring
/// `a_and_b_triangles_snapshot_distinct_blend_colors_not_a_collapsed_final_value`
/// above for the new `env_color`/`prim_color` fields.
#[test]
fn a_and_b_triangles_snapshot_distinct_env_and_prim_colors_not_a_collapsed_final_value() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = other_mode_command(0, 0, 0); // None mode, no blend_color needed
    let combine = combine_command(1, 1, 2);
    let env_a = env_color_command(2, 0x1111_1111);
    let prim_a = prim_color_command(3, 10, 5, 0x2222_2222);
    let triangle_a = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);
    let env_b = env_color_command(4, 0x3333_3333);
    let prim_b = prim_color_command(5, 20, 10, 0x4444_4444);
    let triangle_b = triangle_command([vertex(10.0), vertex(11.0), vertex(12.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::State(&env_a));
    collector.command(RawDpcSemanticCommandRef::State(&prim_a));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle_a));
    collector.command(RawDpcSemanticCommandRef::State(&env_b));
    collector.command(RawDpcSemanticCommandRef::State(&prim_b));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle_b));

    let draws = triangle_draws(collector).expect("both triangles have state");
    assert_eq!(draws.len(), 2);
    assert_eq!(draws[0].env_color, Color4::from_wire(0x1111_1111));
    assert_eq!(
        draws[0].prim_color,
        PrimColor::from_wire(10 | (5 << 8), 0x2222_2222)
    );
    assert_eq!(draws[1].env_color, Color4::from_wire(0x3333_3333));
    assert_eq!(
        draws[1].prim_color,
        PrimColor::from_wire(20 | (10 << 8), 0x4444_4444)
    );
    assert_ne!(
        draws[0].env_color, draws[1].env_color,
        "triangle A must NOT be retroactively affected by a SetEnvColor that comes after it \
         in plan order"
    );
    assert_ne!(
        draws[0].prim_color, draws[1].prim_color,
        "triangle A must NOT be retroactively affected by a SetPrimColor that comes after it \
         in plan order"
    );
}

/// A triangle before the first environment or primitive color write uses
/// the power-on values of both registers.
#[test]
fn a_triangle_before_any_env_or_prim_color_reads_power_on_zero() {
    let mut collector = PlanCollector::seeded(RawDpcCarryIn::default());
    let other_mode = other_mode_command(0, 0, 0);
    let combine = combine_command(1, 1, 2);
    let triangle = triangle_command([vertex(1.0), vertex(2.0), vertex(3.0)]);

    collector.command(RawDpcSemanticCommandRef::State(&other_mode));
    collector.command(RawDpcSemanticCommandRef::State(&combine));
    collector.command(RawDpcSemanticCommandRef::Triangle(&triangle));

    let draws = triangle_draws(collector).expect("no env/prim color needed to resolve");
    assert_eq!(draws[0].env_color, Color4::from_wire(0));
    assert_eq!(draws[0].prim_color, PrimColor::from_wire(0, 0));
}
