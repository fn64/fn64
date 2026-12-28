//! Blender (port card §1): full one-cycle/two-cycle selector and cycle
//! semantics.
//!
//! Characterization-first, selective literal port of
//! `crate::raster::blend::{blend_fragment, blend_color, blend_a, blend_b}`
//! (`crates/fn64-render-reference/src/raster/blend.rs:157-292`), per
//! `/private/tmp/rt64-blender-depth-port-card.md` §1 ("Blender"). Covers:
//! P/M/A/B selector semantics for both blender cycles, sequential cycle
//! handoff (including RT64's selector passthrough forwarding), the
//! no-`FORCE_BL` last-cycle bypass, selector-classified passthrough, the
//! wrapped general numerator, the `Framebuffer`-selecting dual-source
//! composite path, and the `IM_RD`-independent memory color (see
//! [`BlendFramebufferSample`]).
//!
//! `fn64-render-wgpu` has no crate dependency on `fn64-render-reference` (see
//! `depth_strict_less.rs`), so this is a self-contained literal re-expression
//! citing the reference's line numbers, matching this crate's existing
//! citation-comment convention. It reuses the already-landed
//! `crate::state::{OtherMode, BlenderCycle, CycleType}` wire decode
//! (`blender_cycle_1`/`blender_cycle_2`/`cycle_type`/`force_blend`/
//! `image_read_enabled`) rather than re-decoding those bitfields or defining
//! a duplicate mode enum -- this module's job starts one layer up, resolving
//! `BlenderCycle`'s raw 2-bit `color_a`/`alpha_a`/`color_b`/`alpha_b`
//! selectors into the semantic P/M/A/B input enums the reference's
//! `blend_color`/`blend_a`/`blend_b` consume.
//!
//! RT64 citation for the selector ordering and sequential cycle handoff:
//! `shared/rt64_blender.h:68-81,366-504` (pinned commit
//! `5473732a822a4423b5696e7cb18fecc425a59875`, per `docs/rt64/RT64-PORT-AUTHORITY.md`).
//! RT64's actual GPU mechanism for the `Framebuffer`-selecting composite is
//! dual-source alpha blending through the fixed-function blend unit
//! (`rt64_raster_shader.cpp:332-339`), not a shader-computed divide -- see
//! "WGSL/Rust dual-source seam" below for how this module represents that
//! contract without claiming a render-target read or draw integration.
//!
//! ## Scope
//!
//! In scope: P/M/A/B selector resolution for both cycles, sequential
//! cycle handoff, the no-`FORCE_BL` last-cycle bypass, the zero-factor
//! divisor collapse, lazy `Framebuffer`/`FramebufferAlpha` memory reads,
//! and the dual-source output contract. Explicitly out of scope,
//! per the port card: combiner evaluation (upstream input), coverage
//! accumulation and the `blend_enabled` derivation itself (caller-supplied
//! here, matching the reference's `blend_fragment` signature), alpha
//! compare (upstream gate), depth test (upstream gate), dither (applied to
//! source alpha before this module runs), actual framebuffer resource
//! binding/readback, raster primitive/triangle execution, target storage,
//! presentation, native adapter qualification, full-ROM/pixel parity, and
//! any performance claim.
//!
//! ## WGSL/Rust dual-source seam
//!
//! The already-accepted M2.2 Metal-execution evidence
//! (`docs/rt64/RT64-PORT-DASHBOARD.md` `M2.2`, `probes/m2-wgpu-metal-headless`)
//! proves both of the port card's two structural options actually execute on
//! real wgpu/Metal: native dual-source blending via
//! `@blend_src(0)`/`@blend_src(1)` fragment outputs bound to
//! `wgpu::BlendFactor::Src1`/`OneMinusSrc1` (color) and
//! `Src1Alpha`/`OneMinusSrc1Alpha` (alpha) fixed-function blend state, and a
//! manual compute fallback computing the identical
//! `(src*factor + dst*(255-factor) + 127) / 255` per-channel round-to-nearest
//! composite when `wgpu::Features::DUAL_SOURCE_BLENDING` is unavailable. This
//! module reuses that exact contract rather than inventing a third blend
//! model: [`DualSourceBlendOutput`] carries the two values a real dual-source
//! draw call would emit as its two fragment outputs (`source` color,
//! `source1` blend factor), and [`manual_blend_composite`] performs the
//! matching integer fallback arithmetic. Neither type reads or writes an
//! actual render target -- there is no GPU execution, resource binding, or
//! draw-call integration here, matching this slice's nonclaims. The WGSL
//! seam (`BLEND_WGSL`) is a validated, retained compute-shader oracle over
//! the pre-blend selector arithmetic, not a compiled pipeline.

use crate::state::{BlenderCycle, CycleType, OtherMode};

/// Blend-color-input selector (`P`/`M` positions), resolved from
/// `BlenderCycle::color_a`/`color_b`'s raw 2-bit wire value. Literal port of
/// the reference's `BlendColorInput` (`gbi/types.rs:1772-1793` per the port
/// card; reference source at `crates/fn64-render-reference/src/raster/
/// blend.rs:242-268`'s `blend_color` match arms). Wire encoding: `0=Combined,
/// 1=Framebuffer, 2=Blend, 3=Fog` -- the public `SetRenderMode` `G_BL_*`
/// color-selector encoding, ported 1:1 from RT64's
/// `shared/rt64_other_mode.h:14-101`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendColorInput {
    Combined,
    Framebuffer,
    Blend,
    Fog,
}

impl BlendColorInput {
    pub const fn from_wire(selector: u8) -> Self {
        match selector & 0x3 {
            0 => Self::Combined,
            1 => Self::Framebuffer,
            2 => Self::Blend,
            _ => Self::Fog,
        }
    }
}

/// Blend-alpha-input selector (`A` position). Wire encoding: `0=Combined,
/// 1=Fog, 2=Shade, 3=Zero`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendAlphaInput {
    Combined,
    Fog,
    Shade,
    Zero,
}

impl BlendAlphaInput {
    pub const fn from_wire(selector: u8) -> Self {
        match selector & 0x3 {
            0 => Self::Combined,
            1 => Self::Fog,
            2 => Self::Shade,
            _ => Self::Zero,
        }
    }
}

/// Blend-`B`-input selector. Wire encoding: `0=OneMinusA,
/// 1=FramebufferAlpha, 2=One, 3=Zero`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendBInput {
    OneMinusA,
    FramebufferAlpha,
    One,
    Zero,
}

impl BlendBInput {
    pub const fn from_wire(selector: u8) -> Self {
        match selector & 0x3 {
            0 => Self::OneMinusA,
            1 => Self::FramebufferAlpha,
            2 => Self::One,
            _ => Self::Zero,
        }
    }
}

/// One blender cycle's four selectors, resolved from the raw
/// [`crate::state::BlenderCycle`] wire decode into semantic enums. `P`/`M`
/// use [`BlendColorInput`] (from `color_a`/`color_b`), `A` uses
/// [`BlendAlphaInput`] (from `alpha_a`), `B` uses [`BlendBInput`] (from
/// `alpha_b`) -- matching the public `GBL_c1`/`GBL_c2` formula naming
/// `(P*A + M*B) / (A+B)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedBlendCycle {
    pub p: BlendColorInput,
    pub a: BlendAlphaInput,
    pub m: BlendColorInput,
    pub b: BlendBInput,
}

impl ResolvedBlendCycle {
    /// Resolve one wire-decoded [`BlenderCycle`] into semantic selectors.
    /// This function is total: every 2-bit wire value maps to a variant,
    /// there is no reserved/illegal encoding in the blender selector space
    /// (unlike, e.g., alpha compare's encoding 2).
    pub const fn from_wire(cycle: BlenderCycle) -> Self {
        Self {
            p: BlendColorInput::from_wire(cycle.color_a),
            a: BlendAlphaInput::from_wire(cycle.alpha_a),
            m: BlendColorInput::from_wire(cycle.color_b),
            b: BlendBInput::from_wire(cycle.alpha_b),
        }
    }

    /// `true` when this cycle's `P`/`M`/`B` selectors name
    /// [`BlendColorInput::Framebuffer`] or [`BlendBInput::FramebufferAlpha`]
    /// -- i.e. this cycle cannot be evaluated without a real destination
    /// sample ([`BlendFramebufferSample`]), matching exactly the selector
    /// combinations [`blend_fragment`]'s own dispatch (`cycle.p ==
    /// Framebuffer`/`cycle.m == Framebuffer`/`blend_b`'s
    /// `FramebufferAlpha` arm) routes through the dual-source composite or
    /// a memory-coverage read, rather than the general A/B divide. Callers can use this predicate to identify cycles that name
    /// a framebuffer input.
    pub const fn requires_framebuffer_sample(self) -> bool {
        matches!(self.p, BlendColorInput::Framebuffer)
            || matches!(self.m, BlendColorInput::Framebuffer)
            || matches!(self.b, BlendBInput::FramebufferAlpha)
    }

    /// `true` exactly when this cycle's `B` selector is
    /// [`BlendBInput::FramebufferAlpha`]. The CPU rasterizer can supply
    /// the count from its coverage sidecar. The diagnostic GPU pipeline
    /// uses this predicate to reject cycles that name this selector.
    pub const fn requires_framebuffer_alpha(self) -> bool {
        matches!(self.b, BlendBInput::FramebufferAlpha)
    }
}

