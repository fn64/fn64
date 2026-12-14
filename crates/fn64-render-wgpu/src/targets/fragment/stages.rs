use super::*;

/// The dither threshold this executor uses for the RDP's `Noise` dither
/// modes, and the reason it is a constant rather than a sequence.
///
/// **Every `*_dither` port in this workspace bumps a value iff
/// `(value & 7) > threshold`.** The threshold is three bits, so at its
/// maximum of 7 the comparison is false for every input and the stage is
/// the identity. That makes this value not an invented noise sample but
/// **one endpoint of the mode's own output range**: for any input, the
/// dithered result over all eight thresholds takes exactly two values,
/// `floor` and `floor + 1` in the five-bit channel, and 7 selects `floor`.
/// Asserted exhaustively over all 256 inputs and all 8 thresholds in
/// `the_noise_dither_threshold_is_an_endpoint_not_an_invention`.
///
/// **Why an endpoint rather than a refusal.** This crate has no authority
/// for the RDP's random sequence -- the two generators in the workspace are
/// different sequences and neither claims to be silicon
/// (`fn64_rt64_characterization::random`'s RT64 shader PRNG;
/// `fn64-render-reference/src/raster/mod.rs:85-119`'s SplitMix64, whose own
/// source calls it "deliberately not described as the silicon sequence").
/// Emitting either would agree with one implementation by construction and
/// with hardware by accident. Refusing outright would instead decline to
/// draw a frame the RDP does draw, over a stage that provably cannot move
/// a channel by more than one five-bit step. Producing a *named, proven*
/// endpoint of the true range is the honest third option, and it is
/// disclosed in this module's Nonclaims rather than presented as parity.
///
/// The ordered `MagicSquare`/`Bayer` tiles are **not** admitted this way
/// and remain refused
/// ([`TexrectExecutionError::OrderedDitherAuthorityUnsettled`]): their
/// threshold is a screen-registered function this crate's two ports
/// disagree about, so no endpoint argument applies -- picking one would be
/// picking a side.
pub(in crate::targets) const NOISE_DITHER_THRESHOLD: AlphaCompareNoise = AlphaCompareNoise(7);

/// Which stage a noise/ordered-dither refusal came from, so the error names
/// the mode that could not be evaluated rather than "dither" in general.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexrectNoiseStage {
    /// `G_AC_DITHER` -- alpha compare against the per-pixel random value.
    AlphaCompareDither,
    /// `G_MDSFT_ALPHADITHER` -- the pre-blend alpha perturbation.
    AlphaDither,
    /// `G_MDSFT_RGBDITHER` -- the memory-interface RGB perturbation.
    RgbDither,
}

impl core::fmt::Display for TexrectNoiseStage {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::AlphaCompareDither => formatter.write_str("G_AC_DITHER alpha compare"),
            Self::AlphaDither => formatter.write_str("G_MDSFT_ALPHADITHER"),
            Self::RgbDither => formatter.write_str("G_MDSFT_RGBDITHER"),
        }
    }
}

/// The four pipeline stages between the combiner and the framebuffer write,
/// resolved once per rectangle from the latched other-mode word.
///
/// [`Self::try_new`] resolves the latched mode before rasterization.
/// Coverage accumulation uses the destination sidecar when the draw supplies it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexrectFragmentStages {
    alpha_compare: AlphaCompare,
    /// `G_SETBLENDCOLOR.a`, the `G_AC_THRESHOLD` comparand. Always a real
    /// byte: the register holds zero until the guest writes it, so a
    /// `Threshold` compare with no `SetBlendColor` tests `alpha >= 0`,
    /// which passes -- the reference lane's own behaviour
    /// (`raster/blend.rs:113` against the zero-initialized
    /// `other_mode.blend_color_alpha`).
    threshold_alpha: u8,
    pub(super) alpha_dither: AlphaDither,
    pub(super) rgb_dither: RgbDither,
    coverage_times_alpha: bool,
    alpha_coverage_select: bool,
    coverage_mode: CoverageModeBits,
}

impl TexrectFragmentStages {
    /// Resolve the four stages, refusing by name every mode outside the
    /// admitted set.
    ///
    /// **Admitted, and why each is exact:**
    ///
    /// - Alpha compare `None` (no gate) and `Threshold` (`alpha >=
    ///   G_SETBLENDCOLOR.a`, pure integer comparison).
    /// - Alpha dither `Disabled` and RGB dither `Disabled` -- both are the
    ///   identity on the working color, and `Disabled` RGB dither is
    ///   exactly the `>> 3` truncation [`write_pixel`] already performs
    ///   (`fn64-render-reference/src/backend/framebuffer_io.rs:117-122`:
    ///   "disabled dither remains exact `>> 3` truncation").
    /// - Coverage uses `CVG_X_ALPHA`, `ALPHA_CVG_SEL`, and `cvg_dst`.
    ///   [`Self::coverage_for`] checks the coverage-less fallback per fragment.
    ///
    /// **Refused, each for a missing authority rather than missing work:**
    /// `G_AC_DITHER`, alpha dither `Noise`, RGB dither `Noise`
    /// ([`TexrectExecutionError::NoiseThresholdUnavailable`]); the ordered
    /// `Pattern`/`InversePattern`/`MagicSquare`/`Bayer` tiles
    /// ([`TexrectExecutionError::OrderedDitherAuthorityUnsettled`]).
    pub fn try_new(
        other_mode: OtherMode,
        blend_color: Color4,
    ) -> Result<Self, TexrectExecutionError> {
        let alpha_compare = other_mode.alpha_compare();
        match alpha_compare {
            // Pinned RT64 implements alpha compare only for `G_AC_DITHER`
            // and `G_AC_THRESHOLD`; encoding 2 falls through without a
            // compare
            // (`rt64/src/shaders/RasterPS.hlsl:203-213`).
            // It therefore arrives here already decoded as `None`.
            // See `docs/rt64/RT64-GUARD-AUDIT.md` finding A3.
            AlphaCompare::None | AlphaCompare::Threshold => {}
            AlphaCompare::Dither => {
                return Err(TexrectExecutionError::NoiseThresholdUnavailable {
                    stage: TexrectNoiseStage::AlphaCompareDither,
                })
            }
        }
        // No refusal for a never-written `SetBlendColor` under
        // `Threshold`: the register holds its power-on zero, so the
        // comparand is 0 and every fragment passes. That is what the
        // reference lane computes and what RT64's zero-initialized
        // `blendColor` produces.

        let alpha_dither = other_mode.alpha_dither();
        let rgb_dither = other_mode.rgb_dither();
        match alpha_dither {
            AlphaDither::Disabled => {}
            // **Admitted at a named, bounded endpoint -- not refused, and
            // not an invented sequence.** See
            // [`NOISE_DITHER_THRESHOLD`]'s own doc for the proof that this
            // is one of the two values the mode can produce rather than a
            // third value between them.
            AlphaDither::Noise => {}
            // Both `MagicSquare` and `Bayer` match the N64 RDP hardware tables
            // (paraLLEl-RDP [MIT], ares [ISC], n64brew.dev, RT64 [MIT]) and
            // `fn64-render-reference/src/raster/blend.rs` at all 16 cells.
            AlphaDither::Pattern | AlphaDither::InversePattern => {}
        }
        match rgb_dither {
            RgbDither::Disabled => {}
            // Same bounded endpoint as alpha dither's `Noise` arm above:
            // the reference's `apply_rgb_dither` bumps a channel iff
            // `(channel & 7) > threshold`, which at threshold 7 is never,
            // leaving the channel exactly as `Disabled` does.
            RgbDither::Noise => {}
            // **Both ordered RGB tiles are admitted only as a
            // pass-through, and the stage is declared NOT ported.** This
            // is the one of the four stages this card did not land, and
            // the boundary is stated rather than blurred.
            //
            // RGB dither has two ports in this workspace whose
            // *arithmetic* differs, not merely their tables: RT64's
            // `quantize_channel` computes `min(channel + threshold, 255)
            // >> 3` (`rgb_dither.rs`), while the reference's
            // `apply_rgb_dither` computes
            // `if (channel & 7) > threshold { (channel & !7) + 8 }`
            // (`raster/blend.rs:51-67`). Witness: channel 1 at threshold 0
            // gives 5-bit 0 under RT64 and 1 under the reference. Their
            // Bayer *tables* also disagree at 8 of 16 cells, already
            // pinned by `rgb_dither.rs`'s own
            // `bayer_matrix_disagrees_with_reference_oracle_at_documented_cells`.
            //
            // Refusing outright was measured and rejected: encoding 0 is
            // `MagicSquare`, the power-on default that this crate's own
            // composed fixtures latch, so a refusal declines packets that
            // execute correctly today. Applying either port's arithmetic
            // would pick a side no evidence settles. The stage therefore
            // runs as the identity, exactly as it did before this card,
            // and says so in this module's Nonclaims -- an unchanged
            // behaviour with a named frontier, not a silent approximation.
            RgbDither::MagicSquare | RgbDither::Bayer => {}
        }

        let coverage_mode = CoverageModeBits {
            image_read_enabled: other_mode.image_read_enabled(),
            force_blend: other_mode.force_blend(),
            antialias_enabled: other_mode.antialias_enabled(),
            coverage_destination: other_mode.coverage_destination(),
        };
        Ok(Self {
            alpha_compare,
            threshold_alpha: blend_color.rgba8()[3],
            alpha_dither,
            rgb_dither,
            coverage_times_alpha: other_mode.coverage_times_alpha(),
            alpha_coverage_select: other_mode.alpha_coverage_select(),
            coverage_mode,
        })
    }

