//! Exercise the same prepared draw and disjoint strip slices as production/color.rs.
//! Keep draw validation, allocation, seeding and output hashing outside the timer.
use super::*;
use crate::rdp_harness::Tri;
use std::time::Instant;

#[derive(Clone, Copy)]
struct Case {
    program: ProgramCase,
    format: ColorTargetFormat,
    textured: bool,
    short_z: bool,
}

fn cases() -> Vec<Case> {
    use ColorTargetFormat::{Rgba16, Rgba32};
    let mut cases = Vec::new();
    let mut add = |program, format, textured, short_z| {
        cases.push(Case {
            program,
            format,
            textured,
            short_z,
        });
    };
    let opaque = |name, combine, flags| ProgramCase {
        name,
        combine,
        other_mode: OtherMode::from_wire(0x0008_acff, flags),
    };
    let shade = shade_passthrough_program();
    let tex_shade = CombineParams::from_wire(0xfc12_7e24, 0xffff_f9fc);
    add(
        opaque("flat", flat_primitive_program(), 0),
        Rgba16,
        false,
        false,
    );
    add(opaque("shade16", shade, 0), Rgba16, false, false);
    add(opaque("shade32", shade, 0), Rgba32, false, false);
    add(opaque("texture16", tex_shade, 0), Rgba16, true, false);
    add(opaque("texture32", tex_shade, 0), Rgba32, true, false);
    add(opaque("texture16-z", tex_shade, 0x30), Rgba16, true, false);
    add(opaque("texture32-z", tex_shade, 0x30), Rgba32, true, false);
    add(opaque("shade16-prim-z", shade, 0x34), Rgba16, false, false);
    add(opaque("shade32-short-z", shade, 0x30), Rgba32, false, true);
    add(
        opaque("shade16-aa-dither", shade, 0xb),
        Rgba16,
        false,
        false,
    );
    for i in [0, 4, 6, 7, 8, 9, 11, 14] {
        add(PROGRAMS[i], Rgba16, i != 14, false);
    }
    cases
}

type Draw = PreparedRawTriangleStrip<BenchTmem>;

impl Case {
    fn prepare<S: TmemByteSource + Sync>(
        self,
        width: u32,
        tri: Tri,
        z: [u32; 4],
        shading: TexrectShading,
        tmem: S,
    ) -> PreparedRawTriangleStrip<S> {
        let mode = self.program.other_mode;
        let depth = (mode.depth_compare_enabled() || mode.depth_update_enabled()).then_some(
            PreparedTriangleDepthConfig {
                compare: mode.depth_compare_enabled(),
                update: mode.depth_update_enabled(),
                mode: mode.depth_mode(),
                source_is_primitive: mode.primitive_depth_source(),
                prim_depth: Some(PrimDepth::from_wire(z[0])),
            },
        );
        let mut words = tri.words();
        if depth.is_some() && !mode.primitive_depth_source() {
            words[0] |= 1 << 24;
            words.extend(z);
        }
        let opcode = (words[0] >> 24) as u8 & 0x3f;
        let bytes: Vec<_> = words.into_iter().flat_map(u32::to_be_bytes).collect();
        let triangle = RawTriangle::decode(opcode, &bytes).unwrap();
        let key = ColorTargetKey::try_new(
            layout().address(FIXTURE_START).unwrap(),
            ColorTargetExtent::try_new(width, triangle.yl() as u32 / 4).unwrap(),
            self.format,
        )
        .unwrap();
        let registry = ColorTargetRegistry::try_new(layout(), 2).unwrap();
        let candidate = registry.begin_candidate(key).unwrap();
        prepare_raw_triangle_strip(
            &candidate,
            mode,
            triangle,
            None,
            shading,
            TexrectBlendRegisters::default(),
            &declared_accesses(key, &triangle, None),
            self.textured
                .then_some((tmem, crate::TextureLutMode::Disabled)),
            TriangleTileTable::default().with(triangle.tile(), bench_tile_binding()),
            depth,
        )
        .unwrap()
    }

