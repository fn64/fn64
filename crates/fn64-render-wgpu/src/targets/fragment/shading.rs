use super::*;

/// Which primitive a combiner admission is gating, named in every refusal
/// so a triangle's refusal never reads as a texture rectangle's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CombinerPrimitive {
    TextureRectangle,
    Triangle,
    FillRectangle,
}

impl core::fmt::Display for CombinerPrimitive {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::TextureRectangle => "texture rectangle",
            Self::Triangle => "triangle",
            Self::FillRectangle => "combined fill rectangle",
        })
    }
}

/// Where a combiner's `LOD_FRACTION` selector would read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LodFractionSource {
    /// No LOD stage runs for this primitive, so the selector is refused.
    Unavailable,
    /// Non-textured primitive (`FillRectangle`) with no per-pixel LOD stage:
    /// hardware evaluates `LOD_FRACTION` as `0.0`.
    Zero,
    /// The primitive's LOD stage (`targets::raw_triangle::lod`) supplies a
    /// constant or per-pixel value.
    PerPixelLodStage,
}

/// The complete tile state one texrect samples through -- the typed
/// counterpart of `PlanCollector`'s neutral `SetTile`/`SetTileSize`
/// snapshot, converted once at the executor boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexrectTileBinding {
    descriptor: TileDescriptor,
    size: TileSize,
    /// Some part of this binding is power-on state, not a `SetTile`/
    /// `SetTileSize` the stream staged.
    power_on: bool,
}

impl TexrectTileBinding {
    /// Converts `fn64_render`'s neutral `SetTile`/`SetTileSize` mirrors --
    /// the only shape a plan-walking visitor sees -- into this crate's typed
    /// tile pair.
    ///
    /// Field-for-field, with each field's own range check kept
    /// (`TmemWordAddress::try_new`'s nine-bit field,
    /// `TileCoordinate::try_new`'s twelve-bit field): the neutral mirrors are
    /// plain integers, so widening them into the typed newtypes without
    /// their checks would be the one place a wire value could escape the
    /// range its type promises.
    ///
    /// Deliberately carries `palette`, which
    /// [`crate::TileBindingParams::from_neutral`] does not: that struct is a
    /// GPU uniform layout and CI4 palette selection is not one of its
    /// fields, whereas the CPU reader's indexed path requires it.
    pub fn try_from_neutral(
        descriptor: fn64_render::NeutralTileDescriptor,
        size: fn64_render::NeutralTileSize,
    ) -> Result<Self, &'static str> {
        Ok(Self {
            descriptor: TileDescriptor::from_neutral_parts(
                neutral_image_format(descriptor.format),
                neutral_pixel_size(descriptor.size),
                descriptor.line_words,
                TmemWordAddress::try_new(descriptor.tmem_word_address)?,
                descriptor.palette,
                TileAddressMode::from_mirror_clamp(
                    descriptor.t_mode.mirror,
                    descriptor.t_mode.clamp,
                ),
                descriptor.mask_t,
                descriptor.shift_t,
                TileAddressMode::from_mirror_clamp(
                    descriptor.s_mode.mirror,
                    descriptor.s_mode.clamp,
                ),
                descriptor.mask_s,
                descriptor.shift_s,
            ),
            size: TileSize::from_coordinates(
                TileCoordinate::try_new(size.low_s)?,
                TileCoordinate::try_new(size.low_t)?,
                TileCoordinate::try_new(size.high_s)?,
                TileCoordinate::try_new(size.high_t)?,
            ),
            power_on: false,
        })
    }

    pub(crate) const fn new(descriptor: TileDescriptor, size: TileSize) -> Self {
        Self {
            descriptor,
            size,
            power_on: false,
        }
    }

    /// One neutral `SetTile`/`SetTileSize` slot. A wholly undefined slot is
    /// `Ok(None)`; a half-defined one reads its missing half as power-on
    /// zero. Neither counts a diag here: a draw counts one only when it
    /// samples the tile ([`Self::or_power_on`]). `Err` when a defined field
    /// is out of range.
    pub(crate) fn try_from_neutral_slot(
        slot: (
            Option<fn64_render::NeutralTileDescriptor>,
            Option<fn64_render::NeutralTileSize>,
        ),
    ) -> Result<Option<Self>, &'static str> {
        let (descriptor, size) = match slot {
            (None, None) => return Ok(None),
            (Some(descriptor), Some(size)) => (descriptor, size),
            (descriptor, size) => {
                let binding = Self::try_from_neutral(
                    descriptor.unwrap_or(POWER_ON_NEUTRAL_TILE.0),
                    size.unwrap_or(POWER_ON_NEUTRAL_TILE.1),
                )?;
                return Ok(Some(Self {
                    power_on: true,
                    ..binding
                }));
            }
        };
        Self::try_from_neutral(descriptor, size).map(Some)
    }

    /// The tile no `SetTile`/`SetTileSize` defined: the all-zero descriptor
    /// and extent (docs/HARDWARE-AMBIGUITY.md, "Power-on TMEM and tile
    /// state"). Counts nothing; see [`Self::or_power_on`].
    pub(crate) fn power_on() -> Self {
        let (descriptor, size) = POWER_ON_NEUTRAL_TILE;
        Self {
            power_on: true,
            ..Self::try_from_neutral(descriptor, size).expect("all-zero tile fields are in range")
        }
    }

    /// The tile a draw samples: `tile`, or [`Self::power_on`] when nothing
    /// defined it. A binding with any power-on part counts one
    /// `NeverWritten` diag at `site`, so titles that lean on undefined tile
    /// state still rank. Call it once per draw, on the lane that draws.
    pub(crate) fn or_power_on(tile: Option<Self>, site: &'static str) -> Self {
        let binding = tile.unwrap_or_else(Self::power_on);
        binding.count_power_on(site);
        binding
    }

    /// Counts the `NeverWritten` diag for a binding a draw samples, if any
    /// part of it is power-on state.
    pub(crate) fn count_power_on(self, site: &'static str) {
        if self.power_on {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, site);
        }
    }

    /// Whether any part of this binding is power-on state.
    pub(crate) const fn reads_power_on(self) -> bool {
        self.power_on
    }

    pub const fn descriptor(self) -> TileDescriptor {
        self.descriptor
    }

    pub const fn size(self) -> TileSize {
        self.size
    }
}

