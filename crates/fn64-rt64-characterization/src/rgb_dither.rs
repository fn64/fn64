//! The post-float, non-HDR integer tail of RT64's `Float4ToRGBA16`
//! (`src/shaders/Formats.hlsli:95-106`, port source
//! `5473732a822a4423b5696e7cb18fecc425a59875`,
//! `docs/rt64/RT64-PORT-AUTHORITY.md`).
//!
//! The backend owns the ordered dither tiles used by alpha compare. This
//! port consumes its checked threshold and applies it to RGB quantization.

use fn64_render_wgpu::DitherThreshold;

/// The RDP's coverage-accumulator value taken modulo 8, `Float4ToRGBA16`'s
/// `cvgModulo & 0x4` alpha-bit input (`Formats.hlsli:100-101`) narrowed to
/// its own `0..=7` invariant. Never publicly constructible with an
/// out-of-range value; the private field is the enforcement mechanism, not
/// documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverageModulo8(u8);

/// Why a caller-supplied byte cannot be a [`CoverageModulo8`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverageModulo8Error {
    pub value: u8,
}

impl core::fmt::Display for CoverageModulo8Error {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            formatter,
            "coverage modulo-8 value {} is outside the 0..=7 domain a `% 8` result must produce",
            self.value
        )
    }
}

impl std::error::Error for CoverageModulo8Error {}

impl CoverageModulo8 {
    /// Loud, checked constructor. Rejects `>= 8` -- a value that could not
    /// have come from RT64's own `... % 8` (`Formats.hlsli:100`) -- rather
    /// than silently truncating it with a bitmask.
    pub const fn try_new(value: u8) -> Result<Self, CoverageModulo8Error> {
        if value <= 7 {
            Ok(Self(value))
        } else {
            Err(CoverageModulo8Error { value })
        }
    }

    pub const fn value(self) -> u8 {
        self.0
    }
}

/// One already-8-bit-quantized RGB working color plus its alpha-derived
/// coverage input to [`quantize_post_float_rgba16_non_hdr`]. RT64's
/// `Float4ToRGBA16` takes a `float4 i` (a 0.0..=1.0-normalized
/// combiner/blend output) and re-derives `r/g/b = round(clamp(channel*255,
/// 0, 255))` (`Formats.hlsli:97-99`) before ever consulting `dither`; that
/// float-to-u8 rounding step is already covered by `fn64-render-wgpu`'s own
/// boundary (RGBA8888 working colors are `u8` throughout
/// `fn64-render-wgpu`, matching `alpha_compare.rs`'s and `coverage.rs`'s
/// existing `u8`-channel convention), so this module's integer seam starts
/// one step later, from an already-rounded `u8` triple -- see the
/// module-level frontier note on [`quantize_post_float_rgba16_non_hdr`] for
/// exactly where RT64's float path and this integer seam diverge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba16QuantizeInput {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    /// The pre-quantized alpha channel's *coverage* interpretation, RT64's
    /// `i.a` reinterpreted as an already-derived coverage-accumulator value
    /// taken modulo 8 for the non-HDR case (see
    /// [`quantize_post_float_rgba16_non_hdr`]'s frontier note). `Coverage`
    /// (`fn64-render-wgpu`'s `coverage.rs`) already models the RDP's 0..=8 subpixel
    /// population count; this field is that count's low three bits,
    /// matching `Formats.hlsli:100`'s `% 8` -- and, being a
    /// [`CoverageModulo8`], cannot itself be `>= 8`.
    pub coverage_modulo_8: CoverageModulo8,
}

/// Packed RGBA16 output: RT64's `(r << 11) | (g << 6) | (b << 1) | a`
/// (`Formats.hlsli:105`), five bits per color channel and one alpha bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba16Packed(pub u16);

impl Rgba16Packed {
    pub const fn bits(self) -> u16 {
        self.0
    }
}

