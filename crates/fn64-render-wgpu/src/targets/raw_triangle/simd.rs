//! Full-mask interiors only. Match AttributeSpanRow's wrapping X step,
//! closed_programs' separate f32 multiply/adds and raw_triangle's source-over
//! terminals. Texture addressing, filtering and faults stay with the bound
//! sampler. No vector read crosses the end of a row or a strip.
#![allow(unsafe_code)]

use super::*;
use crate::tmem::BoundPreparedTextureSampler;
use arch::*;

#[derive(Clone, Copy)]
pub(super) enum Kernel {
    Shade(ShadePassthroughSpan),
    OneCycle(FullCoverageSpan),
    Fog(FogNoiseSpan, Option<SourceOverProgram>),
}

#[derive(Clone, Copy)]
pub(super) struct Enabled(Kernel);

pub(super) fn detect(kernel: Kernel) -> Option<Enabled> {
    #[cfg(test)]
    if test_override::DISABLE_SIMD.get() {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    if !std::arch::is_x86_feature_detected!("avx2") {
        return None;
    }
    Some(Enabled(kernel))
}

const BYTES: usize = LANES * RGBA16_BYTES;

pub(super) fn write<S: TmemByteSource + ?Sized, P: SpanProgram>(
    enabled: Enabled,
    row: &RowContext<'_, P>,
    x: u32,
    color: &mut [u8],
    coverage: Option<&mut [u8]>,
    sampler: Option<&mut BoundPreparedTextureSampler<'_, S>>,
) -> Result<u32, TexrectExecutionError> {
    let pixels = color.len() / BYTES * LANES;
    if pixels == 0 || color.as_ptr().addr() % 2 != 0 {
        return Ok(0);
    }
    let color = &mut color[..pixels * RGBA16_BYTES];
    let coverage = coverage.map(|cells| {
        let prefix = &mut cells[..pixels];
        // The scalar path constructs Coverage::new even when the terminal
        // replaces the memory count unconditionally.
        assert!(prefix.iter().all(|&count| count <= Coverage::FULL.count()));
        prefix
    });
    #[cfg(test)]
    test_override::VECTOR_ROWS.set(test_override::VECTOR_ROWS.get() + 1);
    // SAFETY: Enabled can only be constructed after AVX2 detection. AArch64
    // includes NEON. Each backend accesses only fixed-size complete blocks.
    unsafe { render(enabled.0, row, x, color, coverage, sampler) }?;
    Ok(pixels as u32)
}

#[inline]
#[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
#[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
fn render<S: TmemByteSource + ?Sized, P: SpanProgram>(
    kernel: Kernel,
    row: &RowContext<'_, P>,
    x: u32,
    color: &mut [u8],
    coverage: Option<&mut [u8]>,
    mut sampler: Option<&mut BoundPreparedTextureSampler<'_, S>>,
) -> Result<(), TexrectExecutionError> {
    let latch = |plane| {
        (
            row.span.interpolate(plane, x as i32) as i32,
            triangle_span::AttributeSpanRow::step(plane, 0) as i32,
        )
    };
    let mut shade = row.shade.map(latch);
    let mut texture = row.texture.map(latch);
    let offsets = match kernel {
        Kernel::Fog(_, Some(program)) => program.alpha_offsets(x, row.y),
        _ => Some([0; 4]),
    };
    for (i, dest) in color.as_chunks_mut::<BYTES>().0.iter_mut().enumerate() {
        let column = i * LANES;
        let mut fault = None;
        let rgb = match kernel {
            Kernel::Shade(program) => {
                let alpha = normalized(shade_byte(advance(&mut shade[3])));
                std::array::from_fn(|c| {
                    let src = normalized(shade_byte(advance(&mut shade[c])));
                    quantize(lerp(
                        mul(src, alpha),
                        splat(program.env[c]),
                        splat(program.prim[c]),
                    ))
                })
            }
            Kernel::OneCycle(_) | Kernel::Fog(..) => {
                let [s, t, w] = texture.each_mut().map(|p| float(advance(p)));
                let [s, t] = [s, t].map(|v| {
                    // triangle_span::texture_coordinates_s10_5 (including W=0).
                    coordinates(if row.perspective {
                        mul(div(v, w), splat(32768.0))
                    } else {
                        div(v, splat(65536.0))
                    })
                });
                let sampler = sampler.as_deref_mut().expect("textured span has a sampler");
                let mut texels = [0; LANES];
                for lane in 0..LANES {
                    let request = PointSampleRequest::new(
                        PointSampleCoordinates::new(
                            TextureCoordinateS10_5::from_raw(s[lane] as i16),
                            TextureCoordinateS10_5::from_raw(t[lane] as i16),
                        ),
                        row.parity,
                    );
                    match sampler.sample(request) {
                        Ok(texel) => texels[lane] = u32::from_le_bytes(texel),
                        Err(source) => {
                            fault = Some((lane, source));
                            break;
                        }
                    }
                }
                let tex = unpack(texels);
                let (fog, env, prim) = match kernel {
                    Kernel::OneCycle(p) => (false, p.env, p.prim),
                    Kernel::Fog(p, _) => (true, p.env, p.prim),
                    Kernel::Shade(_) => unreachable!(),
                };
                let shade_alpha = normalized(shade_byte(advance(&mut shade[3])));
                let alpha = quantize(mul(normalized(tex[3]), splat(prim[3])));
                let a = normalized(weight(alpha, offsets));
                let inv = sub(splat(1.0), a);
                let dst = resident(dest);
                std::array::from_fn(|c| {
                    let t = normalized(tex[c]);
                    let combined = if fog {
                        lerp(mul(t, shade_alpha), splat(env[c]), splat(prim[c]))
                    } else {
                        lerp(splat(env[c]), splat(prim[c]), t)
                    };
                    // One-cycle integer /255 has no half ties (distance at
                    // least 1/510, larger than f32 error in this byte range).
                    // Two-cycle retains the unrounded cycle-zero result.
                    let background = mul(float(dst[c]), inv);
                    let first = add(mul(float(quantize(combined)), a), background);
                    round_byte(if fog {
                        add(mul(first, a), background)
                    } else {
                        first
                    })
                })
            }
        };
        let packed = pack(rgb);
        if let Some((lane, source)) = fault {
            // The scalar prefix ends immediately before the faulting column.
            dest[..2 * lane].copy_from_slice(&packed[..2 * lane]);
            if let Some(cells) = coverage {
                cells[..column + lane].fill(Coverage::FULL.count());
            }
            return Err(TexrectExecutionError::Sample {
                column: x + (column + lane) as u32,
                row: row.y,
                source,
            });
        }
        *dest = packed;
    }
    if let Some(cells) = coverage {
        cells.fill(Coverage::FULL.count());
    }
    Ok(())
}

#[inline]
#[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
#[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
fn advance((value, step): &mut (i32, i32)) -> Int {
    let result = ramp(*value, *step);
    *value = value.wrapping_add(step.wrapping_mul(LANES as i32));
    result
}

#[inline]
#[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
#[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
fn normalized(v: Int) -> Float {
    div(float(v), splat(255.0))
}

#[inline]
#[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
#[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
fn quantize(v: Float) -> Int {
    round_byte(mul(v, splat(255.0)))
}

#[inline]
#[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
#[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
fn lerp(from: Float, to: Float, by: Float) -> Float {
    add(mul(sub(to, from), by), from)
}

#[cfg(target_arch = "x86_64")]
mod arch {
    use core::arch::x86_64::*;
    pub(super) use core::arch::x86_64::{
        __m256 as Float, __m256i as Int, _mm256_add_ps as add, _mm256_cvtepi32_ps as float,
        _mm256_div_ps as div, _mm256_mul_ps as mul, _mm256_set1_ps as splat, _mm256_sub_ps as sub,
    };
    pub(super) const LANES: usize = 8;

    #[target_feature(enable = "avx2")]
    pub(super) fn ramp(value: i32, step: i32) -> Int {
        let index = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
        _mm256_add_epi32(
            _mm256_set1_epi32(value),
            _mm256_mullo_epi32(index, _mm256_set1_epi32(step)),
        )
    }

    // Full mask means zero centroid offsets. Only bits 16..24 survive
    // shade_component's snapping and biased nine-bit sign extension.
    #[target_feature(enable = "avx2")]
    pub(super) fn shade_byte(v: Int) -> Int {
        let bias = _mm256_set1_epi32(128);
        let biased = _mm256_sub_epi32(_mm256_srli_epi32::<16>(v), bias);
        let signed = _mm256_srai_epi32::<23>(_mm256_slli_epi32::<23>(biased));
        _mm256_min_epi32(
            _mm256_max_epi32(_mm256_add_epi32(signed, bias), _mm256_setzero_si256()),
            _mm256_set1_epi32(255),
        )
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn coordinates(v: Float) -> [i32; LANES] {
        let v = _mm256_and_ps(v, _mm256_cmp_ps::<_CMP_ORD_Q>(v, v));
        let clamped = _mm256_min_ps(_mm256_max_ps(v, splat(-32768.0)), splat(32767.0));
        // SAFETY: eight initialized i32 lanes have the same layout as this array.
        unsafe { core::mem::transmute(_mm256_cvttps_epi32(clamped)) }
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn round_byte(v: Float) -> Int {
        // All inputs are in [0,255]. Adding 0.5 before truncating can
        // round the predecessor of 0.5 up to 1.0.
        let whole = _mm256_cvttps_epi32(v);
        let up = _mm256_cmp_ps::<_CMP_GE_OQ>(sub(v, float(whole)), splat(0.5));
        _mm256_sub_epi32(whole, _mm256_castps_si256(up))
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn unpack(texels: [u32; LANES]) -> [Int; 4] {
        // SAFETY: the fixed-size input contains exactly eight initialized words.
        let t = unsafe { _mm256_loadu_si256(texels.as_ptr().cast()) };
        let byte = |v| _mm256_and_si256(v, _mm256_set1_epi32(255));
        [
            byte(t),
            byte(_mm256_srli_epi32::<8>(t)),
            byte(_mm256_srli_epi32::<16>(t)),
            _mm256_srli_epi32::<24>(t),
        ]
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn weight(alpha: Int, offsets: Option<[u8; 4]>) -> Int {
        let Some(offsets) = offsets else { return alpha };
        let repeated = _mm_set1_epi32(i32::from_le_bytes(offsets));
        let dithered = _mm256_min_epi32(
            _mm256_add_epi32(alpha, _mm256_cvtepu8_epi32(repeated)),
            _mm256_set1_epi32(255),
        );
        _mm256_or_si256(
            _mm256_and_si256(dithered, _mm256_set1_epi32(248)),
            _mm256_srli_epi32::<5>(dithered),
        )
    }

    #[target_feature(enable = "avx2")]
    fn swap_bytes(v: __m128i) -> __m128i {
        _mm_or_si128(_mm_slli_epi16::<8>(v), _mm_srli_epi16::<8>(v))
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn resident(dest: &[u8; 16]) -> [Int; 3] {
        // SAFETY: the block is exactly 16 readable bytes, with no alignment requirement.
        let bytes = unsafe { _mm_loadu_si128(dest.as_ptr().cast()) };
        let rgb = _mm256_cvtepu16_epi32(swap_bytes(bytes));
        let five = |v| _mm256_and_si256(v, _mm256_set1_epi32(248));
        [
            five(_mm256_srli_epi32::<8>(rgb)),
            five(_mm256_srli_epi32::<3>(rgb)),
            five(_mm256_slli_epi32::<2>(rgb)),
        ]
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn pack([r, g, b]: [Int; 3]) -> [u8; 16] {
        let five = |v| _mm256_srli_epi32::<3>(v);
        let rg = _mm256_or_si256(
            _mm256_slli_epi32::<11>(five(r)),
            _mm256_slli_epi32::<6>(five(g)),
        );
        let rgb = _mm256_or_si256(rg, _mm256_slli_epi32::<1>(five(b)));
        let rgba = _mm256_or_si256(rgb, _mm256_set1_epi32(1));
        let words = _mm_packus_epi32(
            _mm256_castsi256_si128(rgba),
            _mm256_extracti128_si256::<1>(rgba),
        );
        // SAFETY: all 16 bytes of the packed register are initialized.
        unsafe { core::mem::transmute(swap_bytes(words)) }
    }
}

#[cfg(target_arch = "aarch64")]
mod arch {
    use core::arch::aarch64::*;
    pub(super) use core::arch::aarch64::{
        float32x4_t as Float, int32x4_t as Int, vaddq_f32 as add, vcvtq_f32_s32 as float,
        vdivq_f32 as div, vdupq_n_f32 as splat, vmulq_f32 as mul, vsubq_f32 as sub,
    };
    pub(super) const LANES: usize = 4;

    #[target_feature(enable = "neon")]
    pub(super) fn ramp(value: i32, step: i32) -> Int {
        let index = [0i32, 1, 2, 3];
        // SAFETY: the array holds four initialized i32 lanes.
        let lanes = unsafe { vld1q_s32(index.as_ptr()) };
        vaddq_s32(vdupq_n_s32(value), vmulq_n_s32(lanes, step))
    }

    #[target_feature(enable = "neon")]
    pub(super) fn shade_byte(v: Int) -> Int {
        let bias = vdupq_n_s32(128);
        let biased = vsubq_s32(vshrq_n_s32::<16>(v), bias);
        let signed = vshrq_n_s32::<23>(vshlq_n_s32::<23>(biased));
        vminq_s32(
            vmaxq_s32(vaddq_s32(signed, bias), vdupq_n_s32(0)),
            vdupq_n_s32(255),
        )
    }

    #[target_feature(enable = "neon")]
    pub(super) fn coordinates(v: Float) -> [i32; LANES] {
        // FCVTZS maps NaN to zero and saturates infinities before the clamp.
        let v = vminq_s32(
            vmaxq_s32(vcvtq_s32_f32(v), vdupq_n_s32(-32768)),
            vdupq_n_s32(32767),
        );
        // SAFETY: four initialized i32 lanes have the same layout as this array.
        unsafe { core::mem::transmute(v) }
    }

    #[target_feature(enable = "neon")]
    pub(super) fn round_byte(v: Float) -> Int {
        vcvtaq_s32_f32(v)
    }

    #[target_feature(enable = "neon")]
    pub(super) fn unpack(texels: [u32; LANES]) -> [Int; 4] {
        // SAFETY: the fixed-size input contains exactly four initialized words.
        let t = unsafe { vld1q_u32(texels.as_ptr()) };
        let byte = |v| vreinterpretq_s32_u32(vandq_u32(v, vdupq_n_u32(255)));
        [
            byte(t),
            byte(vshrq_n_u32::<8>(t)),
            byte(vshrq_n_u32::<16>(t)),
            byte(vshrq_n_u32::<24>(t)),
        ]
    }

    #[target_feature(enable = "neon")]
    pub(super) fn weight(alpha: Int, offsets: Option<[u8; 4]>) -> Int {
        let Some(offsets) = offsets else { return alpha };
        let offsets = offsets.map(i32::from);
        // SAFETY: the array holds four initialized i32 offsets.
        let offsets = unsafe { vld1q_s32(offsets.as_ptr()) };
        let dithered = vminq_s32(vaddq_s32(alpha, offsets), vdupq_n_s32(255));
        vorrq_s32(
            vandq_s32(dithered, vdupq_n_s32(248)),
            vshrq_n_s32::<5>(dithered),
        )
    }

    #[target_feature(enable = "neon")]
    pub(super) fn resident(dest: &[u8; 8]) -> [Int; 3] {
        // SAFETY: the block is exactly eight readable bytes.
        let bytes = unsafe { vld1_u8(dest.as_ptr()) };
        let rgb = vreinterpretq_s32_u32(vmovl_u16(vreinterpret_u16_u8(vrev16_u8(bytes))));
        let five = |v| vandq_s32(v, vdupq_n_s32(248));
        [
            five(vshrq_n_s32::<8>(rgb)),
            five(vshrq_n_s32::<3>(rgb)),
            five(vshlq_n_s32::<2>(rgb)),
        ]
    }

    #[target_feature(enable = "neon")]
    pub(super) fn pack([r, g, b]: [Int; 3]) -> [u8; 8] {
        let five = |v| vshrq_n_s32::<3>(v);
        let rg = vorrq_s32(vshlq_n_s32::<11>(five(r)), vshlq_n_s32::<6>(five(g)));
        let rgb = vorrq_s32(rg, vshlq_n_s32::<1>(five(b)));
        let words = vmovn_s32(vorrq_s32(rgb, vdupq_n_s32(1)));
        let bytes = vrev16_u8(vreinterpret_u8_s16(words));
        // SAFETY: all eight bytes of the packed register are initialized.
        unsafe { core::mem::transmute(bytes) }
    }
}
