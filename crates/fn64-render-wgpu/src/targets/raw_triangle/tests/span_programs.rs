//! **Span-program differential.**
//!
//! `span_programs` re-walks a draw with its fragment program, coverage mode
//! and shade reads fixed per draw, and with every pixel inside a scanline's
//! full-coverage interval taking the eight-sample mask as `0xff` without
//! testing it. Each test here renders the same draw twice -- once through
//! that loop with production stepping, once forced onto the scalar loop with
//! every covered pixel re-evaluated from the exact span formula
//! (`Stepping::Exact`) -- and requires identical verdicts, color bytes and
//! hidden coverage.
//!
//! The domain is every program the span loop admits, both coverage modes,
//! generated edges that overhang the target on both sides (clipped rows,
//! edge pixels, holes), both edge majors, and signed, zero and sign-crossing
//! W planes. Non-vacuity is asserted, not assumed: the span loop must have
//! run, pixels must have changed, and both interior and edge pixels must
//! occur.

use super::*;
use crate::raw_dpc::triangle_span;
use crate::targets::raw_triangle::span_programs::test_override;
use crate::targets::raw_triangle::Stepping;
use crate::targets::ColorCoverageState;

#[path = "simd_spans.rs"]
mod simd_spans;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 40;

#[derive(Clone, Copy, Debug)]
struct ProgramCase {
    name: &'static str,
    combine: CombineParams,
    other_mode: OtherMode,
}

const fn program(
    name: &'static str,
    low: u32,
    high: u32,
    mode_high: u32,
    mode_low: u32,
) -> ProgramCase {
    ProgramCase {
        name,
        combine: CombineParams::from_wire(low, high),
        other_mode: OtherMode::from_wire(mode_high, mode_low),
    }
}

/// Every closed program the span loop admits.
const PROGRAMS: [ProgramCase; 15] = [
    program(
        "full-coverage",
        0xfc30_9661,
        0x552e_ff7f,
        0x0008_ecef,
        0x0050_4240,
    ),
    program(
        "env-texel-lerp-full",
        0xfc51_96a3,
        0x112c_fe7f,
        0x0008_acef,
        0x0050_4240,
    ),
    program(
        "env-texel-lerp-wrap",
        0xfc51_96a3,
        0x112c_fe7f,
        0x0008_acef,
        0x0050_41c8,
    ),
    program(
        "coverage-fog-ac8f",
        0xfc15_fea3,
        0xf00f_f23f,
        0x0018_ac8f,
        0x0f0a_7008,
    ),
    program(
        "coverage-fog-acff",
        0xfc15_fea3,
        0xf00f_f23f,
        0x0018_acff,
        0x0f0a_7008,
    ),
    program(
        "coverage-fog-acef",
        0xfc15_fea3,
        0xf00f_f23f,
        0x0018_acef,
        0x0f0a_7008,
    ),
    program(
        "fog-noise-acef",
        0xfc15_96a3,
        0xf0ff_fe38,
        0x0018_acef,
        0x0050_4240,
    ),
    program(
        "shade-alpha",
        0xfc15_fe2b,
        0xffff_f3f9,
        0x0008_acff,
        0x0f0a_7008,
    ),
    program(
        "shade-alpha-point",
        0xfc15_fe2b,
        0xffff_f3f9,
        0x0008_8cff,
        0x0f0a_7008,
    ),
    CLOSED_PROGRAMS[0],
    CLOSED_PROGRAMS[1],
    CLOSED_PROGRAMS[2],
    CLOSED_PROGRAMS[3],
    CLOSED_PROGRAMS[4],
    CLOSED_PROGRAMS[5],
];