/// The neutral `SetTile`/`SetTileSize` pair of a tile nothing defined: every
/// field zero, which is RGBA at 4 bits (decoded as I4) over TMEM word 0.
pub(crate) const POWER_ON_NEUTRAL_TILE: (
    fn64_render::NeutralTileDescriptor,
    fn64_render::NeutralTileSize,
) = {
    let wrap = fn64_render::NeutralTileAddressMode {
        mirror: false,
        clamp: false,
    };
    (
        fn64_render::NeutralTileDescriptor {
            format: fn64_render::NeutralImageFormat::Rgba,
            size: fn64_render::NeutralPixelSize::Bits4,
            line_words: 0,
            tmem_word_address: 0,
            palette: 0,
            s_mode: wrap,
            mask_s: 0,
            shift_s: 0,
            t_mode: wrap,
            mask_t: 0,
            shift_t: 0,
        },
        fn64_render::NeutralTileSize {
            low_s: 0,
            low_t: 0,
            high_s: 0,
            high_t: 0,
        },
    )
};

/// Candidate `SetTile`/`SetTileSize` bindings snapshotted at a
/// `TextureRectangle`'s stream position.
///
/// Either slot may be `None` when no `SetTile`/`SetTileSize` was staged; the
/// executor binds [`TexrectTileBinding::or_power_on`] for a slot the active
/// cycle/combiner references, and samples no other slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TexrectTileBindings {
    pub tile0: Option<TexrectTileBinding>,
    pub tile1: Option<TexrectTileBinding>,
}

impl TexrectTileBindings {
    pub const fn new(
        tile0: Option<TexrectTileBinding>,
        tile1: Option<TexrectTileBinding>,
    ) -> Self {
        Self { tile0, tile1 }
    }

    #[cfg(test)]
    pub const fn single(tile0: TexrectTileBinding) -> Self {
        Self {
            tile0: Some(tile0),
            tile1: None,
        }
    }
}

/// Which tile slots an active primitive cycle + combiner program actually samples.
///
/// In `Copy` cycle a `TextureRectangle` always samples `tile0` (no combiner).
/// In `OneCycle` and `TwoCycle` modes, tile descriptors and TMEM are only
/// consulted for the tile slot(s) referenced by the evaluated combiner slice(s)
/// (including the two-cycle second-slice `TEXEL0`/`TEXEL1` swap).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CombinerTileUsage {
    None,
    Tile0Only,
    Tile1Only,
    BothTiles,
}

impl CombinerTileUsage {
    pub const fn from_slots(tile0: bool, tile1: bool) -> Self {
        match (tile0, tile1) {
            (false, false) => Self::None,
            (true, false) => Self::Tile0Only,
            (false, true) => Self::Tile1Only,
            (true, true) => Self::BothTiles,
        }
    }

    pub const fn needs_tile0(self) -> bool {
        matches!(self, Self::Tile0Only | Self::BothTiles)
    }

    pub const fn needs_tile1(self) -> bool {
        matches!(self, Self::Tile1Only | Self::BothTiles)
    }

    pub const fn needs_any(self) -> bool {
        !matches!(self, Self::None)
    }
}

fn neutral_image_format(format: fn64_render::NeutralImageFormat) -> ImageFormat {
    match format {
        fn64_render::NeutralImageFormat::Rgba => ImageFormat::Rgba,
        fn64_render::NeutralImageFormat::Yuv => ImageFormat::Yuv,
        fn64_render::NeutralImageFormat::ColorIndex => ImageFormat::ColorIndex,
        fn64_render::NeutralImageFormat::IntensityAlpha => ImageFormat::IntensityAlpha,
        fn64_render::NeutralImageFormat::Intensity => ImageFormat::Intensity,
        fn64_render::NeutralImageFormat::Reserved(format) => ImageFormat::Reserved(format),
    }
}

fn neutral_pixel_size(size: fn64_render::NeutralPixelSize) -> PixelSize {
    match size {
        fn64_render::NeutralPixelSize::Bits4 => PixelSize::Bits4,
        fn64_render::NeutralPixelSize::Bits8 => PixelSize::Bits8,
        fn64_render::NeutralPixelSize::Bits16 => PixelSize::Bits16,
        fn64_render::NeutralPixelSize::Bits32 => PixelSize::Bits32,
    }
}

/// The one-cycle shading state a texrect's fragments are combined with:
/// the `SetCombine` program current at the texrect's own stream position,
/// plus the two constant color registers the measured programs read.
///
/// Constructed by [`Self::try_new`], which refuses -- by name, before any
/// pixel is written -- every combiner selector this executor does not
/// evaluate.
///
/// `Primitive` and `Environment` are **not** `Option`: they name RDP
/// registers, which always hold a value (zero until the guest writes one).
/// `fn64-render-reference` models the constant color registers as
/// zero-initialized `[u8; 4]` (`gbi/state.rs:227`, `:387`) and RT64's own
/// C++ zero-initializes `primColor`/`envColor` at
/// `src/hle/rt64_state.cpp:126-129`. The refusal this replaced invented an
/// "unset" state the hardware has no way to be in.
///
/// This is a different question from the selector refusals above, which
/// stay: a register's power-on zero is its **real content**.
/// `K4`/`K5`/`KeyCenter`/`KeyScale` read the `SetConvert`/`SetKey*`
/// registers, which only a caller that snapshots them per draw can supply
/// ([`TexrectShading::with_constants`]). `Noise` has no register behind it:
/// it reads [`FragmentNoise`], seeded per draw by
/// [`TexrectShading::with_noise_draw`] and
/// [`TexrectShading::with_noise_target_generation`].
///
/// Not a `CombinerInputs` itself: that struct is per-pixel (its `tex_val0`
/// changes on every texel), whereas this is the per-rectangle half. The
/// per-pixel half is assembled inside the sampling loop from this plus the
/// sampled texel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexrectShading {
    combine: CombineParams,
    env_color: Color4,
    prim_color: PrimColor,
    /// The `SetConvert`/`SetKey*` registers at the draw's stream position,
    /// or `None` for a caller that does not track them: `K4`/`K5`/
    /// `KEY_CENTER`/`KEY_SCALE` are then refused by name.
    constants: Option<crate::state::CombinerConstantRegisters>,
    /// Which of those registers (and whether `NOISE`) the validated
    /// program's evaluated slices read, recorded by
    /// [`Self::validate_combiner_program_for_tiles`].
    constant_reads: ConstantRegisterReads,
    noise: FragmentNoise,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ConstantRegisterReads {
    convert: bool,
    key: bool,
    noise: bool,
}

