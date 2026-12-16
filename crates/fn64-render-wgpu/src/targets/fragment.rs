//! Shared fragment stage for the CPU color-target executors.
//!
//! Everything downstream of texel fetch that [`super::texrect`] and
//! [`super::raw_triangle`] (and, for the blend/write helpers, [`super::fill`])
//! run identically: the color-combiner program and register shading state,
//! the blender, alpha-compare, alpha-dither and coverage stage bundle, the
//! pixel read/write packing, and the named refusals every one of those
//! gates raises. Geometry, tile sampling and the per-primitive loops stay in
//! the executors that own them.
//!
//! The `Texrect*` type names predate this module: the texrect executor was
//! the first consumer, and the names are public API, so they are kept rather
//! than churned.

use super::texrect::{RdpScissorRect, TexrectAxis};
#[cfg(test)]
use crate::alpha_compare::apply_alpha_dither;
use crate::alpha_compare::{alpha_compare_value, AlphaCompareNoise};
#[cfg(test)]
use crate::blend::{blend_fragment, BlendedFragment};
use crate::blend::{BlendFramebufferSample, BlendModeState, PreparedBlender};
use crate::combiner::{
    combiner_inputs_from_fragment_registers, run_one_cycle, run_two_cycle, AlphaInput,
    AlphaInputSlot, ColorInput, ColorInputSlot, CombineParams, CombinerInputs,
    PreparedTwoCycleCombiner,
};
#[cfg(test)]
use crate::coverage::apply_coverage_alpha;
use crate::coverage::{coverage_result, memory_coverage, Coverage, CoverageModeBits};
use crate::state::{AlphaCompare, AlphaDither, Color4, PrimColor, PrimLod, RgbDither};
use crate::targets::{ColorTargetFormat, ColorTargetKey, TargetError, TargetRectangle};
use crate::tmem::{
    TextureSampleError, TileAddressMode, TileCoordinate, TileDescriptor, TileSize, TmemWordAddress,
};
use crate::{CycleType, ImageFormat, OtherMode, PixelSize};
use fn64_render::RectViewportPixels;

mod combine;
mod errors;
mod noise;
mod shading;
mod stages;

pub use combine::TexrectBlendRegisters;
pub use errors::TexrectExecutionError;
pub use noise::{DitherSample, FragmentNoise};
pub use shading::{
    CombinerPrimitive, CombinerProgramCycles, CombinerTileUsage, LodFractionSource,
    TexrectShading, TexrectTileBinding, TexrectTileBindings,
};
#[cfg(test)]
pub(crate) use shading::POWER_ON_NEUTRAL_TILE;
#[cfg(test)]
pub(in crate::targets) use shading::{ADMITTED_ALPHA_INPUTS, ADMITTED_COLOR_INPUTS};

pub(in crate::targets) use combine::{
    admitted_cycle_evaluation, combine_one_texel, combine_one_texel_prepared_two_cycle,
    TexrectCombinerEvaluation,
};
#[cfg(test)]
pub(in crate::targets) use stages::{
    blend_and_write_pixel, blend_and_write_pixel_with_coverage, require_blendable_mode,
    require_blendable_mode_with_coverage,
};
pub(in crate::targets) use stages::{
    blend_state_reads_shade_alpha, count_rectangle_shade_alpha_zero, require_blendable_mode_for,
    validate_visible_rectangle_blend,
    require_resolved_two_cycle_memory_handoff, BlendCoverageAvailability, BlendShadeAlphaSource,
    PreparedFragmentTerminal, TexrectFragmentStages, NOISE_DITHER_THRESHOLD,
};

/// The blender stage this executor runs, checked against hand-derived
/// arithmetic rather than against either implementation's output.
///
/// Every expectation here is derived from WM2000's frame-0 packet's own
/// latched words and the public `GBL_c1` formula, computed independently in
/// the test body from those words -- never captured from a run. The
/// measured whole-image consequence lives in `fn64-abi`'s
/// `wm2000_frame_zero_*` comparison against `fn64-render-reference`; these
/// pin the arithmetic that produces it.
#[cfg(test)]
#[path = "fragment/tests/blend_stage.rs"]
mod blend_stage_tests;

/// The three post-combiner stages this card wired into the executor
/// alongside the blender: coverage, alpha compare and alpha dither.
///
/// **None of these is validated by the WM2000 oracle comparison, and that
/// is stated rather than implied.** All four captured entries latch
/// `alpha_compare = G_AC_NONE`, `CVG_X_ALPHA` and `ALPHA_CVG_SEL` clear,
/// and `alpha_dither = Noise` -- so the comparison would not detect a
/// defect in the alpha-compare gate or in the coverage-alpha interaction
/// at all, and detects the dither stage only as the endpoint it already
/// produced. Every expectation below is therefore hand-derived twice and
/// reconciled, because no differential covers it.
#[cfg(test)]
#[path = "fragment/tests/fragment_stage.rs"]
mod fragment_stage_tests;