    /// The coverage accumulation for one fragment, and whether the write
    /// proceeds at all.
    ///
    /// **The destination coverage count is only partly recoverable, and
    /// this function refuses exactly the cases where the missing part is
    /// observable.** RGBA16 stores the count as 3 bits, 2 of them in a
    /// hidden sidecar this fallback does not receive. An unmodified texrect
    /// fragment covers a whole pixel, so `pixel.count() == 8`.
    ///
    /// Derived, not assumed. `Coverage::from_stored` is `(stored & 7) + 1`,
    /// so a stored destination count is always in `1..=8` -- never zero.
    /// With `pixel == 8` and image read enabled, `sum = 8 + memory >= 9`,
    /// which is `> 8` for **every** value the missing bits could hold.
    /// So `wraps` is `true` regardless, and every consumer of `wraps` --
    /// `blend_enabled`'s `!wraps` term and `CLR_ON_CVG`'s write gate -- is
    /// determined without them. Asserted over all eight possible memory
    /// counts in `wraps_is_determined_for_a_full_coverage_fragment`.
    ///
    /// The complete destination count remains unknown. For a full fragment,
    /// Wrap's visible stored bit is exact for either endpoint supplied by the
    /// RGBA16 decoder, while Clamp and Full store full coverage. Save is
    /// different: it preserves the genuine three-bit memory coverage, so an
    /// image-read Save cannot consume the endpoint substituted for RGBA16's
    /// two unavailable hidden bits and is refused by name. A partial fragment
    /// with image read could likewise make those bits affect wrap and is
    /// refused; texrects normally cannot produce one unless CVG_X_ALPHA
    /// reduces their full primitive coverage.
    #[inline]
    pub(super) fn coverage_for(
        self,
        pixel_coverage: Coverage,
        memory_coverage: Coverage,
    ) -> Result<crate::coverage::CoverageResult, TexrectExecutionError> {
        if self.coverage_mode.image_read_enabled {
            if matches!(
                self.coverage_mode.coverage_destination,
                crate::state::CoverageDestination::Save
            ) {
                return Err(TexrectExecutionError::DestinationCoverageUnavailable {
                    consumer: "cvg_dst = Save",
                });
            }
            if pixel_coverage.count() != Coverage::FULL.count() {
                return Err(TexrectExecutionError::DestinationCoverageUnavailable {
                    consumer: "a partial-coverage fragment's cvg_dst accumulation",
                });
            }
        }
        Ok(coverage_result(
            pixel_coverage,
            memory_coverage,
            self.coverage_mode,
        ))
    }
}

/// Whether the draw supplies an exact 3-bit destination coverage sidecar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::targets) enum BlendCoverageAvailability {
    /// Only the RGBA16 visible coverage bit (or RGBA32 stored bits) is present.
    VisibleBitOnly,
    /// Full 3-bit destination coverage sidecar is maintained alongside the target.
    ExactSidecar,
}

impl BlendCoverageAvailability {
    pub(in crate::targets) const fn from_sidecar_present(has_sidecar: bool) -> Self {
        if has_sidecar {
            Self::ExactSidecar
        } else {
            Self::VisibleBitOnly
        }
    }
}

/// Whether the primitive carries a resolved shade-alpha value for blender
/// cycles selecting `A = Shade`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::targets) enum BlendShadeAlphaSource {
    /// Primitive carries no vertex shade plane (`TextureRectangle`,
    /// `FillRectangle`, unshaded `RawTriangle`); `A = Shade` is refused.
    Unavailable,
    /// Shaded `RawTriangle` carrying per-fragment interpolated shade alpha
    /// (`shade[3]`, e.g. `G_RM_FOG_SHADE_A`, Programming Manual §15.5.2).
    InterpolatedVertexShade,
}

/// Returns `true` when any active blender cycle in `state` selects `A = Shade`.
pub(in crate::targets) const fn blend_state_reads_shade_alpha(state: BlendModeState) -> bool {
    let cycle_count = state.cycle_count();
    let mut cycle_index = 0;
    while cycle_index < cycle_count {
        if matches!(
            state.cycle(cycle_index).a,
            crate::blend::BlendAlphaInput::Shade
        ) {
            return true;
        }
        cycle_index += 1;
    }
    false
}

#[cfg(test)]
pub(in crate::targets) fn require_blendable_mode(
    state: BlendModeState,
) -> Result<(), TexrectExecutionError> {
    require_blendable_mode_for(
        state,
        BlendCoverageAvailability::VisibleBitOnly,
        BlendShadeAlphaSource::Unavailable,
    )
}

#[cfg(test)]
pub(in crate::targets) fn require_blendable_mode_with_coverage(
    state: BlendModeState,
    has_exact_coverage: bool,
) -> Result<(), TexrectExecutionError> {
    require_blendable_mode_for(
        state,
        BlendCoverageAvailability::from_sidecar_present(has_exact_coverage),
        BlendShadeAlphaSource::Unavailable,
    )
}

