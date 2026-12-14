//! Backend-neutral deterministic realizations of public VI filter mechanisms.
//!
//! Public documentation specifies fresh random low-bit noise before final
//! seven-bit gamma-dither quantization, but does not publish the silicon
//! generator, seed, or advancement. The policy below preserves fn64's
//! existing reproducible coordinate/channel stream and names that boundary
//! explicitly; it is an executable cross-backend contract, not a hardware-RNG
//! claim.

/// Stable identity for the deterministic policy implemented by this module.
pub const VI_PUBLIC_FILTER_POLICY_ID: &str = "fn64.vi-public-filters.bounded-v1";

/// Restore one five-bit RGBA16 component to the VI's eight-bit digital output
/// using the signed comparisons against every available 3x3 neighbor.
///
/// The comparison topology follows US 5,699,079. Valid five-bit inputs and at
/// most eight neighbors keep the exact result in `0..=248`.
pub fn restore_rgba16_component_bounded_v1(center: u8, neighbors: &[u8]) -> u8 {
    assert!(center < 32, "RGBA16 center component exceeds five bits");
    assert!(
        neighbors.len() <= 8,
        "RGBA16 restoration has more than eight neighbors"
    );
    let mut restored = i16::from(center) << 3;
    for &neighbor in neighbors {
        assert!(neighbor < 32, "RGBA16 neighbor component exceeds five bits");
        restored += match neighbor.cmp(&center) {
            core::cmp::Ordering::Less => -1,
            core::cmp::Ordering::Equal => 0,
            core::cmp::Ordering::Greater => 1,
        };
    }
    u8::try_from(restored).expect("valid RGBA16 restoration result fits eight bits")
}

/// Restore all three RGBA16 color components while sharing one neighborhood
/// traversal. This is exactly three applications of
/// [`restore_rgba16_component_bounded_v1`]; grouping the channels changes no
/// comparison or arithmetic, but lets scanout gather each neighboring pixel
/// once rather than rediscovering the same 3x3 geometry for R, G, and B.
pub fn restore_rgba16_rgb_bounded_v1(center: [u8; 3], neighbors: &[[u8; 3]]) -> [u8; 3] {
    assert!(
        center.iter().all(|component| *component < 32),
        "RGBA16 center component exceeds five bits"
    );
    assert!(
        neighbors.len() <= 8,
        "RGBA16 restoration has more than eight neighbors"
    );
    let mut restored = center.map(|component| i16::from(component) << 3);
    for neighbor in neighbors {
        assert!(
            neighbor.iter().all(|component| *component < 32),
            "RGBA16 neighbor component exceeds five bits"
        );
        for channel in 0..3 {
            restored[channel] += match neighbor[channel].cmp(&center[channel]) {
                core::cmp::Ordering::Less => -1,
                core::cmp::Ordering::Equal => 0,
                core::cmp::Ordering::Greater => 1,
            };
        }
    }
    restored.map(|component| {
        u8::try_from(component).expect("valid RGBA16 restoration result fits eight bits")
    })
}

/// An RGB triplet proven to contain only RGBA16's five-bit components.
/// Construction from expanded bytes makes the range invariant structural,
/// so the restoration loop need not re-audit it for every neighbor.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Rgba16Rgb5([u8; 3]);

impl Rgba16Rgb5 {
    pub const fn from_expanded_rgba8(rgb: [u8; 3]) -> Self {
        Self([rgb[0] >> 3, rgb[1] >> 3, rgb[2] >> 3])
    }

    const fn components(self) -> [u8; 3] {
        self.0
    }
}