/// Literal integer port of the **post-float** tail of RT64's
/// `Float4ToRGBA16` (`Formats.hlsli:95-106`) for the non-HDR
/// (`usesHDR == false`) case: `cvgRange = 255.0f`. This function is
/// deliberately *not* named `float4_to_rgba16` -- it does not take RT64's
/// `float4 i` parameter and does not perform RT64's float rounding/clamp
/// steps at all (see the frontier note below); it is the exact integer-only
/// remainder that begins once `r`/`g`/`b` are already `u8` and the
/// coverage-alpha modulo is already computed, not a complete
/// re-implementation of `Float4ToRGBA16`'s signature.
///
/// ## Frontier: where this integer seam stops
///
/// RT64's real signature is `Float4ToRGBA16(float4 i, uint dither, bool
/// usesHDR)`. Three float-rounding steps precede the part this function
/// covers:
///
/// 1. `r/g/b = round(clamp(i.r * 255.0f, 0.0f, 255.0f))` -- already-`u8`
///    RGBA8888 working colors (this crate's existing convention) make this
///    step's `round`/`clamp` a no-op identity for any value that started as
///    a `u8` channel; this module's `r`/`g`/`b` inputs assume that identity
///    holds and does not re-derive it from a float.
/// 2. `cvgModulo = round(i.a * cvgRange) % 8` where `cvgRange` is
///    `usesHDR ? 65535.0f : 255.0f` -- **the HDR branch is out of scope
///    here.** `usesHDR` selects an HDR render-target's wider coverage
///    range, a target-format concern this module does not own (this crate
///    has no HDR target format yet: `fn64_render_wgpu::ColorImage`/`PixelSize`
///    do not encode one). Faithfully porting the `65535.0f` branch would
///    require inventing HDR coverage semantics this slice has no authority
///    for; this function accepts only the already-computed, range-checked
///    [`CoverageModulo8`] (RT64's `cvgModulo` for the `usesHDR == false`
///    case, where `round(i.a * 255.0) % 8` is exactly an 8-bit alpha
///    channel's low three bits when `i.a` is itself an exact `u8/255.0`
///    value) rather than reproducing the `round(_, cvgRange) % 8` float
///    arithmetic. A future HDR-target slice must port the `usesHDR == true`
///    branch separately; this module does not stub, approximate, or
///    silently normalize it.
/// 3. `int cvgModulo = ... % 8` uses a signed-`int` HLSL modulo of a
///    `round()` result that is always nonnegative for finite, in-range
///    input (`i.a` is combiner/blend output, itself derived from `u8`
///    channels elsewhere in this pipeline, so `round(i.a * 255.0)` is
///    always a nonnegative integer here in practice); this module's
///    checked `CoverageModulo8` input sidesteps the signed/unsigned
///    distinction entirely rather than re-deriving it, and its private
///    field statically rules out the values a signed `int % 8` could never
///    have produced.
///
/// From `cvgModulo` onward the arithmetic is exact, bounded integer
/// arithmetic with no float rounding, and is what this function ports
/// literally:
///
/// - `a = (cvgModulo & 0x4) ? 1 : 0` (`Formats.hlsli:101`) -- the coverage
///   modulo's bit 2 becomes the packed alpha bit.
/// - `r = min(r + dither, 255) >> 3`, likewise for `g`/`b`
///   (`Formats.hlsli:102-104`) -- add the 0..=7 dither threshold, saturate
///   at 255 (not wrap), then truncate (not round) to 5 bits by `>> 3`.
/// - `(r << 11) | (g << 6) | (b << 1) | a` (`Formats.hlsli:105`).
pub const fn quantize_post_float_rgba16_non_hdr(
    input: Rgba16QuantizeInput,
    dither: DitherThreshold,
) -> Rgba16Packed {
    let a: u16 = if input.coverage_modulo_8.value() & 0x4 != 0 {
        1
    } else {
        0
    };
    let r = quantize_channel(input.r, dither);
    let g = quantize_channel(input.g, dither);
    let b = quantize_channel(input.b, dither);
    Rgba16Packed(((r as u16) << 11) | ((g as u16) << 6) | ((b as u16) << 1) | a)
}

/// `min(channel as u32 + dither as u32, 255) >> 3`, RT64's per-channel
/// `min(r + dither, 255) >> 3` (`Formats.hlsli:102-104`) for one channel.
/// `dither` is a checked [`DitherThreshold`] (`0..=7`), so the widened
/// `u32` addition cannot overflow before the `min` saturates it back into
/// `u8` range; the final `>> 3` always produces a value `0..=31` (5 bits).
const fn quantize_channel(channel: u8, dither: DitherThreshold) -> u8 {
    let sum = channel as u32 + dither.value() as u32;
    let saturated = if sum > 255 { 255 } else { sum };
    (saturated >> 3) as u8
}