/// The measured Brood keys `closed_programs` admits. Each is also rendered
/// against the generic-terminal oracle, not only against the scalar loop
/// running the same closed program.
const CLOSED_PROGRAMS: [ProgramCase; 6] = [
    program(
        "source-over-texel-env-lerp-acff",
        0xfcff_c2a3,
        0xf00c_fe3f,
        0x0018_acff,
        0x0050_4240,
    ),
    program(
        "source-over-prim-env-texel-ec8f",
        0xfc30_fe61,
        0x55fe_f379,
        0x0008_ec8f,
        0x0050_4240,
    ),
    program(
        "source-over-fog-lerp-ac8f",
        0xfc15_96a3,
        0xf0ff_fe38,
        0x0018_ac8f,
        0x0050_4240,
    ),
    program(
        "source-over-texel-shade-alpha-acef",
        0xfc15_962b,
        0xff2f_ffff,
        0x0008_acef,
        0x0050_4240,
    ),
    program(
        "source-over-prim-times-texel-ec8f",
        0xfc30_b261,
        0xff67_ffff,
        0x0008_ec8f,
        0x0050_4240,
    ),
    program(
        "shade-passthrough-acff",
        0xfc45_fea3,
        0xf00f_f83f,
        0x0018_acff,
        0x0f0a_4000,
    ),
];

/// Measured WM2000 keys that still take the generic terminal. The span loop
/// measured 3-4% slower than the scalar loop on these, so they stay scalar.
const SCALAR_PROGRAMS: [ProgramCase; 4] = [
    program(
        "generic-1c-fc45fe8b",
        0xfc45_fe8b,
        0xffff_f9fc,
        0x0008_acff,
        0x0f0a_4000,
    ),
    program(
        "generic-1c-fcffb3ff",
        0xfcff_b3ff,
        0xff64_fe7f,
        0x0008_acff,
        0x0050_4240,
    ),
    program(
        "generic-2c-fc1596a3-ac8f",
        0xfc15_96a3,
        0xf0ff_fe38,
        0x0018_ac8f,
        0x0f0a_7008,
    ),
    program(
        "observable-identity-mode",
        0xfc51_96a3,
        0x112c_fe7f,
        0x0000_0000,
        0x0000_0000,
    ),
];

fn shading(case: ProgramCase) -> TexrectShading {
    shading_with(case, 0x7f31_c2a0, 0x58e0_3c9b)
}

fn shading_with(case: ProgramCase, env: u32, prim: u32) -> TexrectShading {
    TexrectShading::new(
        case.combine,
        Color4::from_wire(env),
        PrimColor::from_wire(PRIM_LOD_W0, prim),
    )
}

/// A TMEM image whose RGBA5551 alpha bit varies per word, so programs whose
/// coverage or blend weight follows texel alpha both write and skip.
fn mixed_alpha_tmem() -> BenchTmem {
    let mut tmem = BenchTmem::new();
    for address in (0..fn64_render_ir::TMEM_BYTES as usize).step_by(2) {
        if (address / 2) % 3 != 0 {
            tmem.bytes[address + 1] |= 1;
        }
    }
    tmem
}

/// Resident color and exact hidden coverage whose visible bit agrees with
/// each pixel's stored coverage, with every pixel distinct.
fn resident(key: ColorTargetKey) -> (Vec<u8>, ColorCoverageState) {
    let mut coverage = ColorCoverageState::unknown(key.extent());
    let mut bytes = Vec::with_capacity((WIDTH * HEIGHT * 2) as usize);
    for pixel in 0..WIDTH * HEIGHT {
        let count = 1 + ((pixel * 5 + pixel / WIDTH) % 8) as u8;
        coverage.set_exact(pixel as usize, crate::Coverage::new(count));
        let rgba16 = (((pixel * 13) & 0x1f) << 11)
            | (((pixel * 7) & 0x1f) << 6)
            | (((pixel * 3) & 0x1f) << 1)
            | u32::from(count >= 5);
        bytes.extend_from_slice(&(rgba16 as u16).to_be_bytes());
    }
    (bytes, coverage)
}