/// Restore typed five-bit RGB inputs without repeating their range checks.
///
/// This is arithmetic-identical to [`restore_rgba16_rgb_bounded_v1`]. The
/// fixed array bounds neighborhood storage to eight entries (and slicing
/// still traps loudly if its count disagrees), while [`Rgba16Rgb5`]'s private
/// representation proves every component is below 32.
#[inline]
pub fn restore_rgba16_rgb5_bounded_v1(
    center: Rgba16Rgb5,
    neighbors: &[Rgba16Rgb5; 8],
    neighbor_count: usize,
) -> [u8; 3] {
    debug_assert!(neighbor_count <= neighbors.len());
    let center = center.components();
    let mut restored = center.map(|component| i16::from(component) << 3);
    for neighbor in &neighbors[..neighbor_count] {
        let neighbor = neighbor.components();
        for channel in 0..3 {
            let n = neighbor[channel];
            let c = center[channel];
            restored[channel] += i16::from(n > c) - i16::from(n < c);
        }
    }
    // Five-bit inputs and at most eight comparisons bound every component
    // to 0..=248; the type and fixed array make those premises structural.
    restored.map(|component| component as u8)
}

/// Restore all interior pixels (`x in 1..width - 1`) of one RGBA8 scanline
/// from its 3x3 neighborhood in `prev_row`/`curr_row`/`next_row` whenever
/// `cov_row[x] == 8`, preserving alpha bytes and uncovered pixels untouched.
///
/// Arithmetic-identical to applying [`restore_rgba16_rgb5_bounded_v1`] at every
/// full-coverage interior pixel: comparing masked top-5-bit bytes (`b & 0xf8`)
/// has identical ordering to comparing `b >> 3`, and the 8 neighbor signed
/// comparisons keep `(center & 0xf8) + gt - lt` strictly inside `0..=248` so
/// `u8` wrapping arithmetic over fixed 64-byte (16-pixel) blocks is exact and
/// auto-vectorizes cleanly.
#[inline]
pub fn restore_rgba16_rgba8_interior_bounded_v1(
    row: &mut [u8],
    prev_row: &[u8],
    curr_row: &[u8],
    next_row: &[u8],
    cov_row: &[u8],
) {
    let width = cov_row.len();
    if width < 3 {
        return;
    }
    let row_bytes = width * 4;
    assert!(row.len() >= row_bytes);
    assert!(prev_row.len() >= row_bytes);
    assert!(curr_row.len() >= row_bytes);
    assert!(next_row.len() >= row_bytes);

    #[inline(always)]
    fn restore_scalar_pixel(
        dst: &mut [u8],
        prev_row: &[u8],
        curr_row: &[u8],
        next_row: &[u8],
        x: usize,
    ) {
        let lo = (x - 1) * 4;
        let mid = x * 4;
        let hi = (x + 1) * 4;
        for ch in 0..3 {
            let c = curr_row[mid + ch] & 0xf8;
            let mut acc = c;
            let p0 = prev_row[lo + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(p0 > c))
                .wrapping_sub(u8::from(p0 < c));
            let p1 = prev_row[mid + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(p1 > c))
                .wrapping_sub(u8::from(p1 < c));
            let p2 = prev_row[hi + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(p2 > c))
                .wrapping_sub(u8::from(p2 < c));
            let c0 = curr_row[lo + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(c0 > c))
                .wrapping_sub(u8::from(c0 < c));
            let c2 = curr_row[hi + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(c2 > c))
                .wrapping_sub(u8::from(c2 < c));
            let n0 = next_row[lo + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(n0 > c))
                .wrapping_sub(u8::from(n0 < c));
            let n1 = next_row[mid + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(n1 > c))
                .wrapping_sub(u8::from(n1 < c));
            let n2 = next_row[hi + ch] & 0xf8;
            acc = acc
                .wrapping_add(u8::from(n2 > c))
                .wrapping_sub(u8::from(n2 < c));
            dst[mid + ch] = acc;
        }
    }

    const ALL_FULL_COV16: u128 = 0x0808_0808_0808_0808_0808_0808_0808_0808;
    let end = width - 1;
    let mut x = 1usize;
    while x + 16 <= end {
        let cov16: [u8; 16] = cov_row[x..x + 16]
            .try_into()
            .expect("16-pixel coverage slice");
        if u128::from_ne_bytes(cov16) == ALL_FULL_COV16 {
            let lo = (x - 1) * 4;
            let mid = x * 4;
            let hi = (x + 1) * 4;
            let pl: &[u8; 64] = prev_row[lo..lo + 64].try_into().expect("64-byte prev left");
            let pm: &[u8; 64] = prev_row[mid..mid + 64]
                .try_into()
                .expect("64-byte prev mid");
            let pr: &[u8; 64] = prev_row[hi..hi + 64]
                .try_into()
                .expect("64-byte prev right");
            let cl: &[u8; 64] = curr_row[lo..lo + 64].try_into().expect("64-byte curr left");
            let cm: &[u8; 64] = curr_row[mid..mid + 64]
                .try_into()
                .expect("64-byte curr mid");
            let cr: &[u8; 64] = curr_row[hi..hi + 64]
                .try_into()
                .expect("64-byte curr right");
            let nl: &[u8; 64] = next_row[lo..lo + 64].try_into().expect("64-byte next left");
            let nm: &[u8; 64] = next_row[mid..mid + 64]
                .try_into()
                .expect("64-byte next mid");
            let nr: &[u8; 64] = next_row[hi..hi + 64]
                .try_into()
                .expect("64-byte next right");
            let dst: &mut [u8; 64] = (&mut row[mid..mid + 64])
                .try_into()
                .expect("64-byte dst slice");
            let mut out = [0u8; 64];
            for i in 0..64 {
                let c = cm[i] & 0xf8;
                let mut acc = c;
                let p0 = pl[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(p0 > c))
                    .wrapping_sub(u8::from(p0 < c));
                let p1 = pm[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(p1 > c))
                    .wrapping_sub(u8::from(p1 < c));
                let p2 = pr[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(p2 > c))
                    .wrapping_sub(u8::from(p2 < c));
                let c0 = cl[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(c0 > c))
                    .wrapping_sub(u8::from(c0 < c));
                let c2 = cr[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(c2 > c))
                    .wrapping_sub(u8::from(c2 < c));
                let n0 = nl[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(n0 > c))
                    .wrapping_sub(u8::from(n0 < c));
                let n1 = nm[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(n1 > c))
                    .wrapping_sub(u8::from(n1 < c));
                let n2 = nr[i] & 0xf8;
                acc = acc
                    .wrapping_add(u8::from(n2 > c))
                    .wrapping_sub(u8::from(n2 < c));
                out[i] = acc;
            }
            for p in 0..16 {
                out[p * 4 + 3] = dst[p * 4 + 3];
            }
            *dst = out;
        } else if cov16.iter().any(|&cov| cov == 8) {
            for offset in 0..16 {
                if cov16[offset] == 8 {
                    restore_scalar_pixel(row, prev_row, curr_row, next_row, x + offset);
                }
            }
        }
        x += 16;
    }
    while x < end {
        if cov_row[x] == 8 {
            restore_scalar_pixel(row, prev_row, curr_row, next_row, x);
        }
        x += 1;
    }
}

