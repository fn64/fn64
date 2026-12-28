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
    /// The `G_AC_DITHER` sample; `Some` only when that mode was admitted.
    dither_sample: Option<DitherSample>,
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
    /// **Refused:** `G_AC_DITHER`
    /// ([`TexrectExecutionError::NoiseThresholdUnavailable`]); a per-draw
    /// executor admits it through [`Self::try_new_with_dither`].
    pub fn try_new(
        other_mode: OtherMode,
        blend_color: Color4,
    ) -> Result<Self, TexrectExecutionError> {
        Self::try_new_with_dither(other_mode, blend_color, None)
    }

    /// [`Self::try_new`], admitting `G_AC_DITHER` when the caller supplies
    /// the draw's per-fragment [`DitherSample`]: the fragment passes iff
    /// `alpha * 256 > sample * 255` (Programming Manual §15.5.4, alpha
    /// greater than a random value in [0, 1)). The sample is fn64 policy,
    /// the same byte combiner `NOISE` reads at that fragment, and each draw
    /// counts the Unmodeled diag `rdp.alpha_compare_dither_policy`
    /// (`docs/HARDWARE-AMBIGUITY.md` entry 13).
    pub(in crate::targets) fn try_new_with_dither(
        other_mode: OtherMode,
        blend_color: Color4,
        dither_sample: Option<DitherSample>,
    ) -> Result<Self, TexrectExecutionError> {
        let alpha_compare = other_mode.alpha_compare();
        let alpha_dither = other_mode.alpha_dither();
        let rgb_dither = other_mode.rgb_dither();
        let dither_sample = match alpha_compare {
            // Pinned RT64 implements alpha compare only for `G_AC_DITHER`
            // and `G_AC_THRESHOLD`; encoding 2 falls through without a
            // compare
            // (`rt64/src/shaders/RasterPS.hlsl:203-213`).
            // It therefore arrives here already decoded as `None`.
            // See `docs/rt64/RT64-GUARD-AUDIT.md` finding A3.
            AlphaCompare::None | AlphaCompare::Threshold => None,
            AlphaCompare::Dither => {
                let Some(sample) = dither_sample else {
                    return Err(TexrectExecutionError::NoiseThresholdUnavailable {
                        stage: TexrectNoiseStage::AlphaCompareDither,
                    });
                };
                fn64_diag::hit(fn64_diag::Kind::Unmodeled, "rdp.alpha_compare_dither_policy");
                Some(sample)
            }
        };
        // No refusal for a never-written `SetBlendColor` under
        // `Threshold`: the register holds its power-on zero, so the
        // comparand is 0 and every fragment passes. That is what the
        // reference lane computes and what RT64's zero-initialized
        // `blendColor` produces.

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

        let coverage_mode = coverage_mode_bits(other_mode);
        Ok(Self {
            alpha_compare,
            threshold_alpha: blend_color.rgba8()[3],
            alpha_dither,
            rgb_dither,
            coverage_times_alpha: other_mode.coverage_times_alpha(),
            alpha_coverage_select: other_mode.alpha_coverage_select(),
            coverage_mode,
            dither_sample,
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
        if matches!(
            self.coverage_mode.image_read,
            crate::state::ImageRead::Enabled
        ) {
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

const fn coverage_mode_bits(other_mode: crate::OtherMode) -> CoverageModeBits {
    CoverageModeBits {
        image_read: other_mode.image_read(),
        force_blend: other_mode.force_blend(),
        antialias_enabled: other_mode.antialias_enabled(),
        coverage_destination: other_mode.coverage_destination(),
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
    /// Unshaded raw triangles still refuse blender shade alpha.
    Unavailable,
    /// The rectangle terminals supply zero (HARDWARE-AMBIGUITY entry 1).
    RectangleZero,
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

/// Refuses [`BlendModeState::unresolved_two_cycle_memory_handoff`]
/// (fn64/fn64#354). Callers check it only once the primitive is known to
/// reach a pixel: a fully clipped draw is a valid empty draw, so a mode it
/// never evaluates is not refused.
pub(in crate::targets) fn require_resolved_two_cycle_memory_handoff(
    state: BlendModeState,
) -> Result<(), TexrectExecutionError> {
    if let Some(handoff) = state.unresolved_two_cycle_memory_handoff() {
        return Err(TexrectExecutionError::UnsupportedTwoCycleMemoryBlendHandoff(handoff));
    }
    Ok(())
}

/// Count only after clipping and handoff validation, never during speculative lowering.
pub(in crate::targets) fn validate_visible_rectangle_blend(
    state: BlendModeState,
) -> Result<(), TexrectExecutionError> {
    require_resolved_two_cycle_memory_handoff(state)?;
    if blend_state_reads_shade_alpha(state) {
        count_rectangle_shade_alpha_zero();
    }
    Ok(())
}

pub(in crate::targets) fn count_rectangle_shade_alpha_zero() {
    fn64_diag::hit(fn64_diag::Kind::Unmodeled, "rdp.rectangle_shade_alpha_zero");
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
    // fn64/fn64#354 takes precedence in every lane: callers refuse it by name
    // once the draw reaches a pixel, so an empty draw stays valid and a
    // visible one gets that name rather than another admission refusal.
    if state.unresolved_two_cycle_memory_handoff().is_some() {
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
        // With `IM_RD` clear the blender's memory coverage is forced full
        // ([`memory_coverage`]), so `B = FramebufferAlpha` needs no stored
        // count.
        if !has_exact_coverage
            && state.other_mode.image_read_enabled()
            && cycle.requires_framebuffer_alpha()
        {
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
/// empty coverage count rather than to an alpha byte. RGBA32's fourth byte
/// is [`write_pixel`]'s `(coverage - 1) << 5 | alpha >> 3`; it decodes as the
/// reference's `read_color_image` does (`framebuffer_io.rs:99-104`): the low
/// five bits expand to alpha and the top three are a stored coverage count.
///
/// The exact fragment terminal supplies the destination coverage count
/// from the sidecar before evaluating the blender.
#[inline(always)]
pub(super) fn read_pixel(format: ColorTargetFormat, source: &[u8]) -> BlendFramebufferSample {
    match format {
        ColorTargetFormat::Index8 => BlendFramebufferSample {
            rgba: [source[0], source[0], source[0], 255],
            coverage_count: Coverage::FULL.count(),
        },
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
        ColorTargetFormat::Rgba32 => {
            let alpha5 = source[3] & 0x1f;
            BlendFramebufferSample {
                rgba: [
                    source[0],
                    source[1],
                    source[2],
                    (alpha5 << 3) | (alpha5 >> 2),
                ],
                coverage_count: Coverage::from_stored(source[3] >> 5).count(),
            }
        }
    }
}

/// The destination as the blender's memory inputs see it: its color always,
/// and the coverage [`memory_coverage`] selects. For RGBA16, real hardware
/// (`paraLLEl-RDP` `decode_memory_color`) zero-extends 5-bit channels (`c5 << 3`)
/// rather than replicating the top 2 bits, preventing untouched transparent
/// pixels (`a == 0`) from being bumped by RGB dithering and matching
/// `B = FramebufferAlpha` overflow wrapping.
#[inline(always)]
fn blender_sample(
    format: ColorTargetFormat,
    mut sample: BlendFramebufferSample,
    stored: Option<Coverage>,
    image_read: crate::state::ImageRead,
) -> BlendFramebufferSample {
    if format == ColorTargetFormat::Rgba16 {
        sample.rgba[0] &= !7;
        sample.rgba[1] &= !7;
        sample.rgba[2] &= !7;
    }
    let stored = stored.unwrap_or(Coverage::new(sample.coverage_count));
    sample.coverage_count = memory_coverage(image_read, stored).count();
    sample
}

/// Runs the blender for draws without a destination coverage sidecar.
///
/// With `IM_RD` clear every covered pixel wraps, so `blend_enabled` is
/// `FORCE_BL`. With `IM_RD` set the admission gate guarantees that
/// `force_blend || aa_en` agrees with `force_blend || (aa_en && !wraps)`. The exact fragment
/// terminal supplies the wrap-dependent decision for draws with a sidecar.
#[cfg(test)]
#[inline]
pub(super) fn blend_texrect_fragment(
    combined: [u8; 4],
    destination: BlendFramebufferSample,
    state: BlendModeState,
    _column: u32,
    _row: u32,
) -> Result<[u8; 4], TexrectExecutionError> {
    let blend_enabled = state.other_mode.force_blend()
        || (state.other_mode.antialias_enabled() && state.other_mode.image_read_enabled());
    let read_memory = || {
        Ok::<_, TexrectExecutionError>(blender_sample(
            ColorTargetFormat::Rgba32,
            destination,
            None,
            state.other_mode.image_read(),
        ))
    };
    let BlendedFragment { rgba } = blend_fragment(combined, read_memory, 0, state, blend_enabled)?;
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
    if state.other_mode.cycle_type() == CycleType::Copy {
        if alpha_compare_texrect_fragment(stages, combined[3], column, row)? {
            write_pixel(format, dest, combined, Coverage::FULL);
        }
        return Ok(());
    }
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

    // Hardware discards `coverage_count == 0` only when `AA_EN` is set
    // (paraLLEl-RDP `shaders/shading.h:340`, `memory_interfacing.h:521`).
    if state.other_mode.antialias_enabled() && pixel_coverage.count() == 0 {
        return Ok(());
    }
    let memory_coverage = match format {
        // RGBA16 exposes only stored coverage bit 2. The missing low bits
        // cannot affect the admitted full-fragment Clamp or Wrap result. Use
        // an endpoint with the same visible bit; image-read Save and partial
        // fragments with IM_RD are refused below.
        ColorTargetFormat::Index8 => Coverage::FULL,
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
    let destination_cov = if coverage.destination.count() == 0 {
        Coverage::FULL
    } else {
        coverage.destination
    };
    if !alpha_compare_texrect_fragment(stages, combined[3], column, row)? {
        return Ok(());
    }
    // `CLR_ON_CVG` without a wrap returns the final cycle's `M` input
    // (paraLLEl-RDP `shaders/blender.h:69-73`).
    let mut blended = if state.other_mode.clear_on_coverage() && !coverage.wraps {
        match ClearOnCoverageSource::from_state(state) {
            ClearOnCoverageSource::Framebuffer => return Ok(()),
            ClearOnCoverageSource::Combined => [combined[0], combined[1], combined[2], 255],
            ClearOnCoverageSource::Constant(rgb) => [rgb[0], rgb[1], rgb[2], 255],
            ClearOnCoverageSource::TwoCycleCycle0Output => {
                let mut combined = combined;
                combined[3] = apply_alpha_dither(
                    combined[3],
                    stages.alpha_dither,
                    stages.rgb_dither,
                    column as i32,
                    row as i32,
                    NOISE_DITHER_THRESHOLD,
                );
                let c0_state = crate::blend::cycle0_handoff_state(state);
                let mut dest_sample = read_pixel(format, dest);
                if format == ColorTargetFormat::Rgba16 {
                    dest_sample.rgba[0] &= !7;
                    dest_sample.rgba[1] &= !7;
                    dest_sample.rgba[2] &= !7;
                }
                let c0 = blend_texrect_fragment(combined, dest_sample, c0_state, column, row)?;
                [c0[0], c0[1], c0[2], 255]
            }
        }
    } else {
        let mut combined = combined;
        combined[3] = apply_alpha_dither(
            combined[3],
            stages.alpha_dither,
            stages.rgb_dither,
            column as i32,
            row as i32,
            NOISE_DITHER_THRESHOLD,
        );
        let mut dest_sample = read_pixel(format, dest);
        if format == ColorTargetFormat::Rgba16 {
            dest_sample.rgba[0] &= !7;
            dest_sample.rgba[1] &= !7;
            dest_sample.rgba[2] &= !7;
        }
        blend_texrect_fragment(combined, dest_sample, state, column, row)?
    };
    if format == ColorTargetFormat::Rgba16 {
        let rgb_dither = PreparedRgbDither::new(stages.rgb_dither);
        let (r, g, b) = rgb_dither.apply_rgb(blended[0], blended[1], blended[2], column, row);
        blended[0] = r;
        blended[1] = g;
        blended[2] = b;
    }
    write_pixel(format, dest, blended, destination_cov);
    Ok(())
}

/// Outcome of one coverage-tracked fragment: its final destination coverage,
/// whether color was written, and whether depth should commit under `Z_UPD`
/// (`commit_depth` is `true` whenever the fragment survives coverage/alpha
/// gates, including non-wrapping `CLR_ON_CVG` per paraLLEl-RDP
/// `memory_interfacing.h:553-558`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::targets) struct FragmentWriteOutcome {
    pub(in crate::targets) destination: Coverage,
    pub(in crate::targets) wrote_color: bool,
    pub(in crate::targets) commit_depth: bool,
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
        if !alpha_compare_texrect_fragment(stages, combined[3], column, row)? {
            return Ok(FragmentWriteOutcome {
                destination: memory_coverage,
                wrote_color: false,
                commit_depth: false,
            });
        }
        write_pixel(format, dest, combined, Coverage::FULL);
        return Ok(FragmentWriteOutcome {
            destination: Coverage::FULL,
            wrote_color: true,
            commit_depth: true,
        });
    }
    let (combined, pixel_coverage) = apply_coverage_alpha(
        stages.coverage_times_alpha,
        stages.alpha_coverage_select,
        combined,
        primitive_coverage,
    );
    if state.other_mode.antialias_enabled() && pixel_coverage.count() == 0 {
        return Ok(FragmentWriteOutcome {
            destination: memory_coverage,
            wrote_color: false,
            commit_depth: false,
        });
    }
    let visible_memory_coverage = match format {
        ColorTargetFormat::Index8 => memory_coverage,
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
    let destination_cov = if coverage.destination.count() == 0 {
        Coverage::FULL
    } else {
        coverage.destination
    };
    if !alpha_compare_texrect_fragment(stages, combined[3], column, row)? {
        return Ok(FragmentWriteOutcome {
            destination: memory_coverage,
            wrote_color: false,
            commit_depth: false,
        });
    }
    let mut blended = if state.other_mode.clear_on_coverage() && !coverage.wraps {
        match ClearOnCoverageSource::from_state(state) {
            ClearOnCoverageSource::Framebuffer => {
                write_coverage_only(format, dest, destination_cov);
                return Ok(FragmentWriteOutcome {
                    destination: destination_cov,
                    wrote_color: false,
                    commit_depth: true,
                });
            }
            ClearOnCoverageSource::Combined => [combined[0], combined[1], combined[2], 255],
            ClearOnCoverageSource::Constant(rgb) => [rgb[0], rgb[1], rgb[2], 255],
            ClearOnCoverageSource::TwoCycleCycle0Output => {
                let mut combined = combined;
                combined[3] = apply_alpha_dither(
                    combined[3],
                    stages.alpha_dither,
                    stages.rgb_dither,
                    column as i32,
                    row as i32,
                    NOISE_DITHER_THRESHOLD,
                );
                let c0_state = crate::blend::cycle0_handoff_state(state);
                let read_memory = || {
                    Ok::<_, TexrectExecutionError>(blender_sample(
                        format,
                        read_pixel(format, dest),
                        exact_memory_coverage.then_some(memory_coverage),
                        stages.coverage_mode.image_read,
                    ))
                };
                let c0 = blend_fragment(combined, read_memory, 0, c0_state, true)?.rgba;
                [c0[0], c0[1], c0[2], 255]
            }
        }
    } else {
        let mut combined = combined;
        combined[3] = apply_alpha_dither(
            combined[3],
            stages.alpha_dither,
            stages.rgb_dither,
            column as i32,
            row as i32,
            NOISE_DITHER_THRESHOLD,
        );
        if exact_memory_coverage {
            let read_memory = || {
                Ok::<_, TexrectExecutionError>(blender_sample(
                    format,
                    read_pixel(format, dest),
                    Some(memory_coverage),
                    stages.coverage_mode.image_read,
                ))
            };
            blend_fragment(combined, read_memory, 0, state, coverage.blend_enabled)?.rgba
        } else {
            let mut dest_sample = read_pixel(format, dest);
            if format == ColorTargetFormat::Rgba16 {
                dest_sample.rgba[0] &= !7;
                dest_sample.rgba[1] &= !7;
                dest_sample.rgba[2] &= !7;
            }
            blend_texrect_fragment(combined, dest_sample, state, column, row)?
        }
    };
    if format == ColorTargetFormat::Rgba16 {
        let rgb_dither = PreparedRgbDither::new(stages.rgb_dither);
        let (r, g, b) = rgb_dither.apply_rgb(blended[0], blended[1], blended[2], column, row);
        blended[0] = r;
        blended[1] = g;
        blended[2] = b;
    }
    write_pixel(format, dest, blended, destination_cov);
    Ok(FragmentWriteOutcome {
        destination: destination_cov,
        wrote_color: true,
        commit_depth: true,
    })
}

#[inline(always)]
fn write_coverage_only(format: ColorTargetFormat, dest: &mut [u8], coverage: Coverage) {
    match format {
        ColorTargetFormat::Index8 => {} // Coverage lives only in the target sidecar.
        ColorTargetFormat::Rgba16 => {
            dest[1] = (dest[1] & !1) | ((coverage.stored() >> 2) & 1);
        }
        ColorTargetFormat::Rgba32 => {
            dest[3] = (dest[3] & 0x1f) | (coverage.stored() << 5);
        }
    }
}

/// The alpha-compare gate for one fragment at draw-relative (`column`,
/// `row`): `true` writes, `false` is a silent-by-design non-write (the
/// RDP's own behaviour, not a refusal).
#[cfg(test)]
pub(super) fn alpha_compare_texrect_fragment(
    stages: TexrectFragmentStages,
    alpha: u8,
    column: u32,
    row: u32,
) -> Result<bool, TexrectExecutionError> {
    PreparedAlphaCompare::new(stages).passes(alpha, column, row)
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
        ColorTargetFormat::Index8 => dest[0] = red,
        ColorTargetFormat::Rgba16 => {
            let packed = (u16::from(red >> 3) << 11)
                | (u16::from(green >> 3) << 6)
                | (u16::from(blue >> 3) << 1)
                | u16::from((coverage.stored() >> 2) & 1);
            dest.copy_from_slice(&packed.to_be_bytes());
        }
        // The alpha byte stores coverage in its top three bits beside five
        // bits of alpha (fn64-render-reference `framebuffer_io.rs:301`).
        ColorTargetFormat::Rgba32 => {
            dest.copy_from_slice(&[red, green, blue, (coverage.stored() << 5) | (alpha >> 3)]);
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
    Dither(Option<DitherSample>),
}

impl PreparedAlphaCompare {
    const fn new(stages: TexrectFragmentStages) -> Self {
        match stages.alpha_compare {
            AlphaCompare::None => Self::None,
            AlphaCompare::Threshold => Self::Threshold(stages.threshold_alpha),
            AlphaCompare::Dither => Self::Dither(stages.dither_sample),
        }
    }

    #[inline(always)]
    fn passes(self, alpha: u8, column: u32, row: u32) -> Result<bool, TexrectExecutionError> {
        match self {
            Self::None => Ok(true),
            Self::Threshold(threshold) => Ok(alpha >= threshold),
            Self::Dither(Some(sample)) => Ok(alpha_compare_value(
                AlphaCompare::Dither,
                alpha,
                0,
                AlphaCompareNoise(sample.byte(column, row)),
            )),
            Self::Dither(None) => Err(TexrectExecutionError::NoiseThresholdUnavailable {
                stage: TexrectNoiseStage::AlphaCompareDither,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparedRgbDither {
    Disabled,
    MagicSquare,
    Bayer,
    /// Uses [`NOISE_DITHER_THRESHOLD`] (`7`, the bounded floor endpoint matching
    /// [`PreparedAlphaDither::NoiseFloor`]): `(ch & 7) > 7` is always false.
    NoiseFloor,
}

impl PreparedRgbDither {
    const fn new(rgb_dither: RgbDither) -> Self {
        match rgb_dither {
            RgbDither::Disabled => Self::Disabled,
            RgbDither::MagicSquare => Self::MagicSquare,
            RgbDither::Bayer => Self::Bayer,
            RgbDither::Noise => Self::NoiseFloor,
        }
    }

    #[inline(always)]
    fn apply_rgb(self, r: u8, g: u8, b: u8, column: u32, row: u32) -> (u8, u8, u8) {
        let threshold = match self {
            Self::Disabled | Self::NoiseFloor => return (r, g, b),
            Self::MagicSquare => crate::rgb_dither::ordered_tile_value(
                RgbDither::MagicSquare,
                column as i32,
                row as i32,
            ),
            Self::Bayer => {
                crate::rgb_dither::ordered_tile_value(RgbDither::Bayer, column as i32, row as i32)
            }
        };
        (
            dither_rgb_channel(r, threshold),
            dither_rgb_channel(g, threshold),
            dither_rgb_channel(b, threshold),
        )
    }
}

/// Real-silicon 8-to-5-bit RGB dither bump (paraLLEl-RDP `shaders/dither.h:30-37`,
/// `fn64-render-reference/src/raster/blend.rs:51-69`): bumps a channel to the next
/// 5-bit quantum iff `(channel & 7) > threshold`, saturating at 255.
#[inline(always)]
const fn dither_rgb_channel(channel: u8, threshold: u8) -> u8 {
    if (channel & 7) > threshold {
        (channel & !7).saturating_add(8)
    } else {
        channel
    }
}

/// Final blender cycle's `M` source under `CLR_ON_CVG && !wraps`
/// (paraLLEl-RDP `shaders/blender.h:69-73`). Returns `None` when `M` is
/// `Framebuffer` (existing destination color stays unchanged).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClearOnCoverageSource {
    Framebuffer,
    Combined,
    TwoCycleCycle0Output,
    Constant([u8; 3]),
}

impl ClearOnCoverageSource {
    const fn from_state(state: BlendModeState) -> Self {
        let count = state.cycle_count();
        if count == 0 {
            return Self::Framebuffer;
        }
        let final_cycle = state.cycle(count - 1);
        match final_cycle.m {
            crate::blend::BlendColorInput::Framebuffer => Self::Framebuffer,
            crate::blend::BlendColorInput::Combined if count == 2 => Self::TwoCycleCycle0Output,
            crate::blend::BlendColorInput::Combined => Self::Combined,
            crate::blend::BlendColorInput::Blend => Self::Constant([
                state.blend_color_register[0],
                state.blend_color_register[1],
                state.blend_color_register[2],
            ]),
            crate::blend::BlendColorInput::Fog => Self::Constant([
                state.fog_color[0],
                state.fog_color[1],
                state.fog_color[2],
            ]),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastRgba16ExactPath {
    Copy {
        threshold: Option<u8>,
    },
    OpaqueNoRead {
        force_blend: bool,
        aa_en: bool,
        coverage_dest: crate::state::CoverageDestination,
        alpha_cvg_sel: bool,
        threshold: Option<u8>,
        rgb_dither: PreparedRgbDither,
    },
    AlphaBlend {
        force_blend: bool,
        aa_en: bool,
        coverage_dest: crate::state::CoverageDestination,
        alpha_cvg_sel: bool,
        threshold: Option<u8>,
        clear_on_coverage: bool,
        alpha_dither: PreparedAlphaDither,
        rgb_dither: PreparedRgbDither,
    },
    TwoCycleFogOpaque {
        force_blend: bool,
        aa_en: bool,
        coverage_dest: crate::state::CoverageDestination,
        alpha_cvg_sel: bool,
        threshold: Option<u8>,
        fog_rgb: [u8; 3],
        fog_alpha_reg: u8,
        fog_alpha_input: crate::blend::BlendAlphaInput,
        alpha_dither: PreparedAlphaDither,
        rgb_dither: PreparedRgbDither,
    },
    TwoCycleFogAlphaBlend {
        force_blend: bool,
        aa_en: bool,
        coverage_dest: crate::state::CoverageDestination,
        alpha_cvg_sel: bool,
        threshold: Option<u8>,
        clear_on_coverage: bool,
        fog_rgb: [u8; 3],
        fog_alpha_reg: u8,
        fog_alpha_input: crate::blend::BlendAlphaInput,
        alpha_dither: PreparedAlphaDither,
        rgb_dither: PreparedRgbDither,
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
/// Pre-resolves `OtherMode` cycle/blend/coverage/alpha-compare/alpha-dither/
/// rgb-dither dispatch once per primitive and skips `read_pixel` whenever the
/// active [`PreparedBlendPlan`] does not read destination color or coverage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::targets) struct PreparedFragmentTerminal {
    fast_rgba16: FastRgba16ExactPath,
    format: ColorTargetFormat,
    is_copy: bool,
    coverage_times_alpha: bool,
    alpha_coverage_select: bool,
    clear_on_coverage: bool,
    clear_on_coverage_source: ClearOnCoverageSource,
    coverage_mode: CoverageModeBits,
    non_exact_blend_enabled: bool,
    alpha_compare: PreparedAlphaCompare,
    alpha_dither: PreparedAlphaDither,
    rgb_dither: PreparedRgbDither,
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
        let clear_on_coverage_source = ClearOnCoverageSource::from_state(state);
        // With `IM_RD` clear every covered pixel wraps, so `blend_enabled` is
        // `FORCE_BL`. With it set, the sidecar-free path is admitted only
        // where `FORCE_BL || AA_EN` is exact (`require_blendable_mode`).
        let non_exact_blend_enabled = state.other_mode.force_blend()
            || (state.other_mode.antialias_enabled() && image_read_enabled);
        let alpha_compare = PreparedAlphaCompare::new(stages);
        let alpha_dither = PreparedAlphaDither::new(stages.alpha_dither, stages.rgb_dither);
        let rgb_dither = PreparedRgbDither::new(stages.rgb_dither);
        let blender = PreparedBlender::new(state);

        let threshold = match alpha_compare {
            PreparedAlphaCompare::None => Some(None),
            PreparedAlphaCompare::Threshold(t) => Some(Some(t)),
            PreparedAlphaCompare::Dither(_) => None,
        };
        let fast_rgba16 = match (format, threshold) {
            (ColorTargetFormat::Rgba16, Some(threshold)) if is_copy => {
                FastRgba16ExactPath::Copy { threshold }
            }
            (ColorTargetFormat::Rgba16, Some(threshold))
                if !image_read_enabled
                    && (!clear_on_coverage
                        || !stages.coverage_times_alpha
                        || stages.coverage_mode.antialias_enabled)
                    && matches!(
                        blender.plan(non_exact_blend_enabled),
                        crate::blend::PreparedBlendPlan::PassSrcOpaque
                    ) =>
            {
                FastRgba16ExactPath::OpaqueNoRead {
                    force_blend: stages.coverage_mode.force_blend,
                    aa_en: stages.coverage_mode.antialias_enabled,
                    coverage_dest: stages.coverage_mode.coverage_destination,
                    alpha_cvg_sel: stages.alpha_coverage_select,
                    threshold,
                    rgb_dither,
                }
            }
            (ColorTargetFormat::Rgba16, Some(threshold))
                if image_read_enabled
                    && (!clear_on_coverage
                        || matches!(clear_on_coverage_source, ClearOnCoverageSource::Framebuffer))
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
                    alpha_cvg_sel: stages.alpha_coverage_select,
                    threshold,
                    clear_on_coverage,
                    alpha_dither,
                    rgb_dither,
                }
            }
            (ColorTargetFormat::Rgba16, Some(threshold))
                if !image_read_enabled
                    && (!clear_on_coverage
                        || !stages.coverage_times_alpha
                        || stages.coverage_mode.antialias_enabled)
                    && matches!(
                        blender.plan(non_exact_blend_enabled),
                        crate::blend::PreparedBlendPlan::TwoCycle {
                            step0: crate::blend::CompiledCycleStep::General {
                                p: crate::blend::BlendColorInput::Fog,
                                m: crate::blend::BlendColorInput::Combined,
                                b: crate::blend::BlendBInput::OneMinusA,
                                numerator_overflow: false,
                                ..
                            },
                            step1: crate::blend::CompiledCycleStep::Bypass {
                                p: crate::blend::BlendColorInput::Combined,
                            }
                            | crate::blend::CompiledCycleStep::Passthrough {
                                selected: crate::blend::BlendColorInput::Combined,
                            },
                            ..
                        }
                    ) =>
            {
                let crate::blend::PreparedBlendPlan::TwoCycle {
                    step0:
                        crate::blend::CompiledCycleStep::General {
                            a: fog_alpha_input, ..
                        },
                    fog_alpha: fog_alpha_reg,
                    ..
                } = *blender.plan(non_exact_blend_enabled)
                else {
                    unreachable!();
                };
                FastRgba16ExactPath::TwoCycleFogOpaque {
                    force_blend: stages.coverage_mode.force_blend,
                    aa_en: stages.coverage_mode.antialias_enabled,
                    coverage_dest: stages.coverage_mode.coverage_destination,
                    alpha_cvg_sel: stages.alpha_coverage_select,
                    threshold,
                    fog_rgb: [state.fog_color[0], state.fog_color[1], state.fog_color[2]],
                    fog_alpha_reg,
                    fog_alpha_input,
                    alpha_dither,
                    rgb_dither,
                }
            }
            (ColorTargetFormat::Rgba16, Some(threshold))
                if image_read_enabled
                    && (!clear_on_coverage
                        || matches!(clear_on_coverage_source, ClearOnCoverageSource::Framebuffer))
                    && matches!(
                        blender.on_plan(),
                        crate::blend::PreparedBlendPlan::TwoCycle {
                            step0: crate::blend::CompiledCycleStep::General {
                                p: crate::blend::BlendColorInput::Fog,
                                m: crate::blend::BlendColorInput::Combined,
                                b: crate::blend::BlendBInput::OneMinusA,
                                numerator_overflow: false,
                                ..
                            },
                            step1: crate::blend::CompiledCycleStep::DualSource {
                                fg: crate::blend::BlendColorInput::Combined,
                                a: crate::blend::BlendAlphaInput::Combined,
                                invert_alpha: false,
                            },
                            ..
                        }
                    )
                    && (stages.coverage_mode.force_blend
                        || matches!(
                            blender.off_plan(),
                            crate::blend::PreparedBlendPlan::TwoCycle {
                                step0: crate::blend::CompiledCycleStep::General {
                                    p: crate::blend::BlendColorInput::Fog,
                                    m: crate::blend::BlendColorInput::Combined,
                                    b: crate::blend::BlendBInput::OneMinusA,
                                    numerator_overflow: false,
                                    ..
                                },
                                step1: crate::blend::CompiledCycleStep::Bypass {
                                    p: crate::blend::BlendColorInput::Combined,
                                }
                                | crate::blend::CompiledCycleStep::Passthrough {
                                    selected: crate::blend::BlendColorInput::Combined,
                                },
                                ..
                            }
                        )) =>
            {
                let crate::blend::PreparedBlendPlan::TwoCycle {
                    step0:
                        crate::blend::CompiledCycleStep::General {
                            a: fog_alpha_input, ..
                        },
                    fog_alpha: fog_alpha_reg,
                    ..
                } = *blender.on_plan()
                else {
                    unreachable!();
                };
                FastRgba16ExactPath::TwoCycleFogAlphaBlend {
                    force_blend: stages.coverage_mode.force_blend,
                    aa_en: stages.coverage_mode.antialias_enabled,
                    coverage_dest: stages.coverage_mode.coverage_destination,
                    alpha_cvg_sel: stages.alpha_coverage_select,
                    threshold,
                    clear_on_coverage,
                    fog_rgb: [state.fog_color[0], state.fog_color[1], state.fog_color[2]],
                    fog_alpha_reg,
                    fog_alpha_input,
                    alpha_dither,
                    rgb_dither,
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
            clear_on_coverage,
            clear_on_coverage_source,
            coverage_mode: stages.coverage_mode,
            non_exact_blend_enabled,
            alpha_compare,
            alpha_dither,
            rgb_dither,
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
        self.execute_with_pixel_coverage(
            dest, combined, column, row,
            self.pixel_coverage(primitive_coverage, combined[3]),
            memory_coverage, shade_alpha,
        )
    }

    #[inline]
    pub(in crate::targets) fn pixel_coverage(&self, primitive: Coverage, alpha: u8) -> Coverage {
        if self.coverage_times_alpha && !self.is_copy {
            primitive.times_alpha(alpha)
        } else {
            primitive
        }
    }

    /// Accepts coverage after CVG_X_ALPHA, shared with the triangle depth test.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::targets) fn execute_with_pixel_coverage(
        &self,
        dest: &mut [u8],
        combined: [u8; 4],
        column: u32,
        row: u32,
        pixel_coverage: Coverage,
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
                            commit_depth: false,
                        });
                    }
                }
                write_rgba16_packed(dest, combined[0], combined[1], combined[2], 1);
                Ok(FragmentWriteOutcome {
                    destination: Coverage::FULL,
                    wrote_color: true,
                    commit_depth: true,
                })
            }
            FastRgba16ExactPath::OpaqueNoRead {
                force_blend,
                aa_en,
                coverage_dest,
                alpha_cvg_sel,
                threshold,
                rgb_dither,
            } => {
                let p = pixel_coverage.count();
                if aa_en && p == 0 {
                    return Ok(FragmentWriteOutcome {
                        destination: memory_coverage,
                        wrote_color: false,
                        commit_depth: false,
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
                            commit_depth: false,
                        });
                    }
                }
                // `IM_RD` is clear on this path, so memory coverage reads as 8.
                let destination = match coverage_dest {
                    crate::state::CoverageDestination::Clamp if force_blend => Coverage::FULL,
                    crate::state::CoverageDestination::Clamp
                    | crate::state::CoverageDestination::Wrap => {
                        if p == 0 {
                            Coverage::FULL
                        } else {
                            pixel_coverage
                        }
                    }
                    crate::state::CoverageDestination::Full
                    | crate::state::CoverageDestination::Save => Coverage::FULL,
                };
                let cov_bit = (destination.stored() >> 2) & 1;
                let (r, g, b) =
                    rgb_dither.apply_rgb(combined[0], combined[1], combined[2], column, row);
                write_rgba16_packed(dest, r, g, b, cov_bit);
                Ok(FragmentWriteOutcome {
                    destination,
                    wrote_color: true,
                    commit_depth: true,
                })
            }
            FastRgba16ExactPath::AlphaBlend {
                force_blend,
                aa_en,
                coverage_dest,
                alpha_cvg_sel,
                threshold,
                clear_on_coverage,
                alpha_dither,
                rgb_dither,
            } => {
                let p = pixel_coverage.count();
                if aa_en && p == 0 {
                    return Ok(FragmentWriteOutcome {
                        destination: memory_coverage,
                        wrote_color: false,
                        commit_depth: false,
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
                            commit_depth: false,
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
                        } else if p == 0 {
                            Coverage::FULL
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
                // `AlphaBlend` always has `M == Framebuffer`, so non-wrapping
                // `CLR_ON_CVG` preserves framebuffer RGB while still committing
                // destination coverage and depth.
                if clear_on_coverage && !wraps {
                    dest[1] = (dest[1] & !1) | cov_bit;
                    return Ok(FragmentWriteOutcome {
                        destination,
                        wrote_color: false,
                        commit_depth: true,
                    });
                }
                if !blend_enabled {
                    let (r, g, b) =
                        rgb_dither.apply_rgb(combined[0], combined[1], combined[2], column, row);
                    write_rgba16_packed(dest, r, g, b, cov_bit);
                    return Ok(FragmentWriteOutcome {
                        destination,
                        wrote_color: true,
                        commit_depth: true,
                    });
                }
                let a_u8 = alpha_dither.apply(alpha, column, row);
                if a_u8 == 255 {
                    let (r, g, b) =
                        rgb_dither.apply_rgb(combined[0], combined[1], combined[2], column, row);
                    write_rgba16_packed(dest, r, g, b, cov_bit);
                } else if a_u8 == 0 {
                    dest[1] = (dest[1] & !1) | cov_bit;
                } else {
                    let packed = u16::from_be_bytes([dest[0], dest[1]]);
                    let dr = (((packed >> 11) & 0x1f) << 3) as f32;
                    let dg = (((packed >> 6) & 0x1f) << 3) as f32;
                    let db = (((packed >> 1) & 0x1f) << 3) as f32;
                    let fa = crate::combiner::combiner_u8_norm_f32(a_u8);
                    let inv = 1.0 - fa;
                    let out_r = crate::blend::round_clamp_u8(combined[0] as f32 * fa + dr * inv);
                    let out_g = crate::blend::round_clamp_u8(combined[1] as f32 * fa + dg * inv);
                    let out_b = crate::blend::round_clamp_u8(combined[2] as f32 * fa + db * inv);
                    let (r, g, b) = rgb_dither.apply_rgb(out_r, out_g, out_b, column, row);
                    write_rgba16_packed(dest, r, g, b, cov_bit);
                }
                Ok(FragmentWriteOutcome {
                    destination,
                    wrote_color: true,
                    commit_depth: true,
                })
            }
            FastRgba16ExactPath::TwoCycleFogOpaque {
                force_blend,
                aa_en,
                coverage_dest,
                alpha_cvg_sel,
                threshold,
                fog_rgb,
                fog_alpha_reg,
                fog_alpha_input,
                alpha_dither,
                rgb_dither,
            } => {
                let p = pixel_coverage.count();
                if aa_en && p == 0 {
                    return Ok(FragmentWriteOutcome {
                        destination: memory_coverage,
                        wrote_color: false,
                        commit_depth: false,
                    });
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
                            commit_depth: false,
                        });
                    }
                }
                let destination = match coverage_dest {
                    crate::state::CoverageDestination::Clamp if force_blend => Coverage::FULL,
                    crate::state::CoverageDestination::Clamp
                    | crate::state::CoverageDestination::Wrap => {
                        if p == 0 {
                            Coverage::FULL
                        } else {
                            pixel_coverage
                        }
                    }
                    crate::state::CoverageDestination::Full
                    | crate::state::CoverageDestination::Save => Coverage::FULL,
                };
                let cov_bit = (destination.stored() >> 2) & 1;
                let src_alpha = if matches!(fog_alpha_input, crate::blend::BlendAlphaInput::Combined)
                {
                    alpha_dither.apply(alpha, column, row)
                } else {
                    alpha
                };
                let a_val = crate::blend::blend_a_fast(
                    fog_alpha_input,
                    src_alpha,
                    shade_alpha,
                    fog_alpha_reg,
                );
                let b_val = 1.0 - a_val;
                let out_r = crate::blend::round_clamp_u8(
                    (crate::combiner::combiner_u8_norm_f32(fog_rgb[0]) * a_val
                        + crate::combiner::combiner_u8_norm_f32(combined[0]) * b_val)
                        * 255.0,
                );
                let out_g = crate::blend::round_clamp_u8(
                    (crate::combiner::combiner_u8_norm_f32(fog_rgb[1]) * a_val
                        + crate::combiner::combiner_u8_norm_f32(combined[1]) * b_val)
                        * 255.0,
                );
                let out_b = crate::blend::round_clamp_u8(
                    (crate::combiner::combiner_u8_norm_f32(fog_rgb[2]) * a_val
                        + crate::combiner::combiner_u8_norm_f32(combined[2]) * b_val)
                        * 255.0,
                );
                let (r, g, b) = rgb_dither.apply_rgb(out_r, out_g, out_b, column, row);
                write_rgba16_packed(dest, r, g, b, cov_bit);
                Ok(FragmentWriteOutcome {
                    destination,
                    wrote_color: true,
                    commit_depth: true,
                })
            }
            FastRgba16ExactPath::TwoCycleFogAlphaBlend {
                force_blend,
                aa_en,
                coverage_dest,
                alpha_cvg_sel,
                threshold,
                clear_on_coverage,
                fog_rgb,
                fog_alpha_reg,
                fog_alpha_input,
                alpha_dither,
                rgb_dither,
            } => {
                let p = pixel_coverage.count();
                if aa_en && p == 0 {
                    return Ok(FragmentWriteOutcome {
                        destination: memory_coverage,
                        wrote_color: false,
                        commit_depth: false,
                    });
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
                            commit_depth: false,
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
                        } else if p == 0 {
                            Coverage::FULL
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
                        commit_depth: true,
                    });
                }
                let a_u8 = alpha_dither.apply(alpha, column, row);
                if blend_enabled && a_u8 == 0 {
                    dest[1] = (dest[1] & !1) | cov_bit;
                    return Ok(FragmentWriteOutcome {
                        destination,
                        wrote_color: true,
                        commit_depth: true,
                    });
                }
                let a_val = crate::blend::blend_a_fast(
                    fog_alpha_input,
                    a_u8,
                    shade_alpha,
                    fog_alpha_reg,
                );
                let b_val = 1.0 - a_val;
                let c0_r = (crate::combiner::combiner_u8_norm_f32(fog_rgb[0]) * a_val
                    + crate::combiner::combiner_u8_norm_f32(combined[0]) * b_val)
                    * 255.0;
                let c0_g = (crate::combiner::combiner_u8_norm_f32(fog_rgb[1]) * a_val
                    + crate::combiner::combiner_u8_norm_f32(combined[1]) * b_val)
                    * 255.0;
                let c0_b = (crate::combiner::combiner_u8_norm_f32(fog_rgb[2]) * a_val
                    + crate::combiner::combiner_u8_norm_f32(combined[2]) * b_val)
                    * 255.0;
                if !blend_enabled || a_u8 == 255 {
                    let (r, g, b) = rgb_dither.apply_rgb(
                        crate::blend::round_clamp_u8(c0_r),
                        crate::blend::round_clamp_u8(c0_g),
                        crate::blend::round_clamp_u8(c0_b),
                        column,
                        row,
                    );
                    write_rgba16_packed(dest, r, g, b, cov_bit);
                } else {
                    let packed = u16::from_be_bytes([dest[0], dest[1]]);
                    let dr = (((packed >> 11) & 0x1f) << 3) as f32;
                    let dg = (((packed >> 6) & 0x1f) << 3) as f32;
                    let db = (((packed >> 1) & 0x1f) << 3) as f32;
                    let fa = crate::combiner::combiner_u8_norm_f32(a_u8);
                    let inv = 1.0 - fa;
                    let out_r = crate::blend::round_clamp_u8(c0_r * fa + dr * inv);
                    let out_g = crate::blend::round_clamp_u8(c0_g * fa + dg * inv);
                    let out_b = crate::blend::round_clamp_u8(c0_b * fa + db * inv);
                    let (r, g, b) = rgb_dither.apply_rgb(out_r, out_g, out_b, column, row);
                    write_rgba16_packed(dest, r, g, b, cov_bit);
                }
                Ok(FragmentWriteOutcome {
                    destination,
                    wrote_color: true,
                    commit_depth: true,
                })
            }
            FastRgba16ExactPath::General => self.execute_exact_coverage_outcome_general(
                dest,
                combined,
                column,
                row,
                pixel_coverage,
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
        pixel_coverage: Coverage,
        memory_coverage: Coverage,
        shade_alpha: u8,
    ) -> Result<FragmentWriteOutcome, TexrectExecutionError> {
        if self.is_copy {
            if !self.alpha_compare.passes(combined[3], column, row)? {
                return Ok(FragmentWriteOutcome {
                    destination: memory_coverage,
                    wrote_color: false,
                    commit_depth: false,
                });
            }
            write_pixel(self.format, dest, combined, Coverage::FULL);
            return Ok(FragmentWriteOutcome {
                destination: Coverage::FULL,
                wrote_color: true,
                commit_depth: true,
            });
        }

        if self.coverage_mode.antialias_enabled && pixel_coverage.count() == 0 {
            return Ok(FragmentWriteOutcome {
                destination: memory_coverage,
                wrote_color: false,
                commit_depth: false,
            });
        }
        if self.alpha_coverage_select {
            combined[3] = pixel_coverage.alpha();
        }

        #[cfg(debug_assertions)]
        {
            let visible_memory_coverage = match self.format {
                ColorTargetFormat::Index8 => memory_coverage,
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

        if !self.alpha_compare.passes(combined[3], column, row)? {
            return Ok(FragmentWriteOutcome {
                destination: memory_coverage,
                wrote_color: false,
                commit_depth: false,
            });
        }

        let crate::coverage::CoverageResult {
            destination: destination_cov,
            blend_enabled,
            wraps,
            ..
        } = coverage_result(pixel_coverage, memory_coverage, self.coverage_mode);
        let destination_cov = if destination_cov.count() == 0 {
            Coverage::FULL
        } else {
            destination_cov
        };
        let mut blended = if self.clear_on_coverage && !wraps {
            match self.clear_on_coverage_source {
                ClearOnCoverageSource::Framebuffer => {
                    write_coverage_only(self.format, dest, destination_cov);
                    return Ok(FragmentWriteOutcome {
                        destination: destination_cov,
                        wrote_color: false,
                        commit_depth: true,
                    });
                }
                ClearOnCoverageSource::Combined => [combined[0], combined[1], combined[2], 255],
                ClearOnCoverageSource::Constant(rgb) => [rgb[0], rgb[1], rgb[2], 255],
                ClearOnCoverageSource::TwoCycleCycle0Output => {
                    combined[3] = self.alpha_dither.apply(combined[3], column, row);
                    let read_memory = || {
                        Ok::<_, TexrectExecutionError>(blender_sample(
                            self.format,
                            read_pixel(self.format, dest),
                            Some(memory_coverage),
                            self.coverage_mode.image_read,
                        ))
                    };
                    let c0 = self
                        .blender
                        .cycle0_plan()
                        .execute(combined, read_memory, shade_alpha)?
                        .rgba;
                    [c0[0], c0[1], c0[2], 255]
                }
            }
        } else {
            combined[3] = self.alpha_dither.apply(combined[3], column, row);
            let read_memory = || {
                Ok::<_, TexrectExecutionError>(blender_sample(
                    self.format,
                    read_pixel(self.format, dest),
                    Some(memory_coverage),
                    self.coverage_mode.image_read,
                ))
            };
            self.blender
                .plan(blend_enabled)
                .execute(combined, read_memory, shade_alpha)?
                .rgba
        };
        if self.format == ColorTargetFormat::Rgba16 {
            let (r, g, b) = self
                .rgb_dither
                .apply_rgb(blended[0], blended[1], blended[2], column, row);
            blended[0] = r;
            blended[1] = g;
            blended[2] = b;
        }
        write_pixel(self.format, dest, blended, destination_cov);
        Ok(FragmentWriteOutcome {
            destination: destination_cov,
            wrote_color: true,
            commit_depth: true,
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
            .map(|_| ())
    }

    /// Executes one full-coverage fragment without a destination coverage
    /// sidecar. Returns whether color/depth committed, for Z_UPD.
    #[inline]
    pub(in crate::targets) fn execute_without_coverage_with_shade_alpha(
        &self,
        dest: &mut [u8],
        mut combined: [u8; 4],
        column: u32,
        row: u32,
        shade_alpha: u8,
    ) -> Result<bool, TexrectExecutionError> {
        if self.is_copy {
            let passes = self.alpha_compare.passes(combined[3], column, row)?;
            if passes {
                write_pixel(self.format, dest, combined, Coverage::FULL);
            }
            return Ok(passes);
        }
        let pixel_coverage = self.pixel_coverage(Coverage::FULL, combined[3]);
        if self.coverage_mode.antialias_enabled && pixel_coverage.count() == 0 {
            return Ok(false);
        }
        if self.alpha_coverage_select {
            combined[3] = pixel_coverage.alpha();
        }
        let memory_coverage = match self.format {
            ColorTargetFormat::Index8 => Coverage::FULL,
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
        let destination_cov = if coverage.destination.count() == 0 {
            Coverage::FULL
        } else {
            coverage.destination
        };
        if !self.alpha_compare.passes(combined[3], column, row)? {
            return Ok(false);
        }
        let mut blended = if self.clear_on_coverage && !coverage.wraps {
            match self.clear_on_coverage_source {
                ClearOnCoverageSource::Framebuffer => return Ok(true),
                ClearOnCoverageSource::Combined => [combined[0], combined[1], combined[2], 255],
                ClearOnCoverageSource::Constant(rgb) => [rgb[0], rgb[1], rgb[2], 255],
                ClearOnCoverageSource::TwoCycleCycle0Output => {
                    combined[3] = self.alpha_dither.apply(combined[3], column, row);
                    let read_memory = || {
                        Ok::<_, TexrectExecutionError>(blender_sample(
                            self.format,
                            read_pixel(self.format, dest),
                            None,
                            self.coverage_mode.image_read,
                        ))
                    };
                    let c0 = self
                        .blender
                        .cycle0_plan()
                        .execute(combined, read_memory, shade_alpha)?
                        .rgba;
                    [c0[0], c0[1], c0[2], 255]
                }
            }
        } else {
            combined[3] = self.alpha_dither.apply(combined[3], column, row);
            let read_memory = || {
                Ok::<_, TexrectExecutionError>(blender_sample(
                    self.format,
                    read_pixel(self.format, dest),
                    None,
                    self.coverage_mode.image_read,
                ))
            };
            self.blender
                .plan(self.non_exact_blend_enabled)
                .execute(combined, read_memory, shade_alpha)?
                .rgba
        };
        if self.format == ColorTargetFormat::Rgba16 {
            let (r, g, b) = self
                .rgb_dither
                .apply_rgb(blended[0], blended[1], blended[2], column, row);
            blended[0] = r;
            blended[1] = g;
            blended[2] = b;
        }
        write_pixel(self.format, dest, blended, destination_cov);
        Ok(true)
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
    fn copy_dither_compares_texel_alpha_before_coverage_selection() {
        let regs = TexrectBlendRegisters::default();
        let sample = DitherSample::new(FragmentNoise::seeded(7), 0, 0);
        let passing = (0..16).filter(|&x| sample.byte(x, 0) <= 128).count();
        assert!((1..16).contains(&passing));
        for bits in [1 << 13, (1 << 12) | (1 << 13)] {
            let mode = OtherMode::from_wire((2 << 20) | 0xf0, bits | 3);
            let stages = TexrectFragmentStages::try_new_with_dither(
                mode, regs.blend_color(), Some(sample),
            ).unwrap();
            let terminal = PreparedFragmentTerminal::new(
                ColorTargetFormat::Rgba16, regs.mode_state(mode), stages,
            );
            for alpha in [0, 128, 255] {
                for x in 0..16 {
                    let texel = [255, 255, 255, alpha];
                    let mut plain = [0x5a; 2];
                    let mut exact = plain;
                    terminal.execute_without_coverage(&mut plain, texel, x, 0).unwrap();
                    let outcome = terminal.execute_exact_coverage_outcome(
                        &mut exact, texel, x, 0, Coverage::FULL, Coverage::new(1),
                    ).unwrap();
                    let pass = u32::from(alpha) * 256 > u32::from(sample.byte(x, 0)) * 255;
                    assert_eq!(outcome.wrote_color, pass);
                    assert_eq!(exact, if pass { [0xff; 2] } else { [0x5a; 2] });
                    assert_eq!(plain, exact, "alpha {alpha} at {x}");
                }
            }
        }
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

    /// `CLR_ON_CVG` keeps the memory color only while paraLLEl-RDP's
    /// `coverage_wrap` is clear (`shaders/blender.h` `blender`). With
    /// `IM_RD` clear `decode_memory_color` forces memory coverage to 7, so
    /// `pixel + 7 >= 8` carries for a full fragment (scenario A) and every
    /// partial one (scenario B): each blends and writes, on the general exact
    /// path, the RGBA16 `OpaqueNoRead` fast path, and the sidecar-free path.
    /// Mirrors the reference's
    /// `image_read_disabled_color_on_coverage_blends_full_and_partial_fragments`.
    #[test]
    fn image_read_disabled_color_on_coverage_writes_full_and_partial_fragments() {
        const COMBINED: [u8; 4] = [248, 8, 240, 0x80];
        // RGBA32 keeps stored coverage in alpha bits 5..7: count 3 stores 2.
        const DESTINATION: [u8; 4] = [16, 16, 16, (2 << 5) | 0x10];
        let blend_regs = TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0));
        let high = (3 << 4) | (3 << 6);
        // FORCE_BL, CVG_DST_WRAP, CLR_ON_CVG, `P*A + M*(1-A)` with M = memory.
        let blend_low = pack_cycle1(0, 0, 1, 0) | 0x4000 | 0x0100 | 0x0080;
        // No blend enable, `Combined*0 + Combined*1`: the passthrough plan.
        let opaque_low = pack_cycle1(0, 3, 0, 0) | 0x0100 | 0x0080;
        let terminal_for = |format, low| {
            let other_mode = OtherMode::from_wire(high, low);
            let state = blend_regs.mode_state(other_mode);
            let stages = TexrectFragmentStages::try_new(other_mode, blend_regs.blend_color())
                .expect("admitted mode");
            (
                state,
                stages,
                PreparedFragmentTerminal::new(format, state, stages),
            )
        };
        for format in [ColorTargetFormat::Rgba16, ColorTargetFormat::Rgba32] {
            let bpp = format.bytes_per_pixel() as usize;
            let seeded = || {
                let mut dest = [0u8; 4];
                write_pixel(format, &mut dest[..bpp], DESTINATION, Coverage::new(3));
                dest
            };
            for (low, rgb) in [(blend_low, [132, 12, 128]), (opaque_low, [248, 8, 240])] {
                let (state, stages, terminal) = terminal_for(format, low);
                for count in 1..=Coverage::FULL.count() {
                    let mut actual = seeded();
                    let outcome = terminal
                        .execute_exact_coverage_outcome(
                            &mut actual[..bpp],
                            COMBINED,
                            0,
                            0,
                            Coverage::new(count),
                            Coverage::new(3),
                        )
                        .unwrap();
                    assert_eq!(
                        outcome,
                        FragmentWriteOutcome {
                            destination: Coverage::new(count),
                            wrote_color: true,
                            commit_depth: true,
                        },
                        "{format:?} low={low:#010x} pixel coverage {count}"
                    );
                    let mut oracle = seeded();
                    let oracle_outcome = blend_and_write_pixel_with_coverage_outcome(
                        format,
                        &mut oracle[..bpp],
                        COMBINED,
                        state,
                        stages,
                        0,
                        0,
                        Coverage::new(count),
                        Coverage::new(3),
                        true,
                    );
                    assert_eq!(oracle_outcome, Ok(outcome));
                    assert_eq!(oracle, actual);
                    let written = read_pixel(format, &actual[..bpp]).rgba;
                    assert_eq!(
                        written[..3].iter().map(|c| c >> 3).collect::<Vec<_>>(),
                        rgb.iter().map(|c| c >> 3).collect::<Vec<_>>()
                    );
                }
            }

            // Scenario B without a sidecar: CVG_X_ALPHA scales full coverage
            // by alpha 0x80 to a partial count of 4.
            let (state, stages, terminal) = terminal_for(format, blend_low | 0x1000);
            let mut actual = seeded();
            terminal
                .execute_without_coverage(&mut actual[..bpp], COMBINED, 0, 0)
                .unwrap();
            let mut oracle = seeded();
            blend_and_write_pixel(format, &mut oracle[..bpp], COMBINED, state, stages, 0, 0)
                .unwrap();
            assert_eq!(oracle, actual);
            assert_ne!(actual, seeded(), "{format:?}: the partial fragment writes");
        }

        // `IM_RD` set: 3 + 3 does not wrap, so the memory color stays.
        let (_, _, terminal) = terminal_for(ColorTargetFormat::Rgba32, blend_low | 0x0040);
        let mut dest = [0u8; 4];
        write_pixel(
            ColorTargetFormat::Rgba32,
            &mut dest,
            DESTINATION,
            Coverage::new(3),
        );
        let outcome = terminal
            .execute_exact_coverage_outcome(
                &mut dest,
                COMBINED,
                0,
                0,
                Coverage::new(3),
                Coverage::new(3),
            )
            .unwrap();
        assert_eq!(
            outcome,
            FragmentWriteOutcome {
                destination: Coverage::new(6),
                wrote_color: false,
                commit_depth: true,
            }
        );
    }

    /// With `IM_RD` clear memory coverage reads as 8, so every covered
    /// fragment wraps (paraLLEl-RDP `depth_test.h` `overflow`) and the
    /// terminal follows `coverage_result` with that memory on every path:
    /// `AA_EN` without `FORCE_BL` returns the 1A input unblended, Clamp
    /// stores full under `FORCE_BL` and the pixel count otherwise, Wrap
    /// stores the pixel count, and Save stores full. RGBA16 takes the
    /// `OpaqueNoRead` fast path, RGBA32 the general exact path, and both are
    /// also run without a sidecar.
    #[test]
    fn image_read_disabled_terminal_follows_full_memory_coverage_on_every_path() {
        const COMBINED: [u8; 4] = [248, 8, 240, 0x80];
        const DESTINATION: [u8; 4] = [16, 16, 16, (2 << 5) | 0x10];
        let blend_regs = TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0));
        let high = (3 << 4) | (3 << 6);
        let blend = pack_cycle1(0, 0, 1, 0);
        let passthrough = pack_cycle1(0, 3, 0, 0);
        const AA_EN: u32 = 0x0008;
        const FORCE_BL: u32 = 0x4000;
        const WRAP: u32 = 0x0100;
        const SAVE: u32 = 0x0300;
        // (low, expected destination for pixel `count`, expected RGB)
        let cases: [(u32, fn(u8) -> u8, [u8; 3]); 5] = [
            (blend | AA_EN, |count| count, [248, 8, 240]),
            (blend | AA_EN | WRAP, |count| count, [248, 8, 240]),
            (passthrough | FORCE_BL, |_| 8, [248, 8, 240]),
            (
                passthrough | AA_EN | FORCE_BL | WRAP,
                |count| count,
                [248, 8, 240],
            ),
            (passthrough | SAVE, |_| 8, [248, 8, 240]),
        ];
        for format in [ColorTargetFormat::Rgba16, ColorTargetFormat::Rgba32] {
            let bpp = format.bytes_per_pixel() as usize;
            let seeded = || {
                let mut dest = [0u8; 4];
                write_pixel(format, &mut dest[..bpp], DESTINATION, Coverage::new(3));
                dest
            };
            for (low, destination, rgb) in cases {
                let other_mode = OtherMode::from_wire(high, low);
                let state = blend_regs.mode_state(other_mode);
                let stages = TexrectFragmentStages::try_new(other_mode, blend_regs.blend_color())
                    .expect("admitted mode");
                assert_eq!(require_blendable_mode(state), Ok(()));
                let terminal = PreparedFragmentTerminal::new(format, state, stages);
                assert_eq!(
                    matches!(
                        terminal.fast_rgba16,
                        FastRgba16ExactPath::OpaqueNoRead { .. }
                    ),
                    format == ColorTargetFormat::Rgba16,
                    "{format:?} low={low:#010x} path"
                );
                for count in 1..=Coverage::FULL.count() {
                    let mut actual = seeded();
                    let outcome = terminal
                        .execute_exact_coverage_outcome(
                            &mut actual[..bpp],
                            COMBINED,
                            0,
                            0,
                            Coverage::new(count),
                            Coverage::new(3),
                        )
                        .unwrap();
                    assert_eq!(
                        outcome,
                        FragmentWriteOutcome {
                            destination: Coverage::new(destination(count)),
                            wrote_color: true,
                            commit_depth: true,
                        },
                        "{format:?} low={low:#010x} pixel coverage {count}"
                    );
                    if format == ColorTargetFormat::Rgba32 {
                        assert_eq!(
                            Coverage::from_stored(actual[3] >> 5),
                            outcome.destination,
                            "RGBA32 alpha carries the coverage, low={low:#010x} count {count}"
                        );
                    }
                    let mut oracle = seeded();
                    assert_eq!(
                        blend_and_write_pixel_with_coverage_outcome(
                            format,
                            &mut oracle[..bpp],
                            COMBINED,
                            state,
                            stages,
                            0,
                            0,
                            Coverage::new(count),
                            Coverage::new(3),
                            true,
                        ),
                        Ok(outcome)
                    );
                    assert_eq!(oracle, actual);
                    let written = read_pixel(format, &actual[..bpp]).rgba;
                    assert_eq!(
                        written[..3].iter().map(|c| c >> 3).collect::<Vec<_>>(),
                        rgb.iter().map(|c| c >> 3).collect::<Vec<_>>(),
                        "{format:?} low={low:#010x} pixel coverage {count}"
                    );
                }
                let mut actual = seeded();
                terminal
                    .execute_without_coverage(&mut actual[..bpp], COMBINED, 0, 0)
                    .unwrap();
                let mut oracle = seeded();
                blend_and_write_pixel(format, &mut oracle[..bpp], COMBINED, state, stages, 0, 0)
                    .unwrap();
                assert_eq!(oracle, actual, "{format:?} low={low:#010x} without sidecar");
                let written = read_pixel(format, &actual[..bpp]).rgba;
                assert_eq!(
                    written[..3].iter().map(|c| c >> 3).collect::<Vec<_>>(),
                    vec![31, 1, 30]
                );
            }
        }
    }

    /// Temporary lane gap (fn64/fn64#354): a two-cycle program with `IM_RD`
    /// clear refuses by name, with its state, whenever cycle 0 names memory
    /// color (`P` or `M`) or memory alpha (`B`), as `fn64-render-reference`
    /// does, whatever `FORCE_BL`, `AA_EN` or pass-through classification say.
    /// A memory read only in cycle 1, `IM_RD` set, one-cycle programs and
    /// memory-free two-cycle programs stay admitted.
    #[test]
    fn two_cycle_memory_blend_without_image_read_refuses_by_name() {
        const AA_EN: u32 = 0x0008;
        const IM_RD: u32 = 0x0040;
        const FORCE_BL: u32 = 0x4000;
        let blend_regs = TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0));
        let source_over = pack_cycle1(0, 0, 1, 0);
        let combined_over = pack_cycle2(0, 0, 1, 0);
        let combined_only = pack_cycle2(0, 0, 0, 0);
        let check = |cycle_type: u32, cycle0: u32, cycle1: u32, low: u32| {
            let state = blend_regs.mode_state(OtherMode::from_wire(
                cycle_type << 20,
                cycle0 | cycle1 | low,
            ));
            assert_eq!(require_blendable_mode(state), Ok(()));
            let refused = Err(
                TexrectExecutionError::UnsupportedTwoCycleMemoryBlendHandoff(
                    crate::blend::TwoCycleMemoryHandoff {
                        cycles: [state.cycle(0), state.cycle(1)],
                        force_blend: low & FORCE_BL != 0,
                        antialias: low & AA_EN != 0,
                    },
                ),
            );
            (require_resolved_two_cycle_memory_handoff(state), refused)
        };
        for (cycle0, cycle1, low, case) in [
            (source_over, combined_only, AA_EN, "cycle 0 M = memory"),
            (source_over, combined_only, FORCE_BL, "FORCE_BL"),
            (
                pack_cycle1(1, 0, 3, 0),
                combined_only,
                0,
                "cycle 0 P = memory",
            ),
            (
                pack_cycle1(0, 3, 1, 0),
                combined_only,
                AA_EN,
                "pass-through of memory",
            ),
            (
                pack_cycle1(1, 3, 0, 0),
                combined_only,
                AA_EN,
                "P = memory, passes combined",
            ),
            (
                pack_cycle1(0, 0, 3, 1),
                combined_only,
                FORCE_BL,
                "cycle 0 B = memory alpha",
            ),
            (source_over, combined_over, AA_EN, "both cycles M = memory"),
        ] {
            let (result, refused) = check(1, cycle0, cycle1, low);
            assert_eq!(result, refused, "{case}");
        }
        let message = check(1, pack_cycle1(1, 0, 3, 0), combined_over, FORCE_BL)
            .0
            .unwrap_err()
            .to_string();
        for needle in [
            "fn64/fn64#354",
            "reads memory in cycle 0 and cycle 1;",
            "cycle 0 P=Framebuffer",
            "cycle 1 P=Combined",
            "FORCE_BL=1 AA_EN=0",
        ] {
            assert!(
                message.contains(needle),
                "{needle:?} missing from {message}"
            );
        }
        // Cycle 1 alone reads memory as a one-cycle program does.
        for (cycle0, cycle1, low, case) in [
            (
                pack_cycle1(0, 0, 3, 0),
                combined_over,
                AA_EN,
                "cycle 1 M = memory",
            ),
            (
                pack_cycle1(0, 0, 3, 0),
                pack_cycle2(0, 0, 3, 1),
                FORCE_BL,
                "cycle 1 B = memory alpha",
            ),
            (source_over, combined_over, IM_RD, "IM_RD set"),
            (
                pack_cycle1(0, 0, 3, 0),
                pack_cycle2(3, 0, 0, 2),
                FORCE_BL,
                "no memory in either cycle",
            ),
        ] {
            assert_eq!(check(1, cycle0, cycle1, low).0, Ok(()), "{case}");
        }
        assert_eq!(check(0, source_over, 0, AA_EN).0, Ok(()), "one cycle");
    }

    /// RGBA32's fourth byte round-trips through a memory read. A fully
    /// covered pixel with alpha 0 packs as `0xe0`. A later `P = Framebuffer`
    /// bypass reads that byte back as alpha 0 and coverage 8, so it keeps
    /// `0xe0`. Reading the whole byte as alpha (224) would repack `0xfc`.
    #[test]
    fn rgba32_memory_bypass_keeps_the_stored_alpha_and_coverage() {
        let blend_regs = TexrectBlendRegisters::new(Color4::from_wire(0), Color4::from_wire(0));
        let other_mode = OtherMode::from_wire((3 << 4) | (3 << 6), pack_cycle1(1, 0, 0, 0));
        let state = blend_regs.mode_state(other_mode);
        assert_eq!(require_blendable_mode(state), Ok(()));
        let stages = TexrectFragmentStages::try_new(other_mode, blend_regs.blend_color())
            .expect("admitted mode");
        let terminal = PreparedFragmentTerminal::new(ColorTargetFormat::Rgba32, state, stages);
        let mut dest = [0u8; 4];
        write_pixel(
            ColorTargetFormat::Rgba32,
            &mut dest,
            [10, 20, 30, 0],
            Coverage::FULL,
        );
        assert_eq!(dest, [10, 20, 30, 0xe0]);
        let sample = read_pixel(ColorTargetFormat::Rgba32, &dest);
        assert_eq!((sample.rgba, sample.coverage_count), ([10, 20, 30, 0], 8));
        for draw in 0..2 {
            terminal
                .execute_without_coverage(&mut dest, [200, 100, 50, 255], 0, 0)
                .unwrap();
            assert_eq!(dest, [10, 20, 30, 0xe0], "bypass draw {draw}");
        }
    }

    /// With `IM_RD` clear, `B = FramebufferAlpha` reads the forced full
    /// memory coverage, so no stored count and no sidecar is needed. With
    /// `IM_RD` set it still needs the sidecar.
    #[test]
    fn framebuffer_alpha_without_image_read_needs_no_coverage_sidecar() {
        let blend_regs = TexrectBlendRegisters::new(
            Color4::from_wire(0),
            Color4::from_wire(u32::from_be_bytes([40, 200, 60, 0])),
        );
        let high = (3 << 4) | (3 << 6);
        // FORCE_BL, CVG_DST_WRAP, `P*A + M*MemoryAlpha` with P = combined and
        // M = fog, so B reaches the output.
        let low = pack_cycle1(0, 0, 3, 1) | 0x4000 | 0x0100;
        let without_read = blend_regs.mode_state(OtherMode::from_wire(high, low));
        let with_read = blend_regs.mode_state(OtherMode::from_wire(high, low | 0x0040));
        assert!(without_read.cycle(0).requires_framebuffer_alpha());
        assert_eq!(require_blendable_mode(without_read), Ok(()));
        assert_eq!(
            require_blendable_mode(with_read),
            Err(TexrectExecutionError::UnsupportedBlendFramebufferAlpha)
        );

        let other_mode = OtherMode::from_wire(high, low);
        let stages = TexrectFragmentStages::try_new(other_mode, blend_regs.blend_color())
            .expect("admitted mode");
        let terminal =
            PreparedFragmentTerminal::new(ColorTargetFormat::Rgba32, without_read, stages);
        let combined = [248, 8, 240, 0x80];
        let mut dest = [0u8; 4];
        // A stored count of 1 must not reach the blender: the read is full.
        write_pixel(
            ColorTargetFormat::Rgba32,
            &mut dest,
            [16, 16, 16, 0x10],
            Coverage::new(1),
        );
        terminal
            .execute_without_coverage(&mut dest, combined, 0, 0)
            .unwrap();
        // `FORCE_BL` with `B = FramebufferAlpha` and `IM_RD` clear uses full
        // memory coverage 8 (`a1+1 = 32`, `a0 = (0x80>>3)&0x3c = 16`):
        // `((P*16 + M*32) >> 5) & 0xff` -> `[164, 204, 180]`. Stored count 1
        // (`a1+1 = 4`) would yield `[129, 29, 127]`.
        assert_eq!(
            read_pixel(ColorTargetFormat::Rgba32, &dest).rgba[..3],
            [164, 204, 180]
        );
    }

    #[test]
    fn hw3b_rgb_dither_magic_square_and_bayer_bump_rgba16_on_all_fast_paths() {
        let blend_regs = TexrectBlendRegisters::default();
        // Low 3 bits = 4 for R (16*8+4=132), 2 for G (8*8+2=66), 6 for B (4*8+6=38).
        let combined = [132u8, 66, 38, 255];
        for (dither_bits, mode_enum) in [
            (0u32 << 6, RgbDither::MagicSquare),
            (1u32 << 6, RgbDither::Bayer),
        ] {
            let high = dither_bits | (3 << 4);
            // Exercise OpaqueNoRead (0), AlphaBlend (FORCE_BL+IM_RD), and General (FORCE_BL+IM_RD+CVG_DST_WRAP).
            for low in [
                0u32,
                pack_cycle1(0, 0, 1, 0) | 0x4000 | 0x0040,
                pack_cycle1(0, 0, 1, 0) | 0x4000 | 0x0040 | 0x0100,
            ] {
                let other_mode = OtherMode::from_wire(high, low);
                let state = blend_regs.mode_state(other_mode);
                let stages = TexrectFragmentStages::try_new(other_mode, blend_regs.blend_color())
                    .unwrap();
                let terminal =
                    PreparedFragmentTerminal::new(ColorTargetFormat::Rgba16, state, stages);
                for y in 0..4u32 {
                    for x in 0..4u32 {
                        let threshold =
                            crate::rgb_dither::ordered_tile_value(mode_enum, x as i32, y as i32);
                        let expected_r = 16u16 + u16::from(4 > threshold);
                        let expected_g = 8u16 + u16::from(2 > threshold);
                        let expected_b = 4u16 + u16::from(6 > threshold);
                        let expected_word =
                            (expected_r << 11) | (expected_g << 6) | (expected_b << 1) | 1;

                        let mut fast = [0u8, 1];
                        terminal
                            .execute_without_coverage(&mut fast, combined, x, y)
                            .unwrap();
                        let mut exact = [0u8, 1];
                        terminal
                            .execute_exact_coverage_outcome(
                                &mut exact,
                                combined,
                                x,
                                y,
                                Coverage::FULL,
                                Coverage::FULL,
                            )
                            .unwrap();
                        assert_eq!(
                            u16::from_be_bytes(fast),
                            expected_word,
                            "{mode_enum:?} low={low:#x} ({x},{y}) fast path"
                        );
                        assert_eq!(
                            u16::from_be_bytes(exact),
                            expected_word,
                            "{mode_enum:?} low={low:#x} ({x},{y}) exact path"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn hw3b_alpha_coverage_zero_cvg_without_aa_and_clr_on_cvg_commit_depth() {
        let blend_regs = TexrectBlendRegisters::new(
            Color4::from_wire(0x00f8_00ff), // green blend color
            Color4::from_wire(0x0000_f8ff), // blue fog color
        );
        let high = (3 << 6) | (3 << 4);

        // 1. `!AA_EN` retains pixel_coverage == 0 (CVG_X_ALPHA with alpha=0);
        //    `AA_EN` discards it.
        let no_aa_low = 0x1000 | 0x2000; // CVG_X_ALPHA | ALPHA_CVG_SEL, AA_EN=0
        let no_aa_mode = OtherMode::from_wire(high, no_aa_low);
        let no_aa_term = PreparedFragmentTerminal::new(
            ColorTargetFormat::Rgba16,
            blend_regs.mode_state(no_aa_mode),
            TexrectFragmentStages::try_new(no_aa_mode, blend_regs.blend_color()).unwrap(),
        );
        let mut buf = [0u8, 1];
        let out = no_aa_term
            .execute_exact_coverage_outcome(
                &mut buf,
                [248, 0, 0, 0],
                0,
                0,
                Coverage::FULL,
                Coverage::FULL,
            )
            .unwrap();
        assert!(out.wrote_color, "!AA_EN must not discard zero coverage");
        assert!(out.commit_depth);
        assert_eq!(u16::from_be_bytes(buf) >> 11, 31);

        let aa_mode = OtherMode::from_wire(high, no_aa_low | 0x0008);
        let aa_term = PreparedFragmentTerminal::new(
            ColorTargetFormat::Rgba16,
            blend_regs.mode_state(aa_mode),
            TexrectFragmentStages::try_new(aa_mode, blend_regs.blend_color()).unwrap(),
        );
        let mut aa_buf = [0u8, 1];
        let aa_out = aa_term
            .execute_exact_coverage_outcome(
                &mut aa_buf,
                [248, 0, 0, 0],
                0,
                0,
                Coverage::FULL,
                Coverage::FULL,
            )
            .unwrap();
        assert!(!aa_out.wrote_color, "AA_EN must discard zero coverage");
        assert!(!aa_out.commit_depth);

        // 2. `CLR_ON_CVG` without coverage wrap returns final cycle's `M`
        //    (here Blend = green) and STILL sets `commit_depth = true`.
        let clr_low = pack_cycle1(0, 0, 2, 0) | 0x0080 | 0x0040 | 0x4000; // M=Blend, CLR_ON_CVG, IM_RD, FORCE_BL
        let clr_mode = OtherMode::from_wire(high, clr_low);
        let clr_term = PreparedFragmentTerminal::new(
            ColorTargetFormat::Rgba16,
            blend_regs.mode_state(clr_mode),
            TexrectFragmentStages::try_new(clr_mode, blend_regs.blend_color()).unwrap(),
        );
        let mut clr_buf = [0u8; 2];
        let clr_out = clr_term
            .execute_exact_coverage_outcome(
                &mut clr_buf,
                [248, 0, 0, 255],
                0,
                0,
                Coverage::new(3),
                Coverage::new(4), // 3 + 4 = 7 <= 8 -> no wrap!
            )
            .unwrap();
        assert!(clr_out.wrote_color);
        assert!(clr_out.commit_depth, "CLR_ON_CVG must still commit depth");
        assert_eq!((u16::from_be_bytes(clr_buf) >> 6) & 0x1f, 31);
        assert_eq!(u16::from_be_bytes(clr_buf) >> 11, 0);

        // 3. `Rgba16` memory read zero-extends (`c5 << 3`), so a 0%-alpha
        //    source-over quad under MagicSquare never bumps the background.
        let dither_mode = OtherMode::from_wire(
            0u32 | (3 << 4),
            pack_cycle1(0, 0, 1, 0) | 0x4000 | 0x0040,
        );
        let dither_term = PreparedFragmentTerminal::new(
            ColorTargetFormat::Rgba16,
            blend_regs.mode_state(dither_mode),
            TexrectFragmentStages::try_new(dither_mode, blend_regs.blend_color()).unwrap(),
        );
        let bg_word = (16u16 << 11) | (24u16 << 6) | (31u16 << 1) | 1;
        for y in 0..4u32 {
            for x in 0..4u32 {
                let mut px = bg_word.to_be_bytes();
                dither_term
                    .execute_without_coverage(&mut px, [255, 255, 255, 0], x, y)
                    .unwrap();
                assert_eq!(
                    u16::from_be_bytes(px),
                    bg_word,
                    "0%-alpha blend under MagicSquare must preserve RGBA16 background at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn hw3b_r2_two_cycle_clr_on_cvg_m_combined_preserves_cycle0_composite() {
        let blend_regs = TexrectBlendRegisters::default();
        // TwoCycle (1 << 20), G_CD_DISABLE (3 << 6), G_AD_DISABLE (3 << 4).
        let high = (1 << 20) | (3 << 6) | (3 << 4);
        // Cycle 0: source-over P=Combined(0), A=Combined(0), M=Framebuffer(1), B=OneMinusA(0).
        // Cycle 1: M=Combined(0) -> P=Combined(0), A=Combined(0), M=Combined(0), B=OneMinusA(0).
        // Flags: CLR_ON_CVG (0x80) | IM_RD (0x40) | FORCE_BL (0x4000) | CVG_DST_WRAP (0x100).
        let low = pack_cycle1(0, 0, 1, 0) | pack_cycle2(0, 0, 0, 0) | 0x41c0;
        let mode = OtherMode::from_wire(high, low);
        let state = blend_regs.mode_state(mode);
        let stages = TexrectFragmentStages::try_new(mode, blend_regs.blend_color()).unwrap();
        let terminal = PreparedFragmentTerminal::new(ColorTargetFormat::Rgba32, state, stages);

        // Non-wrapping coverage: prim_cov=3 + mem_cov=4 = 7 <= 8 (`!wraps`).
        let mut seed = [0u8; 4];
        write_pixel(
            ColorTargetFormat::Rgba32,
            &mut seed,
            [200, 40, 16, 255],
            Coverage::new(4),
        );
        let combined = [40, 200, 240, 128]; // ~50% alpha

        let mut actual_buf = seed;
        let actual = terminal
            .execute_exact_coverage_outcome(
                &mut actual_buf,
                combined,
                0,
                0,
                Coverage::new(3),
                Coverage::new(4),
            )
            .unwrap();
        let mut oracle_buf = seed;
        let oracle = blend_and_write_pixel_with_coverage_outcome(
            ColorTargetFormat::Rgba32,
            &mut oracle_buf,
            combined,
            state,
            stages,
            0,
            0,
            Coverage::new(3),
            Coverage::new(4),
            true,
        )
        .unwrap();

        assert_eq!(actual, oracle);
        assert_eq!(actual_buf, oracle_buf);
        assert!(actual.wrote_color);
        assert!(actual.commit_depth);
        // Must be the Cycle-0 ~50% blend (~[120, 120, 128]), NOT raw `combined` [40, 200, 240]!
        let rgb = &actual_buf[0..3];
        assert_ne!(rgb, &combined[0..3], "must not drop Cycle-0 composite");
        assert!((rgb[0] as i16 - 120).abs() <= 1, "R={}", rgb[0]);
        assert!((rgb[1] as i16 - 120).abs() <= 1, "G={}", rgb[1]);
        assert!((rgb[2] as i16 - 128).abs() <= 1, "B={}", rgb[2]);
    }

    #[test]
    fn two_cycle_fog_fast_paths_match_general_oracle_bit_for_bit() {
        // Modes covering 2-cycle Fog+Opaque (ShadeAlpha / FogAlpha / Combined)
        // and 2-cycle Fog+AlphaBlend across RGB/Alpha dither & coverage combos.
        let modes = [
            // Fog * ShadeAlpha + Combined * (1 - A); Cycle 1 Bypass (opaque Z-buf)
            (0x0018_acc0u32, 0xc811_2220u32),
            (0x0018_ac00u32, 0xc811_2230u32),
            // Fog * FogAlpha + Combined * (1 - A); Cycle 1 Source-Over XLU
            (0x0010_2ca0u32, 0xc410_4a54u32),
            // Fog * ShadeAlpha + Combined * (1 - A); Cycle 1 Source-Over XLU
            (0x0018_2ca0u32, 0xc810_4a50u32),
            // AA + IM_RD + Fog + Source-Over (tests both blend_enabled=true and false)
            (0x0018_2ca0u32, 0xc810_4a58u32),
            // CLR_ON_CVG + Fog + Source-Over
            (0x0018_2ca0u32, 0xc810_4ad8u32),
        ];
        for (hi, lo) in modes {
            let other_mode = OtherMode::from_wire(hi, lo);
            let state = BlendModeState {
                other_mode,
                blend_color_register: [12, 34, 56, 78],
                fog_color: [200, 140, 80, 117],
            };
            let stages = TexrectFragmentStages::try_new(
                other_mode,
                crate::state::Color4::from_wire(u32::from_be_bytes(state.blend_color_register)),
            )
            .expect("admitted mode");
            let terminal = PreparedFragmentTerminal::new(ColorTargetFormat::Rgba16, state, stages);
            assert!(
                matches!(
                    terminal.fast_rgba16,
                    FastRgba16ExactPath::TwoCycleFogOpaque { .. }
                        | FastRgba16ExactPath::TwoCycleFogAlphaBlend { .. }
                ),
                "expected 2-cycle fog fast path for {hi:#010x}/{lo:#010x}, got {:?}",
                terminal.fast_rgba16
            );

            for &(combined, shade_alpha, prim_cov, mem_cov, x, y, seed_rgb) in &[
                ([255, 0, 128, 0], 0u8, 8u8, 8u8, 0u32, 0u32, [40u8, 80, 120]),
                ([12, 234, 56, 128], 127, 4, 4, 1, 2, [200, 100, 50]),
                ([240, 200, 160, 255], 255, 8, 2, 3, 3, [16, 32, 64]),
                ([99, 177, 45, 73], 191, 3, 6, 2, 1, [248, 8, 136]),
                ([0, 0, 0, 255], 64, 0, 8, 0, 3, [120, 120, 120]),
            ] {
                let mut seed = [0u8; 2];
                write_pixel(
                    ColorTargetFormat::Rgba16,
                    &mut seed,
                    [seed_rgb[0], seed_rgb[1], seed_rgb[2], 255],
                    Coverage::new(mem_cov),
                );
                let mut fast_buf = seed;
                let fast = terminal
                    .execute_exact_coverage_outcome_with_shade_alpha(
                        &mut fast_buf,
                        combined,
                        x,
                        y,
                        Coverage::new(prim_cov),
                        Coverage::new(mem_cov),
                        shade_alpha,
                    )
                    .unwrap();
                let mut general_buf = seed;
                let general = terminal
                    .execute_exact_coverage_outcome_general(
                        &mut general_buf,
                        combined,
                        x,
                        y,
                        terminal.pixel_coverage(Coverage::new(prim_cov), combined[3]),
                        Coverage::new(mem_cov),
                        shade_alpha,
                    )
                    .unwrap();
                assert_eq!(
                    fast, general,
                    "outcome mismatch for {hi:#010x}/{lo:#010x} combined={combined:?} shade_a={shade_alpha}"
                );
                assert_eq!(
                    fast_buf, general_buf,
                    "bytes mismatch for {hi:#010x}/{lo:#010x} combined={combined:?} shade_a={shade_alpha}"
                );
            }
        }
    }
}