/// The blender's per-fragment framebuffer sample, needed only when a
/// selector in an active cycle names [`BlendColorInput::Framebuffer`] or
/// [`BlendBInput::FramebufferAlpha`]. This module does not read an actual
/// render target -- callers supply a closure that produces this sample, and
/// [`MemoryRead`] invokes it only when a term whose value reaches the output
/// consumes memory.
///
/// The color is the destination pixel whatever `IM_RD` says. Programming
/// Manual Chapter 15, "Mode Bit Descriptions," names `IM_RD` the
/// color/coverage read-modify-write enable without saying what the memory
/// inputs hold when it is clear; paraLLEl-RDP (MIT)
/// `shaders/memory_interfacing.h` loads the destination unconditionally
/// (`init_tile` -> `load_vram_color`) and `decode_memory_color` keeps its RGB
/// either way, and RT64's framebuffer selector is a dual-source composite
/// against the render target with no `IM_RD` gate (`shared/rt64_blender.h`
/// `runCycle`). Callers apply [`crate::coverage::memory_coverage`]
/// for `coverage_count`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlendFramebufferSample {
    /// Framebuffer color, `[R, G, B, A]` bytes.
    pub rgba: [u8; 4],
    /// Framebuffer coverage count, `0..=8` (see port card §2; this module
    /// only consumes the already-computed count, it does not derive it).
    pub coverage_count: u8,
}

/// The destination sample for one fragment, read at most once and only by a
/// term that consumes it. A read error (the caller's refusal) propagates
/// out of the blender unchanged.
pub(crate) struct MemoryRead<F> {
    read: Option<F>,
    sample: Option<BlendFramebufferSample>,
}

impl<F> MemoryRead<F> {
    #[inline(always)]
    pub(crate) const fn new(read: F) -> Self {
        Self {
            read: Some(read),
            sample: None,
        }
    }

    #[inline(always)]
    pub(crate) fn get<E>(&mut self) -> Result<BlendFramebufferSample, E>
    where
        F: FnOnce() -> Result<BlendFramebufferSample, E>,
    {
        if let Some(sample) = self.sample {
            return Ok(sample);
        }
        let read = self
            .read
            .take()
            .expect("MemoryRead caches the sample its first read returns");
        let sample = read()?;
        self.sample = Some(sample);
        Ok(sample)
    }
}

/// A test fixture's memory: always available, never refused.
#[cfg(test)]
pub(crate) fn supplied(
    sample: BlendFramebufferSample,
) -> impl FnOnce() -> Result<BlendFramebufferSample, core::convert::Infallible> {
    move || Ok(sample)
}

/// A test fixture asserting no blender term consumes memory.
#[cfg(test)]
pub(crate) fn unread() -> impl FnOnce() -> Result<BlendFramebufferSample, core::convert::Infallible>
{
    || panic!("the blender read memory that this fixture asserts no term consumes")
}

/// Resolve a [`BlendColorInput`] to its `[R, G, B]` `f32` value. Literal
/// port of `blend_color` (`blend.rs:242-268`). `Combined` reads the
/// pre-blend source color on cycle 0 and the *previous cycle's* blender
/// output on cycle 1 (sequential cycle handoff: `G_BL_CLR_IN` names the
/// first cycle's result once a second cycle runs).
///
/// # Errors
/// The memory read's own error, if `input` is
/// [`BlendColorInput::Framebuffer`].
#[cfg(test)]
pub(crate) fn blend_color<F, E>(
    input: BlendColorInput,
    src_rgb: [f32; 3],
    memory: &mut MemoryRead<F>,
    blend_color_register: [u8; 4],
    fog_color: [u8; 4],
    is_first_cycle: bool,
    running_rgb: [f32; 3],
) -> Result<[f32; 3], E>
where
    F: FnOnce() -> Result<BlendFramebufferSample, E>,
{
    match input {
        BlendColorInput::Combined if is_first_cycle => Ok(src_rgb),
        BlendColorInput::Combined => Ok(running_rgb),
        BlendColorInput::Framebuffer => {
            let sample = memory.get()?;
            Ok([
                sample.rgba[0] as f32,
                sample.rgba[1] as f32,
                sample.rgba[2] as f32,
            ])
        }
        BlendColorInput::Blend => Ok([
            blend_color_register[0] as f32,
            blend_color_register[1] as f32,
            blend_color_register[2] as f32,
        ]),
        BlendColorInput::Fog => Ok([
            fog_color[0] as f32,
            fog_color[1] as f32,
            fog_color[2] as f32,
        ]),
    }
}

/// Resolve a [`BlendAlphaInput`] to its normalized `[0,1]` `f32` value.
/// Literal port of `blend_a` (`blend.rs:270-278`).
#[cfg(test)]
pub fn blend_a(input: BlendAlphaInput, combined: u8, shade: u8, fog: u8) -> f32 {
    let value = match input {
        BlendAlphaInput::Combined => combined,
        BlendAlphaInput::Fog => fog,
        BlendAlphaInput::Shade => shade,
        BlendAlphaInput::Zero => 0,
    };
    value as f32 / 255.0
}

/// Resolve a [`BlendBInput`] to its normalized `[0,1]` `f32` value. Literal
/// port of `blend_b` (`blend.rs:280-292`). `FramebufferAlpha` reads the
/// sample's coverage count over eight, so an `IM_RD`-disabled sample
/// (count 8, see [`crate::coverage::memory_coverage`]) reads 1.0.
///
/// # Errors
/// The memory read's own error, if `input` is
/// [`BlendBInput::FramebufferAlpha`].
#[inline(always)]
pub(crate) fn blend_b<F, E>(
    input: BlendBInput,
    a: f32,
    memory: &mut MemoryRead<F>,
) -> Result<f32, E>
where
    F: FnOnce() -> Result<BlendFramebufferSample, E>,
{
    match input {
        BlendBInput::OneMinusA => Ok(1.0 - a),
        BlendBInput::FramebufferAlpha => Ok(memory.get()?.coverage_count as f32 / 8.0),
        BlendBInput::One => Ok(1.0),
        BlendBInput::Zero => Ok(0.0),
    }
}

/// Full mode state this module needs from [`OtherMode`], gathered once per
/// draw call by a caller that already owns the decode. Mirrors the
/// reference's `BlenderState` (`cycle_count`, `cycles`, `blend_color`,
/// `fog_color`) but sources `cycle_count`/`cycles` directly from
/// [`OtherMode::cycle_type`]/`blender_cycle_1`/`blender_cycle_2` rather than
/// owning a parallel copy of that decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlendModeState {
    pub other_mode: OtherMode,
    pub blend_color_register: [u8; 4],
    pub fog_color: [u8; 4],
}

impl BlendModeState {
    /// Number of blender cycles this mode runs: `0` for Copy/Fill (blender
    /// fully bypassed, matching `BlenderState.cycle_count == 0`'s short
    /// circuit in the reference's `blend_fragment`, `blend.rs:164-166`), `1`
    /// for OneCycle, `2` for TwoCycle.
    pub const fn cycle_count(self) -> u8 {
        match self.other_mode.cycle_type() {
            CycleType::OneCycle => 1,
            CycleType::TwoCycle => 2,
            CycleType::Copy | CycleType::Fill => 0,
        }
    }

    pub const fn cycle(self, cycle_index: u8) -> ResolvedBlendCycle {
        match cycle_index {
            0 => ResolvedBlendCycle::from_wire(self.other_mode.blender_cycle_1()),
            _ => ResolvedBlendCycle::from_wire(self.other_mode.blender_cycle_2()),
        }
    }

    /// Temporary lane gap (fn64/fn64#354): a two-cycle program with `IM_RD`
    /// clear whose cycle 0 names memory color (`P` or `M`) or memory alpha
    /// (`B`), returned with the state every lane names in its refusal.
    /// Cycle 1's output with `IM_RD` clear follows the one-cycle rules
    /// (paraLLEl-RDP `memory_interfacing.h:513-544` decodes one memory color
    /// and one `blend_en` per pixel and runs cycle 1 as the final cycle), so
    /// a memory read only in cycle 1 is admitted. A memory read in cycle 0
    /// changes the value cycle 1's `Combined` inputs receive, and the lanes
    /// do not yet agree on that handoff.
    pub(crate) const fn unresolved_two_cycle_memory_handoff(self) -> Option<TwoCycleMemoryHandoff> {
        if self.cycle_count() == 2
            && !self.other_mode.image_read_enabled()
            && self.cycle(0).requires_framebuffer_sample()
        {
            Some(TwoCycleMemoryHandoff {
                cycles: [self.cycle(0), self.cycle(1)],
                force_blend: self.other_mode.force_blend(),
                antialias: self.other_mode.antialias_enabled(),
            })
        } else {
            None
        }
    }
}

/// The blender state a fn64/fn64#354 refusal names: both cycles' selectors
/// plus `FORCE_BL` and `AA_EN`. Cycle 0 always reads memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TwoCycleMemoryHandoff {
    pub cycles: [ResolvedBlendCycle; 2],
    pub force_blend: bool,
    pub antialias: bool,
}

impl core::fmt::Display for TwoCycleMemoryHandoff {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let [cycle0, cycle1] = self.cycles;
        write!(
            formatter,
            "reads memory in cycle 0{}; cycle 0 P={:?} A={:?} M={:?} B={:?}; cycle 1 P={:?} \
             A={:?} M={:?} B={:?}; FORCE_BL={} AA_EN={}",
            if cycle1.requires_framebuffer_sample() {
                " and cycle 1"
            } else {
                ""
            },
            cycle0.p,
            cycle0.a,
            cycle0.m,
            cycle0.b,
            cycle1.p,
            cycle1.a,
            cycle1.m,
            cycle1.b,
            u8::from(self.force_blend),
            u8::from(self.antialias),
        )
    }
}