#[derive(Debug, PartialEq, Eq)]
struct Rendered {
    color: Vec<u8>,
    coverage: Option<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lane {
    SpanIncremental,
    ScalarExact,
    /// The scalar loop with exact stepping and the generic combiner and
    /// blender in place of every closed program.
    ScalarExactGeneric,
}

fn render(
    lane: Lane,
    case: ProgramCase,
    triangle: &RawTriangle,
    tmem: &BenchTmem,
    tracked: bool,
) -> Option<Rendered> {
    render_shaded(lane, case, shading(case), triangle, tmem, tracked)
}

fn render_shaded(
    lane: Lane,
    case: ProgramCase,
    shading: TexrectShading,
    triangle: &RawTriangle,
    tmem: &BenchTmem,
    tracked: bool,
) -> Option<Rendered> {
    let key = key_at(WIDTH, HEIGHT);
    let declared = declared_accesses(key, triangle, None);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let (bytes, coverage) = resident(key);
    let texture = Some(RawTriangleTexture {
        tile: bench_tile_binding(),
        tmem,
        lut_mode: crate::TextureLutMode::Disabled,
    });
    let generic = lane == Lane::ScalarExactGeneric;
    let draw = || match (tracked, generic) {
        (true, false) => execute_raw_triangle_with_coverage(
            &candidate,
            case.other_mode,
            triangle,
            shading,
            TexrectBlendRegisters::default(),
            &bytes,
            &declared,
            texture,
            None,
            coverage.clone(),
        ),
        (true, true) => execute_raw_triangle_with_coverage_generic_oracle(
            &candidate,
            case.other_mode,
            triangle,
            shading,
            TexrectBlendRegisters::default(),
            &bytes,
            &declared,
            texture,
            coverage.clone(),
        ),
        (false, false) => execute_raw_triangle(
            &candidate,
            case.other_mode,
            triangle,
            shading,
            TexrectBlendRegisters::default(),
            &bytes,
            &declared,
            texture,
            None,
        ),
        (false, true) => execute_raw_triangle_generic_oracle(
            &candidate,
            case.other_mode,
            triangle,
            shading,
            TexrectBlendRegisters::default(),
            &bytes,
            &declared,
            texture,
            None,
        ),
    };
    let before = test_override::fast_draws();
    let result = match lane {
        Lane::SpanIncremental => with_stepping(Stepping::Incremental, draw),
        Lane::ScalarExact | Lane::ScalarExactGeneric => {
            test_override::with_scalar(|| with_stepping(Stepping::Exact, draw))
        }
    };
    let ran_span = test_override::fast_draws() != before;
    if result.is_ok() || lane != Lane::SpanIncremental {
        let admitted = PROGRAMS.iter().any(|program| program.name == case.name);
        assert_eq!(
            ran_span,
            lane == Lane::SpanIncremental && admitted,
            "{}: {lane:?} took the wrong loop",
            case.name
        );
    }
    result.ok().map(|completed| Rendered {
        color: completed.device_bytes().device_bytes().to_vec(),
        coverage: tracked.then(|| completed.coverage().cells().to_vec()),
    })
}

/// A deterministic 64-bit LCG: the cases must be reproducible and the
/// non-vacuity totals must not depend on a proptest seed.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 11
    }

    fn range(&mut self, low: i64, high: i64) -> i64 {
        low + (self.next() % (high - low) as u64) as i64
    }

    fn unit(&mut self) -> f64 {
        (self.next() % 1_000_000) as f64 / 1_000_000.0
    }

    fn derivative(&mut self) -> i32 {
        match self.next() % 10 {
            0..=3 => self.range(-(1 << 22), 1 << 22) as i32,
            4..=5 => self.range(-0x20, 0x20) as i32,
            6..=8 => {
                let shift = self.range(12, 24);
                ((self.range(0, 8) << shift) | 0x1f) as i32
            }
            _ => self.next() as i32,
        }
    }

    fn origin(&mut self) -> i32 {
        if self.next() % 5 == 0 {
            self.next() as i32
        } else {
            self.range(-(1 << 24), 1 << 24) as i32
        }
    }

    fn quad(&mut self, component: fn(&mut Self) -> i32) -> [i32; 4] {
        [
            component(self),
            component(self),
            component(self),
            component(self),
        ]
    }
}

#[derive(Clone, Copy, Debug)]
enum WShape {
    Generated,
    Zero,
    Negative,
    CrossesZero,
}