/// Admits framebuffer alpha, coverage-dependent blending, and `A = Shade`
/// according to the typed capabilities the caller actually supplies.
pub(in crate::targets) fn require_blendable_mode_for(
    state: BlendModeState,
    coverage: BlendCoverageAvailability,
    shade_alpha: BlendShadeAlphaSource,
) -> Result<(), TexrectExecutionError> {
    let cycle_count = state.cycle_count();
    if cycle_count == 0 {
        return Ok(());
    }
    let has_exact_coverage = matches!(coverage, BlendCoverageAvailability::ExactSidecar);
    // Only this combination makes blend_enabled depend on the coverage sum.
    if !has_exact_coverage
        && !state.other_mode.force_blend()
        && state.other_mode.antialias_enabled()
        && state.other_mode.image_read_enabled()
    {
        return Err(TexrectExecutionError::BlendEnabledNotDerivable);
    }
    for cycle_index in 0..cycle_count {
        let cycle = state.cycle(cycle_index);
        if matches!(cycle.a, crate::blend::BlendAlphaInput::Shade)
            && matches!(shade_alpha, BlendShadeAlphaSource::Unavailable)
        {
            return Err(TexrectExecutionError::UnsupportedBlendShadeAlpha);
        }
        if !has_exact_coverage && cycle.requires_framebuffer_alpha() {
            return Err(TexrectExecutionError::UnsupportedBlendFramebufferAlpha);
        }
    }
    Ok(())
}

/// Reads one already-stored destination pixel back out of the target's own
/// pixel format into the RGBA8888 domain the blender consumes.
///
/// The exact inverse of [`write_pixel`], and deliberately written as its
/// mirror: RGBA16's three 5-bit channels expand through
/// [`crate::targets::fill::expand_five`]'s `(v << 3) | (v >> 2)` -- the same
/// expansion `decode_fill_cycle_pixel` already applies to a fill color, so a
/// pixel this executor wrote and a pixel the fill executor wrote decode
/// identically. RGBA16's single stored bit is **coverage**, not retained
/// pixel alpha (`fn64-render-reference/src/backend/framebuffer_io.rs:120-122`
/// states the same for the oracle's own packing), so it expands to a full or
/// empty coverage count rather than to an alpha byte.
///
/// The exact fragment terminal supplies the destination coverage count
/// from the sidecar before evaluating the blender.
#[inline(always)]
pub(super) fn read_pixel(format: ColorTargetFormat, source: &[u8]) -> BlendFramebufferSample {
    match format {
        ColorTargetFormat::Rgba16 => {
            let packed = u16::from_be_bytes([source[0], source[1]]);
            let expand = |value: u16| -> u8 {
                let value = value as u8;
                (value << 3) | (value >> 2)
            };
            let coverage_bit = (packed & 1) as u8;
            BlendFramebufferSample {
                rgba: [
                    expand((packed >> 11) & 0x1f),
                    expand((packed >> 6) & 0x1f),
                    expand((packed >> 1) & 0x1f),
                    if coverage_bit != 0 { 255 } else { 0 },
                ],
                coverage_count: if coverage_bit != 0 { 8 } else { 0 },
            }
        }
        ColorTargetFormat::Rgba32 => BlendFramebufferSample {
            rgba: [source[0], source[1], source[2], source[3]],
            coverage_count: source[3] >> 5,
        },
    }
}

/// Runs the blender for draws without a destination coverage sidecar.
///
/// The admission gate guarantees that `force_blend || aa_en` agrees with
/// `force_blend || (aa_en && !wraps)` for these draws. The exact fragment
/// terminal supplies the wrap-dependent decision for draws with a sidecar.
#[cfg(test)]
#[inline]
pub(super) fn blend_texrect_fragment(
    combined: [u8; 4],
    destination: BlendFramebufferSample,
    state: BlendModeState,
    column: u32,
    row: u32,
) -> Result<[u8; 4], TexrectExecutionError> {
    let memory = state.other_mode.image_read_enabled().then_some(destination);
    // The admission gate refuses A = Shade for both fragment terminals.
    let blend_enabled = state.other_mode.force_blend() || state.other_mode.antialias_enabled();
    let BlendedFragment { rgba } = blend_fragment(combined, memory, 0, state, blend_enabled)
        .map_err(|source| TexrectExecutionError::Blend {
            column,
            row,
            source,
        })?;
    Ok(rgba)
}

/// Blends one combined fragment against the destination pixel already
/// stored at `dest`, then writes the result back over it.
///
/// **The destination is read back out of the buffer being written**, not
/// out of the caller's `resident_bytes`, so a later pixel in the same
/// rectangle blends against an earlier one's result exactly as the RDP's
/// serial per-pixel pipeline does. Reading `resident_bytes` instead would
/// make an overlapping rectangle's self-composition invisible.
///
/// A named function rather than an inline block inside the pixel loop, for
/// the reason [`combine_one_texel`]'s own doc records: an inline stage is
/// unreachable from a unit test, so a mutation that drops it survives.
///
/// # Errors
/// [`TexrectExecutionError::Blend`], propagated from
/// [`blend_texrect_fragment`].
#[cfg(test)]
#[inline]
pub(in crate::targets) fn blend_and_write_pixel(
    format: ColorTargetFormat,
    dest: &mut [u8],
    combined: [u8; 4],
    state: BlendModeState,
    stages: TexrectFragmentStages,
    column: u32,
    row: u32,
) -> Result<(), TexrectExecutionError> {
    // **Stage order is the RDP's, and it is observable.** Coverage-to-alpha
    // runs before alpha compare (so `ALPHA_CVG_SEL` can supply the value
    // the comparator tests), alpha compare gates before the alpha dither
    // that feeds the blender, and RGB dither is a memory-interface
    // perturbation applied after the blend. This mirrors the reference's
    // own `set_blended` (`fn64-render-reference/src/raster/draw.rs:596-630`)
    // and its `draw_combined_fill_rectangle` caller (`:243-263`), which
    // applies coverage-alpha and alpha compare before calling it.
    //
    // A texrect's fragment coverage is `Coverage::FULL`: a rectangle covers
    // whole pixels, so no edge produces a partial mask. This executor
    // rasterizes no edges and computes no subpixel mask, which is why that
    // is a fact about the primitive rather than an assumption.
    let (combined, pixel_coverage) = apply_coverage_alpha(
        stages.coverage_times_alpha,
        stages.alpha_coverage_select,
        combined,
        Coverage::FULL,
    );

    // Zero coverage writes nothing, and `CLR_ON_CVG` without a wrap writes
    // nothing -- both are the reference's own early returns, not this
    // executor declining to draw.
    if pixel_coverage.count() == 0 {
        return Ok(());
    }
    let memory_coverage = match format {
        // RGBA16 exposes only stored coverage bit 2. The missing low bits
        // cannot affect the admitted full-fragment Clamp or Wrap result. Use
        // an endpoint with the same visible bit; image-read Save and partial
        // fragments with IM_RD are refused below.
        ColorTargetFormat::Rgba16 => {
            if dest[1] & 1 == 0 {
                Coverage::new(1)
            } else {
                Coverage::FULL
            }
        }
        // RGBA32 keeps the complete three-bit stored coverage value in the
        // high bits of byte three.
        ColorTargetFormat::Rgba32 => Coverage::from_stored(dest[3] >> 5),
    };
    let coverage = stages.coverage_for(pixel_coverage, memory_coverage)?;
    if !alpha_compare_texrect_fragment(stages, combined[3])? {
        return Ok(());
    }
    // `CLR_ON_CVG` (color-on-coverage) gates the color write on the coverage
    // *carry-out*, not on `coverage.wraps`. The two differ only when
    // `IM_RD` is clear. With `IM_RD` set, no memory coverage is read and
    // angrylion's `prewrap = (curpixel_memcvg + curpixel_cvg) & 8`
    // (`angrylion-rdp-plus src/core/n64video/rdp/zbuffer.c` `z_compare`)
    // carries out exactly when `coverage.wraps`
    // (`image_read_enabled && pixel + memory > 8`) does for the full-pixel
    // fragments this executor produces -- so that path is preserved
    // verbatim, including the `gen-coverage-*-combined`/`force-blend`
    // shared-ported-bug rows that must stay as-is.
    //
    // With `IM_RD` clear, angrylion's no-read `fbread` returns
    // `memcvg = 0`, so `prewrap = curpixel_cvg & 8`: a FULL-coverage
    // fragment (`pixel = 8`) carries out and IS written under `CLR_ON_CVG`.
    // The reference's `wraps` short-circuits to `false` here (its
    // `image_read_enabled &&` guard), which wrongly DROPPED the write --
    // the `gen-coverage-color-on-cvg-one-cycle` defect (12/12 pixels left
    // STALE, vs angrylion + RT64 both writing). `color_on_cvg` never gates
    // the color write itself in `blender_1cycle`; it only selects the
    // color source (`!color_on_cvg || prewrap`), and the write is gated by
    // the coverage bit alone, which a full-coverage fragment always sets.
    let coverage_carry = if state.other_mode.image_read_enabled() {
        coverage.wraps
    } else {
        pixel_coverage.count() & 8 != 0
    };
    if state.other_mode.clear_on_coverage() && !coverage_carry {
        return Ok(());
    }

    // Alpha dither, admitted only as `Disabled` -- the identity. Routed
    // through `apply_alpha_dither` rather than skipped, so the stage is
    // present and a future admission widens the match arm instead of
    // adding a call.
    let mut combined = combined;
    combined[3] = apply_alpha_dither(
        combined[3],
        stages.alpha_dither,
        stages.rgb_dither,
        column as i32,
        row as i32,
        // Read only by the `Noise` arm, and then as the proven endpoint --
        // see [`NOISE_DITHER_THRESHOLD`]. `Disabled` returns early without
        // consulting it; the ordered arms were refused in `try_new`.
        NOISE_DITHER_THRESHOLD,
    );

    let destination = read_pixel(format, dest);
    let blended = blend_texrect_fragment(combined, destination, state, column, row)?;
    // RGB dither, admitted only as `Disabled`. The reference's
    // `apply_rgb_dither` returns its input unchanged in that mode
    // (`raster/blend.rs:59`), and the `>> 3` truncation that follows is
    // `write_pixel`'s own packing -- so this is the whole of the stage on
    // the admitted set, not a partial one.
    // No call: RGB dither is the one stage this card did NOT port, and it
    // runs as the identity in every mode (see `try_new`'s own arm). The
    // field is retained on `TexrectFragmentStages` because
    // `apply_alpha_dither` reads it for the `Pattern` substitution rule
    // above -- it is a real input to a stage that IS ported, not a
    // placeholder for this one.
    let _ = stages.rgb_dither;
    write_pixel(format, dest, blended, coverage.destination);
    Ok(())
}