/// The blender's final per-fragment output: an `[R, G, B, A]` byte quad
/// ready to write to the color framebuffer. Produced by [`blend_fragment`]
/// after both the running blend composite and the final memory-blend
/// (dual-source or bypass alpha) have been applied -- this is the same
/// "final RGB and alpha" the reference computes at `blend.rs:227-239`, not
/// an intermediate dual-source pair (see [`DualSourceBlendOutput`] for that
/// lower-level seam).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlendedFragment {
    pub rgba: [u8; 4],
}

/// Round-half-away-from-zero clamp to `[0,255]`, matching the reference's
/// `.round().clamp(0.0, 255.0) as u8` (`blend.rs:230-238`). RT64's actual
/// GPU blend-unit rounding mode is unverified (port card §1 nonclaim);
/// fixed-function blend hardware typically rounds differently from this
/// software round-to-nearest.
#[inline(always)]
pub(crate) fn round_clamp_u8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

#[inline(always)]
fn blend_a_byte(input: BlendAlphaInput, combined: u8, shade: u8, fog: u8) -> u8 {
    match input {
        BlendAlphaInput::Combined => combined,
        BlendAlphaInput::Fog => fog,
        BlendAlphaInput::Shade => shade,
        BlendAlphaInput::Zero => 0,
    }
}

/// Real-silicon RDP blender evaluation when `B = FramebufferAlpha` (`B_M2B_0_1`),
/// matching paraLLEl-RDP `shaders/blender.h:112-138` (MIT):
/// - `a0 = (a_byte >> 3) & 0x3c` (5-bit alpha masked to top 3 bits)
/// - `a1 = ((stored_mem_cov << 2) | 3)` so `a1 + 1 = mem_cov * 4`
/// - `blended = P * a0 + M * (a1 + 1)`
/// - On cycle 0 or with `FORCE_BL`: `(blended >> 5) & 0xff` (wrapping overflow).
/// - On final cycle without `FORCE_BL`: `(blended >> 2) / ((a0 >> 2) + (a1 >> 2) + 1)`.
#[inline(always)]
fn blend_memory_alpha_channels(
    p_rgb: [f32; 3],
    m_rgb: [f32; 3],
    a_byte: u8,
    memory_coverage: u8,
    use_shift_wrap: bool,
) -> [f32; 3] {
    let a0 = u32::from((a_byte >> 3) & 0x3c);
    let mem_cov = u32::from(memory_coverage.min(8));
    let a1_plus_1 = if mem_cov == 0 { 4 } else { mem_cov * 4 };
    let mut out = [0.0f32; 3];
    for ch in 0..3 {
        let p = p_rgb[ch].round().clamp(0.0, 255.0) as u32;
        let m = m_rgb[ch].round().clamp(0.0, 255.0) as u32;
        let blended = p * a0 + m * a1_plus_1;
        let val = if use_shift_wrap {
            (blended >> 5) & 0xff
        } else {
            let blend_sum = (a0 >> 2) + (a1_plus_1 >> 2);
            ((blended >> 2) / blend_sum).min(255)
        };
        out[ch] = val as f32;
    }
    out
}

#[inline(always)]
fn wrap_blend_numerator(raw_numerator: f32) -> f32 {
    const OVERFLOW: f32 = 1.0 + 8.0 / 255.0;
    if raw_numerator >= 0.0 && raw_numerator < OVERFLOW {
        raw_numerator
    } else if raw_numerator >= OVERFLOW && raw_numerator < 2.0 * OVERFLOW {
        raw_numerator - OVERFLOW
    } else {
        raw_numerator % OVERFLOW
    }
}