/// One generated triangle: slanted edges with an XM/XL split, overhanging
/// the target on every side, plus its shade and S/T/W planes.
#[derive(Clone, Copy, Debug)]
struct PlaneCase {
    left_x: f64,
    right_x: f64,
    upper_right_x: f64,
    left_slope: f64,
    right_slope: f64,
    rows: (i16, i16),
    ym_row: i16,
    shade_base: [i32; 4],
    shade_dx: [i32; 4],
    shade_de: [i32; 4],
    shade_dy: [i32; 4],
    texture_base: [i32; 4],
    texture_dx: [i32; 4],
    texture_de: [i32; 4],
    texture_dy: [i32; 4],
    left_major: bool,
}

fn plane_case_triangle(case: &PlaneCase) -> Option<RawTriangle> {
    let mut tri = crate::rdp_harness::Tri::flat()
        .edges(case.left_x, case.right_x)
        .upper_right(case.upper_right_x)
        .slopes(case.left_slope, case.right_slope)
        .rows(case.rows.0..case.rows.1)
        .ym_row(case.ym_row);
    if case.left_major {
        tri = tri.left_major();
    }
    let words = tri
        .shade(case.shade_base, case.shade_dx, case.shade_de, case.shade_dy)
        .texture_planes(
            case.texture_base,
            case.texture_dx,
            case.texture_de,
            case.texture_dy,
        )
        .words();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for word in words {
        bytes.extend_from_slice(&word.to_be_bytes());
    }
    let triangle = RawTriangle::decode(0x0e, &bytes).ok()?;
    (!triangle_span::covered_rows(&triangle, WIDTH, HEIGHT).is_empty()).then_some(triangle)
}

fn generated_case(rng: &mut Lcg, w: WShape) -> PlaneCase {
    let span = f64::from(WIDTH) + 24.0;
    let left_x = -12.0 + rng.unit() * span;
    let right_x = left_x + rng.unit() * span;
    let upper_right_x = left_x + rng.unit() * span;
    let slope = |rng: &mut Lcg| (rng.unit() - 0.5) * 4.0;
    // The fixture declares rows against the decoder's 4096-row bound, so a
    // triangle reaching below the target is refused before rasterization.
    let y0 = rng.range(-4, i64::from(HEIGHT) - 2) as i16;
    let y1 = rng.range(i64::from(y0) + 1, i64::from(HEIGHT) + 1) as i16;
    let ym_row = rng.range(i64::from(y0), i64::from(y1) + 1) as i16;
    let mut texture_base = rng.quad(Lcg::origin);
    let mut texture_dx = rng.quad(Lcg::derivative);
    let mut texture_de = rng.quad(Lcg::derivative);
    let texture_dy = rng.quad(Lcg::derivative);
    // Shade planes in the realistic band so shade alpha spans its domain
    // instead of saturating at a clamp on most pixels.
    let shade_band = |rng: &mut Lcg| rng.range(-(1 << 22), 1 << 22) as i32;
    let shade_base = [
        rng.range(0, 256 << 16) as i32,
        rng.range(0, 256 << 16) as i32,
        rng.range(0, 256 << 16) as i32,
        rng.range(0, 256 << 16) as i32,
    ];
    match w {
        WShape::Generated => {}
        WShape::Zero => {
            texture_base[2] = 0;
            texture_dx[2] = 0;
            texture_de[2] = 0;
        }
        WShape::Negative => {
            texture_base[2] = -(rng.range(1 << 16, 1 << 24) as i32);
            texture_dx[2] = rng.range(-(1 << 10), 1 << 10) as i32;
            texture_de[2] = rng.range(-(1 << 10), 1 << 10) as i32;
        }
        WShape::CrossesZero => {
            // W passes through zero inside the target on most rows.
            let slope = rng.range(1 << 12, 1 << 16) as i32;
            texture_dx[2] = if rng.next() & 1 == 0 { slope } else { -slope };
            texture_base[2] =
                -texture_dx[2].wrapping_mul(rng.range(4, i64::from(WIDTH) - 4) as i32);
            texture_de[2] = rng.range(-(1 << 12), 1 << 12) as i32;
        }
    }
    PlaneCase {
        left_x,
        right_x,
        upper_right_x,
        left_slope: slope(rng),
        right_slope: slope(rng),
        rows: (y0, y1),
        ym_row,
        shade_base,
        shade_dx: [
            shade_band(rng),
            shade_band(rng),
            shade_band(rng),
            shade_band(rng),
        ],
        shade_de: [
            shade_band(rng),
            shade_band(rng),
            shade_band(rng),
            shade_band(rng),
        ],
        shade_dy: [
            shade_band(rng),
            shade_band(rng),
            shade_band(rng),
            shade_band(rng),
        ],
        texture_base,
        texture_dx,
        texture_de,
        texture_dy,
        left_major: rng.next() & 1 == 0,
    }
}