impl ConstantRegisterReads {
    fn note(&mut self, input: ColorInput) {
        self.convert |= matches!(input, ColorInput::K4 | ColorInput::K5);
        self.key |= matches!(input, ColorInput::KeyCenter | ColorInput::KeyScale);
        self.noise |= matches!(input, ColorInput::Noise);
    }

    const fn any(self) -> bool {
        self.convert || self.key
    }
}

/// Every color selector this executor evaluates.
///
/// The first five were measured against WM2000's entire
/// boot-through-attract window (`docs/rt64/RT64-WM2000-CYCLE-MODES.md` §2): its
/// 2,520 texrects run exactly two programs, and between them they read only
/// those. Everything else is refused by name so a future title gets a loud
/// error instead of wrong pixels -- `Shade` in particular, which this
/// executor has no vertex-interpolated color to supply and would otherwise
/// silently combine against zero.
///
/// **The last four are admitted on a different ground, and the distinction
/// is the whole point of this comment.** They are not measured in WM2000's
/// window; they are admitted because each resolves to a component of a
/// value this executor *already sources from a real wire register*, so
/// evaluating them invents nothing:
///
/// - `Texel0Alpha` is `texel0[3]`, the alpha of the very texel the sampling
///   loop decodes for `Texel0` (`combiner.rs`'s `resolve_color_input`).
/// - `PrimitiveAlpha` is `prim_color[3]` and `EnvAlpha` is `env_color[3]`.
///   Both registers are already required to be set -- a program reading
///   them with no wire command staged is
///   [`TexrectExecutionError::UnsetConstantRegister`], not a black default.
/// - `PrimLodFrac` is `PrimColor::lod().lod_frac_normalized()`, wired into
///   `CombinerInputs` by `combiner_inputs_from_fragment_registers` from the
///   same `SetPrimColor` word that supplies `Primitive`.
///
/// `docs/rt64/RT64-LANE-DIVERGENCES.md` D4/D30: `Texel1` and `Texel1Alpha`
/// (plus `AlphaInput::Texel1`) are admitted on `TextureRectangle` and textured
/// `RawTriangle`. Under `G_TL_LOD`, detail rectangles and triangles can
/// select a different pair at each pixel. Non-LOD draws sample
/// `tile1 = (tile_index + 1) & 7` when
/// referenced (binding the power-on all-zero tile, with a `NeverWritten`
/// diag, if `tile1` has no `SetTile`/`SetTileSize`). An untextured
/// `RawTriangle` passes `texel1_available = false` and refuses
/// `Texel1`/`Texel1Alpha`; a combined `FillRectangle` passes `true` and reads
/// the zero texel for both (`docs/HARDWARE-AMBIGUITY.md` entry 12).
/// `Noise` is admitted for every primitive, outside this list: it reads the
/// per-fragment [`FragmentNoise`] policy (the manual's per-pixel random value,
/// whose generator is unpublished), never [`TexrectShading::base_inputs`]'
/// zero, and every draw that reads it counts the Unmodeled diag
/// `rdp.combiner_noise_policy`. `K4`, `K5`, `KeyCenter` and `KeyScale` are admitted, outside
/// this list, only when the caller supplied the draw's `SetConvert`/`SetKey*`
/// snapshot. `LodFraction` is admitted where the caller passes
/// [`LodFractionSource::PerPixelLodStage`] (triangles and texture rectangles
/// running `targets::raw_triangle::lod` under `G_TL_LOD` or a two-cycle
/// combiner reading `LOD_FRACTION`) or [`LodFractionSource::Zero`] (combined
/// fills). One-cycle draws without `G_TL_LOD` pass
/// [`LodFractionSource::Unavailable`] and refuse it by name.
pub(in crate::targets) const ADMITTED_COLOR_INPUTS: [ColorInput; 11] = [
    ColorInput::Texel0,
    ColorInput::Texel1,
    ColorInput::Primitive,
    ColorInput::Environment,
    ColorInput::One,
    ColorInput::Zero,
    ColorInput::Texel0Alpha,
    ColorInput::Texel1Alpha,
    ColorInput::PrimitiveAlpha,
    ColorInput::EnvAlpha,
    ColorInput::PrimLodFrac,
];

/// [`ADMITTED_COLOR_INPUTS`]' alpha counterpart, same measurement and same
/// rationale -- including `AlphaInput::Texel1` (gated on `texel1_available`)
/// and `PrimLodFrac`. The alpha enum has no `*Alpha` variants: an alpha
/// selector already resolves to a scalar, so `AlphaInput::Primitive` *is*
/// `prim_color[3]`.
pub(in crate::targets) const ADMITTED_ALPHA_INPUTS: [AlphaInput; 7] = [
    AlphaInput::Texel0,
    AlphaInput::Texel1,
    AlphaInput::Primitive,
    AlphaInput::Environment,
    AlphaInput::One,
    AlphaInput::Zero,
    AlphaInput::PrimLodFrac,
];

/// Which combiner bitfield slices a program's cycle mode actually
/// evaluates, and therefore which ones must be validated.
///
/// Validating a slice that never runs would refuse programs the RDP
/// executes; skipping one that does run would admit a program and then
/// evaluate selectors nothing checked. The mapping is RT64's own: one-cycle
/// mode reads the *second*-cycle slice (`run`:
/// `runCycle(inputs, twoCycle ? 0 : 1, twoCycle, ...)`), so the first slice
/// of a one-cycle program is dead bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CombinerProgramCycles {
    /// One-cycle mode: only the second-cycle slice runs.
    OnlySecondSlice,
    /// Two-cycle mode: the first slice runs, then the second over its
    /// result.
    BothSlices,
}