#[inline(always)]
pub(crate) fn blend_a_fast(input: BlendAlphaInput, combined: u8, shade: u8, fog: u8) -> f32 {
    let value = blend_a_byte(input, combined, shade, fog);
    crate::combiner::combiner_u8_norm_f32(value)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SingleColorSource {
    Src,
    Constant([u8; 3], [f32; 3]),
    Framebuffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompiledCycleStep {
    Bypass {
        p: BlendColorInput,
    },
    Passthrough {
        selected: BlendColorInput,
    },
    MemoryAlpha {
        p: BlendColorInput,
        m: BlendColorInput,
        a: BlendAlphaInput,
        use_shift_wrap: bool,
    },
    DualSource {
        fg: BlendColorInput,
        a: BlendAlphaInput,
        invert_alpha: bool,
    },
    General {
        p: BlendColorInput,
        m: BlendColorInput,
        a: BlendAlphaInput,
        b: BlendBInput,
        numerator_overflow: bool,
    },
}

/// Per-primitive pre-compiled blender plan for one fixed `blend_enabled` state.
///
/// Every selector decode, cycle count, passthrough forwarding rule, and
/// constant register conversion is resolved once at primitive prepare time so
/// the per-pixel path executes without `OtherMode` bit-extraction, cycle
/// loops, or redundant framebuffer reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PreparedBlendPlan {
    CopySrc,
    PassSrcOpaque,
    PassConstantOpaque([u8; 3]),
    KeepFramebuffer,
    MemoryAlphaSingle {
        p: SingleColorSource,
        m: SingleColorSource,
        a: BlendAlphaInput,
        fog_alpha: u8,
        use_shift_wrap: bool,
    },
    DualSourceSingle {
        fg: SingleColorSource,
        alpha: BlendAlphaInput,
        invert_alpha: bool,
        fog_alpha: u8,
    },
    GeneralSingle {
        p: SingleColorSource,
        m: SingleColorSource,
        a: BlendAlphaInput,
        b: BlendBInput,
        numerator_overflow: bool,
        fog_alpha: u8,
    },
    TwoCycle {
        step0: CompiledCycleStep,
        step1: CompiledCycleStep,
        blend_rgb: [f32; 3],
        fog_rgb: [f32; 3],
        fog_alpha: u8,
    },
}

impl PreparedBlendPlan {
    const fn static_color(
        input: BlendColorInput,
        blend_rgb_u8: [u8; 3],
        blend_rgb_f32: [f32; 3],
        fog_rgb_u8: [u8; 3],
        fog_rgb_f32: [f32; 3],
    ) -> SingleColorSource {
        match input {
            BlendColorInput::Combined => SingleColorSource::Src,
            BlendColorInput::Framebuffer => SingleColorSource::Framebuffer,
            BlendColorInput::Blend => SingleColorSource::Constant(blend_rgb_u8, blend_rgb_f32),
            BlendColorInput::Fog => SingleColorSource::Constant(fog_rgb_u8, fog_rgb_f32),
        }
    }

    const fn is_passthrough(cycle: ResolvedBlendCycle) -> bool {
        matches!(cycle.a, BlendAlphaInput::Zero)
            || matches!(cycle.b, BlendBInput::Zero)
            || (matches!(cycle.b, BlendBInput::OneMinusA)
                && (cycle.p as u8 == cycle.m as u8))
    }

    const fn compile_single_effective(
        cycle: ResolvedBlendCycle,
        passthrough_enabled: bool,
        passthrough_input: BlendColorInput,
        blend_enabled: bool,
        force_blend: bool,
        blend_rgb_u8: [u8; 3],
        blend_rgb_f32: [f32; 3],
        fog_rgb_u8: [u8; 3],
        fog_rgb_f32: [f32; 3],
        fog_alpha: u8,
    ) -> Self {
        if !blend_enabled {
            return match Self::static_color(
                cycle.p,
                blend_rgb_u8,
                blend_rgb_f32,
                fog_rgb_u8,
                fog_rgb_f32,
            ) {
                SingleColorSource::Src => Self::PassSrcOpaque,
                SingleColorSource::Constant(rgb, _) => Self::PassConstantOpaque(rgb),
                SingleColorSource::Framebuffer => Self::KeepFramebuffer,
            };
        }

        let passthrough = Self::is_passthrough(cycle);
        let numerator_overflow = !passthrough && !matches!(cycle.b, BlendBInput::OneMinusA);
        let mut p_input = cycle.p;
        let mut m_input = cycle.m;
        let mut framebuffer_color = matches!(p_input, BlendColorInput::Framebuffer)
            || matches!(m_input, BlendColorInput::Framebuffer);
        if passthrough_enabled {
            if matches!(p_input, BlendColorInput::Combined) {
                p_input = passthrough_input;
                framebuffer_color |= matches!(passthrough_input, BlendColorInput::Framebuffer);
            } else if matches!(m_input, BlendColorInput::Combined) {
                m_input = passthrough_input;
                framebuffer_color |= matches!(passthrough_input, BlendColorInput::Framebuffer);
            }
        }

        if passthrough {
            let selected = if matches!(cycle.a, BlendAlphaInput::Zero) {
                m_input
            } else {
                p_input
            };
            return match Self::static_color(
                selected,
                blend_rgb_u8,
                blend_rgb_f32,
                fog_rgb_u8,
                fog_rgb_f32,
            ) {
                SingleColorSource::Src => Self::PassSrcOpaque,
                SingleColorSource::Constant(rgb, _) => Self::PassConstantOpaque(rgb),
                SingleColorSource::Framebuffer => Self::KeepFramebuffer,
            };
        }

        if matches!(cycle.b, BlendBInput::FramebufferAlpha) {
            return Self::MemoryAlphaSingle {
                p: Self::static_color(
                    p_input,
                    blend_rgb_u8,
                    blend_rgb_f32,
                    fog_rgb_u8,
                    fog_rgb_f32,
                ),
                m: Self::static_color(
                    m_input,
                    blend_rgb_u8,
                    blend_rgb_f32,
                    fog_rgb_u8,
                    fog_rgb_f32,
                ),
                a: cycle.a,
                fog_alpha,
                use_shift_wrap: force_blend,
            };
        }

        if framebuffer_color {
            let (fg_input, invert_alpha) = if matches!(p_input, BlendColorInput::Framebuffer) {
                (m_input, true)
            } else {
                (p_input, false)
            };
            let fg = Self::static_color(
                fg_input,
                blend_rgb_u8,
                blend_rgb_f32,
                fog_rgb_u8,
                fog_rgb_f32,
            );
            if matches!(cycle.a, BlendAlphaInput::Fog) && !matches!(fg, SingleColorSource::Framebuffer) {
                let effective_a = if invert_alpha { 255 - fog_alpha } else { fog_alpha };
                if effective_a == 255 {
                    return match fg {
                        SingleColorSource::Src => Self::PassSrcOpaque,
                        SingleColorSource::Constant(rgb, _) => Self::PassConstantOpaque(rgb),
                        SingleColorSource::Framebuffer => unreachable!(),
                    };
                }
                if effective_a == 0 {
                    return Self::KeepFramebuffer;
                }
            }
            return Self::DualSourceSingle {
                fg,
                alpha: cycle.a,
                invert_alpha,
                fog_alpha,
            };
        }

        Self::GeneralSingle {
            p: Self::static_color(
                p_input,
                blend_rgb_u8,
                blend_rgb_f32,
                fog_rgb_u8,
                fog_rgb_f32,
            ),
            m: Self::static_color(
                m_input,
                blend_rgb_u8,
                blend_rgb_f32,
                fog_rgb_u8,
                fog_rgb_f32,
            ),
            a: cycle.a,
            b: cycle.b,
            numerator_overflow,
            fog_alpha,
        }
    }

    const fn compile_non_passthrough_step(
        cycle: ResolvedBlendCycle,
        is_last: bool,
        blend_enabled: bool,
        force_blend: bool,
    ) -> CompiledCycleStep {
        if is_last && !blend_enabled {
            return CompiledCycleStep::Bypass { p: cycle.p };
        }
        let passthrough = Self::is_passthrough(cycle);
        let framebuffer_color = matches!(cycle.p, BlendColorInput::Framebuffer)
            || matches!(cycle.m, BlendColorInput::Framebuffer);
        if passthrough {
            let selected = if matches!(cycle.a, BlendAlphaInput::Zero) {
                cycle.m
            } else {
                cycle.p
            };
            return CompiledCycleStep::Passthrough { selected };
        }
        if matches!(cycle.b, BlendBInput::FramebufferAlpha) {
            return CompiledCycleStep::MemoryAlpha {
                p: cycle.p,
                m: cycle.m,
                a: cycle.a,
                use_shift_wrap: !is_last || force_blend,
            };
        }
        if framebuffer_color {
            let (fg, invert_alpha) = if matches!(cycle.p, BlendColorInput::Framebuffer) {
                (cycle.m, true)
            } else {
                (cycle.p, false)
            };
            return CompiledCycleStep::DualSource {
                fg,
                a: cycle.a,
                invert_alpha,
            };
        }
        CompiledCycleStep::General {
            p: cycle.p,
            m: cycle.m,
            a: cycle.a,
            b: cycle.b,
            numerator_overflow: !matches!(cycle.b, BlendBInput::OneMinusA),
        }
    }

    pub(crate) const fn compile(state: BlendModeState, blend_enabled: bool) -> Self {
        let cycle_count = state.cycle_count();
        if cycle_count == 0 {
            return Self::CopySrc;
        }
        let force_blend = state.other_mode.force_blend();
        let blend_rgb_u8 = [
            state.blend_color_register[0],
            state.blend_color_register[1],
            state.blend_color_register[2],
        ];
        let blend_rgb_f32 = [
            blend_rgb_u8[0] as f32,
            blend_rgb_u8[1] as f32,
            blend_rgb_u8[2] as f32,
        ];
        let fog_rgb_u8 = [state.fog_color[0], state.fog_color[1], state.fog_color[2]];
        let fog_rgb_f32 = [
            fog_rgb_u8[0] as f32,
            fog_rgb_u8[1] as f32,
            fog_rgb_u8[2] as f32,
        ];
        let fog_alpha = state.fog_color[3];
        let cycle0 = state.cycle(0);

        if cycle_count == 1 {
            return Self::compile_single_effective(
                cycle0,
                false,
                BlendColorInput::Combined,
                blend_enabled,
                force_blend,
                blend_rgb_u8,
                blend_rgb_f32,
                fog_rgb_u8,
                fog_rgb_f32,
                fog_alpha,
            );
        }

        let cycle1 = state.cycle(1);
        if Self::is_passthrough(cycle0) {
            let selected = if matches!(cycle0.a, BlendAlphaInput::Zero) {
                cycle0.m
            } else {
                cycle0.p
            };
            return Self::compile_single_effective(
                cycle1,
                true,
                selected,
                blend_enabled,
                force_blend,
                blend_rgb_u8,
                blend_rgb_f32,
                fog_rgb_u8,
                fog_rgb_f32,
                fog_alpha,
            );
        }

        let step0 = Self::compile_non_passthrough_step(cycle0, false, true, force_blend);
        let step1 = Self::compile_non_passthrough_step(cycle1, true, blend_enabled, force_blend);
        Self::TwoCycle {
            step0,
            step1,
            blend_rgb: blend_rgb_f32,
            fog_rgb: fog_rgb_f32,
            fog_alpha,
        }
    }

    #[inline(always)]
    fn resolve_single_rgb<F, E>(
        source: SingleColorSource,
        src: [u8; 4],
        memory: &mut MemoryRead<F>,
    ) -> Result<[f32; 3], E>
    where
        F: FnOnce() -> Result<BlendFramebufferSample, E>,
    {
        match source {
            SingleColorSource::Src => Ok([src[0] as f32, src[1] as f32, src[2] as f32]),
            SingleColorSource::Constant(_, rgb_f32) => Ok(rgb_f32),
            SingleColorSource::Framebuffer => {
                let sample = memory.get()?;
                Ok([
                    sample.rgba[0] as f32,
                    sample.rgba[1] as f32,
                    sample.rgba[2] as f32,
                ])
            }
        }
    }

    #[inline(always)]
    fn resolve_step_color<F, E>(
        input: BlendColorInput,
        src_rgb: [f32; 3],
        running_rgb: [f32; 3],
        is_first_cycle: bool,
        memory: &mut MemoryRead<F>,
        blend_rgb: [f32; 3],
        fog_rgb: [f32; 3],
    ) -> Result<[f32; 3], E>
    where
        F: FnOnce() -> Result<BlendFramebufferSample, E>,
    {
        match input {
            BlendColorInput::Combined if is_first_cycle => Ok(src_rgb),
            BlendColorInput::Combined => Ok(running_rgb),
            BlendColorInput::Framebuffer => {
                let sample = memory.get()?;
                Ok([
                    sample.rgba[0] as f32,
                    sample.rgba[1] as f32,
                    sample.rgba[2] as f32,
                ])
            }
            BlendColorInput::Blend => Ok(blend_rgb),
            BlendColorInput::Fog => Ok(fog_rgb),
        }
    }

    #[inline(always)]
    fn run_compiled_step<F, E>(
        step: CompiledCycleStep,
        is_first_cycle: bool,
        src_rgb: [f32; 3],
        src_alpha: u8,
        shade_alpha: u8,
        memory: &mut MemoryRead<F>,
        blend_rgb: [f32; 3],
        fog_rgb: [f32; 3],
        fog_alpha: u8,
        blender_rgb: &mut [f32; 3],
        final_alpha: &mut f32,
    ) -> Result<(), E>
    where
        F: FnOnce() -> Result<BlendFramebufferSample, E>,
    {
        match step {
            CompiledCycleStep::Bypass { p } => {
                *blender_rgb = Self::resolve_step_color(
                    p,
                    src_rgb,
                    *blender_rgb,
                    is_first_cycle,
                    memory,
                    blend_rgb,
                    fog_rgb,
                )?;
                *final_alpha = if p == BlendColorInput::Framebuffer {
                    0.0
                } else {
                    1.0
                };
            }
            CompiledCycleStep::Passthrough { selected } => {
                if selected == BlendColorInput::Framebuffer {
                    if is_first_cycle {
                        let sample = memory.get()?;
                        *blender_rgb = [
                            sample.rgba[0] as f32,
                            sample.rgba[1] as f32,
                            sample.rgba[2] as f32,
                        ];
                        *final_alpha = 1.0;
                    } else {
                        *final_alpha = 0.0;
                    }
                } else {
                    *blender_rgb = Self::resolve_step_color(
                        selected,
                        src_rgb,
                        *blender_rgb,
                        is_first_cycle,
                        memory,
                        blend_rgb,
                        fog_rgb,
                    )?;
                    *final_alpha = 1.0;
                }
            }
            CompiledCycleStep::MemoryAlpha {
                p,
                m,
                a,
                use_shift_wrap,
            } => {
                let a_byte = blend_a_byte(a, src_alpha, shade_alpha, fog_alpha);
                let mem_cov = memory.get()?.coverage_count;
                let p_rgb = Self::resolve_step_color(
                    p,
                    src_rgb,
                    *blender_rgb,
                    is_first_cycle,
                    memory,
                    blend_rgb,
                    fog_rgb,
                )?;
                let m_rgb = Self::resolve_step_color(
                    m,
                    src_rgb,
                    *blender_rgb,
                    is_first_cycle,
                    memory,
                    blend_rgb,
                    fog_rgb,
                )?;
                *blender_rgb =
                    blend_memory_alpha_channels(p_rgb, m_rgb, a_byte, mem_cov, use_shift_wrap);
                *final_alpha = 1.0;
            }
            CompiledCycleStep::DualSource {
                fg,
                a,
                invert_alpha,
            } => {
                let a_val = blend_a_fast(a, src_alpha, shade_alpha, fog_alpha);
                let fg_rgb = Self::resolve_step_color(
                    fg,
                    src_rgb,
                    *blender_rgb,
                    is_first_cycle,
                    memory,
                    blend_rgb,
                    fog_rgb,
                )?;
                let weight = if invert_alpha { 1.0 - a_val } else { a_val };
                if is_first_cycle {
                    // Cycle 0 feeds its composited RGB into Cycle 1's `Combined`
                    // input (paraLLEl-RDP `memory_interfacing.h:528-540`).
                    if weight == 1.0 {
                        *blender_rgb = fg_rgb;
                    } else {
                        let sample = memory.get()?;
                        let inv = 1.0 - weight;
                        *blender_rgb = [
                            fg_rgb[0] * weight + sample.rgba[0] as f32 * inv,
                            fg_rgb[1] * weight + sample.rgba[1] as f32 * inv,
                            fg_rgb[2] * weight + sample.rgba[2] as f32 * inv,
                        ];
                    }
                    *final_alpha = 1.0;
                } else {
                    *blender_rgb = fg_rgb;
                    *final_alpha = weight;
                }
            }
            CompiledCycleStep::General {
                p,
                m,
                a,
                b,
                numerator_overflow,
            } => {
                let a_val = blend_a_fast(a, src_alpha, shade_alpha, fog_alpha);
                let b_val = blend_b(b, a_val, memory)?;
                let p_rgb = Self::resolve_step_color(
                    p,
                    src_rgb,
                    *blender_rgb,
                    is_first_cycle,
                    memory,
                    blend_rgb,
                    fog_rgb,
                )?;
                let m_rgb = Self::resolve_step_color(
                    m,
                    src_rgb,
                    *blender_rgb,
                    is_first_cycle,
                    memory,
                    blend_rgb,
                    fog_rgb,
                )?;
                const COLOR_SCALE: f32 = 255.0;
                let divisor = (a_val + b_val).max(1.0 / 255.0);
                for channel in 0..3 {
                    let raw_numerator =
                        (p_rgb[channel] / COLOR_SCALE) * a_val + (m_rgb[channel] / COLOR_SCALE) * b_val;
                    let numerator = if numerator_overflow {
                        wrap_blend_numerator(raw_numerator)
                    } else {
                        raw_numerator
                    };
                    blender_rgb[channel] = (numerator / divisor) * COLOR_SCALE;
                }
                *final_alpha = 1.0;
            }
        }
        Ok(())
    }

    /// Blends one fragment. `read_memory` produces the destination sample
    /// and runs at most once, only when a term whose value reaches the
    /// output consumes memory; its error is returned unchanged.
    #[inline(always)]
    pub(crate) fn execute<F, E>(
        &self,
        src: [u8; 4],
        read_memory: F,
        shade_alpha: u8,
    ) -> Result<BlendedFragment, E>
    where
        F: FnOnce() -> Result<BlendFramebufferSample, E>,
    {
        let mut memory = MemoryRead::new(read_memory);
        match *self {
            Self::CopySrc => Ok(BlendedFragment { rgba: src }),
            Self::PassSrcOpaque => Ok(BlendedFragment {
                rgba: [src[0], src[1], src[2], 255],
            }),
            Self::PassConstantOpaque(rgb) => Ok(BlendedFragment {
                rgba: [rgb[0], rgb[1], rgb[2], 255],
            }),
            Self::KeepFramebuffer => Ok(BlendedFragment {
                rgba: memory.get()?.rgba,
            }),
            Self::MemoryAlphaSingle {
                p,
                m,
                a,
                fog_alpha,
                use_shift_wrap,
            } => {
                let a_byte = blend_a_byte(a, src[3], shade_alpha, fog_alpha);
                let mem_cov = memory.get()?.coverage_count;
                let p_rgb = Self::resolve_single_rgb(p, src, &mut memory)?;
                let m_rgb = Self::resolve_single_rgb(m, src, &mut memory)?;
                let out =
                    blend_memory_alpha_channels(p_rgb, m_rgb, a_byte, mem_cov, use_shift_wrap);
                Ok(BlendedFragment {
                    rgba: [
                        round_clamp_u8(out[0]),
                        round_clamp_u8(out[1]),
                        round_clamp_u8(out[2]),
                        255,
                    ],
                })
            }
            Self::DualSourceSingle {
                fg,
                alpha,
                invert_alpha,
                fog_alpha,
            } => {
                let a = blend_a_fast(alpha, src[3], shade_alpha, fog_alpha);
                let final_alpha = if invert_alpha { 1.0 - a } else { a };
                if final_alpha == 1.0 {
                    let rgb = match fg {
                        SingleColorSource::Src => [src[0], src[1], src[2]],
                        SingleColorSource::Constant(rgb, _) => rgb,
                        SingleColorSource::Framebuffer => {
                            let rgba = memory.get()?.rgba;
                            [rgba[0], rgba[1], rgba[2]]
                        }
                    };
                    return Ok(BlendedFragment {
                        rgba: [rgb[0], rgb[1], rgb[2], 255],
                    });
                }
                let sample = memory.get()?;
                if final_alpha == 0.0 {
                    return Ok(BlendedFragment { rgba: sample.rgba });
                }
                let fg_rgb = Self::resolve_single_rgb(fg, src, &mut memory)?;
                let inv = 1.0 - final_alpha;
                let dst = sample.rgba;
                Ok(BlendedFragment {
                    rgba: [
                        round_clamp_u8(fg_rgb[0] * final_alpha + dst[0] as f32 * inv),
                        round_clamp_u8(fg_rgb[1] * final_alpha + dst[1] as f32 * inv),
                        round_clamp_u8(fg_rgb[2] * final_alpha + dst[2] as f32 * inv),
                        round_clamp_u8(255.0 * final_alpha + dst[3] as f32 * inv),
                    ],
                })
            }
            Self::GeneralSingle {
                p,
                m,
                a,
                b,
                numerator_overflow,
                fog_alpha,
            } => {
                let a_val = blend_a_fast(a, src[3], shade_alpha, fog_alpha);
                let b_val = blend_b(b, a_val, &mut memory)?;
                let p_rgb = Self::resolve_single_rgb(p, src, &mut memory)?;
                let m_rgb = Self::resolve_single_rgb(m, src, &mut memory)?;
                const COLOR_SCALE: f32 = 255.0;
                let divisor = (a_val + b_val).max(1.0 / 255.0);
                let mut out_rgb = [0u8; 3];
                for channel in 0..3 {
                    let raw_numerator =
                        (p_rgb[channel] / COLOR_SCALE) * a_val + (m_rgb[channel] / COLOR_SCALE) * b_val;
                    let numerator = if numerator_overflow {
                        wrap_blend_numerator(raw_numerator)
                    } else {
                        raw_numerator
                    };
                    out_rgb[channel] = round_clamp_u8((numerator / divisor) * COLOR_SCALE);
                }
                Ok(BlendedFragment {
                    rgba: [out_rgb[0], out_rgb[1], out_rgb[2], 255],
                })
            }
            Self::TwoCycle {
                step0,
                step1,
                blend_rgb,
                fog_rgb,
                fog_alpha,
            } => {
                let src_rgb = [src[0] as f32, src[1] as f32, src[2] as f32];
                let mut blender_rgb = src_rgb;
                let mut final_alpha = 1.0_f32;
                Self::run_compiled_step(
                    step0,
                    true,
                    src_rgb,
                    src[3],
                    shade_alpha,
                    &mut memory,
                    blend_rgb,
                    fog_rgb,
                    fog_alpha,
                    &mut blender_rgb,
                    &mut final_alpha,
                )?;
                Self::run_compiled_step(
                    step1,
                    false,
                    src_rgb,
                    src[3],
                    shade_alpha,
                    &mut memory,
                    blend_rgb,
                    fog_rgb,
                    fog_alpha,
                    &mut blender_rgb,
                    &mut final_alpha,
                )?;
                if final_alpha == 1.0 {
                    return Ok(BlendedFragment {
                        rgba: [
                            round_clamp_u8(blender_rgb[0]),
                            round_clamp_u8(blender_rgb[1]),
                            round_clamp_u8(blender_rgb[2]),
                            255,
                        ],
                    });
                }
                let sample = memory.get()?;
                if final_alpha == 0.0 {
                    return Ok(BlendedFragment { rgba: sample.rgba });
                }
                let inv = 1.0 - final_alpha;
                let dst = sample.rgba;
                Ok(BlendedFragment {
                    rgba: [
                        round_clamp_u8(blender_rgb[0] * final_alpha + dst[0] as f32 * inv),
                        round_clamp_u8(blender_rgb[1] * final_alpha + dst[1] as f32 * inv),
                        round_clamp_u8(blender_rgb[2] * final_alpha + dst[2] as f32 * inv),
                        round_clamp_u8(255.0 * final_alpha + dst[3] as f32 * inv),
                    ],
                })
            }
        }
    }
}

/// Returns a one-cycle [`BlendModeState`] carrying `state`'s cycle-0 selectors
/// with `FORCE_BL` enabled so cycle 0 runs with hardware's non-final-cycle
/// rules (never bypassed by `!blend_enabled`, shift-by-5 wrap for
/// `B = FramebufferAlpha`, per paraLLEl-RDP `blender.h:122` and
/// `memory_interfacing.h:534-544`). Used when two-cycle `CLR_ON_CVG` selects
/// `M = Combined` on a non-wrapping fragment.
pub(crate) const fn cycle0_handoff_state(state: BlendModeState) -> BlendModeState {
    let high = state.other_mode.high() & !(0x3 << 20);
    let low = state.other_mode.low() | (1 << 14);
    BlendModeState {
        other_mode: OtherMode::from_wire(high, low),
        blend_color_register: state.blend_color_register,
        fog_color: state.fog_color,
    }
}

/// Pair of pre-compiled blender plans (`blend_enabled = false` and `true`) for
/// one primitive's latched [`BlendModeState`], plus the cycle-0-only plan used
/// when two-cycle `CLR_ON_CVG` selects `M = Combined` on a non-wrapping pixel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PreparedBlender {
    off: PreparedBlendPlan,
    on: PreparedBlendPlan,
    cycle0: PreparedBlendPlan,
}