#[derive(Default)]
struct Totals {
    compared: u64,
    refused: u64,
    changed_pixels: u64,
    coverage_changes: u64,
    interior_pixels: u64,
    edge_pixels: u64,
}

fn compare_program(case: ProgramCase, cases: u32, seed: u64, totals: &mut Totals) {
    let tmem = mixed_alpha_tmem();
    let key = key_at(WIDTH, HEIGHT);
    let (initial, initial_coverage) = resident(key);
    let mut rng = Lcg(seed);
    let shapes = [
        WShape::Generated,
        WShape::Zero,
        WShape::Negative,
        WShape::CrossesZero,
    ];
    for index in 0..cases {
        let plane_case = generated_case(&mut rng, shapes[index as usize % shapes.len()]);
        let Some(triangle) = plane_case_triangle(&plane_case) else {
            continue;
        };
        for row in triangle_span::covered_rows(&triangle, WIDTH, HEIGHT) {
            let samples = triangle_span::AttributeSampleRow::new(&triangle, row.y as i32);
            let interior = samples
                .full_coverage_span()
                .map(|(start, end)| {
                    let start = start.max(row.x0 as i32);
                    let end = end.min(row.x1 as i32);
                    (end - start).max(0) as u64
                })
                .unwrap_or(0);
            totals.interior_pixels += interior;
            totals.edge_pixels += u64::from(row.x1 - row.x0) - interior;
        }
        for tracked in [false, true] {
            let span = render(Lane::SpanIncremental, case, &triangle, &tmem, tracked);
            let scalar = render(Lane::ScalarExact, case, &triangle, &tmem, tracked);
            assert_eq!(
                span.is_some(),
                scalar.is_some(),
                "{} case {index} tracked={tracked}: one loop refused ({plane_case:?})",
                case.name
            );
            let (Some(span), Some(scalar)) = (span, scalar) else {
                totals.refused += 1;
                continue;
            };
            if span != scalar {
                let byte = span
                    .color
                    .iter()
                    .zip(&scalar.color)
                    .position(|(a, b)| a != b);
                panic!(
                    "{} case {index} tracked={tracked}: span loop diverged from exact scalar \
                     (first color byte {byte:?}, coverage equal {}) for {plane_case:?}",
                    case.name,
                    span.coverage == scalar.coverage,
                );
            }
            totals.compared += 1;
            totals.changed_pixels += span
                .color
                .chunks_exact(2)
                .zip(initial.chunks_exact(2))
                .filter(|(a, b)| a != b)
                .count() as u64;
            if let Some(cells) = &span.coverage {
                totals.coverage_changes += cells
                    .iter()
                    .zip(initial_coverage.cells())
                    .filter(|(a, b)| a != b)
                    .count() as u64;
            }
        }
    }
}

#[test]
fn span_programs_match_exact_scalar_for_every_admitted_program() {
    for (index, case) in PROGRAMS.into_iter().enumerate() {
        let mut totals = Totals::default();
        compare_program(case, 160, 0x5eed_0000 + index as u64, &mut totals);
        assert!(
            totals.compared >= 100,
            "{}: only {} draws compared ({} refused)",
            case.name,
            totals.compared,
            totals.refused
        );
        assert!(
            totals.changed_pixels > 1_000,
            "{}: the draws changed only {} pixels",
            case.name,
            totals.changed_pixels
        );
        assert!(
            totals.coverage_changes > 0 || matches!(case.name, "fog-noise-acef" | "full-coverage"),
            "{}: hidden coverage never changed",
            case.name
        );
        assert!(
            totals.interior_pixels > 10_000 && totals.edge_pixels > 1_000,
            "{}: interior {} / edge {} pixels",
            case.name,
            totals.interior_pixels,
            totals.edge_pixels
        );
    }
}