impl CombinerProgramCycles {
    /// Maps an RDP [`CycleType`] onto the evaluated combiner slices, returning
    /// `None` for bypass modes (`Copy` and `Fill`).
    pub(crate) const fn from_cycle_type(cycle_type: CycleType) -> Option<Self> {
        match cycle_type {
            CycleType::OneCycle => Some(Self::OnlySecondSlice),
            CycleType::TwoCycle => Some(Self::BothSlices),
            CycleType::Copy | CycleType::Fill => None,
        }
    }

    /// The slices this mode evaluates, in evaluation order.
    fn evaluated_slices(self) -> &'static [CombinerProgramSlice] {
        match self {
            Self::OnlySecondSlice => &[CombinerProgramSlice::OnlyCycleOfOneCycleMode],
            Self::BothSlices => &[
                CombinerProgramSlice::FirstOfTwoCycles,
                CombinerProgramSlice::SecondOfTwoCycles,
            ],
        }
    }
}

/// One evaluated pass, named the same way
/// [`crate::combiner`]'s own private `CyclePass` is -- this is the
/// admission-side mirror of that evaluation-side enum, and the two must
/// agree on which bitfield slice each pass reads or the gate would check a
/// program the combiner never runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CombinerProgramSlice {
    OnlyCycleOfOneCycleMode,
    FirstOfTwoCycles,
    SecondOfTwoCycles,
}

impl CombinerProgramSlice {
    /// `decodeColorInput`/`decodeAlphaInput`'s `secondCycleInputs` selector,
    /// identical to `combiner::CyclePass::bitfield_second_cycle`.
    const fn reads_second_bitfield_slice(self) -> bool {
        !matches!(self, Self::FirstOfTwoCycles)
    }

    /// Whether `Combined`/`CombinedAlpha` names a value this executor can
    /// resolve in this pass.
    ///
    /// **True in every slice, including cycle 0 of two-cycle mode.** The
    /// authority is RT64's pinned `5473732a`,
    /// `src/shared/rt64_color_combiner.h`:
    ///
    /// - `fromColorInput`'s `case C_COMBINED: return combinerColor.rgb;`
    ///   (lines 470-471) and `fromAlphaInput`'s `case A_COMBINED: return
    ///   combinerAlpha;` (lines 517-518) are **unconditional**. RT64 has no
    ///   refusal, no cycle guard and no special case for the selector.
    /// - `run()` (line 611) zero-initializes `combinerColor = float4(0, 0,
    ///   0, 0)` (line 612) before both one-cycle and two-cycle cycle-0
    ///   evaluation, and gates the cross-cycle input wrap on
    ///   `const bool secondCycle = twoCycle && secondCycleInputs` (line 577).
    ///
    /// Both CPU evaluators (`combiner.rs`'s `run_one_cycle`, `run_two_cycle`,
    /// `PreparedTwoCycleCombiner`, `PreparedCombiner`) and the GPU WGSL shader
    /// (`shaders/color_combiner.wgsl`'s `run_combiner`) initialize cycle 0's
    /// accumulator to `[0.0; 4]` with no wrap, so cycle 0 `COMBINED` /
    /// `COMBINED_ALPHA` reads `0.0` identically across CPU and GPU
    /// (`docs/HARDWARE-AMBIGUITY.md`).
    const fn resolves_the_combined_selector(self) -> bool {
        let _ = self;
        true
    }

    /// `Shade` and `ShadeAlpha` are admitted for every primitive. A shaded raw
    /// triangle interpolates them from its own coefficient planes. A primitive
    /// that carries no shade coefficient words (a texture or fill rectangle,
    /// or an unshaded raw triangle) reads zero, the value in
    /// [`TexrectShading::base_inputs`]. The rectangle is internally a
    /// triangle with zero edge slopes, so both cases get the same rule.
    fn admits_color(
        self,
        input: ColorInput,
        texel0_available: bool,
        texel1_available: bool,
        lod_fraction: LodFractionSource,
        constants_tracked: bool,
    ) -> bool {
        if matches!(
            input,
            ColorInput::K4 | ColorInput::K5 | ColorInput::KeyCenter | ColorInput::KeyScale
        ) {
            return constants_tracked;
        }
        if matches!(input, ColorInput::LodFraction) {
            return matches!(
                lod_fraction,
                LodFractionSource::PerPixelLodStage | LodFractionSource::Zero
            );
        }
        if matches!(input, ColorInput::Combined | ColorInput::CombinedAlpha) {
            return self.resolves_the_combined_selector();
        }
        if matches!(
            input,
            ColorInput::Shade | ColorInput::ShadeAlpha | ColorInput::Noise
        ) {
            return true;
        }
        // An UNTEXTURED raw triangle has no texel, so a program selecting
        // Texel0 would combine against a fabricated zero -- the exact
        // substitution every other refusal here exists to prevent. (The
        // production plan first gives such a triangle zero texture
        // coefficients, so it samples its tile at S = T = 0.) Likewise,
        // single-tile primitives (`RawTriangle`, combined `FillRectangle`) pass
        // `texel1_available = false`, while `TextureRectangle` supplies
        // `tile1 = (tile_index + 1) & 7` when referenced.
        if !texel0_available && matches!(input, ColorInput::Texel0 | ColorInput::Texel0Alpha) {
            return false;
        }
        if !texel1_available && matches!(input, ColorInput::Texel1 | ColorInput::Texel1Alpha) {
            return false;
        }
        ADMITTED_COLOR_INPUTS
            .iter()
            .any(|admitted| core::mem::discriminant(admitted) == core::mem::discriminant(&input))
    }