/// One checked random bit consumed by the public gamma-dither quantizer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ViRandomBit(u8);

impl ViRandomBit {
    pub const fn new(value: u8) -> Option<Self> {
        if value <= 1 {
            Some(Self(value))
        } else {
            None
        }
    }

    pub const fn value(self) -> u8 {
        self.0
    }
}

/// Stochastically round one eight-bit channel to seven bits, then expand that
/// result back to eight-bit host storage by replicating its high bit.
pub const fn gamma_dither_quantize_bounded_v1(channel: u8, random: ViRandomBit) -> u8 {
    let quantized = channel.saturating_add(random.value()) >> 1;
    (quantized << 1) | (quantized >> 6)
}

/// Deterministic SplitMix64-derived bit keyed by retrace cycle, output pixel,
/// and RGB channel. This is fn64 policy, not silicon random-stream identity.
pub const fn reference_noise_bit_v1(
    retrace_cycle: u64,
    output_pixel: u64,
    channel: u8,
) -> ViRandomBit {
    let key = retrace_cycle
        ^ output_pixel.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (channel as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mut mixed = key.wrapping_add(0x9e37_79b9_7f4a_7c15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ViRandomBit((mixed ^ (mixed >> 31)) as u8 & 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_bit_is_checked() {
        assert_eq!(ViRandomBit::new(0).unwrap().value(), 0);
        assert_eq!(ViRandomBit::new(1).unwrap().value(), 1);
        assert_eq!(ViRandomBit::new(2), None);
    }

    #[test]
    fn rgba16_restoration_preserves_exact_neighbor_and_border_vectors() {
        assert_eq!(restore_rgba16_component_bounded_v1(10, &[11; 8]), 88);
        assert_eq!(restore_rgba16_component_bounded_v1(10, &[9; 8]), 72);
        assert_eq!(restore_rgba16_component_bounded_v1(10, &[11; 3]), 83);
        assert_eq!(restore_rgba16_component_bounded_v1(10, &[9; 5]), 75);
        assert_eq!(
            restore_rgba16_component_bounded_v1(10, &[9, 10, 11, 9, 10, 11, 9, 11]),
            80
        );
    }

    #[test]
    fn rgba16_restoration_exhausts_every_comparison_partition() {
        for center in 0u8..32 {
            for total in 0usize..=8 {
                for less in 0usize..=total {
                    for equal in 0usize..=total - less {
                        let greater = total - less - equal;
                        if (less > 0 && center == 0) || (greater > 0 && center == 31) {
                            continue;
                        }
                        let mut neighbors = Vec::with_capacity(total);
                        neighbors.extend(std::iter::repeat_n(center.saturating_sub(1), less));
                        neighbors.extend(std::iter::repeat_n(center, equal));
                        neighbors
                            .extend(std::iter::repeat_n(center + u8::from(greater > 0), greater));
                        let expected = (i16::from(center) << 3) - less as i16 + greater as i16;
                        assert_eq!(
                            restore_rgba16_component_bounded_v1(center, &neighbors),
                            u8::try_from(expected)
                                .expect("valid RGBA16 restoration result fits eight bits")
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rgb_restoration_is_three_exact_component_restorations() {
        for center in [[0u8, 15, 31], [10u8, 20, 30], [31u8, 0, 16]] {
            let neighbors = [
                [center[0].saturating_sub(1), center[1], center[2]],
                [center[0], center[1].saturating_add(1).min(31), center[2]],
                [center[0], center[1], center[2].saturating_sub(1)],
                [31, 0, 31],
                [0, 31, 0],
                center,
                [center[0], 0, center[2]],
                [center[0], 31, center[2]],
            ];
            let grouped = restore_rgba16_rgb_bounded_v1(center, &neighbors);
            for channel in 0..3 {
                let scalar_neighbors = neighbors.map(|neighbor| neighbor[channel]);
                assert_eq!(
                    grouped[channel],
                    restore_rgba16_component_bounded_v1(center[channel], &scalar_neighbors)
                );
            }
        }
    }

    #[test]
    fn typed_rgb_restoration_matches_checked_path_at_all_centers_and_counts() {
        for center in 0u8..32 {
            let center_rgb = [center, 31 - center, center / 2];
            let mut neighbors = [[0u8; 3]; 8];
            for (index, neighbor) in neighbors.iter_mut().enumerate() {
                *neighbor = [
                    (center + index as u8).min(31),
                    (31 - center).saturating_sub(index as u8),
                    ((center / 2) + index as u8).min(31),
                ];
            }
            let typed_neighbors = neighbors
                .map(|rgb| Rgba16Rgb5::from_expanded_rgba8(rgb.map(|component| component << 3)));
            let typed_center =
                Rgba16Rgb5::from_expanded_rgba8(center_rgb.map(|component| component << 3));
            for count in 0..=8 {
                assert_eq!(
                    restore_rgba16_rgb5_bounded_v1(typed_center, &typed_neighbors, count),
                    restore_rgba16_rgb_bounded_v1(center_rgb, &neighbors[..count]),
                    "center={center_rgb:?} count={count}"
                );
            }
        }
    }

    #[test]
    fn interior_rgba8_restoration_matches_typed_rgb5_across_widths_and_coverage_patterns() {
        for width in [3usize, 17, 18, 34, 52] {
            let row_bytes = width * 4;
            let mut prev = vec![0u8; row_bytes];
            let mut curr = vec![0u8; row_bytes];
            let mut next = vec![0u8; row_bytes];
            let mut cov = vec![0u8; width];
            for x in 0..width {
                let b = (x as u8).wrapping_mul(37);
                prev[x * 4..x * 4 + 4].copy_from_slice(&[
                    b,
                    b.wrapping_add(73),
                    b.wrapping_mul(3),
                    211,
                ]);
                curr[x * 4..x * 4 + 4].copy_from_slice(&[
                    b.wrapping_add(19),
                    b.wrapping_mul(5),
                    b.wrapping_add(129),
                    173,
                ]);
                next[x * 4..x * 4 + 4].copy_from_slice(&[
                    b.wrapping_mul(7),
                    b.wrapping_add(211),
                    b.wrapping_add(5),
                    99,
                ]);
                // Cover all-full 16-pixel blocks (1..17), mixed blocks (17..33),
                // all-uncovered 16-pixel blocks (33..49), and tail pixels (49..).
                cov[x] = if x < 17 {
                    8
                } else if x < 33 {
                    if x % 3 == 0 {
                        4
                    } else {
                        8
                    }
                } else if x < 49 {
                    1
                } else if x % 2 == 0 {
                    8
                } else {
                    1
                };
            }
            let mut actual = curr.clone();
            // Distinct sentinel alpha in destination row to prove alpha is preserved verbatim.
            for x in 0..width {
                actual[x * 4 + 3] = (x as u8).wrapping_mul(13).wrapping_add(7);
            }
            let mut expected = actual.clone();
            restore_rgba16_rgba8_interior_bounded_v1(&mut actual, &prev, &curr, &next, &cov);

            for x in 1..width - 1 {
                if cov[x] == 8 {
                    let at = |src: &[u8], px: usize| {
                        Rgba16Rgb5::from_expanded_rgba8([
                            src[px * 4],
                            src[px * 4 + 1],
                            src[px * 4 + 2],
                        ])
                    };
                    let neighbors = [
                        at(&prev, x - 1),
                        at(&prev, x),
                        at(&prev, x + 1),
                        at(&curr, x - 1),
                        at(&curr, x + 1),
                        at(&next, x - 1),
                        at(&next, x),
                        at(&next, x + 1),
                    ];
                    let restored = restore_rgba16_rgb5_bounded_v1(at(&curr, x), &neighbors, 8);
                    expected[x * 4..x * 4 + 3].copy_from_slice(&restored);
                }
            }
            assert_eq!(actual, expected, "mismatch at width={width}");
        }
    }

    #[test]
    fn gamma_dither_quantizer_preserves_exact_bounded_vectors() {
        let zero = ViRandomBit::new(0).unwrap();
        let one = ViRandomBit::new(1).unwrap();
        assert_eq!(gamma_dither_quantize_bounded_v1(0, zero), 0);
        assert_eq!(gamma_dither_quantize_bounded_v1(0, one), 0);
        assert_eq!(gamma_dither_quantize_bounded_v1(100, zero), 100);
        assert_eq!(gamma_dither_quantize_bounded_v1(100, one), 100);
        assert_eq!(gamma_dither_quantize_bounded_v1(101, zero), 100);
        assert_eq!(gamma_dither_quantize_bounded_v1(101, one), 102);
        assert_eq!(gamma_dither_quantize_bounded_v1(128, zero), 129);
        assert_eq!(gamma_dither_quantize_bounded_v1(255, one), 255);
    }

    #[test]
    fn seeded_stream_preserves_the_reference_vector() {
        let input = [0, 1, 2, 63, 64, 65, 100, 101, 127, 128, 129, 254, 255];
        let actual = input.map(|channel| {
            let pixel = input
                .iter()
                .position(|candidate| candidate == &channel)
                .unwrap() as u64;
            gamma_dither_quantize_bounded_v1(
                channel,
                reference_noise_bit_v1(0x0123_4567_89ab_cdef, pixel, 0),
            )
        });
        assert_eq!(
            actual,
            [0, 0, 2, 64, 64, 64, 100, 100, 126, 129, 131, 255, 255]
        );
    }
}