/// Every closed Brood program equals the generic combiner and blender: the
/// span loop with production stepping against the scalar loop with exact
/// stepping and the generic terminal, over generated triangles with clipped
/// rows, edge pixels and holes, both coverage modes, and a spread of
/// environment and primitive colors including the 0x00/0xff endpoints.
#[test]
fn closed_programs_match_the_generic_oracle() {
    const MATERIALS: [(u32, u32); 5] = [
        (0x7f31_c2a0, 0x58e0_3c9b),
        (0x0000_0000, 0xffff_ffff),
        (0xffff_ffff, 0x0000_0000),
        (0x10f0_8001, 0xc7_3a_ff_80),
        (0x80_80_80_80, 0x01_fe_7f_c0),
    ];
    let tmem = mixed_alpha_tmem();
    let key = key_at(WIDTH, HEIGHT);
    let (initial, _) = resident(key);
    let shapes = [
        WShape::Generated,
        WShape::Zero,
        WShape::Negative,
        WShape::CrossesZero,
    ];
    for (index, case) in CLOSED_PROGRAMS.into_iter().enumerate() {
        let mut rng = Lcg(0x0c10_5ed0 + index as u64);
        let (mut compared, mut changed, mut interior, mut edge) = (0u64, 0u64, 0u64, 0u64);
        for draw in 0..200u32 {
            let plane_case = generated_case(&mut rng, shapes[draw as usize % shapes.len()]);
            let Some(triangle) = plane_case_triangle(&plane_case) else {
                continue;
            };
            for row in triangle_span::covered_rows(&triangle, WIDTH, HEIGHT) {
                let samples = triangle_span::AttributeSampleRow::new(&triangle, row.y as i32);
                let full = samples
                    .full_coverage_span()
                    .map(|(start, end)| {
                        (end.min(row.x1 as i32) - start.max(row.x0 as i32)).max(0) as u64
                    })
                    .unwrap_or(0);
                interior += full;
                edge += u64::from(row.x1 - row.x0) - full;
            }
            let (env, prim) = MATERIALS[draw as usize % MATERIALS.len()];
            let shading = shading_with(case, env, prim);
            for tracked in [false, true] {
                let span = render_shaded(
                    Lane::SpanIncremental,
                    case,
                    shading,
                    &triangle,
                    &tmem,
                    tracked,
                );
                let generic = render_shaded(
                    Lane::ScalarExactGeneric,
                    case,
                    shading,
                    &triangle,
                    &tmem,
                    tracked,
                );
                assert_eq!(
                    span.is_some(),
                    generic.is_some(),
                    "{} draw {draw} tracked={tracked}: one lane refused",
                    case.name
                );
                let (Some(span), Some(generic)) = (span, generic) else {
                    continue;
                };
                if span != generic {
                    let pixel = span
                        .color
                        .chunks_exact(2)
                        .zip(generic.color.chunks_exact(2))
                        .position(|(a, b)| a != b);
                    panic!(
                        "{} draw {draw} tracked={tracked} env={env:#010x} prim={prim:#010x}: \
                         closed program diverged from the generic oracle at pixel {pixel:?} \
                         (coverage equal {}) for {plane_case:?}",
                        case.name,
                        span.coverage == generic.coverage,
                    );
                }
                compared += 1;
                changed += span
                    .color
                    .chunks_exact(2)
                    .zip(initial.chunks_exact(2))
                    .filter(|(a, b)| a != b)
                    .count() as u64;
            }
        }
        assert!(
            compared >= 100 && changed > 1_000 && interior > 5_000 && edge > 1_000,
            "{}: compared {compared}, changed {changed}, interior {interior}, edge {edge}",
            case.name
        );
    }
}