    fn admits_alpha(
        self,
        input: AlphaInput,
        texel0_available: bool,
        texel1_available: bool,
        lod_fraction: LodFractionSource,
    ) -> bool {
        if matches!(input, AlphaInput::LodFraction) {
            return matches!(
                lod_fraction,
                LodFractionSource::PerPixelLodStage | LodFractionSource::Zero
            );
        }
        if matches!(input, AlphaInput::Combined) {
            return self.resolves_the_combined_selector();
        }
        if matches!(input, AlphaInput::Shade) {
            return true;
        }
        if !texel0_available && matches!(input, AlphaInput::Texel0) {
            return false;
        }
        if !texel1_available && matches!(input, AlphaInput::Texel1) {
            return false;
        }
        ADMITTED_ALPHA_INPUTS
            .iter()
            .any(|admitted| core::mem::discriminant(admitted) == core::mem::discriminant(&input))
    }
}

impl TexrectShading {
    /// Validates that `combine`'s one-cycle program reads only selectors
    /// this executor evaluates, and that every constant register it does
    /// read is actually set.
    ///
    /// `second_cycle = true` throughout, matching [`run_one_cycle`]'s own
    /// hardcoded `SECOND_CYCLE` constant: RT64's one-cycle mode reads the
    /// *second-cycle* bitfield slice, so validating the first-cycle slice
    /// would check a program that never runs. This function and
    /// `run_one_cycle` must agree on which slice they read or the gate
    /// would admit one program and evaluate another.
    pub fn new(combine: CombineParams, env_color: Color4, prim_color: PrimColor) -> Self {
        Self {
            combine,
            env_color,
            prim_color,
            constants: None,
            constant_reads: ConstantRegisterReads::default(),
            noise: FragmentNoise::seeded(0),
        }
    }

    /// Seeds the draw's [`FragmentNoise`] with its command ordinal in the
    /// packet, so two draws of one packet (which share a target generation)
    /// get different patterns.
    pub fn with_noise_draw(self, ordinal: u64) -> Self {
        Self {
            noise: FragmentNoise::seeded(ordinal),
            ..self
        }
    }

    /// Salts the draw's [`FragmentNoise`] with the destination target's
    /// generation; every executor does this.
    pub fn with_noise_target_generation(self, generation: u64) -> Self {
        Self {
            noise: self.noise.salted(generation),
            ..self
        }
    }

    /// The draw's noise source, which `G_AC_DITHER` samples whatever the
    /// program reads.
    pub(in crate::targets) const fn draw_noise(self) -> FragmentNoise {
        self.noise
    }

    /// The draw's noise source when the validated program reads `NOISE`.
    pub(in crate::targets) const fn fragment_noise(self) -> Option<FragmentNoise> {
        if self.constant_reads.noise {
            Some(self.noise)
        } else {
            None
        }
    }

    /// Whether `cycles` reads `NOISE`. The batch raster lanes have no
    /// per-fragment noise feed and decline such a draw.
    pub(crate) fn reads_noise(self, cycles: CombinerProgramCycles) -> bool {
        cycles.evaluated_slices().iter().any(|slice| {
            self.combine
                .decode_color(ColorInputSlot::A, slice.reads_second_bitfield_slice())
                == ColorInput::Noise
        })
    }

    /// The `SetConvert`/`SetKey*` registers this draw snapshotted; `None`
    /// for a caller that supplied no snapshot.
    pub(in crate::targets) const fn constants(
        self,
    ) -> Option<crate::state::CombinerConstantRegisters> {
        self.constants
    }

    /// Supplies the `SetConvert`/`SetKey*` registers current at the draw's
    /// stream position, admitting the `K4`/`K5`/`KEY_CENTER`/`KEY_SCALE`
    /// selectors that read them.
    pub fn with_constants(self, constants: crate::state::CombinerConstantRegisters) -> Self {
        Self {
            constants: Some(constants),
            ..self
        }
    }

    /// Whether `cycles` reads `K4`, `K5`, `KEY_CENTER` or `KEY_SCALE`. A
    /// GPU lane that does not upload those registers declines such a draw.
    pub(crate) fn reads_constant_registers(self, cycles: CombinerProgramCycles) -> bool {
        let mut reads = ConstantRegisterReads::default();
        for slice in cycles.evaluated_slices() {
            let second_cycle = slice.reads_second_bitfield_slice();
            for slot in [
                ColorInputSlot::A,
                ColorInputSlot::B,
                ColorInputSlot::C,
                ColorInputSlot::D,
            ] {
                reads.note(self.combine.decode_color(slot, second_cycle));
            }
        }
        reads.any()
    }

    /// Validates that `combine`'s one-cycle program reads only selectors
    /// this executor evaluates, and that every constant register it does
    /// read is actually set.
    ///
    /// Thin alias for [`Self::validate_combiner_program`] at
    /// [`CombinerProgramCycles::OnlySecondSlice`], kept because one-cycle is
    /// the mode every existing caller and fixture names.
    #[cfg(test)]
    pub fn validate_one_cycle(self) -> Result<Self, TexrectExecutionError> {
        self.validate_combiner_program(CombinerProgramCycles::OnlySecondSlice)
    }

    /// Validates every bitfield slice `cycles` says will actually be
    /// evaluated, and that every constant register any of them reads is set.
    ///
    /// Called by the executor **only when a combiner runs**. Copy cycle
    /// consults no combiner program on real hardware, so gating a Copy
    /// rectangle on the program that happens to be latched would refuse
    /// rectangles the RDP draws -- measured, not reasoned: the existing
    /// composed Copy fixture latches `SetCombine(0, 0)`, whose slot A
    /// decodes to `COMBINED`, and validating it unconditionally refused a
    /// packet that had executed correctly for the whole life of the Copy
    /// path.
    ///
    /// `Combined`/`CombinedAlpha` is admitted **only in the second slice of
    /// a two-cycle program**, which is the one place a first-cycle result
    /// exists to carry. That is the reference lane's own rule
    /// (`fn64-render-reference/src/backend/validate.rs:476-478`: "selects
    /// COMBINED before a first-cycle result exists"), and it is why the
    /// admitted set is a function of the slice rather than a constant.
    #[cfg(test)]
    pub fn validate_combiner_program(
        self,
        cycles: CombinerProgramCycles,
    ) -> Result<Self, TexrectExecutionError> {
        // Rectangle shade reads zero from `base_inputs` (HARDWARE-AMBIGUITY
        // entry 1). TexrectDraw::active_tiles resolves both texel inputs.
        self.validate_combiner_program_for_tiles(
            CombinerPrimitive::TextureRectangle,
            cycles,
            true,
            true,
            LodFractionSource::Unavailable,
        )
    }