    fn bench_draw(self) -> Draw {
        let mut tri = Tri::flat().left_major().edges(0.25, 319.75).rows(0..240);
        if self.program.combine != flat_primitive_program() {
            tri = tri.shade(
                [32, 167, 80, 245].map(|v| v << 16),
                [46337, -27136, 5981, -33856],
                [1597, 8192, -777, 513],
                [0; 4],
            );
        }
        if self.textured {
            tri = tri.texture_planes(
                [0, 0, 1 << 20, 0],
                [3089, 5131, 0, 0],
                [256, 512, 0, 0],
                [64, 64, 0, 0],
            );
        }
        self.prepare(
            320,
            tri,
            [0x2000_0001, 4096, 8192, 32],
            shading(self.program),
            BenchTmem::with_opaque_alpha(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Surface {
    color: Vec<u8>,
    coverage: Vec<u8>,
    depth: Vec<DepthCell>,
}

impl Surface {
    fn new(draw: &Draw, short_z: bool) -> Self {
        let pixels = draw.width as usize * draw.y_max as usize;
        let depth_len = if short_z { pixels / 2 + 1 } else { pixels };
        let mut surface = Self {
            color: (0..pixels * draw.format.bytes_per_pixel() as usize)
                .map(|i| (i * 29) as u8)
                .collect(),
            coverage: (0..pixels).map(|i| 1 + (i % 8) as u8).collect(),
            depth: vec![DepthCell::image(0x3ffff, 0); depth_len],
        };
        surface.sync_coverage(draw);
        surface
    }

    fn sync_coverage(&mut self, draw: &Draw) {
        let bpp = draw.format.bytes_per_pixel() as usize;
        for (pixel, &count) in self.color.chunks_exact_mut(bpp).zip(&self.coverage) {
            let stored = count - 1;
            if bpp == 2 {
                pixel[1] = (pixel[1] & !1) | (stored >> 2);
            } else {
                pixel[3] = (pixel[3] & 31) | (stored << 5);
            }
        }
    }

    fn raster(&mut self, draw: &Draw, parallel: bool, scalar: bool) {
        // A thread-local set on the caller alone cannot control pool workers.
        let strip = |color: &mut [u8], coverage: &mut [u8], z: &mut [DepthCell], y0, y1| {
            let previous = test_override::DISABLE_SIMD.replace(scalar);
            let result = draw.raster_strip(
                color,
                Some(coverage),
                Some(DepthCells::ReadWrite(z)),
                y0,
                y1,
            );
            test_override::DISABLE_SIMD.set(previous);
            result
        };
        if !parallel {
            strip(
                &mut self.color,
                &mut self.coverage,
                &mut self.depth,
                0,
                draw.y_max,
            )
            .unwrap();
            return;
        }
        let rows = if draw.y_max >= 80 {
            16
        } else {
            draw.y_max.div_ceil(5).max(1)
        };
        let pixels = rows as usize * draw.width as usize;
        let mut depth = self.depth.chunks_mut(pixels);
        let bands = self
            .color
            .chunks_mut(pixels * draw.format.bytes_per_pixel() as usize)
            .zip(self.coverage.chunks_mut(pixels))
            .enumerate()
            .map(|(i, (color, coverage))| {
                (
                    i as u32 * rows,
                    color,
                    coverage,
                    depth.next().unwrap_or_default(),
                )
            });
        band_pool::drain(bands, |(y, color, coverage, z)| {
            strip(color, coverage, z, y, (y + rows).min(draw.y_max))
        })
        .unwrap();
    }

    fn digest(&self) -> u64 {
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        hash.update(&self.color);
        hash.update(&self.coverage);
        for cell in &self.depth {
            hash.update(&cell.z.to_le_bytes());
            hash.update(&[cell.dz, cell.source as u8]);
        }
        hash.digest()
    }
}

#[test]
#[ignore = "release prepared span throughput, run alone with --ignored --nocapture"]
fn simd_span_benchmark() {
    for case in cases() {
        let draw = case.bench_draw();
        let initial = Surface::new(&draw, case.short_z);
        let mut expected = None;
        let mut vector = false;
        for parallel in [false, true] {
            let mut measurements = [Vec::new(), Vec::new()];
            for scalar in [true, false, false, true].repeat(3) {
                let mut surface = initial.clone();
                let before = test_override::VECTOR_ROWS.get();
                surface.raster(&draw, parallel, scalar);
                if !parallel && before != test_override::VECTOR_ROWS.get() {
                    assert!(!scalar);
                    vector = true;
                }
                let mut elapsed = std::time::Duration::ZERO;
                for _ in 0..16 {
                    if draw.uses_depth() {
                        surface.depth.copy_from_slice(&initial.depth);
                    }
                    let start = Instant::now();
                    std::hint::black_box(&mut surface).raster(&draw, parallel, scalar);
                    elapsed += start.elapsed();
                }
                measurements[usize::from(!scalar)].push(elapsed.as_secs_f64() * 1000.0 / 16.);
                assert!(
                    expected.get_or_insert_with(|| surface.clone()) == &surface,
                    "{}",
                    case.program.name
                );
            }
            let [a, b] = measurements.map(|mut times| {
                times.sort_by(f64::total_cmp);
                (times[2] + times[3]) * 0.5
            });
            let rate = |ms| draw.declared_pixels() as f64 / (ms * 1000.);
            println!("{} parallel={parallel} scalar={:.3}/{a:.5} auto={:.3}/{b:.5} {:.3}x {:016x} vector_program={vector}",
                case.program.name, rate(a), rate(b), a / b, expected.as_ref().unwrap().digest());
        }
    }
}

fn simd_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    cfg!(target_arch = "aarch64")
}

fn boundary(rng: &mut Lcg) -> i32 {
    match rng.next() % 12 {
        0 => i32::MIN,
        1 => i32::MAX,
        n @ 2..=7 => [0, 1, 127, 128, 254, 255][n as usize - 2] << 16,
        _ => rng.derivative(),
    }
}

#[test]
fn simd_span_differential() {
    const WIDTHS: [u32; 14] = [1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 63, 64, 320];
    const KERNELS: [usize; 4] = [0, 6, 11, 14];
    let mut rng = Lcg(0x78fa_656e_b1de_0c51);
    let controls = cases();
    let mut active = [0usize; KERNELS.len()];
    let mut parallel_count = 0;
    let mut updated = 0;
    for index in 0..56_000 {
        // Reserve 42k wide serial draws for observed SIMD hits. Narrow,
        // parallel and fallback cases never supply that minimum.
        let wide = index < 42_000;
        let parallel = !wide && rng.next() % 8 == 0;
        let width = if wide {
            [15, 16, 17, 63, 64, 17, 16, 15, 320][rng.next() as usize % 9]
        } else {
            WIDTHS[index % WIDTHS.len()]
        };
        let height = if parallel {
            20
        } else {
            1 + (rng.next() % 3) as i16
        };
        let lane = rng.next() as usize % KERNELS.len();
        let mut case = if index < 50_000 {
            Case {
                program: PROGRAMS[KERNELS[lane]],
                format: ColorTargetFormat::Rgba16,
                textured: KERNELS[lane] != 14,
                short_z: false,
            }
        } else {
            controls[rng.next() as usize % controls.len()]
        };
        let mode = case.program.other_mode;
        if case.program.name == PROGRAMS[11].name {
            // All four alpha dither selectors, including the disabled 8-bit weight.
            case.program.other_mode = OtherMode::from_wire(
                (mode.high() & !0x30) | (rng.next() as u32 & 0x30),
                mode.low(),
            );
        } else if index >= 50_000 && mode.depth_compare_enabled() {
            let flags = [0x10, 0x20, 0x30][rng.next() as usize % 3];
            case.program.other_mode =
                OtherMode::from_wire(mode.high(), (mode.low() & !0x30) | flags);
        }
        let edge = if width == 1 {
            0.0
        } else {
            (rng.next() % 4) as f64 / 4.0
        };
        let mut tri = Tri::flat()
            .left_major()
            .edges(edge, f64::from(width) - edge)
            .slopes(-rng.unit() * 0.25, rng.unit() * 0.25)
            .rows(0..height)
            .shade(
                rng.quad(boundary),
                rng.quad(boundary),
                rng.quad(Lcg::derivative),
                rng.quad(Lcg::derivative),
            );
        if case.textured {
            tri = tri.texture_planes(
                rng.quad(boundary),
                rng.quad(boundary),
                rng.quad(Lcg::origin),
                rng.quad(Lcg::derivative),
            );
        }
        let mut tmem = BenchTmem::new();
        for bytes in tmem.bytes[..512].chunks_exact_mut(4) {
            bytes.copy_from_slice(&(rng.next() as u32).to_le_bytes());
        }
        let shading = shading_with(case.program, rng.next() as u32, rng.next() as u32);
        let mut draw = case.prepare(
            width,
            tri,
            rng.quad(boundary).map(|v| v as u32),
            shading,
            tmem,
        );
        let mut scalar = Surface::new(&draw, case.short_z);
        scalar.color.fill_with(|| rng.next() as u8);
        scalar.coverage.fill_with(|| 1 + (rng.next() as u8 & 7));
        scalar.sync_coverage(&draw);
        scalar
            .depth
            .fill_with(|| DepthCell::image(rng.next() as u32 & 0x3ffff, rng.next() as u8 & 15));
        let mut actual = scalar.clone();
        let before = test_override::VECTOR_ROWS.get();
        actual.raster(&draw, parallel, false);
        if wide && test_override::VECTOR_ROWS.get() != before {
            active[lane] += 1;
        }
        parallel_count += usize::from(parallel);
        updated += usize::from(actual.depth != scalar.depth);
        draw.use_span_programs = false;
        draw.incremental_texture_planes = false;
        with_stepping(Stepping::Exact, || scalar.raster(&draw, false, true));
        if actual != scalar {
            let first = |a: &[u8], b: &[u8]| a.iter().zip(b).position(|(x, y)| x != y);
            panic!("case {index}, {width}x{height}, {:?}, parallel={parallel}: first differing color byte {:?}, coverage {:?}, depth {:?}",
                case.program, first(&actual.color, &scalar.color), first(&actual.coverage, &scalar.coverage),
                actual.depth.iter().zip(&scalar.depth).position(|(x,y)| x != y));
        }
    }
    if simd_available() {
        assert!(active.iter().all(|&hits| hits > 9000), "{active:?}");
        assert!(active.iter().sum::<usize>() >= 40_000, "{active:?}");
    }
    assert!(updated > 0 && parallel_count > 0);
    println!("56000 draws, confirmed wide vector draws {active:?}, {parallel_count} parallel, {updated} changed depth, 0 mismatches");
}

#[test]
fn simd_span_differential_odd_address_and_unwritten_texel() {
    struct MissingTexel(BenchTmem);
    impl TmemByteSource for MissingTexel {
        fn snapshot(&self) -> crate::TmemSnapshotIdentity {
            self.0.snapshot
        }
        fn valid_byte(&self, address: u16) -> Option<u8> {
            if matches!(address, 6 | 7) {
                None
            } else {
                self.0.valid_byte(address)
            }
        }
    }

    let mut program = PROGRAMS[11];
    program.other_mode = OtherMode::from_wire(
        program.other_mode.high() & !0x3000,
        program.other_mode.low(),
    );
    let case = Case {
        program,
        format: ColorTargetFormat::Rgba16,
        textured: true,
        short_z: false,
    };
    let tri = Tri::flat()
        .left_major()
        .edges(0., 16.)
        .rows(0..1)
        .shade([255 << 16; 4], [0; 4], [0; 4], [0; 4])
        .texture_planes([0, 0, 1 << 20, 0], [1024, 0, 0, 0], [0; 4], [0; 4]);
    let mut draw = case.prepare(
        16,
        tri,
        [0; 4],
        shading(program),
        MissingTexel(BenchTmem::with_opaque_alpha()),
    );
    let mut render = |scalar: bool, odd: usize| {
        let mut color = [0x54u8; 33];
        let offset = (color.as_ptr().addr() & 1) ^ odd;
        let mut coverage = [2; 16];
        draw.use_span_programs = !scalar;
        let before = test_override::VECTOR_ROWS.get();
        draw.raster_strip(
            &mut color[offset..offset + 32],
            Some(&mut coverage),
            None,
            0,
            1,
        )
        .unwrap();
        assert_eq!(
            test_override::VECTOR_ROWS.get() != before,
            !scalar && odd == 0 && simd_available()
        );
        // Power-on TMEM reads zero. The transparent source leaves the
        // resident RGB5 untouched but still stores full coverage.
        assert_eq!(&color[offset + 6..offset + 8], &[0x54, 0x55]);
        assert_eq!(coverage, [8; 16]);
        assert_eq!(color[32 * (1 - offset)], 0x54);
        color[offset..offset + 32].to_vec()
    };
    let expected = render(true, 0);
    assert_eq!(render(false, 0), expected);
    assert_eq!(render(false, 1), expected);
}
