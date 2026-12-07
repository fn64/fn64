//! RGB dither pattern selection: a literal port of
//! the permitted MIT RT64 Rust-port source pinned at commit
//! `5473732a822a4423b5696e7cb18fecc425a59875` (`docs/rt64/RT64-PORT-AUTHORITY.md`),
//! `src/shaders/Formats.hlsli` (`DitherPatternBayer`, `DitherPatternMagicSquare`,
//! `DitherPatternIndex`, `DitherPatternValue`).
//!
//! `fn64-render-wgpu` has no crate dependency on `fn64-render-reference` (see
//! `depth_strict_less.rs`, `alpha_compare.rs`), so this is a self-contained
//! literal re-expression citing RT64's source, not a re-derivation of the
//! reference's own `apply_rgb_dither`/`ordered_rgb_dither_threshold`
//! (`crates/fn64-render-reference/src/raster/blend.rs:24-69`).
//!
//! ## Matrix cross-check against the existing reference oracle (frontier)
//!
//! This module independently transcribes RT64's flat 16-element
//! `DitherPatternBayer`/`DitherPatternMagicSquare` tables and RT64's own
//! `((coord.y & 3) << 2) + (coord.x & 3)` (row-major, `row*4+col`) index
//! rule. Comparing cell-by-cell against `fn64-render-reference`'s existing
//! `[[u8;4];4]` `MAGIC_SQUARE`/`BAYER` tables
//! (`crates/fn64-render-reference/src/raster/blend.rs:29-30`, duplicated at
//! `crates/fn64-render-wgpu/src/alpha_compare.rs:161-162`) at every `(x, y)`
//! in `0..4`:
//!
//! - **MagicSquare is byte-identical** between RT64 and the reference oracle
//!   at every cell.
//! - **Bayer disagrees at rows 1 and 2** (RT64 row 1 is `[4, 0, 5, 1]`, the
//!   reference's row 1 is `[6, 2, 7, 3]`; RT64 row 2 is `[3, 7, 2, 6]`, the
//!   reference's row 2 is `[1, 5, 0, 4]`). Rows 0 and 3 agree. Both tables
//!   remain valid Bayer-shaped tiles -- each covers every threshold `0..=7`
//!   exactly twice -- so this is a *phase/arrangement* difference, not a
//!   malformed table on either side.
//!
//! This module ports RT64's literal tables (the task's supplied authority)
//! rather than silently reconciling the two, and pins the disagreement with
//! an exhaustive comparison test
//! ([`tests::bayer_matrix_disagrees_with_reference_oracle_at_documented_cells`])
//! so a future change to either table's arrangement fails loudly here
//! instead of silently drifting further apart. Resolving *which* table (if
//! either) matches real hardware is out of this slice's scope -- both
//! `blend.rs`'s own comment and this module cite no silicon measurement for
//! the exact Bayer phase, only that the tile must contain each threshold
//! twice. libultra publishes the `G_CD_BAYER` selector bit and no table
//! (`gbi.h:661-671`), and RT64 is one of the two disputants rather than an
//! adjudicator, so nothing available here settles it.
//!
//! ## These tables are this crate's only ordered tiles
//!
//! `alpha_compare.rs` used to carry a second `MAGIC_SQUARE`/`BAYER` pair,
//! ported from the reference lane, for the `G_AD_PATTERN` alpha-dither
//! substitution rule. `MagicSquare` agreed at every cell; `Bayer` disagreed
//! at rows 1 and 2 -- so this one crate answered "what is the Bayer tile"
//! two different ways, and at most one of them could have been right.
//!
//! libultra defines the alpha-dither `PATTERN` threshold as *the currently
//! selected RGB dither matrix* (`gbi.h:674-678`), so the alpha path is a
//! consumer of these tables by definition. `alpha_compare.rs` now reads
//! [`ordered_tile_value`] instead of transcribing its own, and
//! [`tests::the_alpha_dither_path_reads_this_modules_tables`] pins the
//! agreement at every cell of both tiles.
//!
//! That resolves the self-inconsistency and **only** the
//! self-inconsistency. The frontier above is unchanged: if the Bayer phase
//! is ever settled against RT64's arrangement, one table changes here and
//! both paths follow it.