    /// Validates a texture rectangle's combiner program with its latched
    /// `OtherMode`, admitting `LOD_FRACTION` whenever the RDP LOD stage runs
    /// (`G_TL_LOD`, or a two-cycle combiner reading `LOD_FRACTION`).
    pub(crate) fn validate_texrect_combiner_program(
        self,
        other_mode: OtherMode,
        cycles: CombinerProgramCycles,
    ) -> Result<Self, TexrectExecutionError> {
        let lod_source = if crate::targets::raw_triangle::lod::uses_lod(other_mode, self, cycles) {
            LodFractionSource::PerPixelLodStage
        } else {
            LodFractionSource::Unavailable
        };
        self.validate_combiner_program_for_tiles(
            CombinerPrimitive::TextureRectangle,
            cycles,
            true,
            true,
            lod_source,
        )
    }

    /// [`Self::validate_combiner_program`] for a single-tile primitive, told
    /// which per-fragment inputs the caller can actually supply (`texel1` is
    /// unavailable).
    ///
    /// `texel_available` is `true` for textured triangles (which bind one
    /// tile) and `false` for untextured raw triangles -- so a program reading
    /// `Texel0` or `Texel1` without a bound tile is refused rather than
    /// combined against a fabricated zero.
    pub fn validate_combiner_program_for(
        self,
        cycles: CombinerProgramCycles,
        texel_available: bool,
    ) -> Result<Self, TexrectExecutionError> {
        self.validate_combiner_program_for_tiles(
            CombinerPrimitive::Triangle,
            cycles,
            texel_available,
            false,
            LodFractionSource::Unavailable,
        )
    }

    /// [`Self::validate_combiner_program_for`] with explicit `texel0` and
    /// `texel1` availability, the `LOD_FRACTION` source, and the primitive
    /// every refusal names.
    pub fn validate_combiner_program_for_tiles(
        self,
        primitive: CombinerPrimitive,
        cycles: CombinerProgramCycles,
        texel0_available: bool,
        texel1_available: bool,
        lod_fraction: LodFractionSource,
    ) -> Result<Self, TexrectExecutionError> {
        let Self {
            combine,
            env_color,
            prim_color,
            constants,
            noise,
            ..
        } = self;
        let mut reads_env = false;
        let mut reads_prim = false;
        let mut constant_reads = ConstantRegisterReads::default();
        for slice in cycles.evaluated_slices() {
            let second_cycle = slice.reads_second_bitfield_slice();
            let ca = combine.decode_color(ColorInputSlot::A, second_cycle);
            let cb = combine.decode_color(ColorInputSlot::B, second_cycle);
            for slot in [
                ColorInputSlot::A,
                ColorInputSlot::B,
                ColorInputSlot::C,
                ColorInputSlot::D,
            ] {
                let input = combine.decode_color(slot, second_cycle);
                // When `A == B` in `(A - B) * C + D`, slot C multiplies an
                // exact zero (`(x - x) * lod_frac == 0` for every finite
                // fixed-point `lod_frac`), so an unobservable `LOD_FRACTION`
                // in slot C (e.g. a `0, 0, 0, COMBINED` idiom) requires no
                // per-pixel LOD stage -- matching `tile_usage`'s `ca != cb`
                // rule below.
                let dead_lod_multiplier =
                    slot == ColorInputSlot::C && input == ColorInput::LodFraction && ca == cb;
                if !dead_lod_multiplier
                    && !slice.admits_color(
                        input,
                        texel0_available,
                        texel1_available,
                        lod_fraction,
                        constants.is_some(),
                    )
                {
                    return Err(TexrectExecutionError::UnsupportedColorInput {
                        primitive,
                        slot,
                        input,
                    });
                }
                // **Every selector that reads the register, not only the
                // one named after it.** `EnvAlpha` is `env_color[3]`, and
                // `PrimitiveAlpha`/`PrimLodFrac` are `prim_color[3]` and
                // `PrimColor::lod()` -- all three come from the same wire
                // word as the plain variant. Matching only the plain
                // variant would let a program reading `EnvAlpha` with no
                // `SetEnvColor` staged fall through to `base_inputs`'
                // `unwrap_or(Color4::from_wire(0))` and silently combine
                // against a black default, which is the exact substitution
                // `UnsetConstantRegister` exists to prevent.
                constant_reads.note(input);
                reads_env |= matches!(input, ColorInput::Environment | ColorInput::EnvAlpha);
                reads_prim |= matches!(
                    input,
                    ColorInput::Primitive | ColorInput::PrimitiveAlpha | ColorInput::PrimLodFrac
                );
            }
            let aa = combine.decode_alpha(AlphaInputSlot::A, second_cycle);
            let ab = combine.decode_alpha(AlphaInputSlot::B, second_cycle);
            for slot in [
                AlphaInputSlot::A,
                AlphaInputSlot::B,
                AlphaInputSlot::C,
                AlphaInputSlot::D,
            ] {
                let input = combine.decode_alpha(slot, second_cycle);
                let dead_lod_multiplier =
                    slot == AlphaInputSlot::C && input == AlphaInput::LodFraction && aa == ab;
                if !dead_lod_multiplier
                    && !slice.admits_alpha(
                        input,
                        texel0_available,
                        texel1_available,
                        lod_fraction,
                    )
                {
                    return Err(TexrectExecutionError::UnsupportedAlphaInput {
                        primitive,
                        slot,
                        input,
                    });
                }
                reads_env |= matches!(input, AlphaInput::Environment);
                reads_prim |= matches!(input, AlphaInput::Primitive | AlphaInput::PrimLodFrac);
            }
        }
        // **Diagnostic-only census, over exactly the slices just walked.**
        // Placed inside this function, sharing its `evaluated_slices()`
        // walk, so the tally cannot disagree with the admission gate about
        // WHICH bitfield slice runs -- a census of the other slice would
        // report selectors the hardware never consults, which is the exact
        // silent-wrong-answer shape this probe exists to rule out.
        // Only programs that pass admission are counted: a refused one
        // never draws a pixel.
        if crate::combiner::census::enabled() {
            crate::combiner::census::note_wire(combine.low(), combine.high());
            for slice in cycles.evaluated_slices() {
                let second_cycle = slice.reads_second_bitfield_slice();
                crate::combiner::census::note_program(
                    [
                        combine.decode_color(ColorInputSlot::A, second_cycle),
                        combine.decode_color(ColorInputSlot::B, second_cycle),
                        combine.decode_color(ColorInputSlot::C, second_cycle),
                        combine.decode_color(ColorInputSlot::D, second_cycle),
                    ],
                    [
                        combine.decode_alpha(AlphaInputSlot::A, second_cycle),
                        combine.decode_alpha(AlphaInputSlot::B, second_cycle),
                        combine.decode_alpha(AlphaInputSlot::C, second_cycle),
                        combine.decode_alpha(AlphaInputSlot::D, second_cycle),
                    ],
                    texel0_available,
                    match slice {
                        CombinerProgramSlice::OnlyCycleOfOneCycleMode => {
                            crate::combiner::census::Pass::OneCycleOnly
                        }
                        CombinerProgramSlice::FirstOfTwoCycles => {
                            crate::combiner::census::Pass::TwoCycleFirst
                        }
                        CombinerProgramSlice::SecondOfTwoCycles => {
                            crate::combiner::census::Pass::TwoCycleSecond
                        }
                    },
                );
            }
        }
        // No refusal for a never-written `SetEnvColor`/`SetPrimColor`: both
        // are RDP registers holding their power-on zero until the guest
        // writes them (see this type's own doc). `reads_env`/`reads_prim`
        // are still computed above because the *selector* admission checks
        // below them depend on the same walk, and because a future consumer
        // that genuinely cannot supply a register needs the same tracking.
        let _ = (reads_env, reads_prim);
        Ok(Self {
            combine,
            env_color,
            prim_color,
            constants,
            constant_reads,
            noise,
        })
    }