/// Generic-terminal keys never enter the span loop: both lanes run scalar,
/// and the production lane's output still equals `Stepping::Exact`.
#[test]
fn generic_programs_stay_on_the_scalar_loop() {
    let tmem = mixed_alpha_tmem();
    for (index, case) in SCALAR_PROGRAMS.into_iter().enumerate() {
        let mut rng = Lcg(0x5ca1_0000 + index as u64);
        let mut compared = 0;
        for _ in 0..24 {
            let Some(triangle) = plane_case_triangle(&generated_case(&mut rng, WShape::Generated))
            else {
                continue;
            };
            for tracked in [false, true] {
                let incremental = render(Lane::SpanIncremental, case, &triangle, &tmem, tracked);
                let exact = render(Lane::ScalarExact, case, &triangle, &tmem, tracked);
                assert_eq!(incremental, exact, "{}", case.name);
                compared += usize::from(exact.is_some());
            }
        }
        assert!(
            compared >= 16,
            "{}: only {compared} draws compared",
            case.name
        );
    }
}

/// The interior interval is exactly the set of pixels whose mask is full.
#[test]
fn full_coverage_span_is_exactly_the_full_mask_pixels() {
    let mut rng = Lcg(0xc0ff_ee00);
    let mut full = 0u64;
    let mut partial = 0u64;
    for _ in 0..2_000 {
        let case = generated_case(&mut rng, WShape::Generated);
        let Some(triangle) = plane_case_triangle(&case) else {
            continue;
        };
        for y in -2..HEIGHT as i32 + 2 {
            let samples = triangle_span::AttributeSampleRow::new(&triangle, y);
            let span = samples.full_coverage_span();
            for x in -16..WIDTH as i32 + 16 {
                let is_full = samples.coverage_mask(x) == Some(crate::CoverageMask::FULL);
                let inside = span.is_some_and(|(start, end)| x >= start && x < end);
                assert_eq!(is_full, inside, "x={x} y={y} span={span:?} case={case:?}");
                if is_full {
                    full += 1;
                } else if samples.coverage_mask(x).is_some() {
                    partial += 1;
                }
            }
        }
    }
    assert!(
        full > 50_000 && partial > 5_000,
        "full={full} partial={partial}"
    );
}

/// The control selector keeps every draw on the scalar loop.
#[test]
fn scalar_override_runs_no_span_draws() {
    let tmem = mixed_alpha_tmem();
    let mut rng = Lcg(7);
    let triangle = loop {
        if let Some(triangle) = plane_case_triangle(&generated_case(&mut rng, WShape::Generated)) {
            break triangle;
        }
    };
    let before = test_override::fast_draws();
    let _ = test_override::with_scalar(|| render_plain(&triangle, &tmem));
    assert_eq!(test_override::fast_draws(), before);
    let _ = render_plain(&triangle, &tmem);
    assert_eq!(test_override::fast_draws(), before + 1);
}

fn render_plain(triangle: &RawTriangle, tmem: &BenchTmem) -> bool {
    let key = key_at(WIDTH, HEIGHT);
    let declared = declared_accesses(key, triangle, None);
    let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
    let candidate = registry.begin_candidate(key).unwrap();
    let (bytes, _) = resident(key);
    execute_raw_triangle(
        &candidate,
        PROGRAMS[3].other_mode,
        triangle,
        shading(PROGRAMS[3]),
        TexrectBlendRegisters::default(),
        &bytes,
        &declared,
        Some(RawTriangleTexture {
            tile: bench_tile_binding(),
            tmem,
            lut_mode: crate::TextureLutMode::Disabled,
        }),
        None,
    )
    .is_ok()
}