impl PreparedBlender {
    pub(crate) const fn new(state: BlendModeState) -> Self {
        Self {
            off: PreparedBlendPlan::compile(state, false),
            on: PreparedBlendPlan::compile(state, true),
            cycle0: PreparedBlendPlan::compile(cycle0_handoff_state(state), true),
        }
    }

    #[inline(always)]
    pub(crate) const fn plan(&self, blend_enabled: bool) -> &PreparedBlendPlan {
        if blend_enabled {
            &self.on
        } else {
            &self.off
        }
    }

    #[inline(always)]
    pub(crate) const fn cycle0_plan(&self) -> &PreparedBlendPlan {
        &self.cycle0
    }

    #[inline(always)]
    pub(crate) const fn off_plan(&self) -> &PreparedBlendPlan {
        &self.off
    }

    #[inline(always)]
    pub(crate) const fn on_plan(&self) -> &PreparedBlendPlan {
        &self.on
    }
}

/// Evaluate the RDP blender selectors for one covered fragment across every
/// active cycle. Literal port of `blend_fragment`
/// (`crates/fn64-render-reference/src/raster/blend.rs:157-240`).
///
/// - `state.cycle_count() == 0` (Copy/Fill) returns `src` unchanged.
/// - Each cycle: without `FORCE_BL`, the *last* active cycle selects `P`
///   directly (bypass) and the memory-composite alpha becomes `0.0` if
///   `P == Framebuffer` else `1.0`; earlier cycles (and the last cycle when
///   `blend_enabled` is true) evaluate the full selector set.
/// - RT64 classifies passthrough from selectors, before resolving values:
///   `A == Zero`, `B == Zero`, or `P == M && B == OneMinusA`. An earlier
///   passthrough cycle forwards its selected P/M selector into the next
///   cycle's `Combined` slot (`rt64_blender.h:385-413`). A passthrough's
///   output is the selected operand only.
/// - A non-passthrough cycle selecting framebuffer color uses the dual-source
///   path. Otherwise RT64 classifies numerator overflow only when
///   `B != OneMinusA`, wraps the normalized RGB numerator modulo
///   `1 + 8/255`, then divides. RT64 applies `fmod` to the `float3` only and
///   sets `finalAlpha` separately, so alpha is not wrapped
///   (`rt64_blender.h:180-220,385-438`, pinned RT64 `f0728a2520d5`).
/// - The final composite blends the last cycle's `blender_rgb`/`final_alpha`
///   against the memory sample (or nothing, when `final_alpha == 1.0`).
///
/// `read_memory` runs at most once, only when a term whose value reaches the
/// output consumes memory -- the same contract as
/// [`PreparedBlendPlan::execute`].
///
/// # Errors
/// The memory read's own error.
#[cfg(test)]
#[inline]
pub(crate) fn blend_fragment<F, E>(
    src: [u8; 4],
    read_memory: F,
    shade_alpha: u8,
    state: BlendModeState,
    blend_enabled: bool,
) -> Result<BlendedFragment, E>
where
    F: FnOnce() -> Result<BlendFramebufferSample, E>,
{
    let mut memory = MemoryRead::new(read_memory);
    let cycle_count = state.cycle_count();
    if cycle_count == 0 {
        return Ok(BlendedFragment { rgba: src });
    }

    let src_rgb = [src[0] as f32, src[1] as f32, src[2] as f32];
    let mut blender_rgb = src_rgb;
    let mut final_alpha = 1.0_f32;
    let mut passthrough_enabled = false;
    let mut passthrough_input = BlendColorInput::Combined;

    for cycle_index in 0..cycle_count {
        let cycle = state.cycle(cycle_index);
        let is_last = cycle_index + 1 == cycle_count;
        let is_first = cycle_index == 0;
        let replace_combined_with_blender = !is_first && !passthrough_enabled;

        if is_last && !blend_enabled {
            if cycle.p == BlendColorInput::Framebuffer {
                final_alpha = 0.0;
            } else {
                blender_rgb = blend_color(
                    cycle.p,
                    src_rgb,
                    &mut memory,
                    state.blend_color_register,
                    state.fog_color,
                    !replace_combined_with_blender,
                    blender_rgb,
                )?;
                final_alpha = 1.0;
            }
            continue;
        }

        let passthrough = cycle.a == BlendAlphaInput::Zero
            || cycle.b == BlendBInput::Zero
            || (cycle.p == cycle.m && cycle.b == BlendBInput::OneMinusA);
        let numerator_overflow = !passthrough && cycle.b != BlendBInput::OneMinusA;
        let mut p_input = cycle.p;
        let mut m_input = cycle.m;
        let mut framebuffer_color = p_input == BlendColorInput::Framebuffer
            || m_input == BlendColorInput::Framebuffer;
        if passthrough_enabled {
            if p_input == BlendColorInput::Combined {
                p_input = passthrough_input;
                framebuffer_color |= passthrough_input == BlendColorInput::Framebuffer;
            } else if m_input == BlendColorInput::Combined {
                m_input = passthrough_input;
                framebuffer_color |= passthrough_input == BlendColorInput::Framebuffer;
            }
        }

        if passthrough {
            let selected = if cycle.a == BlendAlphaInput::Zero {
                m_input
            } else {
                p_input
            };
            if !is_last {
                passthrough_input = selected;
                passthrough_enabled = true;
            } else if selected == BlendColorInput::Framebuffer {
                final_alpha = 0.0;
            } else {
                blender_rgb = blend_color(
                    selected,
                    src_rgb,
                    &mut memory,
                    state.blend_color_register,
                    state.fog_color,
                    !replace_combined_with_blender,
                    blender_rgb,
                )?;
                final_alpha = 1.0;
            }
        } else if cycle.b == BlendBInput::FramebufferAlpha {
            let a_byte = blend_a_byte(cycle.a, src[3], shade_alpha, state.fog_color[3]);
            let mem_cov = memory.get()?.coverage_count;
            let p = blend_color(
                p_input,
                src_rgb,
                &mut memory,
                state.blend_color_register,
                state.fog_color,
                !replace_combined_with_blender,
                blender_rgb,
            )?;
            let m = blend_color(
                m_input,
                src_rgb,
                &mut memory,
                state.blend_color_register,
                state.fog_color,
                !replace_combined_with_blender,
                blender_rgb,
            )?;
            blender_rgb = blend_memory_alpha_channels(
                p,
                m,
                a_byte,
                mem_cov,
                !is_last || state.other_mode.force_blend(),
            );
            final_alpha = 1.0;
        } else if framebuffer_color {
            let a = blend_a(cycle.a, src[3], shade_alpha, state.fog_color[3]);
            let (fg_input, weight) = if p_input == BlendColorInput::Framebuffer {
                (m_input, 1.0 - a)
            } else {
                (p_input, a)
            };
            let fg_rgb = blend_color(
                fg_input,
                src_rgb,
                &mut memory,
                state.blend_color_register,
                state.fog_color,
                !replace_combined_with_blender,
                blender_rgb,
            )?;
            if !is_last {
                if weight == 1.0 {
                    blender_rgb = fg_rgb;
                } else {
                    let sample = memory.get()?;
                    let inv = 1.0 - weight;
                    blender_rgb = [
                        fg_rgb[0] * weight + sample.rgba[0] as f32 * inv,
                        fg_rgb[1] * weight + sample.rgba[1] as f32 * inv,
                        fg_rgb[2] * weight + sample.rgba[2] as f32 * inv,
                    ];
                }
                final_alpha = 1.0;
            } else {
                blender_rgb = fg_rgb;
                final_alpha = weight;
            }
        } else {
            let a = blend_a(cycle.a, src[3], shade_alpha, state.fog_color[3]);
            let b = blend_b(cycle.b, a, &mut memory)?;
            let p = blend_color(
                p_input,
                src_rgb,
                &mut memory,
                state.blend_color_register,
                state.fog_color,
                !replace_combined_with_blender,
                blender_rgb,
            )?;
            let m = blend_color(
                m_input,
                src_rgb,
                &mut memory,
                state.blend_color_register,
                state.fog_color,
                !replace_combined_with_blender,
                blender_rgb,
            )?;
            const COLOR_SCALE: f32 = 255.0;
            let divisor = (a + b).max(1.0 / 255.0);
            for channel in 0..3 {
                let raw_numerator = (p[channel] / COLOR_SCALE) * a
                    + (m[channel] / COLOR_SCALE) * b;
                let numerator = if numerator_overflow {
                    wrap_blend_numerator(raw_numerator)
                } else {
                    raw_numerator
                };
                blender_rgb[channel] = (numerator / divisor) * COLOR_SCALE;
            }
            final_alpha = 1.0;
        }
    }

    let dst = if final_alpha == 1.0 {
        [0; 4]
    } else {
        memory.get()?.rgba
    };
    let mut out_rgb = [0u8; 3];
    for channel in 0..3 {
        let memory_channel = dst[channel] as f32;
        out_rgb[channel] = round_clamp_u8(
            blender_rgb[channel] * final_alpha + memory_channel * (1.0 - final_alpha),
        );
    }
    let memory_alpha = dst[3] as f32;
    let alpha = round_clamp_u8(255.0 * final_alpha + memory_alpha * (1.0 - final_alpha));
    Ok(BlendedFragment {
        rgba: [out_rgb[0], out_rgb[1], out_rgb[2], alpha],
    })
}