pub const RGB_DITHER_WGSL: &str = include_str!("shaders/rgb_dither.wgsl");
pub const RGB_DITHER_ENTRY_POINT: &str = "rgb_dither_quantize";

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_render_wgpu::{dither_pattern_value, DitherNoiseByte, RgbDither};

    #[test]
    fn coverage_modulo_8_try_new_accepts_every_value_zero_through_seven() {
        for value in 0u8..=7 {
            assert_eq!(CoverageModulo8::try_new(value).unwrap().value(), value);
        }
    }

    #[test]
    fn coverage_modulo_8_try_new_rejects_eight_and_above() {
        for value in [8u8, 9, 100, 254, 255] {
            let error = CoverageModulo8::try_new(value).unwrap_err();
            assert_eq!(error.value, value);
        }
    }

    #[test]
    fn coverage_modulo_8_try_new_boundary_seven_accepts_eight_rejects() {
        assert!(CoverageModulo8::try_new(7).is_ok());
        assert!(CoverageModulo8::try_new(8).is_err());
    }

    #[test]
    fn coverage_modulo_8_error_display_names_the_offending_value() {
        let error = CoverageModulo8::try_new(200).unwrap_err();
        assert!(error.to_string().contains("200"));
    }

    // --- quantize_post_float_rgba16_non_hdr: exhaustive channel x threshold ---

    fn threshold(value: u8) -> DitherThreshold {
        DitherThreshold::try_new(value).expect("test threshold must be 0..=7")
    }

    fn modulo8(value: u8) -> CoverageModulo8 {
        CoverageModulo8::try_new(value).expect("test coverage modulo must be 0..=7")
    }

    #[test]
    fn quantize_channel_exhaustive_every_byte_x_every_threshold() {
        for channel in 0u16..=255 {
            let channel = channel as u8;
            for dither in 0u8..8 {
                let expected = (((channel as u32 + dither as u32).min(255)) >> 3) as u8;
                assert_eq!(
                    quantize_channel(channel, threshold(dither)),
                    expected,
                    "channel={channel} dither={dither}"
                );
            }
        }
    }

    #[test]
    fn quantize_channel_saturates_at_255_not_wraps() {
        // 250 + 7 = 257, must saturate to 255 (>>3 = 31), never wrap to 1.
        assert_eq!(quantize_channel(250, threshold(7)), 255 >> 3);
        assert_eq!(quantize_channel(255, threshold(7)), 255 >> 3);
        assert_eq!(quantize_channel(255, threshold(0)), 255 >> 3);
    }

    #[test]
    fn quantize_channel_result_always_fits_five_bits() {
        for channel in 0u16..=255 {
            for dither in 0u8..8 {
                assert!(quantize_channel(channel as u8, threshold(dither)) <= 31);
            }
        }
    }

    #[test]
    fn quantize_channel_truncates_not_rounds() {
        // 8 + 6 = 14 -> 14>>3 = 1 (truncation), not round(14/8)=2.
        assert_eq!(quantize_channel(8, threshold(6)), 1);
        // 7 + 0 = 7 -> 7>>3 = 0, the dither threshold alone cannot bump a
        // channel already below the next 8-boundary without exceeding it.
        assert_eq!(quantize_channel(7, threshold(0)), 0);
    }

    // --- quantize_post_float_rgba16_non_hdr: full packing incl. alpha bit ---

    fn pack(r: u8, g: u8, b: u8, coverage_modulo_8: u8, dither: u8) -> u16 {
        quantize_post_float_rgba16_non_hdr(
            Rgba16QuantizeInput {
                r,
                g,
                b,
                coverage_modulo_8: modulo8(coverage_modulo_8),
            },
            threshold(dither),
        )
        .bits()
    }

    #[test]
    fn alpha_bit_is_coverage_modulo_bit_two() {
        for coverage_modulo_8 in 0u8..8 {
            let expected_alpha = if coverage_modulo_8 & 0x4 != 0 { 1 } else { 0 };
            let packed = pack(0, 0, 0, coverage_modulo_8, 0);
            assert_eq!(
                packed & 1,
                expected_alpha,
                "coverage_modulo_8={coverage_modulo_8}"
            );
        }
    }

    #[test]
    fn alpha_bit_ignores_low_two_bits_of_coverage_modulo() {
        // 0b100 (4), 0b101 (5), 0b110 (6), 0b111 (7) must all set the bit;
        // 0b000..0b011 must all clear it -- only bit 2 matters.
        for modulo in [0u8, 1, 2, 3] {
            assert_eq!(pack(0, 0, 0, modulo, 0) & 1, 0);
        }
        for modulo in [4u8, 5, 6, 7] {
            assert_eq!(pack(0, 0, 0, modulo, 0) & 1, 1);
        }
    }

    #[test]
    fn channel_placement_matches_r11_g6_b1_a0_layout() {
        // Isolate each channel by zeroing the others and a zero dither, then
        // confirm the bit position independently of quantize_channel's own
        // correctness (already covered above).
        let r_only = pack(255, 0, 0, 0, 0);
        assert_eq!(r_only, (31u16) << 11);
        let g_only = pack(0, 255, 0, 0, 0);
        assert_eq!(g_only, (31u16) << 6);
        let b_only = pack(0, 0, 255, 0, 0);
        assert_eq!(b_only, (31u16) << 1);
    }

    #[test]
    fn full_saturation_with_max_coverage_and_dither_packs_all_ones() {
        let packed = pack(255, 255, 255, 7, 7);
        assert_eq!(packed, 0xFFFF);
    }

    #[test]
    fn zero_input_packs_to_zero() {
        assert_eq!(pack(0, 0, 0, 0, 0), 0);
    }

    #[test]
    fn dither_applies_identically_and_independently_to_each_channel() {
        // Same base value, same dither, across all three channels must
        // quantize identically -- no cross-channel coupling.
        for base in [0u8, 100, 200, 255] {
            for dither in 0u8..8 {
                let packed = pack(base, base, base, 0, dither);
                let r = (packed >> 11) & 0x1F;
                let g = (packed >> 6) & 0x1F;
                let b = (packed >> 1) & 0x1F;
                assert_eq!(r, g);
                assert_eq!(g, b);
            }
        }
    }

    #[test]
    fn rgba16_packed_bits_accessor_matches_constructed_value() {
        let packed = Rgba16Packed(0xBEEF);
        assert_eq!(packed.bits(), 0xBEEF);
    }

    // --- End-to-end: dither_pattern_value feeding quantize_post_float_rgba16_non_hdr ---

    #[test]
    fn end_to_end_magic_square_selector_at_every_screen_cell_and_channel_boundary() {
        for y in 0..4i32 {
            for x in 0..4i32 {
                let dither = dither_pattern_value(RgbDither::MagicSquare, x, y, DitherNoiseByte(0));
                for channel in [0u8, 7, 8, 248, 250, 255] {
                    let expected = quantize_channel(channel, dither);
                    let packed = pack(channel, channel, channel, 0, dither.value());
                    assert_eq!(
                        (packed >> 11) & 0x1F,
                        expected as u16,
                        "x={x} y={y} channel={channel}"
                    );
                }
            }
        }
    }

    // --- WGSL companion: structural/parse/validation guards ---

    #[test]
    fn wgsl_entry_point_name_matches_constant() {
        assert!(RGB_DITHER_WGSL.contains(&format!("fn {RGB_DITHER_ENTRY_POINT}(")));
    }

    #[test]
    fn retained_wgsl_parses_and_validates_under_closed_naga_profile() {
        let module = naga::front::wgsl::parse_str(RGB_DITHER_WGSL).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
    }

    #[test]
    fn wgsl_source_contains_the_exact_literal_expressions_the_oracle_depends_on() {
        assert!(RGB_DITHER_WGSL.contains("min(sum, 255u)"));
        assert!(RGB_DITHER_WGSL.contains(">> 3u"));
        assert!(RGB_DITHER_WGSL.contains("0x4u"));
    }

    #[test]
    fn duplicate_binding_index_fails_naga_validation() {
        let duplicate_binding = RGB_DITHER_WGSL.replacen("@binding(1)", "@binding(0)", 1);
        let module = naga::front::wgsl::parse_str(&duplicate_binding).unwrap();
        assert!(naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .is_err());
    }

    #[test]
    fn malformed_wgsl_fails_to_parse() {
        let truncated = &RGB_DITHER_WGSL[..RGB_DITHER_WGSL.len() / 2];
        assert!(naga::front::wgsl::parse_str(truncated).is_err());
    }

    #[test]
    fn naga_cannot_catch_a_flipped_saturation_bound() {
        // A `255u` -> `254u` mutation in the saturation clamp still parses
        // and validates under naga; semantic drift here is caught by this
        // file's exhaustive Rust oracle tests and the source-text guard
        // above, not by naga validation alone (matching
        // `alpha_compare.rs`'s identically-scoped precedent).
        let mutated = RGB_DITHER_WGSL.replacen("min(sum, 255u)", "min(sum, 254u)", 1);
        assert_ne!(mutated, RGB_DITHER_WGSL);
        let module = naga::front::wgsl::parse_str(&mutated).unwrap();
        assert!(naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .is_ok());
    }
}