/// Span loop versus scalar loop on one large (Brood-scale) and many small
/// (fight-scale) draws per program, tracked coverage, interleaved samples.
#[test]
#[ignore = "timing microbenchmark; run with --ignored --nocapture"]
fn span_programs_microbench() {
    let tmem = BenchTmem::with_opaque_alpha();
    let width = 320u32;
    let height = 240u32;
    let key = key_at(width, height);
    let large = bench_textured_triangle(300.0, 220);
    let small: Vec<RawTriangle> = (0..64)
        .map(|index| {
            let words = crate::rdp_harness::Tri::flat()
                .left_major()
                .edges(
                    4.0 + f64::from(index % 16) * 18.0,
                    16.5 + f64::from(index % 16) * 18.0,
                )
                .slopes(0.35, -0.2)
                .rows((index / 16) as i16 * 40..(index / 16) as i16 * 40 + 13)
                .shade(
                    [0x20, 0x40, 0x60, 0xc0],
                    [1 << 16, 1 << 16, 1 << 16, 3 << 14],
                    [0; 4],
                    [0; 4],
                )
                .texture_planes(
                    [0, 0, 1 << 20, 0],
                    [(3 << 10) + 17, 0, 0, 0],
                    [1 << 8, (5 << 10) + 11, 0, 0],
                    [0; 4],
                )
                .words();
            let mut bytes = Vec::new();
            for word in words {
                bytes.extend_from_slice(&word.to_be_bytes());
            }
            RawTriangle::decode(0x0e, &bytes).unwrap()
        })
        .collect();
    for case in [
        PROGRAMS[7],
        PROGRAMS[8],
        PROGRAMS[3],
        PROGRAMS[5],
        PROGRAMS[6],
        PROGRAMS[0],
        SCALAR_PROGRAMS[2],
    ] {
        for (label, triangles) in [("large", vec![large]), ("small", small.clone())] {
            let declared: Vec<_> = triangles
                .iter()
                .map(|triangle| declared_accesses(key, triangle, None))
                .collect();
            let pixels: u64 = triangles
                .iter()
                .flat_map(|triangle| triangle_span::covered_rows(triangle, width, height))
                .map(|row| u64::from(row.x1 - row.x0))
                .sum();
            let mut coverage = ColorCoverageState::unknown(key.extent());
            for pixel in 0..(width * height) as usize {
                coverage.set_exact(pixel, crate::Coverage::FULL);
            }
            let resident = vec![0x01u8; (width * height * 2) as usize];
            let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
            let candidate = registry.begin_candidate(key).unwrap();
            // Each draw's owned output is the next draw's input, as in
            // production's moving accumulator, so no per-draw target copy is
            // timed; one copy per pass remains.
            let run = |scalar: bool| {
                let draw = || {
                    let mut accumulator = (resident.clone(), coverage.clone());
                    for (triangle, declared) in triangles.iter().zip(&declared) {
                        let completed = execute_raw_triangle_with_coverage(
                            &candidate,
                            case.other_mode,
                            triangle,
                            shading(case),
                            TexrectBlendRegisters::default(),
                            accumulator.0,
                            declared,
                            Some(RawTriangleTexture {
                                tile: bench_tile_binding(),
                                tmem: &tmem,
                                lut_mode: crate::TextureLutMode::Disabled,
                            }),
                            None,
                            accumulator.1,
                        )
                        .unwrap();
                        accumulator = completed.into_task_accumulator();
                    }
                    std::hint::black_box(accumulator);
                };
                let start = std::time::Instant::now();
                if scalar {
                    test_override::with_scalar(draw);
                } else {
                    draw();
                }
                start.elapsed().as_nanos() as f64
            };
            for _ in 0..4 {
                run(true);
                run(false);
            }
            let (mut scalar, mut span) = (Vec::new(), Vec::new());
            for sample in 0..15 {
                if sample & 1 == 0 {
                    scalar.push(run(true));
                    span.push(run(false));
                } else {
                    span.push(run(false));
                    scalar.push(run(true));
                }
            }
            scalar.sort_by(f64::total_cmp);
            span.sort_by(f64::total_cmp);
            let (scalar, span) = (scalar[7] / pixels as f64, span[7] / pixels as f64);
            println!(
                "[span-programs-microbench] {:<26} {label:<5} pixels={pixels:>6} scalar_ns_per_px={scalar:6.2} span_ns_per_px={span:6.2} speedup={:.2}x",
                case.name,
                scalar / span
            );
        }
    }
}