/// RT64's actual per-fragment GPU output for a `Framebuffer`-selecting
/// blend cycle: two fragment-shader outputs consumed by the fixed-function
/// dual-source blend unit, matching `@blend_src(0)`/`@blend_src(1)` in WGSL
/// and `wgpu::BlendFactor::Src1`/`Src1Alpha` in the pipeline's
/// `wgpu::BlendState` (proved executable by M2.2's `execute_dual_source`,
/// `probes/m2-wgpu-metal-headless/src/bin/metal_semantics.rs:616-`). `source`
/// is the non-framebuffer input's resolved color (this cycle's `M` when `P`
/// selects `Framebuffer`, or `P` when `M` does); `source1` is that input's
/// blend factor, broadcast across RGB and written to alpha, matching how
/// `blend_fragment` computes `final_alpha` for the same two cases (`1.0 - a`
/// when `P` is `Framebuffer`, `a` when `M` is). This type carries only the
/// values a real draw call's fragment shader would emit -- it does not read
/// or write an actual render target, and nothing in this module submits a
/// GPU draw call.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DualSourceBlendOutput {
    /// Primary fragment output (`@blend_src(0)`): the resolved non-framebuffer
    /// input color, `[R, G, B]` in `[0,255]`.
    pub source: [f32; 3],
    /// Secondary fragment output (`@blend_src(1)`): the blend factor applied
    /// uniformly to RGB and alpha by the fixed-function blend unit, in
    /// `[0,1]`.
    pub source1: f32,
}

