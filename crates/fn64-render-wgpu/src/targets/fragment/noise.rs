//! The per-fragment value combiner `NOISE` reads.
//!
//! The Programming Manual defines one random value per pixel and routes it
//! to the combiner's `NOISE` input (color slot A only), but publishes neither
//! the generator nor its seed. This is fn64 policy, not the silicon sequence,
//! the same stance as `fn64-render-reference`'s SplitMix64 `NoiseState` and
//! `fn64_render::reference_noise_bit_v1`.
//!
//! The policy is stateless: the byte is a SplitMix64 finalizer of the draw's
//! seed and the fragment's screen position. Banded and parallel CPU rasters
//! therefore produce identical bytes in any order. The seed is the draw's
//! command ordinal in its packet salted with the destination target's
//! generation, so the pattern differs between draws, as the hardware's
//! free-running stream does.

/// The noise source of one draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FragmentNoise {
    seed: u64,
}

impl FragmentNoise {
    pub const fn seeded(seed: u64) -> Self {
        Self { seed }
    }

    /// This source with `salt` folded into its seed.
    pub const fn salted(self, salt: u64) -> Self {
        Self {
            seed: (self.seed ^ salt.wrapping_mul(0x94d0_49bb_1331_11eb)).rotate_left(29),
        }
    }

    /// The eight-bit value at screen pixel (`x`, `y`).
    pub const fn byte(self, x: u32, y: u32) -> u8 {
        let position = ((y as u64) << 32) | x as u64;
        let mut mixed = self
            .seed
            .wrapping_mul(0xbf58_476d_1ce4_e5b9)
            .wrapping_add(position.wrapping_mul(0x9e37_79b9_7f4a_7c15))
            .wrapping_add(0x9e37_79b9_7f4a_7c15);
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((mixed ^ (mixed >> 31)) >> 56) as u8
    }

    /// [`Self::byte`] as the combiner's normalized input.
    #[inline]
    pub fn unit(self, x: u32, y: u32) -> f32 {
        crate::combiner::combiner_u8_norm_f32(self.byte(x, y))
    }
}

/// The sample `G_AC_DITHER` compares a fragment's alpha against: the draw's
/// [`FragmentNoise`] byte at the fragment's screen position, the same byte
/// combiner `NOISE` reads there. `left`/`top` map an executor's
/// draw-relative column and row to screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DitherSample {
    noise: FragmentNoise,
    left: u32,
    top: u32,
}

impl DitherSample {
    /// Samples `noise` at screen (`left + column`, `top + row`).
    pub const fn new(noise: FragmentNoise, left: u32, top: u32) -> Self {
        Self { noise, left, top }
    }

    /// The byte at draw-relative (`column`, `row`).
    #[inline]
    pub const fn byte(self, column: u32, row: u32) -> u8 {
        self.noise
            .byte(self.left.wrapping_add(column), self.top.wrapping_add(row))
    }
}

#[cfg(test)]
mod tests {
    use super::FragmentNoise;

    #[test]
    fn the_byte_depends_on_position_and_seed_only() {
        let noise = FragmentNoise::seeded(7);
        assert_eq!(noise.byte(3, 4), FragmentNoise::seeded(7).byte(3, 4));
        let row: Vec<u8> = (0..64).map(|x| noise.byte(x, 4)).collect();
        assert!(row.windows(2).any(|pair| pair[0] != pair[1]));
        let reseeded: Vec<u8> = (0..64).map(|x| FragmentNoise::seeded(8).byte(x, 4)).collect();
        assert_ne!(row, reseeded);
        let transposed: Vec<u8> = (0..64).map(|x| noise.byte(4, x)).collect();
        assert_ne!(row, transposed);
    }

    #[test]
    fn the_bytes_cover_the_full_range_roughly_evenly() {
        let noise = FragmentNoise::seeded(1);
        let mut buckets = [0u32; 8];
        for y in 0..64 {
            for x in 0..64 {
                buckets[usize::from(noise.byte(x, y) >> 5)] += 1;
            }
        }
        for count in buckets {
            assert!((384..=640).contains(&count), "{buckets:?}");
        }
    }
}