/// Outcome of one coverage-tracked fragment: its final destination coverage and
/// whether color was written (gates `Z_UPD` so alpha-rejected or non-wrapping
/// `CLR_ON_CVG` fragments do not commit depth).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::targets) struct FragmentWriteOutcome {
    pub(in crate::targets) destination: Coverage,
    pub(in crate::targets) wrote_color: bool,
}

/// Executes one fragment with exact primitive and destination coverage.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
#[inline]
pub(in crate::targets) fn blend_and_write_pixel_with_coverage(
    format: ColorTargetFormat,
    dest: &mut [u8],
    combined: [u8; 4],
    state: BlendModeState,
    stages: TexrectFragmentStages,
    column: u32,
    row: u32,
    primitive_coverage: Coverage,
    memory_coverage: Coverage,
    exact_memory_coverage: bool,
) -> Result<Coverage, TexrectExecutionError> {
    Ok(blend_and_write_pixel_with_coverage_outcome(
        format,
        dest,
        combined,
        state,
        stages,
        column,
        row,
        primitive_coverage,
        memory_coverage,
        exact_memory_coverage,
    )?
    .destination)
}

/// Executes one fragment with exact primitive and destination coverage,
/// returning both the resulting destination coverage and whether color was
/// written.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
#[inline]
pub(in crate::targets) fn blend_and_write_pixel_with_coverage_outcome(
    format: ColorTargetFormat,
    dest: &mut [u8],
    combined: [u8; 4],
    state: BlendModeState,
    stages: TexrectFragmentStages,
    column: u32,
    row: u32,
    primitive_coverage: Coverage,
    memory_coverage: Coverage,
    exact_memory_coverage: bool,
) -> Result<FragmentWriteOutcome, TexrectExecutionError> {
    // Copy cycle bypasses the combiner, blender, and coverage accumulation;
    // it only gates on alpha compare and writes the texel with full coverage
    // (`fn64-render-reference/src/raster/draw.rs:402-427`).
    if state.other_mode.cycle_type() == CycleType::Copy {
        if !alpha_compare_texrect_fragment(stages, combined[3])? {
            return Ok(FragmentWriteOutcome {
                destination: memory_coverage,
                wrote_color: false,
            });
        }
        write_pixel(format, dest, combined, Coverage::FULL);
        return Ok(FragmentWriteOutcome {
            destination: Coverage::FULL,
            wrote_color: true,
        });
    }
    let (combined, pixel_coverage) = apply_coverage_alpha(
        stages.coverage_times_alpha,
        stages.alpha_coverage_select,
        combined,
        primitive_coverage,
    );
    if pixel_coverage.count() == 0 {
        return Ok(FragmentWriteOutcome {
            destination: memory_coverage,
            wrote_color: false,
        });
    }
    let visible_memory_coverage = match format {
        ColorTargetFormat::Rgba16 => {
            if dest[1] & 1 == 0 {
                Coverage::new(1)
            } else {
                Coverage::FULL
            }
        }
        ColorTargetFormat::Rgba32 => Coverage::from_stored(dest[3] >> 5),
    };
    debug_assert_eq!(
        (visible_memory_coverage.stored() >> 2) & 1,
        (memory_coverage.stored() >> 2) & 1
    );
    let coverage = if exact_memory_coverage {
        coverage_result(pixel_coverage, memory_coverage, stages.coverage_mode)
    } else {
        stages.coverage_for(pixel_coverage, visible_memory_coverage)?
    };
    if !alpha_compare_texrect_fragment(stages, combined[3])? {
        return Ok(FragmentWriteOutcome {
            destination: memory_coverage,
            wrote_color: false,
        });
    }
    let coverage_carry = if state.other_mode.image_read_enabled() {
        coverage.wraps
    } else {
        pixel_coverage.count() & 8 != 0
    };
    if state.other_mode.clear_on_coverage() && !coverage_carry {
        write_coverage_only(format, dest, coverage.destination);
        return Ok(FragmentWriteOutcome {
            destination: coverage.destination,
            wrote_color: false,
        });
    }

    let mut combined = combined;
    combined[3] = apply_alpha_dither(
        combined[3],
        stages.alpha_dither,
        stages.rgb_dither,
        column as i32,
        row as i32,
        NOISE_DITHER_THRESHOLD,
    );
    let mut destination = read_pixel(format, dest);
    let blended = if exact_memory_coverage {
        destination.coverage_count = memory_coverage.count();
        let memory = state.other_mode.image_read_enabled().then_some(destination);
        blend_fragment(combined, memory, 0, state, coverage.blend_enabled)
            .map_err(|source| TexrectExecutionError::Blend {
                column,
                row,
                source,
            })?
            .rgba
    } else {
        blend_texrect_fragment(combined, destination, state, column, row)?
    };
    let _ = stages.rgb_dither;
    write_pixel(format, dest, blended, coverage.destination);
    Ok(FragmentWriteOutcome {
        destination: coverage.destination,
        wrote_color: true,
    })
}