/// Compute the dual-source fragment-shader output pair for one blend cycle
/// whose `P` or `M` selects [`BlendColorInput::Framebuffer`]. Returns `None`
/// if neither selector is `Framebuffer` (the cycle should use the general
/// A/B divide instead, via [`blend_fragment`]'s own dispatch).
///
/// `P == Framebuffer` takes precedence over `M == Framebuffer` when both
/// selectors name it -- a legally reachable wire state (`color_a` and
/// `color_b` are independent 2-bit fields) -- exactly matching
/// [`blend_fragment`]'s own `if cycle.p == Framebuffer { .. } else if
/// cycle.m == Framebuffer { .. }` precedence. In that combination `M`'s own
/// resolved color legitimately *is* the framebuffer sample, which `memory`
/// supplies (the destination is always loaded; see
/// [`BlendFramebufferSample`]).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn dual_source_blend_output(
    cycle: ResolvedBlendCycle,
    src_rgb: [f32; 3],
    running_rgb: [f32; 3],
    is_first_cycle: bool,
    blend_color_register: [u8; 4],
    fog_color: [u8; 4],
    combined_alpha: u8,
    shade_alpha: u8,
    memory: BlendFramebufferSample,
) -> Option<DualSourceBlendOutput> {
    let a = blend_a(cycle.a, combined_alpha, shade_alpha, fog_color[3]);
    let (foreground, source1) = if cycle.p == BlendColorInput::Framebuffer {
        (cycle.m, 1.0 - a)
    } else if cycle.m == BlendColorInput::Framebuffer {
        (cycle.p, a)
    } else {
        return None;
    };
    let Ok(source) = blend_color(
        foreground,
        src_rgb,
        &mut MemoryRead::new(supplied(memory)),
        blend_color_register,
        fog_color,
        is_first_cycle,
        running_rgb,
    );
    Some(DualSourceBlendOutput { source, source1 })
}

/// RT64's manual-blend fallback arithmetic, proved executable by M2.2's
/// `execute_manual_blend`
/// (`probes/m2-wgpu-metal-headless/src/bin/metal_semantics.rs:584-614`) for
/// GPUs that do not advertise `wgpu::Features::DUAL_SOURCE_BLENDING`. Not a
/// third blend model: this computes the *same* dual-source composite
/// ([`DualSourceBlendOutput`]'s `source`/`source1`) against a supplied
/// destination color, using the exact per-channel integer formula
/// `(src*factor + dst*(255-factor) + 127) / 255` (round-to-nearest via the
/// `+127` bias before the `/255` integer divide) that the fixed-function
/// blend unit's `Src1`/`OneMinusSrc1` factors would otherwise compute in
/// hardware.
#[cfg(test)]
pub fn manual_blend_composite(output: DualSourceBlendOutput, destination_rgba: [u8; 4]) -> [u8; 4] {
    let factor = (output.source1.clamp(0.0, 1.0) * 255.0).round() as u32;
    let mut result = [0u8; 4];
    for channel in 0..3 {
        let source_channel = output.source[channel].round().clamp(0.0, 255.0) as u32;
        let destination_channel = destination_rgba[channel] as u32;
        let numerator = source_channel * factor + destination_channel * (255 - factor) + 127;
        result[channel] = (numerator / 255) as u8;
    }
    // Alpha channel uses the same factor broadcast, matching
    // `Src1Alpha`/`OneMinusSrc1Alpha` reading the identical `source1` value.
    let source_alpha = (output.source1.clamp(0.0, 1.0) * 255.0).round() as u32;
    let destination_alpha = destination_rgba[3] as u32;
    let alpha_numerator = source_alpha * factor + destination_alpha * (255 - factor) + 127;
    result[3] = (alpha_numerator / 255) as u8;
    result
}

#[cfg(test)]
pub const BLEND_WGSL: &str = include_str!("shaders/blend.wgsl");
#[cfg(test)]
pub const BLEND_ENTRY_POINT: &str = "blend_fragment_cycle";

/// Fragment-callable admitted-subset blend library (production blend wiring
/// slice 1): concatenated into the production triangle fragment shader by
/// `shader_manifest.rs`, same mechanism as `alpha_compare.rs`'s/
/// `coverage.rs`'s own `*_FRAGMENT_FN_WGSL` constants. See
/// `shaders/blend_fragment_fn.wgsl`'s own header for scope.
pub const BLEND_FRAGMENT_FN_WGSL: &str = include_str!("shaders/blend_fragment_fn.wgsl");

#[cfg(test)]
mod overflow_wrap_tests {
    use super::*;

    /// Hand-derived from RT64's byte-domain equivalent:
    /// `(255 + 255) % 263 / 2 = 123.5`, rounded to 124.
    #[test]
    fn opaque_white_p_and_m_wrap_each_rgb_numerator_before_division() {
        let state = BlendModeState {
            other_mode: OtherMode::from_wire(0, (2 << 18) | (1 << 14)),
            blend_color_register: [0; 4],
            fog_color: [0; 4],
        };
        let result = blend_fragment([255; 4], unread(), 0, state, true).unwrap();
        assert_eq!(result.rgba, [124, 124, 124, 255]);
    }
}

#[cfg(test)]
mod prepared_blender_differential_tests {
    use super::*;

    fn pack_cycle1(p: u32, a: u32, m: u32, b: u32) -> u32 {
        (p << 30) | (a << 26) | (m << 22) | (b << 18)
    }

    fn pack_cycle2(p: u32, a: u32, m: u32, b: u32) -> u32 {
        (p << 28) | (a << 24) | (m << 20) | (b << 16)
    }

    /// The plan must match the oracle's result AND its memory consumption:
    /// the read closure is the caller's only memory access, and its error
    /// propagates, so a plan that read memory the oracle did not (or skipped
    /// one it needed) would fail a different pixel set.
    fn assert_plan_matches_oracle(
        state: BlendModeState,
        blend_enabled: bool,
        src: [u8; 4],
        memory: BlendFramebufferSample,
        shade_alpha: u8,
    ) {
        let prepared = PreparedBlender::new(state);
        let plan = prepared.plan(blend_enabled);
        fn counted(
            reads: &core::cell::Cell<u32>,
            memory: BlendFramebufferSample,
        ) -> impl FnOnce() -> Result<BlendFramebufferSample, core::convert::Infallible> + '_
        {
            move || {
                reads.set(reads.get() + 1);
                Ok(memory)
            }
        }
        let (oracle_reads, plan_reads) = (core::cell::Cell::new(0), core::cell::Cell::new(0));
        let oracle = blend_fragment(
            src,
            counted(&oracle_reads, memory),
            shade_alpha,
            state,
            blend_enabled,
        );
        let actual = plan.execute(src, counted(&plan_reads, memory), shade_alpha);
        assert_eq!(
            actual, oracle,
            "PreparedBlender mismatch: state={state:?} blend_enabled={blend_enabled} src={src:?} memory={memory:?} shade_alpha={shade_alpha} plan={plan:?}"
        );
        assert_eq!(
            plan_reads.get(),
            oracle_reads.get(),
            "memory consumption mismatch: state={state:?} blend_enabled={blend_enabled} src={src:?} shade_alpha={shade_alpha} plan={plan:?}"
        );
        assert!(oracle_reads.get() <= 1, "memory is read at most once");
    }