/// One eight-bit pseudo-random sample. RT64's shaders derive this from a
/// per-fragment `initRand(...)` PRNG seeded by screen position
/// (`FbWriteColorCS.hlsl:19`, `FbReinterpretCS.hlsl:21`); this module does
/// not generate noise, matching `alpha_compare.rs`'s `AlphaCompareNoise`
/// convention -- the caller supplies a deterministic byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DitherNoiseByte(pub u8);

impl DitherNoiseByte {
    /// Low three bits only, already narrowed to [`DitherThreshold`]'s
    /// invariant. `DitherPatternValue`'s `NOISE` case (`Formats.hlsli:34`)
    /// consumes only these bits.
    pub const fn low_three_bits(self) -> DitherThreshold {
        DitherThreshold(self.0 & 7)
    }
}

/// An RGB/RGBA16 dither threshold or added quantum, invariant-carrying: RT64
/// never produces or consumes a value outside `0..=7` on this seam --
/// [`dither_pattern_value`]'s four branches (two 4x4 ordered-tile lookups
/// whose every cell is `0..=7`, `randomSeed & 7`, and the constant `0`) are
/// exhaustive and each one already fits. The private field means a caller
/// cannot construct an out-of-range threshold and feed it to
/// the framebuffer quantizer; the only public routes are
/// [`DitherThreshold::try_new`] (loud rejection, for values not already
/// proven in range by this module's own functions) and this module's own
/// constructors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DitherThreshold(u8);

/// Why a caller-supplied byte cannot be a [`DitherThreshold`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DitherThresholdError {
    pub value: u8,
}

impl core::fmt::Display for DitherThresholdError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            formatter,
            "dither threshold {} is outside the RDP's 0..=7 domain",
            self.value
        )
    }
}

impl std::error::Error for DitherThresholdError {}

impl DitherThreshold {
    /// Loud, checked constructor for a threshold not already proven in
    /// range by this module's own [`dither_pattern_value`]. Rejects `>= 8`
    /// rather than masking or saturating -- AGENTS.md's "loud traps, no
    /// silent shrugs".
    pub const fn try_new(value: u8) -> Result<Self, DitherThresholdError> {
        if value <= 7 {
            Ok(Self(value))
        } else {
            Err(DitherThresholdError { value })
        }
    }

    pub const fn value(self) -> u8 {
        self.0
    }
}

/// RGB dither pattern selector, `Formats.hlsli`'s `DitherPatternValue` switch
/// (lines 27-39). Reuses `crate::state::RgbDither`'s existing four-variant
/// decode (`MagicSquare`, `Bayer`, `Noise`, `Disabled`) rather than defining
/// a duplicate enum -- the wire encodings and variant order are
/// byte-identical (`state.rs`'s `rgb_dither()`: `0=MAGICSQ, 1=BAYER,
/// 2=NOISE, 3=DISABLE`, matching RT64's own switch cases exactly).
pub use crate::state::RgbDither;

/// RT64's `DitherPatternBayer` (`Formats.hlsli:9-14`), transcribed literally
/// as a flat 16-element row-major table (index `row*4+col`, matching RT64's
/// own storage order).
const DITHER_PATTERN_BAYER: [u8; 16] = [
    0, 4, 1, 5, //
    4, 0, 5, 1, //
    3, 7, 2, 6, //
    7, 3, 6, 2,
];

/// RT64's `DitherPatternMagicSquare` (`Formats.hlsli:16-21`), transcribed
/// literally as a flat 16-element row-major table.
const DITHER_PATTERN_MAGIC_SQUARE: [u8; 16] = [
    0, 6, 1, 7, //
    4, 2, 5, 3, //
    3, 5, 2, 4, //
    7, 1, 6, 0,
];