    /// Which tile slots (`tile0 = tile_index`, `tile1 = (tile_index + 1) & 7`)
    /// `cycles` actually reads when evaluated.
    ///
    /// - In `OneCycle` mode and cycle 0 of `TwoCycle` mode, wire `Texel0` /
    ///   `Texel0Alpha` reads `tile0` and wire `Texel1` / `Texel1Alpha` reads
    ///   `tile1`. All four slots (A, B, C, D) are checked without dead-multiplier
    ///   elision, matching [`Self::validate_combiner_program_for_tiles`] and
    ///   `fn64-render-reference`'s `uses_texel1`.
    /// - In cycle 1 of `TwoCycle` mode, hardware and RT64 swap `Texel0` <->
    ///   `Texel1`: wire `Texel0` / `Texel0Alpha` reads `tile1` (excluding the
    ///   dead `(a - a) * TEXEL0` C-slot pattern so `G_CC_PASS2`-style combiners
    ///   do not spuriously require `tile1`), while wire `Texel1` / `Texel1Alpha`
    ///   in any slot reads `tile0` and also marks `tile1` required to match
    ///   `fn64-render-reference`'s `uses_texel1` and
    ///   `validate_rectangle_{color,alpha}_source` contract.
    pub(crate) fn tile_usage(self, cycles: CombinerProgramCycles) -> CombinerTileUsage {
        let mut needs_tile0 = false;
        let mut needs_tile1 = false;
        for &slice in cycles.evaluated_slices() {
            let second_cycle = slice.reads_second_bitfield_slice();
            let ca = self.combine.decode_color(ColorInputSlot::A, second_cycle);
            let cb = self.combine.decode_color(ColorInputSlot::B, second_cycle);
            let cc = self.combine.decode_color(ColorInputSlot::C, second_cycle);
            let cd = self.combine.decode_color(ColorInputSlot::D, second_cycle);
            let aa = self.combine.decode_alpha(AlphaInputSlot::A, second_cycle);
            let ab = self.combine.decode_alpha(AlphaInputSlot::B, second_cycle);
            let ac = self.combine.decode_alpha(AlphaInputSlot::C, second_cycle);
            let ad = self.combine.decode_alpha(AlphaInputSlot::D, second_cycle);

            let is_tex0_color =
                |input| matches!(input, ColorInput::Texel0 | ColorInput::Texel0Alpha);
            let is_tex1_color =
                |input| matches!(input, ColorInput::Texel1 | ColorInput::Texel1Alpha);
            let is_tex0_alpha = |input| matches!(input, AlphaInput::Texel0);
            let is_tex1_alpha = |input| matches!(input, AlphaInput::Texel1);

            let mentions_tex1 = [ca, cb, cc, cd].into_iter().any(is_tex1_color)
                || [aa, ab, ac, ad].into_iter().any(is_tex1_alpha);

            match slice {
                CombinerProgramSlice::OnlyCycleOfOneCycleMode
                | CombinerProgramSlice::FirstOfTwoCycles => {
                    if [ca, cb, cc, cd].into_iter().any(is_tex0_color)
                        || [aa, ab, ac, ad].into_iter().any(is_tex0_alpha)
                    {
                        needs_tile0 = true;
                    }
                    if mentions_tex1 {
                        needs_tile1 = true;
                    }
                }
                CombinerProgramSlice::SecondOfTwoCycles => {
                    if mentions_tex1 {
                        needs_tile0 = true;
                        needs_tile1 = true;
                    }
                    let color_swapped_reads_tile1 = is_tex0_color(ca)
                        || is_tex0_color(cb)
                        || (ca != cb && is_tex0_color(cc))
                        || is_tex0_color(cd);
                    let alpha_swapped_reads_tile1 = is_tex0_alpha(aa)
                        || is_tex0_alpha(ab)
                        || (aa != ab && is_tex0_alpha(ac))
                        || is_tex0_alpha(ad);
                    if color_swapped_reads_tile1 || alpha_swapped_reads_tile1 {
                        needs_tile1 = true;
                    }
                }
            }
        }
        CombinerTileUsage::from_slots(needs_tile0, needs_tile1)
    }