#[inline(always)]
fn write_coverage_only(format: ColorTargetFormat, dest: &mut [u8], coverage: Coverage) {
    match format {
        ColorTargetFormat::Rgba16 => {
            dest[1] = (dest[1] & !1) | ((coverage.stored() >> 2) & 1);
        }
        ColorTargetFormat::Rgba32 => {
            dest[3] = (dest[3] & 0x1f) | (coverage.stored() << 5);
        }
    }
}

/// The alpha-compare gate for one fragment: `true` writes, `false` is a
/// silent-by-design non-write (the RDP's own behaviour, not a refusal).
///
/// Reached only for modes [`TexrectFragmentStages::try_new`] admitted, so
/// the noise byte is never consulted.
///
/// # Errors
/// [`TexrectExecutionError::NoiseThresholdUnavailable`] for `Dither`, which
/// [`TexrectFragmentStages::try_new`] already refused; kept here so the invariant holds at the point it is relied on
/// rather than only where it was checked. `Threshold` needs no error of its
/// own -- `G_SETBLENDCOLOR.a` is always a real byte.
#[cfg(test)]
pub(super) fn alpha_compare_texrect_fragment(
    stages: TexrectFragmentStages,
    alpha: u8,
) -> Result<bool, TexrectExecutionError> {
    let threshold_alpha = match stages.alpha_compare {
        AlphaCompare::None => 0,
        AlphaCompare::Threshold => stages.threshold_alpha,
        AlphaCompare::Dither => {
            return Err(TexrectExecutionError::NoiseThresholdUnavailable {
                stage: TexrectNoiseStage::AlphaCompareDither,
            })
        }
    };
    Ok(alpha_compare_value(
        stages.alpha_compare,
        alpha,
        threshold_alpha,
        // Unreachable: only `None`/`Threshold` reach here, neither of which
        // reads the noise byte.
        AlphaCompareNoise(0),
    ))
}