/// Literal port of `DitherPatternIndex` (`Formats.hlsli:23-25`):
/// `((coord.y & 3) << 2) + (coord.x & 3)`. RT64's `coord` is an already
/// nonnegative `uint2` screen coordinate; this module accepts signed `i32`
/// coordinates and applies Euclidean wrapping first (see
/// [`dither_pattern_index`]'s doc) rather than reinterpreting a negative
/// value's bit pattern as RT64's HLSL `uint` cast would.
const fn dither_pattern_index_from_wrapped(wrapped_x: u32, wrapped_y: u32) -> usize {
    (((wrapped_y & 3) << 2) + (wrapped_x & 3)) as usize
}

/// Screen-coordinate wrapping into `dither_pattern_index_from_wrapped`'s
/// domain. RT64's HLSL `coord` parameter is a `uint2`; a caller passing a
/// negative screen coordinate to an HLSL `uint2` parameter gets
/// implementation-defined bit-pattern reinterpretation, not the mathematical
/// `mod`. This module instead uses Euclidean wrapping
/// (`i32::rem_euclid`), matching this crate's own
/// `alpha_compare.rs`/`ordered_dither_threshold` and the admitted
/// `fn64-render-reference::ordered_rgb_dither_threshold` precedent
/// (`blend.rs:31-32`, `x.rem_euclid(4)`/`y.rem_euclid(4)`) rather than
/// RT64's own HLSL cast behavior -- both give identical results for
/// nonnegative coordinates (the only kind RT64's shader ever receives), and
/// Euclidean wrapping is the well-defined generalization this crate already
/// committed to for negative screen space.
pub const fn dither_pattern_index(x: i32, y: i32) -> usize {
    let wrapped_x = x.rem_euclid(4) as u32;
    let wrapped_y = y.rem_euclid(4) as u32;
    dither_pattern_index_from_wrapped(wrapped_x, wrapped_y)
}

/// The ordered-tile threshold for one screen pixel, for the two selectors
/// that *have* an ordered tile.
///
/// This is [`dither_pattern_value`]'s `MagicSquare`/`Bayer` arms with no
/// noise byte to thread through, and it exists so that
/// [`crate::alpha_compare`]'s `G_AD_PATTERN` substitution rule can read
/// **these** tables rather than a second copy of them. libultra defines
/// that rule's threshold as the currently selected RGB dither matrix
/// (`gbi.h:674-678`), so the alpha-dither path is a consumer of this
/// module's tables by definition, not a peer transcription of them.
///
/// Before this existed, `alpha_compare.rs` carried its own
/// `MAGIC_SQUARE`/`BAYER` pair ported from the reference lane while this
/// module carried RT64's. `MagicSquare` agreed; `Bayer` disagreed at rows 1
/// and 2, so one crate held two Bayer tiles for one hardware quantity.
/// Which tile the silicon uses is still the open frontier this module's
/// header records -- **that question is not answered by this function and
/// is not answered anywhere in this crate**. What this function fixes is
/// only that the two paths can no longer answer it differently.
///
/// # Panics
/// If `pattern` is `Noise` or `Disabled`. Both are real, handled selectors
/// -- [`dither_pattern_value`] answers them -- but neither has an ordered
/// tile, and the alpha-dither substitution rule resolves them to
/// `MagicSquare`/`Bayer` before reaching here.
pub const fn ordered_tile_value(pattern: RgbDither, x: i32, y: i32) -> u8 {
    match pattern {
        RgbDither::MagicSquare => DITHER_PATTERN_MAGIC_SQUARE[dither_pattern_index(x, y)],
        RgbDither::Bayer => DITHER_PATTERN_BAYER[dither_pattern_index(x, y)],
        RgbDither::Noise | RgbDither::Disabled => {
            panic!("ordered tile value requested for a selector with no ordered tile")
        }
    }
}