    #[test]
    fn prepared_blender_matches_oracle_exhaustively_for_one_cycle_and_copy_fill() {
        let sample = BlendFramebufferSample {
            rgba: [41, 137, 211, 192],
            coverage_count: 5,
        };
        for cycle_bits in [0u32 << 20, 2u32 << 20, 3u32 << 20] {
            let state = BlendModeState {
                other_mode: OtherMode::from_wire(cycle_bits, 0),
                blend_color_register: [17, 99, 203, 144],
                fog_color: [220, 40, 80, 111],
            };
            for blend_enabled in [false, true] {
                assert_plan_matches_oracle(state, blend_enabled, [12, 180, 250, 77], sample, 91);
            }
        }

        // Exhaustive over all 4^4 = 256 one-cycle selector tuples.
        for fog_alpha in [0u8, 128, 255] {
            for p in 0..4u32 {
                for a in 0..4u32 {
                    for m in 0..4u32 {
                        for b in 0..4u32 {
                            let state = BlendModeState {
                                other_mode: OtherMode::from_wire(0, pack_cycle1(p, a, m, b)),
                                blend_color_register: [19, 107, 223, 64],
                                fog_color: [201, 53, 89, fog_alpha],
                            };
                            for blend_enabled in [false, true] {
                                for src_alpha in [0u8, 1, 128, 254, 255] {
                                    let src = [37, 149, 241, src_alpha];
                                    assert_plan_matches_oracle(
                                        state,
                                        blend_enabled,
                                        src,
                                        sample,
                                        0,
                                    );
                                    assert_plan_matches_oracle(
                                        state,
                                        blend_enabled,
                                        src,
                                        sample,
                                        173,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn prepared_blender_matches_oracle_across_two_cycle_combinations() {
        let sample = BlendFramebufferSample {
            rgba: [63, 151, 199, 128],
            coverage_count: 6,
        };
        let interesting_cycles: [(u32, u32, u32, u32); 17] = [
            // Passthroughs: A=Zero, B=Zero, P==M with B=OneMinusA
            (0, 3, 0, 0),
            (1, 3, 0, 0),
            (0, 3, 1, 0),
            (2, 0, 3, 3),
            (3, 1, 3, 0),
            (1, 0, 1, 0),
            // Dual-source (P=FB or M=FB or both)
            (0, 0, 1, 0),
            (1, 0, 0, 0),
            (1, 1, 2, 0),
            (3, 1, 1, 0),
            (1, 0, 1, 1),
            // General (no FB color; with and without FB alpha and overflow)
            (3, 1, 0, 0),
            (0, 0, 2, 2),
            (0, 2, 3, 1),
            (2, 0, 3, 2),
            (0, 0, 0, 1),
            (0, 0, 0, 2),
        ];
        for &(p0, a0, m0, b0) in &interesting_cycles {
            for &(p1, a1, m1, b1) in &interesting_cycles {
                let low = pack_cycle1(p0, a0, m0, b0) | pack_cycle2(p1, a1, m1, b1);
                let state = BlendModeState {
                    other_mode: OtherMode::from_wire(1 << 20, low),
                    blend_color_register: [29, 113, 227, 96],
                    fog_color: [197, 67, 131, 160],
                };
                for blend_enabled in [false, true] {
                    for src_alpha in [0u8, 128, 255] {
                        let src = [71, 163, 251, src_alpha];
                        assert_plan_matches_oracle(state, blend_enabled, src, sample, 0);
                        assert_plan_matches_oracle(state, blend_enabled, src, sample, 211);
                    }
                }
            }
        }
    }

    #[test]
    fn hw3b_two_cycle_cycle0_framebuffer_blend_survives_cycle1_passthrough() {
        // Matches CombinerOverflow.N64: Cycle 0 blends P=Combined, A=Combined,
        // M=Framebuffer, B=OneMinusA; Cycle 1 is P=Combined, A=Combined,
        // M=Combined, B=OneMinusA (passthrough) with FORCE_BL + IM_RD.
        let low = pack_cycle1(0, 0, 1, 0) | pack_cycle2(0, 0, 0, 0) | 0x4000 | 0x0040;
        let state = BlendModeState {
            other_mode: OtherMode::from_wire(1 << 20, low),
            blend_color_register: [0; 4],
            fog_color: [0; 4],
        };
        let memory = BlendFramebufferSample {
            rgba: [200, 100, 40, 255],
            coverage_count: 8,
        };
        let src = [40, 200, 240, 128];
        let result = blend_fragment(src, || Ok::<_, ()>(memory), 0, state, true).unwrap();
        // Cycle 0 composites at ~50% alpha and Cycle 1 passes that composite
        // through; previously Cycle 1 overwrote final_alpha to 1.0 and returned src.
        assert_ne!(result.rgba[..3], src[..3]);
        assert!((result.rgba[0] as i16 - 120).abs() <= 1);
        assert!((result.rgba[1] as i16 - 150).abs() <= 1);
        assert!((result.rgba[2] as i16 - 140).abs() <= 1);
        assert_plan_matches_oracle(state, true, src, memory, 0);
    }

    #[test]
    fn hw3b_framebuffer_alpha_force_blend_uses_shift_by_five_wrap() {
        // Cycle 0: P=Combined, A=Combined, M=Framebuffer, B=FramebufferAlpha (1)
        // with FORCE_BL + IM_RD. Per paraLLEl-RDP `shaders/blender.h:112-138`,
        // FORCE_BL wraps `((P * a0 + M * (a1 + 1)) >> 5) & 0xff`.
        let low = pack_cycle1(0, 0, 1, 1) | 0x4000 | 0x0040;
        let state = BlendModeState {
            other_mode: OtherMode::from_wire(0, low),
            blend_color_register: [0; 4],
            fog_color: [0; 4],
        };
        // a0 = (255 >> 3) & 0x3c = 28; mem_cov = 8 -> mem_a = 0xe0 -> a1 = (0xe0>>3)|3 = 31 -> a1+1 = 32.
        // P=255, M=32: (255*28 + 32*32) >> 5 = (7140 + 1024) >> 5 = 8164 >> 5 = 255 (no wrap).
        // P=255, M=40: (255*28 + 40*32) >> 5 = (7140 + 1280) >> 5 = 8420 >> 5 = 263 -> 263 & 0xff = 7 (wraps!).
        let memory = BlendFramebufferSample {
            rgba: [32, 40, 0, 0xe0],
            coverage_count: 8,
        };
        let src = [255, 255, 128, 255];
        let result = blend_fragment(src, || Ok::<_, ()>(memory), 0, state, true).unwrap();
        assert_eq!(result.rgba[0], 255);
        assert_eq!(result.rgba[1], 7);
        assert_eq!(result.rgba[2], ((128u16 * 28) >> 5) as u8);
        assert_plan_matches_oracle(state, true, src, memory, 0);

        // Without FORCE_BL (e.g. AA_EN with blend_enabled=true), hardware uses
        // the weighted divider `(P*a0 + M*(a1+1)) / (a0 + a1 + 1)` without wrapping.
        let aa_low = pack_cycle1(0, 0, 1, 1) | 0x0008 | 0x0040;
        let aa_state = BlendModeState {
            other_mode: OtherMode::from_wire(0, aa_low),
            blend_color_register: [0; 4],
            fog_color: [0; 4],
        };
        let aa_result = blend_fragment(src, || Ok::<_, ()>(memory), 0, aa_state, true).unwrap();
        assert!(aa_result.rgba[1] > 100, "non-FORCE_BL must divide, not wrap");
        assert_plan_matches_oracle(state, true, src, memory, 0);
        assert_plan_matches_oracle(aa_state, true, src, memory, 0);
    }

    #[test]
    fn wrap_blend_numerator_matches_fmod_bit_for_bit() {
        const OVERFLOW: f32 = 1.0 + 8.0 / 255.0;
        for p in (0u8..=255).step_by(17) {
            for m in (0u8..=255).step_by(17) {
                for a in (0u8..=255).step_by(17) {
                    for b in (0u8..=255).step_by(17) {
                        let raw = (f32::from(p) / 255.0) * (f32::from(a) / 255.0)
                            + (f32::from(m) / 255.0) * (f32::from(b) / 255.0);
                        assert_eq!(
                            wrap_blend_numerator(raw).to_bits(),
                            (raw % OVERFLOW).to_bits(),
                            "raw={raw} (p={p}, m={m}, a={a}, b={b})"
                        );
                    }
                }
            }
        }
        // Boundary and out-of-range fallback cases.
        for raw in [-0.25f32, 0.0, OVERFLOW, 2.0 * OVERFLOW, 3.5] {
            assert_eq!(
                wrap_blend_numerator(raw).to_bits(),
                (raw % OVERFLOW).to_bits(),
                "boundary raw={raw}"
            );
        }
    }
}

#[cfg(test)]
mod tests;