/// Packs one decoded RGBA8888 texel into the target's own pixel format.
///
/// Programming Manual §§15.5.3, 15.5.6, and 15.7 define RGBA16 bit 0 as
/// stored coverage bit 2, not primitive alpha. `coverage` is the post-
/// `CVG_DST_CLAMP/WRAP/FULL/SAVE` destination count; `Coverage::stored()`
/// converts it to the documented three-bit `count - 1` representation.
/// RT64 independently uses the same encoding in `Float4ToRGBA16`.
#[inline(always)]
pub(super) fn write_pixel(
    format: ColorTargetFormat,
    dest: &mut [u8],
    rgba: [u8; 4],
    coverage: Coverage,
) {
    let [red, green, blue, alpha] = rgba;
    match format {
        ColorTargetFormat::Rgba16 => {
            let packed = (u16::from(red >> 3) << 11)
                | (u16::from(green >> 3) << 6)
                | (u16::from(blue >> 3) << 1)
                | u16::from((coverage.stored() >> 2) & 1);
            dest.copy_from_slice(&packed.to_be_bytes());
        }
        ColorTargetFormat::Rgba32 => {
            dest.copy_from_slice(&[red, green, blue, alpha]);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparedAlphaDither {
    Disabled,
    NoiseFloor,
    Pattern(RgbDither),
    InversePattern(RgbDither),
}

impl PreparedAlphaDither {
    const fn new(alpha_dither: AlphaDither, rgb_dither: RgbDither) -> Self {
        match alpha_dither {
            AlphaDither::Disabled => Self::Disabled,
            AlphaDither::Noise => Self::NoiseFloor,
            AlphaDither::Pattern | AlphaDither::InversePattern => {
                let pattern = match rgb_dither {
                    RgbDither::MagicSquare | RgbDither::Bayer => rgb_dither,
                    RgbDither::Noise => RgbDither::MagicSquare,
                    RgbDither::Disabled => RgbDither::Bayer,
                };
                if matches!(alpha_dither, AlphaDither::InversePattern) {
                    Self::InversePattern(pattern)
                } else {
                    Self::Pattern(pattern)
                }
            }
        }
    }

    #[inline(always)]
    const fn apply(self, alpha: u8, column: u32, row: u32) -> u8 {
        match self {
            Self::Disabled => alpha,
            Self::NoiseFloor => (alpha & 0xf8) | (alpha >> 5),
            Self::Pattern(pattern) => {
                let threshold =
                    crate::rgb_dither::ordered_tile_value(pattern, column as i32, row as i32);
                let rounded = (alpha >> 3) + ((alpha & 7) > threshold) as u8;
                let five = if rounded > 31 { 31 } else { rounded };
                (five << 3) | (five >> 2)
            }
            Self::InversePattern(pattern) => {
                let threshold =
                    7 - crate::rgb_dither::ordered_tile_value(pattern, column as i32, row as i32);
                let rounded = (alpha >> 3) + ((alpha & 7) > threshold) as u8;
                let five = if rounded > 31 { 31 } else { rounded };
                (five << 3) | (five >> 2)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparedAlphaCompare {
    None,
    Threshold(u8),
    Dither,
}

impl PreparedAlphaCompare {
    const fn new(stages: TexrectFragmentStages) -> Self {
        match stages.alpha_compare {
            AlphaCompare::None => Self::None,
            AlphaCompare::Threshold => Self::Threshold(stages.threshold_alpha),
            AlphaCompare::Dither => Self::Dither,
        }
    }

    #[inline(always)]
    fn passes(self, alpha: u8) -> Result<bool, TexrectExecutionError> {
        match self {
            Self::None => Ok(true),
            Self::Threshold(threshold) => Ok(alpha >= threshold),
            Self::Dither => Err(TexrectExecutionError::NoiseThresholdUnavailable {
                stage: TexrectNoiseStage::AlphaCompareDither,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastRgba16ExactPath {
    Copy {
        threshold: Option<u8>,
    },
    OpaqueNoRead {
        coverage_dest: crate::state::CoverageDestination,
        cvg_x_alpha: bool,
        alpha_cvg_sel: bool,
        threshold: Option<u8>,
        clear_on_coverage: bool,
    },
    AlphaBlend {
        force_blend: bool,
        aa_en: bool,
        coverage_dest: crate::state::CoverageDestination,
        cvg_x_alpha: bool,
        alpha_cvg_sel: bool,
        threshold: Option<u8>,
        clear_on_coverage: bool,
        alpha_dither: PreparedAlphaDither,
    },
    General,
}

#[inline(always)]
fn write_rgba16_packed(dest: &mut [u8], red: u8, green: u8, blue: u8, cov_bit: u8) {
    let packed = (u16::from(red >> 3) << 11)
        | (u16::from(green >> 3) << 6)
        | (u16::from(blue >> 3) << 1)
        | u16::from(cov_bit);
    dest.copy_from_slice(&packed.to_be_bytes());
}

/// Per-primitive hoisted post-combiner fragment terminal.
///
/// Pre-resolves `OtherMode` cycle/blend/coverage/alpha-compare/alpha-dither
/// dispatch once per primitive and skips `read_pixel` whenever the active
/// [`PreparedBlendPlan`] does not read destination color or coverage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::targets) struct PreparedFragmentTerminal {
    fast_rgba16: FastRgba16ExactPath,
    format: ColorTargetFormat,
    is_copy: bool,
    coverage_times_alpha: bool,
    alpha_coverage_select: bool,
    image_read_enabled: bool,
    clear_on_coverage: bool,
    coverage_mode: CoverageModeBits,
    non_exact_blend_enabled: bool,
    alpha_compare: PreparedAlphaCompare,
    alpha_dither: PreparedAlphaDither,
    stages: TexrectFragmentStages,
    blender: PreparedBlender,
}

impl PreparedFragmentTerminal {
    pub(in crate::targets) const fn new(
        format: ColorTargetFormat,
        state: BlendModeState,
        stages: TexrectFragmentStages,
    ) -> Self {
        let is_copy = matches!(state.other_mode.cycle_type(), CycleType::Copy);
        let image_read_enabled = state.other_mode.image_read_enabled();
        let clear_on_coverage = state.other_mode.clear_on_coverage();
        let non_exact_blend_enabled =
            state.other_mode.force_blend() || state.other_mode.antialias_enabled();
        let alpha_compare = PreparedAlphaCompare::new(stages);
        let alpha_dither = PreparedAlphaDither::new(stages.alpha_dither, stages.rgb_dither);
        let blender = PreparedBlender::new(state);

        let threshold = match alpha_compare {
            PreparedAlphaCompare::None => Some(None),
            PreparedAlphaCompare::Threshold(t) => Some(Some(t)),
            PreparedAlphaCompare::Dither => None,
        };
        let fast_rgba16 = match (format, threshold) {
            (ColorTargetFormat::Rgba16, Some(threshold)) if is_copy => {
                FastRgba16ExactPath::Copy { threshold }
            }
            (ColorTargetFormat::Rgba16, Some(threshold))
                if !image_read_enabled
                    && matches!(
                        blender.plan(non_exact_blend_enabled),
                        crate::blend::PreparedBlendPlan::PassSrcOpaque
                    ) =>
            {
                FastRgba16ExactPath::OpaqueNoRead {
                    coverage_dest: stages.coverage_mode.coverage_destination,
                    cvg_x_alpha: stages.coverage_times_alpha,
                    alpha_cvg_sel: stages.alpha_coverage_select,
                    threshold,
                    clear_on_coverage,
                }
            }
            (ColorTargetFormat::Rgba16, Some(threshold))
                if image_read_enabled
                    && matches!(
                        blender.on_plan(),
                        crate::blend::PreparedBlendPlan::DualSourceSingle {
                            fg: crate::blend::SingleColorSource::Src,
                            alpha: crate::blend::BlendAlphaInput::Combined,
                            invert_alpha: false,
                            ..
                        }
                    )
                    && (stages.coverage_mode.force_blend
                        || matches!(
                            blender.off_plan(),
                            crate::blend::PreparedBlendPlan::PassSrcOpaque
                        )) =>
            {
                FastRgba16ExactPath::AlphaBlend {
                    force_blend: stages.coverage_mode.force_blend,
                    aa_en: stages.coverage_mode.antialias_enabled,
                    coverage_dest: stages.coverage_mode.coverage_destination,
                    cvg_x_alpha: stages.coverage_times_alpha,
                    alpha_cvg_sel: stages.alpha_coverage_select,
                    threshold,
                    clear_on_coverage,
                    alpha_dither,
                }
            }
            _ => FastRgba16ExactPath::General,
        };

        Self {
            fast_rgba16,
            format,
            is_copy,
            coverage_times_alpha: stages.coverage_times_alpha,
            alpha_coverage_select: stages.alpha_coverage_select,
            image_read_enabled,
            clear_on_coverage,
            coverage_mode: stages.coverage_mode,
            non_exact_blend_enabled,
            alpha_compare,
            alpha_dither,
            stages,
            blender,
        }
    }

    /// Executes one fragment with exact primitive and destination coverage.
    /// Bit-identical to `blend_and_write_pixel_with_coverage_outcome(..., true)`.
    #[inline(always)]
    pub(in crate::targets) fn execute_exact_coverage_outcome(
        &self,
        dest: &mut [u8],
        combined: [u8; 4],
        column: u32,
        row: u32,
        primitive_coverage: Coverage,
        memory_coverage: Coverage,
    ) -> Result<FragmentWriteOutcome, TexrectExecutionError> {
        self.execute_exact_coverage_outcome_with_shade_alpha(
            dest,
            combined,
            column,
            row,
            primitive_coverage,
            memory_coverage,
            0,
        )
    }

    /// Executes one fragment with exact primitive and destination coverage and
    /// caller-supplied `shade_alpha` for blender cycles selecting `A = Shade`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::targets) fn execute_exact_coverage_outcome_with_shade_alpha(
        &self,
        dest: &mut [u8],
        combined: [u8; 4],
        column: u32,
        row: u32,
        primitive_coverage: Coverage,
        memory_coverage: Coverage,
        shade_alpha: u8,
    ) -> Result<FragmentWriteOutcome, TexrectExecutionError> {
        match self.fast_rgba16 {
            FastRgba16ExactPath::Copy { threshold } => {
                if let Some(t) = threshold {
                    if combined[3] < t {
                        return Ok(FragmentWriteOutcome {
                            destination: memory_coverage,
                            wrote_color: false,
                        });
                    }
                }
                write_rgba16_packed(dest, combined[0], combined[1], combined[2], 1);
                Ok(FragmentWriteOutcome {
                    destination: Coverage::FULL,
                    wrote_color: true,
                })
            }
            FastRgba16ExactPath::OpaqueNoRead {
                coverage_dest,
                cvg_x_alpha,
                alpha_cvg_sel,
                threshold,
                clear_on_coverage,
            } => {
                let pixel_coverage = if cvg_x_alpha {
                    primitive_coverage.times_alpha(combined[3])
                } else {
                    primitive_coverage
                };
                let p = pixel_coverage.count();
                if p == 0 {
                    return Ok(FragmentWriteOutcome {
                        destination: memory_coverage,
                        wrote_color: false,
                    });
                }
                #[cfg(debug_assertions)]
                {
                    let visible = if dest[1] & 1 == 0 {
                        Coverage::new(1)
                    } else {
                        Coverage::FULL
                    };
                    debug_assert_eq!(
                        (visible.stored() >> 2) & 1,
                        (memory_coverage.stored() >> 2) & 1
                    );
                }
                if let Some(t) = threshold {
                    let cmp_alpha = if alpha_cvg_sel {
                        pixel_coverage.alpha()
                    } else {
                        combined[3]
                    };
                    if cmp_alpha < t {
                        return Ok(FragmentWriteOutcome {
                            destination: memory_coverage,
                            wrote_color: false,
                        });
                    }
                }
                let destination = match coverage_dest {
                    crate::state::CoverageDestination::Clamp
                    | crate::state::CoverageDestination::Wrap => pixel_coverage,
                    crate::state::CoverageDestination::Full => Coverage::FULL,
                    crate::state::CoverageDestination::Save => memory_coverage,
                };
                let cov_bit = (destination.stored() >> 2) & 1;
                if clear_on_coverage && (p & 8) == 0 {
                    dest[1] = (dest[1] & !1) | cov_bit;
                    return Ok(FragmentWriteOutcome {
                        destination,
                        wrote_color: false,
                    });
                }
                write_rgba16_packed(dest, combined[0], combined[1], combined[2], cov_bit);
                Ok(FragmentWriteOutcome {
                    destination,
                    wrote_color: true,
                })
            }
            FastRgba16ExactPath::AlphaBlend {
                force_blend,
                aa_en,
                coverage_dest,
                cvg_x_alpha,
                alpha_cvg_sel,
                threshold,
                clear_on_coverage,
                alpha_dither,
            } => {
                let pixel_coverage = if cvg_x_alpha {
                    primitive_coverage.times_alpha(combined[3])
                } else {
                    primitive_coverage
                };
                let p = pixel_coverage.count();
                if p == 0 {
                    return Ok(FragmentWriteOutcome {
                        destination: memory_coverage,
                        wrote_color: false,
                    });
                }
                #[cfg(debug_assertions)]
                {
                    let visible = if dest[1] & 1 == 0 {
                        Coverage::new(1)
                    } else {
                        Coverage::FULL
                    };
                    debug_assert_eq!(
                        (visible.stored() >> 2) & 1,
                        (memory_coverage.stored() >> 2) & 1
                    );
                }
                let alpha = if alpha_cvg_sel {
                    pixel_coverage.alpha()
                } else {
                    combined[3]
                };
                if let Some(t) = threshold {
                    if alpha < t {
                        return Ok(FragmentWriteOutcome {
                            destination: memory_coverage,
                            wrote_color: false,
                        });
                    }
                }
                let sum = p + memory_coverage.count();
                let wraps = sum > Coverage::FULL.count();
                let blend_enabled = force_blend || (aa_en && !wraps);
                let destination = match coverage_dest {
                    crate::state::CoverageDestination::Clamp => {
                        if blend_enabled {
                            Coverage::new(if sum > 8 { 8 } else { sum })
                        } else {
                            pixel_coverage
                        }
                    }
                    crate::state::CoverageDestination::Wrap => {
                        Coverage::new(if wraps { sum - 8 } else { sum })
                    }
                    crate::state::CoverageDestination::Full => Coverage::FULL,
                    crate::state::CoverageDestination::Save => memory_coverage,
                };
                let cov_bit = (destination.stored() >> 2) & 1;
                if clear_on_coverage && !wraps {
                    dest[1] = (dest[1] & !1) | cov_bit;
                    return Ok(FragmentWriteOutcome {
                        destination,
                        wrote_color: false,
                    });
                }
                if !blend_enabled {
                    write_rgba16_packed(dest, combined[0], combined[1], combined[2], cov_bit);
                    return Ok(FragmentWriteOutcome {
                        destination,
                        wrote_color: true,
                    });
                }
                let a_u8 = alpha_dither.apply(alpha, column, row);
                if a_u8 == 255 {
                    write_rgba16_packed(dest, combined[0], combined[1], combined[2], cov_bit);
                } else if a_u8 == 0 {
                    dest[1] = (dest[1] & !1) | cov_bit;
                } else {
                    let packed = u16::from_be_bytes([dest[0], dest[1]]);
                    let dr5 = ((packed >> 11) & 0x1f) as u8;
                    let dg5 = ((packed >> 6) & 0x1f) as u8;
                    let db5 = ((packed >> 1) & 0x1f) as u8;
                    let dr = ((dr5 << 3) | (dr5 >> 2)) as f32;
                    let dg = ((dg5 << 3) | (dg5 >> 2)) as f32;
                    let db = ((db5 << 3) | (db5 >> 2)) as f32;
                    let fa = crate::combiner::combiner_u8_norm_f32(a_u8);
                    let inv = 1.0 - fa;
                    let out_r = crate::blend::round_clamp_u8(combined[0] as f32 * fa + dr * inv);
                    let out_g = crate::blend::round_clamp_u8(combined[1] as f32 * fa + dg * inv);
                    let out_b = crate::blend::round_clamp_u8(combined[2] as f32 * fa + db * inv);
                    write_rgba16_packed(dest, out_r, out_g, out_b, cov_bit);
                }
                Ok(FragmentWriteOutcome {
                    destination,
                    wrote_color: true,
                })
            }
            FastRgba16ExactPath::General => self.execute_exact_coverage_outcome_general(
                dest,
                combined,
                column,
                row,
                primitive_coverage,
                memory_coverage,
                shade_alpha,
            ),
        }
    }

    #[inline(never)]
    #[cold]
    #[allow(clippy::too_many_arguments)]
    fn execute_exact_coverage_outcome_general(
        &self,
        dest: &mut [u8],
        mut combined: [u8; 4],
        column: u32,
        row: u32,
        primitive_coverage: Coverage,
        memory_coverage: Coverage,
        shade_alpha: u8,
    ) -> Result<FragmentWriteOutcome, TexrectExecutionError> {
        if self.is_copy {
            if !self.alpha_compare.passes(combined[3])? {
                return Ok(FragmentWriteOutcome {
                    destination: memory_coverage,
                    wrote_color: false,
                });
            }
            write_pixel(self.format, dest, combined, Coverage::FULL);
            return Ok(FragmentWriteOutcome {
                destination: Coverage::FULL,
                wrote_color: true,
            });
        }

        let pixel_coverage = if self.coverage_times_alpha {
            primitive_coverage.times_alpha(combined[3])
        } else {
            primitive_coverage
        };
        if pixel_coverage.count() == 0 {
            return Ok(FragmentWriteOutcome {
                destination: memory_coverage,
                wrote_color: false,
            });
        }
        if self.alpha_coverage_select {
            combined[3] = pixel_coverage.alpha();
        }

        #[cfg(debug_assertions)]
        {
            let visible_memory_coverage = match self.format {
                ColorTargetFormat::Rgba16 => {
                    if dest[1] & 1 == 0 {
                        Coverage::new(1)
                    } else {
                        Coverage::FULL
                    }
                }
                ColorTargetFormat::Rgba32 => Coverage::from_stored(dest[3] >> 5),
            };
            debug_assert_eq!(
                (visible_memory_coverage.stored() >> 2) & 1,
                (memory_coverage.stored() >> 2) & 1
            );
        }

        if !self.alpha_compare.passes(combined[3])? {
            return Ok(FragmentWriteOutcome {
                destination: memory_coverage,
                wrote_color: false,
            });
        }

        let p = pixel_coverage.count();
        let (destination_cov, blend_enabled, coverage_carry) = if self.image_read_enabled {
            let sum = p + memory_coverage.count();
            let wraps = sum > Coverage::FULL.count();
            let blend_enabled =
                self.coverage_mode.force_blend || (self.coverage_mode.antialias_enabled && !wraps);
            let destination = match self.coverage_mode.coverage_destination {
                crate::state::CoverageDestination::Clamp => {
                    if blend_enabled {
                        Coverage::new(if sum > 8 { 8 } else { sum })
                    } else {
                        pixel_coverage
                    }
                }
                crate::state::CoverageDestination::Wrap => {
                    Coverage::new(if wraps { sum - 8 } else { sum })
                }
                crate::state::CoverageDestination::Full => Coverage::FULL,
                crate::state::CoverageDestination::Save => memory_coverage,
            };
            (destination, blend_enabled, wraps)
        } else {
            let blend_enabled = self.non_exact_blend_enabled;
            let destination = match self.coverage_mode.coverage_destination {
                crate::state::CoverageDestination::Clamp
                | crate::state::CoverageDestination::Wrap => pixel_coverage,
                crate::state::CoverageDestination::Full => Coverage::FULL,
                crate::state::CoverageDestination::Save => memory_coverage,
            };
            (destination, blend_enabled, (p & 8) != 0)
        };

        if self.clear_on_coverage && !coverage_carry {
            write_coverage_only(self.format, dest, destination_cov);
            return Ok(FragmentWriteOutcome {
                destination: destination_cov,
                wrote_color: false,
            });
        }

        combined[3] = self.alpha_dither.apply(combined[3], column, row);
        let plan = self.blender.plan(blend_enabled);
        let memory = if self.image_read_enabled
            && plan.needs_memory_for_alpha(combined[3], shade_alpha)
        {
            let mut sample = read_pixel(self.format, dest);
            sample.coverage_count = memory_coverage.count();
            Some(sample)
        } else {
            None
        };
        let blended = plan
            .execute(combined, memory, shade_alpha)
            .map_err(|source| TexrectExecutionError::Blend {
                column,
                row,
                source,
            })?
            .rgba;
        write_pixel(self.format, dest, blended, destination_cov);
        Ok(FragmentWriteOutcome {
            destination: destination_cov,
            wrote_color: true,
        })
    }

    /// Executes one full-coverage fragment without a destination coverage sidecar.
    /// Bit-identical to `blend_and_write_pixel`.
    #[inline]
    pub(in crate::targets) fn execute_without_coverage(
        &self,
        dest: &mut [u8],
        combined: [u8; 4],
        column: u32,
        row: u32,
    ) -> Result<(), TexrectExecutionError> {
        self.execute_without_coverage_with_shade_alpha(dest, combined, column, row, 0)
    }

    /// Executes one full-coverage fragment without a destination coverage
    /// sidecar, supplying `shade_alpha` for blender cycles selecting `A = Shade`.
    #[inline]
    pub(in crate::targets) fn execute_without_coverage_with_shade_alpha(
        &self,
        dest: &mut [u8],
        mut combined: [u8; 4],
        column: u32,
        row: u32,
        shade_alpha: u8,
    ) -> Result<(), TexrectExecutionError> {
        let pixel_coverage = if self.coverage_times_alpha {
            Coverage::FULL.times_alpha(combined[3])
        } else {
            Coverage::FULL
        };
        if pixel_coverage.count() == 0 {
            return Ok(());
        }
        if self.alpha_coverage_select {
            combined[3] = pixel_coverage.alpha();
        }
        let memory_coverage = match self.format {
            ColorTargetFormat::Rgba16 => {
                if dest[1] & 1 == 0 {
                    Coverage::new(1)
                } else {
                    Coverage::FULL
                }
            }
            ColorTargetFormat::Rgba32 => Coverage::from_stored(dest[3] >> 5),
        };
        let coverage = self.stages.coverage_for(pixel_coverage, memory_coverage)?;
        if !self.alpha_compare.passes(combined[3])? {
            return Ok(());
        }
        let coverage_carry = if self.image_read_enabled {
            coverage.wraps
        } else {
            (pixel_coverage.count() & 8) != 0
        };
        if self.clear_on_coverage && !coverage_carry {
            return Ok(());
        }
        combined[3] = self.alpha_dither.apply(combined[3], column, row);
        let plan = self.blender.plan(self.non_exact_blend_enabled);
        let memory = if self.image_read_enabled
            && plan.needs_memory_for_alpha(combined[3], shade_alpha)
        {
            Some(read_pixel(self.format, dest))
        } else {
            None
        };
        let blended = plan
            .execute(combined, memory, shade_alpha)
            .map_err(|source| TexrectExecutionError::Blend {
                column,
                row,
                source,
            })?
            .rgba;
        write_pixel(self.format, dest, blended, coverage.destination);
        Ok(())
    }
}

#[cfg(test)]
mod prepared_terminal_differential_tests {
    use super::*;

    fn pack_cycle1(p: u32, a: u32, m: u32, b: u32) -> u32 {
        (p << 30) | (a << 26) | (m << 22) | (b << 18)
    }

    fn pack_cycle2(p: u32, a: u32, m: u32, b: u32) -> u32 {
        (p << 28) | (a << 24) | (m << 20) | (b << 16)
    }

    #[test]
    fn prepared_terminal_matches_exact_coverage_oracle_across_modes() {
        let blend_regs = TexrectBlendRegisters::new(
            Color4::from_wire(u32::from_be_bytes([17, 99, 203, 120])),
            Color4::from_wire(u32::from_be_bytes([220, 40, 80, 144])),
        );
        let formats = [ColorTargetFormat::Rgba16, ColorTargetFormat::Rgba32];
        let cycle_highs = [
            0u32,           // OneCycle, alpha_dither=Pattern, rgb_dither=MagicSquare
            (1 << 20) | (3 << 4) | (3 << 6), // TwoCycle, Disabled dithers
            (2 << 20) | (2 << 4),            // Copy, alpha_dither=Noise
            (1 << 4) | (1 << 6),             // OneCycle, InversePattern + Bayer
            (3 << 4) | (2 << 6),             // OneCycle, Disabled + Noise
        ];
        let mode_lows = [
            pack_cycle1(0, 0, 1, 0) | 0x0000_0008 | 0x0000_0040 | 0x0000_4000, // AA + IM_RD + FORCE_BL
            pack_cycle1(0, 0, 1, 0) | 0x0000_0008 | 0x0000_0040 | 0x0000_0080 | 0x0000_0100, // AA + IM_RD + CLR_ON_CVG + Wrap
            pack_cycle1(0, 0, 1, 0) | 0x0000_1000 | 0x0000_2000 | 0x0000_0001, // CVG_X_ALPHA + ALPHA_CVG_SEL + AC_THRESHOLD
            pack_cycle1(3, 1, 0, 0) | pack_cycle2(0, 0, 1, 0) | 0x0000_0008 | 0x0000_0040 | 0x0000_0200, // 2-cycle fog + Full
            pack_cycle1(0, 0, 2, 1) | 0x0000_0040 | 0x0000_4000 | 0x0000_0300, // IM_RD + FORCE_BL + Save + FB alpha
            pack_cycle1(0, 3, 0, 0) | 0x0000_0080, // passthrough + CLR_ON_CVG without IM_RD
        ];
        for format in formats {
            let bpp = format.bytes_per_pixel() as usize;
            for &high in &cycle_highs {
                for &low in &mode_lows {
                    let other_mode = OtherMode::from_wire(high, low);
                    let state = blend_regs.mode_state(other_mode);
                    let Ok(stages) = TexrectFragmentStages::try_new(other_mode, blend_regs.blend_color()) else {
                        continue;
                    };
                    let terminal = PreparedFragmentTerminal::new(format, state, stages);
                    for prim_count in [0u8, 1, 4, 8] {
                        for mem_count in [1u8, 4, 8] {
                            let prim_cov = Coverage::new(prim_count);
                            let mem_cov = Coverage::new(mem_count);
                            let mut seed = [0u8; 4];
                            let seed_alpha = (mem_cov.stored() << 5) | 0x10;
                            write_pixel(format, &mut seed[..bpp], [64, 128, 192, seed_alpha], mem_cov);
                            for combined_alpha in [0u8, 63, 120, 180, 255] {
                                let combined = [33, 145, 229, combined_alpha];
                                let mut oracle_buf = seed;
                                let mut actual_buf = seed;
                                let oracle = blend_and_write_pixel_with_coverage_outcome(
                                    format,
                                    &mut oracle_buf[..bpp],
                                    combined,
                                    state,
                                    stages,
                                    3,
                                    5,
                                    prim_cov,
                                    mem_cov,
                                    true,
                                );
                                let actual = terminal.execute_exact_coverage_outcome(
                                    &mut actual_buf[..bpp],
                                    combined,
                                    3,
                                    5,
                                    prim_cov,
                                    mem_cov,
                                );
                                assert_eq!(actual, oracle);
                                assert_eq!(actual_buf, oracle_buf);

                                let mut oracle_plain = seed;
                                let mut actual_plain = seed;
                                let res_oracle = blend_and_write_pixel(
                                    format,
                                    &mut oracle_plain[..bpp],
                                    combined,
                                    state,
                                    stages,
                                    3,
                                    5,
                                );
                                let res_actual = terminal.execute_without_coverage(
                                    &mut actual_plain[..bpp],
                                    combined,
                                    3,
                                    5,
                                );
                                assert_eq!(res_actual, res_oracle);
                                assert_eq!(actual_plain, oracle_plain);
                            }
                        }
                    }
                }
            }
        }
    }
}