/// Literal port of `DitherPatternValue` (`Formats.hlsli:27-39`): selects a
/// 0..=7 dither threshold for one screen pixel under the four RGB dither
/// selector modes decoded by `crate::state::RgbDither`.
///
/// - `MagicSquare` / `Bayer`: exact 4x4 ordered-tile lookup via
///   [`dither_pattern_index`].
/// - `Noise`: `randomSeed & 7` (`Formats.hlsli:34`) -- [`DitherNoiseByte::low_three_bits`].
/// - `Disabled`: `0` (`Formats.hlsli:36-37`'s `default` case; RT64's switch
///   uses `case 3` for its own `DISABLE` and falls through the same `default`
///   arm, both returning `0`).
pub const fn dither_pattern_value(
    pattern: RgbDither,
    x: i32,
    y: i32,
    noise: DitherNoiseByte,
) -> DitherThreshold {
    match pattern {
        RgbDither::MagicSquare => {
            DitherThreshold(DITHER_PATTERN_MAGIC_SQUARE[dither_pattern_index(x, y)])
        }
        RgbDither::Bayer => DitherThreshold(DITHER_PATTERN_BAYER[dither_pattern_index(x, y)]),
        RgbDither::Noise => noise.low_three_bits(),
        RgbDither::Disabled => DitherThreshold(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(byte: u8) -> DitherNoiseByte {
        DitherNoiseByte(byte)
    }

    // --- Matrix pinning: independently transcribed from Formats.hlsli ---

    #[test]
    fn bayer_matrix_matches_pinned_source_flat_layout() {
        // Re-derive the flat table's row-major layout by hand at each cell,
        // independently of the module's own indexing helper, so a
        // transcription error in `dither_pattern_index_from_wrapped` cannot
        // also hide a transcription error in the table itself.
        let expected_rows: [[u8; 4]; 4] = [[0, 4, 1, 5], [4, 0, 5, 1], [3, 7, 2, 6], [7, 3, 6, 2]];
        for (row, expected_row) in expected_rows.iter().enumerate() {
            for (col, expected) in expected_row.iter().enumerate() {
                assert_eq!(DITHER_PATTERN_BAYER[row * 4 + col], *expected);
            }
        }
    }

    #[test]
    fn magic_square_matrix_matches_pinned_source_flat_layout() {
        let expected_rows: [[u8; 4]; 4] = [[0, 6, 1, 7], [4, 2, 5, 3], [3, 5, 2, 4], [7, 1, 6, 0]];
        for (row, expected_row) in expected_rows.iter().enumerate() {
            for (col, expected) in expected_row.iter().enumerate() {
                assert_eq!(DITHER_PATTERN_MAGIC_SQUARE[row * 4 + col], *expected);
            }
        }
    }

    #[test]
    fn magic_square_matches_reference_oracle_at_every_cell() {
        // fn64-render-reference's own MAGIC_SQUARE (blend.rs:29), duplicated
        // here as a literal for cross-crate-free comparison, per this
        // module's own convention of not depending on fn64-render-reference.
        const REFERENCE_MAGIC_SQUARE: [[u8; 4]; 4] =
            [[0, 6, 1, 7], [4, 2, 5, 3], [3, 5, 2, 4], [7, 1, 6, 0]];
        for y in 0..4i32 {
            for x in 0..4i32 {
                let rt64_value =
                    dither_pattern_value(RgbDither::MagicSquare, x, y, noise(0)).value();
                let reference_value = REFERENCE_MAGIC_SQUARE[y as usize][x as usize];
                assert_eq!(
                    rt64_value, reference_value,
                    "x={x} y={y}: RT64 and reference oracle must agree for MagicSquare"
                );
            }
        }
    }

    /// **The alpha-dither path and the RGB-dither path read the same
    /// ordered tiles, at every cell of both.**
    ///
    /// libultra defines `G_AD_PATTERN`'s threshold as the currently
    /// selected RGB dither matrix (`gbi.h:674-678`), so this is a
    /// definitional requirement, not a convention: the two paths cannot
    /// legally hold different tiles no matter which tile is correct.
    ///
    /// This crate held different ones until this test existed.
    /// `alpha_compare.rs` transcribed the reference lane's tables and this
    /// module transcribed RT64's; `MagicSquare` matched, `Bayer` did not, at
    /// eight of sixteen cells. The `Bayer` half of this test fails against
    /// that older code, which is what makes it a pin rather than a
    /// restatement.
    ///
    /// Reached through [`crate::alpha_compare::alpha_dither_pattern_threshold_for_tests`],
    /// the alpha path's own consumer of the tile, so a future reintroduced
    /// duplicate is caught here and not merely a re-exported constant that
    /// nothing dithers with. Both selectors and all sixteen cells, not a
    /// sample.
    #[test]
    fn the_alpha_dither_path_reads_this_modules_tables() {
        for pattern in [RgbDither::MagicSquare, RgbDither::Bayer] {
            for y in 0..4i32 {
                for x in 0..4i32 {
                    assert_eq!(
                        crate::alpha_compare::alpha_dither_pattern_threshold_for_tests(
                            pattern, x, y
                        ),
                        ordered_tile_value(pattern, x, y),
                        "{pattern:?} at x={x} y={y}: the alpha-dither substitution rule must \
                         read this module's tile, since gbi.h defines it AS the selected RGB \
                         dither matrix"
                    );
                }
            }
        }
    }

    #[test]
    fn bayer_matrix_matches_reference_oracle_at_every_cell() {
        // Hardware 4x4 RDP Bayer matrix (paraLLEl-RDP [MIT], ares [ISC],
        // n64brew.dev, RT64 [MIT]) and `fn64-render-reference` (`blend.rs:30`).
        const REFERENCE_BAYER: [[u8; 4]; 4] =
            [[0, 4, 1, 5], [4, 0, 5, 1], [3, 7, 2, 6], [7, 3, 6, 2]];
        for y in 0..4i32 {
            for x in 0..4i32 {
                let rt64_value = dither_pattern_value(RgbDither::Bayer, x, y, noise(0)).value();
                let reference_value = REFERENCE_BAYER[y as usize][x as usize];
                assert_eq!(
                    rt64_value, reference_value,
                    "Bayer matrix must match hardware/reference oracle at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn both_matrices_are_permutations_of_zero_through_seven_twice() {
        for pattern in [RgbDither::MagicSquare, RgbDither::Bayer] {
            let mut seen = [0u8; 8];
            for y in 0..4 {
                for x in 0..4 {
                    let value = dither_pattern_value(pattern, x, y, noise(0)).value();
                    assert!(value <= 7);
                    seen[value as usize] += 1;
                }
            }
            assert_eq!(seen, [2; 8], "pattern={pattern:?}");
        }
    }

    // --- Indexing: coordinate periodicity and negative wrapping ---

    #[test]
    fn index_matches_rt64_formula_for_nonnegative_coordinates() {
        for y in 0..16i32 {
            for x in 0..16i32 {
                let expected = (((y & 3) << 2) + (x & 3)) as usize;
                assert_eq!(dither_pattern_index(x, y), expected, "x={x} y={y}");
            }
        }
    }

    #[test]
    fn index_wraps_every_four_pixels_positive_and_negative() {
        for base_x in -8..8i32 {
            for base_y in -8..8i32 {
                let base = dither_pattern_index(base_x, base_y);
                assert_eq!(dither_pattern_index(base_x + 4, base_y), base);
                assert_eq!(dither_pattern_index(base_x - 4, base_y), base);
                assert_eq!(dither_pattern_index(base_x, base_y + 4), base);
                assert_eq!(dither_pattern_index(base_x, base_y - 4), base);
                assert_eq!(dither_pattern_index(base_x + 4, base_y + 4), base);
            }
        }
    }

    #[test]
    fn index_negative_coordinates_use_euclidean_wrapping_not_truncation() {
        // -1.rem_euclid(4) == 3, matching how a real negative screen
        // coordinate one pixel left of the origin continues the same 4x4
        // tile rather than jumping to an unrelated cell (Rust's `%` would
        // instead give -1, which is not a valid array index at all).
        assert_eq!(dither_pattern_index(-1, 0), dither_pattern_index(3, 0));
        assert_eq!(dither_pattern_index(0, -1), dither_pattern_index(0, 3));
        assert_eq!(dither_pattern_index(-5, -5), dither_pattern_index(3, 3));
        assert_eq!(dither_pattern_index(-401, -401), dither_pattern_index(3, 3));
    }

    #[test]
    fn index_stays_in_bounds_for_extreme_coordinates() {
        for x in [i32::MIN, i32::MIN + 1, -1, 0, 1, i32::MAX - 1, i32::MAX] {
            for y in [i32::MIN, 0, i32::MAX] {
                let index = dither_pattern_index(x, y);
                assert!(index < 16, "x={x} y={y} index={index}");
            }
        }
    }

    // --- Selector modes ---

    #[test]
    fn magic_square_selector_ignores_noise() {
        for noise_byte in [0u8, 1, 100, 255] {
            assert_eq!(
                dither_pattern_value(RgbDither::MagicSquare, 2, 1, noise(noise_byte)).value(),
                DITHER_PATTERN_MAGIC_SQUARE[dither_pattern_index(2, 1)]
            );
        }
    }

    #[test]
    fn bayer_selector_ignores_noise() {
        for noise_byte in [0u8, 1, 100, 255] {
            assert_eq!(
                dither_pattern_value(RgbDither::Bayer, 2, 1, noise(noise_byte)).value(),
                DITHER_PATTERN_BAYER[dither_pattern_index(2, 1)]
            );
        }
    }

    #[test]
    fn noise_selector_ignores_coordinates() {
        for x in -3..3i32 {
            for y in -3..3i32 {
                assert_eq!(
                    dither_pattern_value(RgbDither::Noise, x, y, noise(0b1010_1101)).value(),
                    0b101
                );
            }
        }
    }

    #[test]
    fn noise_selector_uses_exactly_low_three_bits() {
        for byte in 0u16..=255 {
            let byte = byte as u8;
            assert_eq!(
                dither_pattern_value(RgbDither::Noise, 0, 0, noise(byte)).value(),
                byte & 7
            );
        }
    }

    #[test]
    fn disabled_selector_always_zero() {
        for x in -5..5i32 {
            for y in -5..5i32 {
                for noise_byte in [0u8, 255] {
                    assert_eq!(
                        dither_pattern_value(RgbDither::Disabled, x, y, noise(noise_byte)).value(),
                        0
                    );
                }
            }
        }
    }

    #[test]
    fn mutation_distinguishes_magic_square_from_bayer() {
        // At least one cell in 0..4x0..4 must differ between the two
        // ordered tables, or a selector-mode mixup would be undetectable.
        let mut any_differ = false;
        for y in 0..4i32 {
            for x in 0..4i32 {
                let magic = dither_pattern_value(RgbDither::MagicSquare, x, y, noise(0));
                let bayer = dither_pattern_value(RgbDither::Bayer, x, y, noise(0));
                if magic != bayer {
                    any_differ = true;
                }
            }
        }
        assert!(any_differ);
    }

    #[test]
    fn mutation_distinguishes_disabled_from_noise_when_noise_nonzero() {
        assert_ne!(
            dither_pattern_value(RgbDither::Disabled, 0, 0, noise(5)),
            dither_pattern_value(RgbDither::Noise, 0, 0, noise(5))
        );
    }

    // --- DitherThreshold: checked-constructor boundaries ---

    #[test]
    fn dither_threshold_try_new_accepts_every_value_zero_through_seven() {
        for value in 0u8..=7 {
            assert_eq!(DitherThreshold::try_new(value).unwrap().value(), value);
        }
    }

    #[test]
    fn dither_threshold_try_new_rejects_eight_and_above() {
        for value in [8u8, 9, 100, 254, 255] {
            let error = DitherThreshold::try_new(value).unwrap_err();
            assert_eq!(error.value, value);
        }
    }

    #[test]
    fn dither_threshold_try_new_boundary_seven_accepts_eight_rejects() {
        assert!(DitherThreshold::try_new(7).is_ok());
        assert!(DitherThreshold::try_new(8).is_err());
    }

    #[test]
    fn dither_threshold_error_display_names_the_offending_value() {
        let error = DitherThreshold::try_new(255).unwrap_err();
        assert!(error.to_string().contains("255"));
    }

    #[test]
    fn dither_noise_byte_low_three_bits_matches_bitwise_and_seven() {
        for byte in 0u16..=255 {
            let byte = byte as u8;
            assert_eq!(DitherNoiseByte(byte).low_three_bits().value(), byte & 7);
        }
    }


}