    /// Tile usage for a combined (`OneCycle`/`TwoCycle`) primitive; returns
    /// [`CombinerTileUsage::None`] for bypass cycle types (`Copy`/`Fill`).
    /// Note that `Copy`-cycle `TextureRectangle` separately requires `tile0`
    /// unconditionally at its executor seam.
    pub(crate) fn tile_usage_for_combined_cycle(self, cycle_type: CycleType) -> CombinerTileUsage {
        match CombinerProgramCycles::from_cycle_type(cycle_type) {
            Some(cycles) => self.tile_usage(cycles),
            None => CombinerTileUsage::None,
        }
    }

    /// Whether any slot of an evaluated slice observably reads `LOD_FRACTION`
    /// (paraLLEl `combiner_accesses_lod_frac`: only the colour and alpha C
    /// slots can, and a dead `(A - A) * LOD_FRACTION` zero-multiplier cannot
    /// observe it).
    pub(crate) fn reads_lod_fraction(self, cycles: CombinerProgramCycles) -> bool {
        cycles.evaluated_slices().iter().any(|slice| {
            let second_cycle = slice.reads_second_bitfield_slice();
            let ca = self.combine.decode_color(ColorInputSlot::A, second_cycle);
            let cb = self.combine.decode_color(ColorInputSlot::B, second_cycle);
            let aa = self.combine.decode_alpha(AlphaInputSlot::A, second_cycle);
            let ab = self.combine.decode_alpha(AlphaInputSlot::B, second_cycle);
            (ca != cb
                && matches!(
                    self.combine.decode_color(ColorInputSlot::C, second_cycle),
                    ColorInput::LodFraction
                ))
                || (aa != ab
                    && matches!(
                        self.combine.decode_alpha(AlphaInputSlot::C, second_cycle),
                        AlphaInput::LodFraction
                    ))
        })
    }

    /// Whether `cycles` requires sampling the adjacent tile `(tile_index + 1) & 7`.
    pub(crate) fn references_tile1(self, cycles: CombinerProgramCycles) -> bool {
        self.tile_usage(cycles).needs_tile1()
    }

    pub const fn combine(self) -> CombineParams {
        self.combine
    }

    pub(in crate::targets) const fn env_color_rgba8(self) -> [u8; 4] {
        self.env_color.rgba8()
    }

    pub(in crate::targets) const fn prim_color_rgba8(self) -> [u8; 4] {
        self.prim_color.color().rgba8()
    }

    pub(in crate::targets) const fn prim_lod(self) -> PrimLod {
        self.prim_color.lod()
    }

    pub(in crate::targets) fn prim_lod_frac_normalized(self) -> f32 {
        self.prim_color.lod().lod_frac_normalized()
    }

    /// The per-rectangle half of [`CombinerInputs`], with `tex_val0` still
    /// zeroed -- the sampling loop overwrites it per texel.
    ///
    /// Built through [`combiner_inputs_from_fragment_registers`], the
    /// crate's existing `RasterPS.hlsl` transcription, rather than by
    /// assigning `env_color`/`prim_color` here: routing both the triangle
    /// pipeline and this executor through one assembly is what makes them
    /// incapable of disagreeing about the normalization
    /// ([`Color4::normalized`]'s `/ 255.0`) or about `prim_lod_frac`.
    ///
    /// There is no "unset case" to substitute for any more: both registers
    /// carry their real contents, which are zero until the guest writes
    /// them (see this type's own doc). A program reading `Environment`
    /// before any `SetEnvColor` therefore combines against the register's
    /// actual power-on value rather than aborting.
    ///
    /// # `shade_color` is fn64's zero, not a placeholder
    ///
    /// A `G_TEXRECT` command carries no shade coefficient words. fn64 reads
    /// that wire layout as requiring a zero shade for the synthesized
    /// rectangle primitive, rather than retaining a previous triangle's
    /// shade, so `Shade` and `ShadeAlpha` are admitted and read zero here.
    ///
    /// **Not independently confirmed against an allowed hardware reference.**
    /// Treat the zero-shade rule as fn64's own reading until an allowed source
    /// or differential experiment settles it.
    ///
    /// An unshaded raw triangle follows the same rule: its command carries
    /// no shade coefficient words either. n64brew lists "always 0" and "the
    /// last value from previous primitives" as the two candidates and marks
    /// the question unverified (Reality Display Processor/Commands, Texture
    /// Rectangle hazards).
    ///
    /// `K4`/`K5`/`KEY_CENTER`/`KEY_SCALE` read the snapshotted
    /// `SetConvert`/`SetKey*` registers. A validated program that reads one
    /// the guest never wrote gets its power-on zero and counts one
    /// `NeverWritten` diag per draw (`rdp.convert_unset`, `rdp.key_unset`).
    pub(in crate::targets) fn base_inputs(self) -> CombinerInputs {
        let constants = self.constants.unwrap_or_default();
        if self.constant_reads.convert && !constants.convert_written() {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "rdp.convert_unset");
        }
        if self.constant_reads.key && !constants.key_written() {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "rdp.key_unset");
        }
        if self.constant_reads.noise {
            fn64_diag::hit(fn64_diag::Kind::Unmodeled, "rdp.combiner_noise_policy");
        }
        combiner_inputs_from_fragment_registers(
            CombinerInputs {
                tex_val0: [0.0; 4],
                tex_val1: [0.0; 4],
                prim_color: [0.0; 4],
                shade_color: [0.0; 4],
                env_color: [0.0; 4],
                key_center: constants.key_center(),
                key_scale: constants.key_scale(),
                lod_fraction: 0.0,
                prim_lod_frac: 0.0,
                noise: 0.0,
                k4: constants.k4(),
                k5: constants.k5(),
            },
            self.env_color,
            self.prim_color,
        )
    }
}
