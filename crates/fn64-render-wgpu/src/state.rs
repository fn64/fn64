//! Typed RDP state staged by one raw-DPC transaction.
//!
//! [`OtherMode`]'s field accessors are a characterization-first, literal port
//! of the already clean-room-admitted `fn64-render-reference`
//! `crates/fn64-render-reference/src/gbi/types.rs` `OtherMode` (bit shifts,
//! field widths, and variant ordering match exactly), cross-checked against
//! the permitted MIT RT64 source pinned by `docs/rt64/RT64-PORT-AUTHORITY.md`:
//! `src/shared/rt64_other_mode.h` (field selection: `alphaCompare`,
//! `blenderInputs`, `cycleType`, `combKey`, `cvgDst`, `clrOnCvg`, `cvgXAlpha`,
//! `alphaCvgSel`, `forceBlend`, `textPersp`, `textFilt`, `textLOD`,
//! `textDetail`, `textLUT`, `alphaDither`, `rgbDither`, `aaEn`, `zCmp`,
//! `zUpd`, `zMode`, `zSource`) and
//! `src/shared/rt64_f3d_defines.h` (the `G_MDSFT_*` shift constants and
//! `AA_EN`/`Z_CMP`/`Z_UPD`/`IM_RD`/`CLR_ON_CVG`/`CVG_DST_*`/`ZMODE_*`/
//! `CVG_X_ALPHA`/`ALPHA_CVG_SEL`/`FORCE_BL` masks), pinned commit
//! `5473732a822a4423b5696e7cb18fecc425a59875`. `one_primitive_pipeline` (high
//! bit 23) is not present in RT64's `OtherMode` struct; it is carried over
//! from the reference's public `ultra64/gbi.h` provenance only.
//!
//! ## Corroboration against the pinned RT64 header
//!
//! The cross-checked source is `src/shared/rt64_other_mode.h` at that pinned
//! commit, SHA-256 of the whole file
//! `01096cbd3ff147bba9bdc334d0112e3a1dfa0f09a87b858bac9965bdcf38ca67` (104
//! lines). That digest was computed here with `shasum -a 256` against the
//! pinned checkout and cross-checked verbatim against
//! `docs/rt64/rt64-port-inventory.json`'s
//! `files[path="src/shared/rt64_other_mode.h"].sources.port.sha256`, which
//! records the identical digest; the inventory's `sources.oracle.sha256`
//! agrees, so the oracle and port trees hold this file byte for byte alike.
//!
//! **The digest citation is not a transcription claim.** The bit positions,
//! field widths, and encoding values here descend from the admitted
//! reference, whose own provenance is the public SGI SDK header
//! `ultra64/gbi.h` (`gbi.h:497-627` for the field shifts, values, and
//! coverage/Z/blender packing). RT64 is the *second* authority the same facts
//! were checked against, not their origin.
//!
//! A bit-by-bit comparison of the two found **21/21 of the header's accessors
//! agreeing in bit position, width, and mask, with zero divergences** -- two
//! independently derived readings of the same public hardware contract
//! corroborating each other. `blenderInputs` (low 16:31) agrees as a
//! decomposition rather than a single accessor: RT64 returns the whole
//! 16-bit window and `shared/rt64_blender.h` shifts within it, while
//! `blender_cycle_1`/`blender_cycle_2` here pre-split it into the same eight
//! two-bit selectors at the same absolute positions.
//!
//! fn64 is a strict **superset** by three accessors the pinned header has no
//! accessor for:
//! - `image_read_enabled` (low bit 6). `IM_RD 0x40` is *defined* at
//!   `shared/rt64_f3d_defines.h:87` but never read anywhere in the pinned
//!   tree.
//! - `texture_convert` (high bits 9:11). No `G_MDSFT_TEXTCONV` appears
//!   anywhere in the pinned tree.
//! - `one_primitive_pipeline` (high bit 23), whose `ultra64/gbi.h` provenance
//!   is disclosed above.
//!
//! The calling convention differs, losslessly. RT64's multi-bit accessors
//! return the field **masked in place, unshifted**, leaving callers to shift
//! or to compare against pre-shifted constants (`cvgDst() == CVG_DST_WRAP`);
//! `blenderInputs` is the one exception that does shift down. The accessors
//! here shift down and decode to typed enums instead. Where RT64's *headers*
//! name an encoding "reserved" but the silicon decodes the field as
//! independent bits, this module follows the silicon: the texture-LUT field
//! (high 15:14) and the alpha-compare field (low 1:0) each decode two
//! independent bits, so their nominally-reserved encodings mean "feature off"
//! and are not distinct variants (pinned RT64 `hle/rt64_rdp_tmem.cpp:176-185`
//! and `:659-660`; `docs/rt64/RT64-GUARD-AUDIT.md` findings A2 and A3). Encodings
//! that are genuinely unverified are still preserved as distinct variants
//! (`TextureFilter::Reserved`). No claim is made about byte layout,
//! `repr(C)`, or ABI compatibility with the C++ struct.
//!
//! This module does not import `fn64-render-reference` (no such crate
//! dependency exists for `fn64-render-wgpu`); it is a self-contained literal
//! re-expression, matching this crate's existing citation-comment convention
//! (see `depth_strict_less.rs`, `src/tmem/sample.rs`).
//!
//! Decode only: no combiner, alpha-compare, coverage, depth, or blender
//! *consumer* wired to these accessors yet. That is future work; this slice
//! is the shared bitfield contract those consumers will read.

use fn64_render::ReservedImageFormat;
use fn64_render_ir::PhysicalAddress;
#[cfg(test)]
use fn64_render_ir::QueueIdentity;

use crate::combiner::CombineParams;
use crate::tmem::TmemState;

/// Texture lookup-table interpretation selected by `SetOtherModes` high bits
/// 15:14 (`G_MDSFT_TEXTLUT`).
///
/// **There is no two-bit TLUT enum on hardware.** Pinned RT64 decodes
/// bits 15 and 14 as two *independent* one-bit fields
/// (`src/core/n64video/rdp.c:630-631`):
///
/// ```c
/// wstate->other_modes.en_tlut   = (args[0] >> 15) & 1;
/// wstate->other_modes.tlut_type = (args[0] >> 14) & 1;
/// ```
///
/// Every consumer gates on `en_tlut` alone (`rdp/rasterizer.c:73`, `:89`;
/// `rdp/tex.c:180`, `:243`, `:385`; `rdp/tmem.c:2014`, `:2043`) and reads
/// `tlut_type` only *inside* an `en_tlut`-true branch (`rasterizer.c:76`:
/// `tformat = tlut_type ? FORMAT_IA : FORMAT_RGBA`; `tmem.c:1612`, `:1799`
/// live inside `fetch_texel_entlut_quadro*`, only reached when the TLUT is
/// on). Wire encoding 1 is therefore `en_tlut = 0, tlut_type = 1`: the TLUT
/// is simply **off** and the type bit is dead. It is decoded as
/// [`TextureLutMode::Disabled`], not refused.
///
/// The earlier "reserved encoding" refusal came from RT64's *header macros*
/// (`shared/rt64_f3d_defines.h`), which name only 0/2/3. A missing macro is
/// not an illegal encoding. See `docs/rt64/RT64-GUARD-AUDIT.md` finding A2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureLutMode {
    Disabled,
    Rgba16,
    Ia16,
}

/// RDP cycle type, other-mode high bits 20:21 (`G_MDSFT_CYCLETYPE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CycleType {
    OneCycle,
    TwoCycle,
    Copy,
    Fill,
}

/// RDP texture filter, other-mode high bits 12:13 (`G_MDSFT_TEXTFILT`).
/// Encoding 1 is reserved; RT64 and the admitted reference both surface it
/// as a distinct variant rather than folding it into `Point`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureFilter {
    Point,
    Reserved,
    Bilinear,
    Average,
}

/// RGB dither selector, other-mode high bits 6:7 (`G_MDSFT_RGBDITHER`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgbDither {
    MagicSquare,
    Bayer,
    Noise,
    Disabled,
}

/// Alpha dither selector, other-mode high bits 4:5 (`G_MDSFT_ALPHADITHER`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaDither {
    Pattern,
    InversePattern,
    Noise,
    Disabled,
}

/// Alpha-compare mode, other-mode low bits 0:1 (`G_MDSFT_ALPHACOMPARE`).
/// Encoding 2 is reserved (`G_AC_NONE=0`, `G_AC_THRESHOLD=1`,
/// `G_AC_DITHER=3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlphaCompare {
    None,
    Threshold,
    Dither,
}

/// `IM_RD` (other-mode low bit 6). Programming Manual Chapter 15, "Mode Bit
/// Descriptions," names it the color/coverage read-modify-write enable but
/// does not say what the blender's memory inputs hold when it is clear.
/// paraLLEl-RDP (MIT) `shaders/memory_interfacing.h` fills that gap: the
/// destination pixel is loaded unconditionally (`init_tile` ->
/// `load_vram_color`), and `decode_memory_color(image_read_en)` keeps its RGB
/// either way, forcing only memory coverage to `0xe0` (three-bit 7, count 8)
/// when the read is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageRead {
    Enabled,
    Disabled,
}

/// Coverage destination, other-mode low bits 8:9 (`CVG_DST_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageDestination {
    Clamp,
    Wrap,
    Full,
    Save,
}

/// Z-buffer compositing mode, other-mode low bits 10:11 (`ZMODE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepthMode {
    Opaque,
    Interpenetrating,
    Translucent,
    Decal,
}

/// One RDP blender cycle's four two-bit selectors (`B = (P*A + M*B) / (A+B)`
/// packing). Values are kept as raw wire selectors -- resolving them to
/// semantic blend inputs is a future consumer's job, not this decode slice's;
/// this mirrors the admitted reference's `BlenderCycle` (`gbi/types.rs`) and
/// RT64's `blenderInputs()` 16-bit low-word slice
/// (`shared/rt64_other_mode.h:22-24`), which these four fields exactly cover:
/// low-word bits 16:31, interleaved two bits at a time between the cycles --
/// cycle 1 reads {30:31, 26:27, 22:23, 18:19} as `color_a, alpha_a, color_b,
/// alpha_b`; cycle 2 reads the same shape shifted down two bits, {28:29,
/// 24:25, 20:21, 16:17}.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlenderCycle {
    pub color_a: u8,
    pub alpha_a: u8,
    pub color_b: u8,
    pub alpha_b: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtherMode {
    high: u32,
    low: u32,
}

impl OtherMode {
    /// Build an `OtherMode` from the two raw `G_SETOTHERMODE` wire words,
    /// exactly as they arrive on the DPC bus.
    ///
    /// This is the total inverse of the already-public [`OtherMode::high`]
    /// and [`OtherMode::low`] accessors: every `(high, low)` pair is a
    /// representable mode word, so the constructor cannot fail and adds no
    /// invariant that the accessors do not already expose. It is public so
    /// out-of-crate characterization tests (`fn64-rt64-characterization`)
    /// can drive the decoders from wire words rather than reconstructing a
    /// mode through an unrelated public path.
    pub const fn from_wire(high: u32, low: u32) -> Self {
        Self { high, low }
    }

    /// The other-modes register's power-on content: both wire words zero.
    /// See `RdpState`'s `other_mode`/`combine` field doc for the citation.
    pub const POWER_ON: Self = Self::from_wire(0, 0);

    pub const fn high(self) -> u32 {
        self.high
    }

    pub const fn low(self) -> u32 {
        self.low
    }

    pub const fn cycle_type(self) -> CycleType {
        match (self.high >> 20) & 0x3 {
            0 => CycleType::OneCycle,
            1 => CycleType::TwoCycle,
            2 => CycleType::Copy,
            _ => CycleType::Fill,
        }
    }

    /// Decodes other-mode high bits 15:14 as the two independent hardware
    /// bits they are: bit 15 is `en_tlut`, bit 14 is `tlut_type`
    /// (pinned RT64 `hle/rt64_rdp_tmem.cpp:176-185`). With `en_tlut` clear
    /// the type bit is dead, so both encodings 0 and 1 are `Disabled`.
    pub const fn texture_lut_mode(self) -> TextureLutMode {
        let enabled = self.high & (1 << 15) != 0;
        let ia = self.high & (1 << 14) != 0;
        if !enabled {
            TextureLutMode::Disabled
        } else if ia {
            TextureLutMode::Ia16
        } else {
            TextureLutMode::Rgba16
        }
    }

    /// Other-mode high bits 12:13 (`G_MDSFT_TEXTFILT`).
    pub const fn texture_filter(self) -> TextureFilter {
        match (self.high >> 12) & 0x3 {
            0 => TextureFilter::Point,
            1 => TextureFilter::Reserved,
            2 => TextureFilter::Bilinear,
            _ => TextureFilter::Average,
        }
    }

    /// Other-mode high bits 6:7 (`G_MDSFT_RGBDITHER`).
    pub const fn rgb_dither(self) -> RgbDither {
        match (self.high >> 6) & 0x3 {
            0 => RgbDither::MagicSquare,
            1 => RgbDither::Bayer,
            2 => RgbDither::Noise,
            _ => RgbDither::Disabled,
        }
    }

    /// Other-mode high bits 4:5 (`G_MDSFT_ALPHADITHER`).
    pub const fn alpha_dither(self) -> AlphaDither {
        match (self.high >> 4) & 0x3 {
            0 => AlphaDither::Pattern,
            1 => AlphaDither::InversePattern,
            2 => AlphaDither::Noise,
            _ => AlphaDither::Disabled,
        }
    }

    /// Other-mode high bit 8 (`G_MDSFT_COMBKEY`): chroma-key enable consumed
    /// by the color combiner's `KeyCenter`/`KeyScale` inputs.
    pub const fn combine_key(self) -> bool {
        self.high & (1 << 8) != 0
    }

    /// Other-mode high bits 9:11 (`G_MDSFT_TEXTCONV`). Kept as a raw 3-bit
    /// selector -- resolving it to a semantic texel-conversion mode is a
    /// future texture-sampling consumer's job, matching the admitted
    /// reference's `texture_convert`.
    pub const fn texture_convert(self) -> u8 {
        ((self.high >> 9) & 0x7) as u8
    }

    /// Other-mode high bit 16 (`G_MDSFT_TEXTLOD`).
    pub const fn texture_lod(self) -> bool {
        self.high & (1 << 16) != 0
    }

    /// Other-mode high bits 17:18 (`G_MDSFT_TEXTDETAIL`).
    pub const fn texture_detail(self) -> u8 {
        ((self.high >> 17) & 0x3) as u8
    }

    /// Other-mode high bit 19 (`G_MDSFT_TEXTPERSP`).
    pub const fn texture_perspective(self) -> bool {
        self.high & (1 << 19) != 0
    }

    /// The same mode without perspective correction, for a triangle whose
    /// texture coefficients are all zero
    /// ([`crate::raw_dpc::RawTriangle::with_zero_texture_coefficients`]).
    /// Its W is 0, and 0/0 has no defined quotient, so it keeps S = T = 0
    /// undivided.
    pub(crate) const fn without_texture_perspective(self) -> Self {
        Self {
            high: self.high & !(1 << 19),
            low: self.low,
        }
    }

    /// Other-mode high bit 23. Not present in RT64's `OtherMode` struct;
    /// carried over from the admitted reference's public `ultra64/gbi.h`
    /// provenance only (see module doc).
    pub const fn one_primitive_pipeline(self) -> bool {
        self.high & (1 << 23) != 0
    }

    /// Other-mode low bits 0:1 (`G_MDSFT_ALPHACOMPARE`). **Not a two-bit
    /// enum on hardware:** pinned RT64 decodes two independent bits
    /// (`src/core/n64video/rdp.c:659-660`):
    ///
    /// ```c
    /// wstate->other_modes.dither_alpha_en  = (args[1] >> 1) & 1;
    /// wstate->other_modes.alpha_compare_en = (args[1] >> 0) & 1;
    /// ```
    ///
    /// `rdp/blender.c`'s `alpha_compare` short-circuits on bit 0 alone
    /// (`if (!alpha_compare_en) return 1;`), and the separate copy-mode
    /// inline compare gates on the same bit alone
    /// (`rdp/rasterizer.c:1971`). Wire encoding 2 is therefore
    /// `alpha_compare_en = 0, dither_alpha_en = 1`: the compare is **off**
    /// and the dither bit is ignored, i.e. behaviourally `G_AC_NONE`.
    /// See `docs/rt64/RT64-GUARD-AUDIT.md` finding A3.
    pub const fn alpha_compare(self) -> AlphaCompare {
        if self.low & 0x1 == 0 {
            AlphaCompare::None
        } else if self.low & 0x2 != 0 {
            AlphaCompare::Dither
        } else {
            AlphaCompare::Threshold
        }
    }

    /// Other-mode low bit 2 (`G_MDSFT_ZSRCSEL` / RT64 `zSource()`): `true`
    /// selects the primitive-supplied depth (`gDPSetPrimDepth`) over the
    /// per-pixel rasterized depth.
    pub const fn primitive_depth_source(self) -> bool {
        self.low & (1 << 2) != 0
    }

    /// Other-mode low bit 3 (`AA_EN`).
    pub const fn antialias_enabled(self) -> bool {
        self.low & 0x0008 != 0
    }

    /// Other-mode low bit 4 (`Z_CMP`).
    pub const fn depth_compare_enabled(self) -> bool {
        self.low & 0x0010 != 0
    }

    /// Other-mode low bit 5 (`Z_UPD`).
    pub const fn depth_update_enabled(self) -> bool {
        self.low & 0x0020 != 0
    }

    /// Other-mode low bit 6 (`IM_RD`).
    pub const fn image_read_enabled(self) -> bool {
        self.low & 0x0040 != 0
    }

    /// Other-mode low bit 6 (`IM_RD`), parsed for the blender's memory
    /// inputs. See [`ImageRead`].
    pub const fn image_read(self) -> ImageRead {
        if self.image_read_enabled() {
            ImageRead::Enabled
        } else {
            ImageRead::Disabled
        }
    }

    /// Other-mode low bit 7 (`CLR_ON_CVG`).
    pub const fn clear_on_coverage(self) -> bool {
        self.low & 0x0080 != 0
    }

    /// Other-mode low bits 8:9 (`CVG_DST_*`).
    pub const fn coverage_destination(self) -> CoverageDestination {
        match (self.low >> 8) & 0x3 {
            0 => CoverageDestination::Clamp,
            1 => CoverageDestination::Wrap,
            2 => CoverageDestination::Full,
            _ => CoverageDestination::Save,
        }
    }

    /// `Z_CMP` with `ZMODE_INTER`: the only depth test that can rescale a
    /// fragment's coverage. `Z_UPD` alone writes depth without running the
    /// test, so it never takes the interpenetrating arm, and `IM_RD` does not
    /// matter because with it clear memory coverage reads as full and every
    /// covered fragment can wrap.
    pub const fn compares_interpenetrating_depth(self) -> bool {
        self.depth_compare_enabled() && matches!(self.depth_mode(), DepthMode::Interpenetrating)
    }

    /// Other-mode low bits 10:11 (`ZMODE_*`).
    pub const fn depth_mode(self) -> DepthMode {
        match (self.low >> 10) & 0x3 {
            0 => DepthMode::Opaque,
            1 => DepthMode::Interpenetrating,
            2 => DepthMode::Translucent,
            _ => DepthMode::Decal,
        }
    }

    /// Other-mode low bit 12 (`CVG_X_ALPHA`).
    pub const fn coverage_times_alpha(self) -> bool {
        self.low & 0x1000 != 0
    }

    /// Other-mode low bit 13 (`ALPHA_CVG_SEL`).
    pub const fn alpha_coverage_select(self) -> bool {
        self.low & 0x2000 != 0
    }

    /// Other-mode low bit 14 (`FORCE_BL`).
    pub const fn force_blend(self) -> bool {
        self.low & 0x4000 != 0
    }

    /// Other-mode low bits 30:31 (color A), 26:27 (alpha A), 22:23 (color
    /// B), 18:19 (alpha B): cycle 1's four blender selectors.
    pub const fn blender_cycle_1(self) -> BlenderCycle {
        BlenderCycle {
            color_a: ((self.low >> 30) & 0x3) as u8,
            alpha_a: ((self.low >> 26) & 0x3) as u8,
            color_b: ((self.low >> 22) & 0x3) as u8,
            alpha_b: ((self.low >> 18) & 0x3) as u8,
        }
    }

    /// Other-mode low bits 28:29 (color A), 24:25 (alpha A), 20:21 (color
    /// B), 16:17 (alpha B): cycle 2's four blender selectors.
    pub const fn blender_cycle_2(self) -> BlenderCycle {
        BlenderCycle {
            color_a: ((self.low >> 28) & 0x3) as u8,
            alpha_a: ((self.low >> 24) & 0x3) as u8,
            color_b: ((self.low >> 20) & 0x3) as u8,
            alpha_b: ((self.low >> 16) & 0x3) as u8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Rgba,
    Yuv,
    ColorIndex,
    IntensityAlpha,
    Intensity,
    Reserved(ReservedImageFormat),
}

impl ImageFormat {
    /// Decodes the three-bit `G_IM_FMT` field in the low bits of `raw`.
    pub(crate) const fn from_wire(raw: u32) -> Self {
        match raw & 7 {
            0 => Self::Rgba,
            1 => Self::Yuv,
            2 => Self::ColorIndex,
            3 => Self::IntensityAlpha,
            4 => Self::Intensity,
            5 => Self::Reserved(ReservedImageFormat::Format5),
            6 => Self::Reserved(ReservedImageFormat::Format6),
            _ => Self::Reserved(ReservedImageFormat::Format7),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelSize {
    Bits4,
    Bits8,
    Bits16,
    Bits32,
}

impl PixelSize {
    pub const fn bytes_per_pixel(self) -> Option<u32> {
        match self {
            Self::Bits4 => None,
            Self::Bits8 => Some(1),
            Self::Bits16 => Some(2),
            Self::Bits32 => Some(4),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorImage {
    format: ImageFormat,
    size: PixelSize,
    width: u32,
    address: PhysicalAddress,
}

/// The depth-buffer binding from `G_SETZIMG` (`0xfe`) or its `G_SETMASKIMG`
/// (`0x3e`) alias. The RDP's Z image carries only a base address -- no
/// format, size, or width field, unlike `SetColorImage` -- because its
/// pixel format is fixed (the 18-bit exponent/mantissa depth-memory
/// encoding, N64 Programming Manual Ch. 16). angrylion binds both opcodes
/// identically as `zb_address = args[1] & 0x00ffffff`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZImage {
    address: PhysicalAddress,
}

impl ZImage {
    pub(crate) const fn from_wire(address: PhysicalAddress) -> Self {
        Self { address }
    }

    pub const fn address(self) -> PhysicalAddress {
        self.address
    }
}

impl ColorImage {
    pub(crate) const fn from_wire(
        format: ImageFormat,
        size: PixelSize,
        width: u32,
        address: PhysicalAddress,
    ) -> Self {
        Self {
            format,
            size,
            width,
            address,
        }
    }

    pub const fn format(self) -> ImageFormat {
        self.format
    }

    pub const fn size(self) -> PixelSize {
        self.size
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn address(self) -> PhysicalAddress {
        self.address
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillColor(u32);

impl FillColor {
    pub(crate) const fn from_wire(value: u32) -> Self {
        Self(value)
    }

    pub const fn value(self) -> u32 {
        self.0
    }

    pub const fn rgba32(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }
}

/// A fragment constant-register RGBA color, decoded from one raw 32-bit wire
/// word exactly as RT64's `setEnvColor`/`setPrimColor`/`setBlendColor`/
/// `setFogColor` do (`src/hle/rt64_rdp.cpp:837-932`, pinned commit
/// `5473732a822a4423b5696e7cb18fecc425a59875`): byte 3 (bits 31:24) is red,
/// byte 2 (bits 23:16) is green, byte 1 (bits 15:8) is blue, byte 0 (bits
/// 7:0) is alpha -- the same big-endian RGBA8888 packing this crate's
/// existing `FillColor` already uses. RT64 additionally normalizes each byte
/// to `[0.0, 1.0]` by dividing by `255.0`; `normalized()` reproduces that
/// exact division while `rgba8()`/`value()` retain the raw byte and word
/// forms so the wire content stays mechanically auditable alongside the
/// derived float.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color4(u32);

/// The RDP color registers power up holding zero, so the `Default` of a
/// color word is the all-zero wire value rather than an "absent" marker --
/// see [`RdpState`]'s constant-color field doc for the reference-lane and
/// RT64 citations.
impl Default for Color4 {
    fn default() -> Self {
        Self::from_wire(0)
    }
}

impl Color4 {
    /// Build a `Color4` from the raw 32-bit RDP color register word.
    ///
    /// The total inverse of the already-public [`Color4::value`]: a color
    /// register holds an arbitrary 32-bit word (the power-up value is zero,
    /// see the `Default` impl above), so every input is representable and
    /// the constructor cannot fail. Public so out-of-crate characterization
    /// tests (`fn64-rt64-characterization`) can compare a decode against the
    /// wire word it came from.
    pub const fn from_wire(value: u32) -> Self {
        Self(value)
    }

    pub const fn value(self) -> u32 {
        self.0
    }

    /// `[red, green, blue, alpha]`, matching `FillColor::rgba32`'s byte
    /// order.
    pub const fn rgba8(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }

    /// `[red, green, blue, alpha]` each divided by `255.0`, matching RT64's
    /// `setEnvColor`/`setPrimColor`/`setBlendColor`/`setFogColor` exactly
    /// (`color.x/y/z/w = ((color >> shift) & 0xFF) / 255.0f`).
    pub fn normalized(self) -> [f32; 4] {
        let [r, g, b, a] = self.rgba8();
        [
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            f32::from(a) / 255.0,
        ]
    }
}

/// `SetPrimColor`'s minimum-LOD and primitive-LOD-fraction bytes, decoded
/// exactly as RT64's `GBI_RDP::setPrimColor` extracts them from the
/// command's first wire word (`src/gbi/rt64_gbi_rdp.cpp:100-106`, pinned
/// commit `5473732a822a4423b5696e7cb18fecc425a59875`):
///
/// ```text
/// lodFrac = w0 bits 0:7   (p0(0, 8), full byte)
/// lodMin  = w0 bits 8:12  (p0(8, 5), only 5 of the public 8 documented bits)
/// ```
///
/// RT64's own comment at that site: "While the manual states that lodMin has
/// 8 bits of precision, the RDP only uses 5 of them" -- so `lod_min()` is
/// deliberately a 5-bit narrow type (`0..=31`), not `u8`, and decode masks to
/// exactly those 5 bits rather than the full byte the command word reserves.
/// `RDP::setPrimColor` (`src/hle/rt64_rdp.cpp:860-871`) then normalizes:
/// `lodFrac / 256.0f`, `lodMin / 32.0f`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrimLod {
    lod_frac: u8,
    lod_min: u8,
}

impl PrimLod {
    pub(crate) const fn from_wire(w0: u32) -> Self {
        Self {
            lod_frac: (w0 & 0xff) as u8,
            lod_min: ((w0 >> 8) & 0x1f) as u8,
        }
    }

    /// Raw primitive-LOD-fraction byte (`w0` bits 0:7, the full byte).
    pub const fn lod_frac(self) -> u8 {
        self.lod_frac
    }

    /// Raw minimum-LOD value, already masked to the 5 bits the RDP consults
    /// (`w0` bits 8:12) -- never the full 8-bit field the public command
    /// layout reserves.
    pub const fn lod_min(self) -> u8 {
        self.lod_min
    }

    /// `lod_frac() / 256.0`, matching RT64's `primLOD.x = lodFrac / 256.0f`.
    pub fn lod_frac_normalized(self) -> f32 {
        f32::from(self.lod_frac) / 256.0
    }

    /// `lod_min() / 32.0`, matching RT64's `primLOD.y = lodMin / 32.0f`.
    pub fn lod_min_normalized(self) -> f32 {
        f32::from(self.lod_min) / 32.0
    }
}

/// `SetPrimColor`'s complete decoded payload: RT64 stages this command's
/// `lodFrac`/`lodMin`/`color` fields together in one call
/// (`RDP::setPrimColor(uint8_t lodFrac, uint8_t lodMin, uint32_t color)`,
/// `src/hle/rt64_rdp.cpp:860`), so this type keeps them together rather than
/// splitting them into two independently-staged registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrimColor {
    lod: PrimLod,
    color: Color4,
}

/// Zero LOD word and zero color word: `SetPrimColor`'s power-on state, the
/// same all-zero `primColor` RT64 installs at `rt64_state.cpp:126`.
impl Default for PrimColor {
    fn default() -> Self {
        Self::from_wire(0, 0)
    }
}

impl PrimColor {
    pub(crate) const fn from_wire(w0: u32, w1: u32) -> Self {
        Self {
            lod: PrimLod::from_wire(w0),
            color: Color4::from_wire(w1),
        }
    }

    pub const fn lod(self) -> PrimLod {
        self.lod
    }

    pub const fn color(self) -> Color4 {
        self.color
    }
}

/// `SetPrimDepth`'s primitive depth and delta-Z, decoded and normalized
/// exactly as RT64's `RDP::setPrimDepth` (`src/hle/rt64_rdp.cpp:961-968`,
/// pinned commit `5473732a822a4423b5696e7cb18fecc425a59875`):
///
/// ```text
/// primDepth.x = (z  & 0x7FFFU) * (1.0f / 32767.0f)   // NOTE: 15-bit mask
/// primDepth.y = (dz & 0xFFFFU) * (1.0f / 65535.0f)   // full 16-bit mask
/// ```
///
/// The `z` mask is deliberately `0x7FFF` (15 bits), not `0xFFFF` -- RT64
/// discards the wire word's top bit rather than treating it as part of the
/// depth value, and the normalizing divisor `32767.0` (`2^15 - 1`) matches
/// that narrower domain exactly. `dz` uses the full 16-bit mask and divisor
/// `65535.0` (`2^16 - 1`). Both raw fields are retained unmasked-input-proof:
/// `z()`/`dz()` return the already-masked values actually consulted, so a
/// caller inspecting this type sees precisely what RT64 saw, not the
/// command's raw, possibly-hostile wire bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrimDepth {
    z: u16,
    dz: u16,
}

impl PrimDepth {
    /// Decodes the value word of a SetPrimDepth command.
    pub const fn from_wire(w1: u32) -> Self {
        let raw_z = (w1 >> 16) as u16;
        let raw_dz = w1 as u16;
        Self {
            z: raw_z & 0x7fff,
            dz: raw_dz,
        }
    }

    /// The masked 15-bit primitive depth (`w1` bits 16:30; bit 31 is
    /// discarded, matching RT64's `z & 0x7FFFU`).
    pub const fn z(self) -> u16 {
        self.z
    }

    /// The full 16-bit delta-Z (`w1` bits 0:15).
    pub const fn dz(self) -> u16 {
        self.dz
    }

    /// `z() / 32767.0`, matching RT64's `(z & 0x7FFFU) * (1.0f / 32767.0f)`.
    pub fn z_normalized(self) -> f32 {
        f32::from(self.z) / 32767.0
    }

    /// `dz() / 65535.0`, matching RT64's `(dz & 0xFFFFU) * (1.0f / 65535.0f)`.
    pub fn dz_normalized(self) -> f32 {
        f32::from(self.dz) / 65535.0
    }
}

/// The six signed nine-bit coefficients from SGI's *RDP Command Summary*,
/// "Set Convert", stored as raw two's-complement bit patterns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SetConvertState {
    pub(crate) k0: u16,
    pub(crate) k1: u16,
    pub(crate) k2: u16,
    pub(crate) k3: u16,
    pub(crate) k4: u16,
    pub(crate) k5: u16,
}

impl SetConvertState {
    pub(crate) const fn from_wire(w0: u32, w1: u32) -> Self {
        Self {
            k0: ((w0 >> 13) & 0x1ff) as u16,
            k1: ((w0 >> 4) & 0x1ff) as u16,
            k2: (((w0 & 0xf) << 5) | (w1 >> 27)) as u16,
            k3: ((w1 >> 18) & 0x1ff) as u16,
            k4: ((w1 >> 9) & 0x1ff) as u16,
            k5: (w1 & 0x1ff) as u16,
        }
    }
}

/// Raw chroma-key fields from SGI's *RDP Command Summary*, "Set Key R".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SetKeyRState {
    pub(crate) width_r: u16,
    pub(crate) center_r: u8,
    pub(crate) scale_r: u8,
}

impl SetKeyRState {
    pub(crate) const fn from_wire(w1: u32) -> Self {
        Self {
            width_r: ((w1 >> 16) & 0xfff) as u16,
            center_r: (w1 >> 8) as u8,
            scale_r: w1 as u8,
        }
    }
}

/// Raw chroma-key fields from SGI's *RDP Command Summary*, "Set Key GB".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SetKeyGbState {
    pub(crate) width_g: u16,
    pub(crate) width_b: u16,
    pub(crate) center_g: u8,
    pub(crate) scale_g: u8,
    pub(crate) center_b: u8,
    pub(crate) scale_b: u8,
}

impl SetKeyGbState {
    pub(crate) const fn from_wire(w0: u32, w1: u32) -> Self {
        Self {
            width_g: ((w0 >> 12) & 0xfff) as u16,
            width_b: (w0 & 0xfff) as u16,
            center_g: (w1 >> 24) as u8,
            scale_g: (w1 >> 16) as u8,
            center_b: (w1 >> 8) as u8,
            scale_b: w1 as u8,
        }
    }
}

/// The `SetConvert` and `SetKeyR`/`SetKeyGB` registers current at one draw's
/// stream position: the combiner's `K4`/`K5` and `KEY_CENTER`/`KEY_SCALE`
/// inputs read them. `None` is a register the guest has not written; its
/// fields read as power-on zero (`docs/HARDWARE-AMBIGUITY.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CombinerConstantRegisters {
    pub(crate) convert: Option<SetConvertState>,
    pub(crate) key_r: Option<SetKeyRState>,
    pub(crate) key_gb: Option<SetKeyGbState>,
}

impl CombinerConstantRegisters {
    pub(crate) const fn convert_written(self) -> bool {
        self.convert.is_some()
    }

    pub(crate) const fn key_written(self) -> bool {
        self.key_r.is_some() && self.key_gb.is_some()
    }

    /// The texture filter's convert stage, K0-K3 as signed S1.7 multipliers:
    /// `R = Y + K0*V`, `G = Y + K1*U + K2*V`, `B = Y + K3*U`, alpha unchanged
    /// (n64brew *Reality Display Processor/Commands*, "Set Convert"; SGI
    /// *RDP Command Summary* Table 28). U and V are biased by 128 and each
    /// channel clamps to eight bits, as `fn64-render-reference`'s
    /// `ConvertState::convert_texel` computes. An unwritten register
    /// converts with power-on zero coefficients, leaving `R = G = B = Y`.
    pub(crate) fn convert_texel(self, texel: [u8; 4]) -> [u8; 4] {
        let [k0, k1, k2, k3] = self.convert.map_or([0; 4], |convert| {
            [convert.k0, convert.k1, convert.k2, convert.k3].map(|k| i32::from(signed_9(k)))
        });
        let y = i32::from(texel[0]);
        let u = i32::from(texel[1]) - 128;
        let v = i32::from(texel[2]) - 128;
        let multiply = |coefficient: i32, component: i32| (coefficient * component).div_euclid(128);
        let clamp = |value: i32| value.clamp(0, 255) as u8;
        [
            clamp(y + multiply(k0, v)),
            clamp(y + multiply(k1, u) + multiply(k2, v)),
            clamp(y + multiply(k3, u)),
            texel[3],
        ]
    }

    /// `K4` as a combiner input: the signed nine-bit field over 255, the
    /// scale of the 8-bit colour inputs it is subtracted from.
    pub(crate) fn k4(self) -> f32 {
        self.convert
            .map_or(0.0, |convert| f32::from(signed_9(convert.k4)) / 255.0)
    }

    /// `K5` as a combiner input: the signed nine-bit field over 256, the
    /// scale of the multiplier slot it is read in.
    pub(crate) fn k5(self) -> f32 {
        self.convert
            .map_or(0.0, |convert| f32::from(signed_9(convert.k5)) / 256.0)
    }

    /// `KEY_CENTER`: red from `SetKeyR`, green and blue from `SetKeyGB`,
    /// each over 255.
    pub(crate) fn key_center(self) -> [f32; 3] {
        let r = self.key_r.map_or(0, |key| key.center_r);
        let (g, b) = self.key_gb.map_or((0, 0), |key| (key.center_g, key.center_b));
        [r, g, b].map(|value| f32::from(value) / 255.0)
    }

    /// `KEY_SCALE`, assembled like [`Self::key_center`].
    pub(crate) fn key_scale(self) -> [f32; 3] {
        let r = self.key_r.map_or(0, |key| key.scale_r);
        let (g, b) = self.key_gb.map_or((0, 0), |key| (key.scale_g, key.scale_b));
        [r, g, b].map(|value| f32::from(value) / 255.0)
    }
}

const fn signed_9(raw: u16) -> i16 {
    ((raw << 7) as i16) >> 7
}

/// Codecs for the RDP registers a save state carries.
pub(crate) mod save_codec {
    use super::*;
    use fn64_render_ir::PhysicalMemoryLayout;
    use fn64_runtime::state_codec::{StateCodec, StateDecodeError, StateReader};
    use fn64_runtime::{state_enum, state_struct};

    state_struct!(OtherMode { high, low });
    state_struct!(FillColor { 0 });
    state_struct!(Color4 { 0 });
    state_struct!(PrimLod { lod_frac, lod_min });
    state_struct!(PrimColor { lod, color });
    state_struct!(PrimDepth { z, dz });
    state_struct!(SetConvertState { k0, k1, k2, k3, k4, k5 });
    state_struct!(SetKeyRState { width_r, center_r, scale_r });
    state_struct!(SetKeyGbState { width_g, width_b, center_g, scale_g, center_b, scale_b });
    impl StateCodec for ImageFormat {
        fn encode(&self, out: &mut Vec<u8>) {
            out.push(match self {
                Self::Rgba => 0,
                Self::Yuv => 1,
                Self::ColorIndex => 2,
                Self::IntensityAlpha => 3,
                Self::Intensity => 4,
                Self::Reserved(format) => format.wire_code(),
            });
        }

        fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
            // The register masks high bits. A save must reject them.
            match u8::decode(input)? {
                tag @ 0..=7 => Ok(Self::from_wire(u32::from(tag))),
                value => Err(StateDecodeError::InvalidValue {
                    what: "ImageFormat",
                    value: u64::from(value),
                }),
            }
        }

        fn shape(out: &mut String) {
            out.push_str("ImageFormat{0..=7 as on the wire}");
        }
    }
    state_enum!(PixelSize { 0 => Bits4, 1 => Bits8, 2 => Bits16, 3 => Bits32 });

    /// Everything [`RdpState`] holds except the host's target height and the
    /// residency cache, which belong to the loading backend.
    pub(crate) struct RdpRegisters {
        other_mode: OtherMode,
        color_image: Option<ColorImage>,
        z_image: Option<ZImage>,
        fill_color: Option<FillColor>,
        env_color: Color4,
        prim_color: PrimColor,
        blend_color: Color4,
        fog_color: Color4,
        convert: Option<SetConvertState>,
        key_r: Option<SetKeyRState>,
        key_gb: Option<SetKeyGbState>,
        prim_depth: Option<PrimDepth>,
        combine: CombineParams,
        scissor: Option<crate::targets::RdpScissorRect>,
        tmem: TmemState,
        target_rows: crate::targets::ColorImageRows,
    }
    state_struct!(RdpRegisters {
        other_mode, color_image, z_image, fill_color, env_color, prim_color, blend_color,
        fog_color, convert, key_r, key_gb, prim_depth, combine, scissor, tmem, target_rows,
    });

    impl RdpRegisters {
        pub(crate) fn capture(state: &RdpState) -> Self {
            let RdpState {
                other_mode,
                color_image,
                z_image,
                fill_color,
                env_color,
                prim_color,
                blend_color,
                fog_color,
                convert,
                key_r,
                key_gb,
                prim_depth,
                combine,
                scissor,
                tmem,
                color_target_height: _,
                target_rows,
                known_resident_targets: _,
            } = state;
            Self {
                other_mode: *other_mode,
                color_image: *color_image,
                z_image: *z_image,
                fill_color: *fill_color,
                env_color: *env_color,
                prim_color: *prim_color,
                blend_color: *blend_color,
                fog_color: *fog_color,
                convert: *convert,
                key_r: *key_r,
                key_gb: *key_gb,
                prim_depth: *prim_depth,
                combine: *combine,
                scissor: *scissor,
                tmem: tmem.clone(),
                target_rows: *target_rows,
            }
        }

        pub(crate) fn apply(self, state: &mut RdpState) {
            *state = RdpState {
                other_mode: self.other_mode,
                color_image: self.color_image,
                z_image: self.z_image,
                fill_color: self.fill_color,
                env_color: self.env_color,
                prim_color: self.prim_color,
                blend_color: self.blend_color,
                fog_color: self.fog_color,
                convert: self.convert,
                key_r: self.key_r,
                key_gb: self.key_gb,
                prim_depth: self.prim_depth,
                combine: self.combine,
                scissor: self.scissor,
                tmem: self.tmem,
                color_target_height: state.color_target_height,
                target_rows: self.target_rows,
                known_resident_targets: Vec::new(),
            };
        }
    }

    pub(crate) const LAYOUT_SHAPE: &str = "layout:u32,";
    pub(crate) const ADDRESS_SHAPE: &str = "layout:u32,address:u32,";

    pub(crate) fn encode_layout(layout: PhysicalMemoryLayout, out: &mut Vec<u8>) {
        layout.bytes().encode(out);
    }

    pub(crate) fn decode_layout(
        input: &mut StateReader<'_>,
    ) -> Result<PhysicalMemoryLayout, StateDecodeError> {
        let bytes = u32::decode(input)?;
        PhysicalMemoryLayout::try_new(bytes).map_err(|_| StateDecodeError::InvalidValue {
            what: "RDRAM layout",
            value: u64::from(bytes),
        })
    }

    pub(crate) fn encode_address(address: PhysicalAddress, out: &mut Vec<u8>) {
        encode_layout(address.layout(), out);
        address.get().encode(out);
    }

    pub(crate) fn decode_address(
        input: &mut StateReader<'_>,
    ) -> Result<PhysicalAddress, StateDecodeError> {
        let layout = decode_layout(input)?;
        let address = u32::decode(input)?;
        layout.address(address).map_err(|_| StateDecodeError::InvalidValue {
            what: "RDP address",
            value: u64::from(address),
        })
    }

    impl StateCodec for ColorImage {
        fn encode(&self, out: &mut Vec<u8>) {
            let Self { format, size, width, address } = self;
            format.encode(out);
            size.encode(out);
            width.encode(out);
            encode_address(*address, out);
        }
        fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
            Ok(Self {
                format: StateCodec::decode(input)?,
                size: StateCodec::decode(input)?,
                width: StateCodec::decode(input)?,
                address: decode_address(input)?,
            })
        }
        fn shape(out: &mut String) {
            out.push_str("ColorImage{");
            <(ImageFormat, PixelSize, u16)>::shape(out);
            out.push_str(ADDRESS_SHAPE);
            out.push('}');
        }
    }

    impl StateCodec for ZImage {
        fn encode(&self, out: &mut Vec<u8>) {
            let Self { address } = self;
            encode_address(*address, out);
        }
        fn decode(input: &mut StateReader<'_>) -> Result<Self, StateDecodeError> {
            decode_address(input).map(|address| Self { address })
        }
        fn shape(out: &mut String) {
            out.push_str("ZImage{");
            out.push_str(ADDRESS_SHAPE);
            out.push('}');
        }
    }
}

/// Durable renderer state is immutable to the decoder. A caller can publish a
/// staged result only at a later owner-controlled commit boundary.
#[derive(Debug, PartialEq, Eq)]
pub struct RdpState {
    /// The other-modes and combiner registers are **not** `Option`, for the
    /// same reason as the constant-color registers below: they are
    /// registers with a defined power-on value, all-zero wire words
    /// ([`OtherMode::POWER_ON`], [`CombineParams::POWER_ON`]).
    ///
    /// paraLLEl-RDP (MIT) value-initializes the whole register image --
    /// `parallel-rdp/rdp_device.hpp:237-238` declares
    /// `StaticRasterizationState static_state = {};` and
    /// `DepthBlendState depth_blend = {};`, which together hold the
    /// combiner and other-modes state -- and `op_set_combine`
    /// (`rdp_device.cpp:661`) and `op_set_other_modes` (`:474`) only
    /// overwrite it. A DP stream may legally draw before either command
    /// has been issued; it draws against zero.
    ///
    /// Divergence: `fn64-render-reference`'s GBI-side
    /// `CombinerMode::default()` (`src/gbi/types.rs:352-356`) is a
    /// TEXEL0*SHADE modulate program kept for its original untextured
    /// fixture behavior, not a hardware power-on claim, and it is not the
    /// value modelled here.
    other_mode: OtherMode,
    color_image: Option<ColorImage>,
    z_image: Option<ZImage>,
    fill_color: Option<FillColor>,
    /// The four RDP constant-color registers are **not** `Option`: they are
    /// registers with a defined power-on value, not state that can be
    /// absent. `Default` gives each one all-zero wire bytes.
    ///
    /// Both other lanes model them exactly this way.
    /// `fn64-render-reference/src/gbi/state.rs:227` declares
    /// `blend_color: [u8; 4]` and `:387` initializes it to `[0; 4]`;
    /// RT64's own C++ (`src/hle/rt64_state.cpp:126-131`) zero-initializes
    /// `primColor`, `envColor`, `fogColor` and `blendColor` to
    /// `{0.0f, 0.0f, 0.0f, 0.0f}`, then overwrites each only when its
    /// `DrawAttribute` is marked changed (`loadDrawState`, `:174-197`).
    ///
    /// Modelling them as `Option` invented an "unset" state the RDP has no
    /// way to be in, and turned it into a refusal: a `Threshold`
    /// alpha-compare against a never-written blend color aborted the plan
    /// instead of comparing against zero. Note this is *not* the same
    /// question as whether a value was invented -- zero here is the
    /// register's real content, cited above, not a stand-in for a value
    /// nobody knows.
    ///
    /// `RdpStateDelta` keeps its `Option`s: there, `None` means "this
    /// packet issued no such command", which is a real distinction.
    env_color: Color4,
    prim_color: PrimColor,
    blend_color: Color4,
    fog_color: Color4,
    // Retain setup writes verbatim. Until a raster path consumes these
    // registers, None records that the command has yet to be issued.
    convert: Option<SetConvertState>,
    key_r: Option<SetKeyRState>,
    key_gb: Option<SetKeyGbState>,
    prim_depth: Option<PrimDepth>,
    /// Power-on value is [`CombineParams::POWER_ON`]; see `other_mode`.
    combine: CombineParams,
    /// `G_SETSCISSOR`'s latched clip rect, in the quarter-pixel wire units
    /// the scissor command latches. The public libultra macro
    /// `gDPSetScissor` (`ultra64/gbi.h:4794-4837`) shows the wire
    /// encoding: each bound is stored as `(int)(coord * 4.0f)`, i.e.
    /// quarter-pixel units in two 12-bit fields.
    ///
    /// **Durable across packets, like every other `Set*` register here.**
    /// A display list that sets the scissor once at the top of a frame and
    /// then submits several packets expects the later packets to be
    /// scissored too; keeping this per-packet would silently unscissor
    /// everything after the first.
    ///
    /// `Option` rather than a defaulted rect for the reason the doc on
    /// [`crate::targets::RdpScissorRect`]'s consumer gives: the honest
    /// default is the colour target's extent, and this struct is not where
    /// the extent is known. `None` means no `SetScissor` has been seen and
    /// the consumer supplies its own widest bound.
    scissor: Option<crate::targets::RdpScissorRect>,
    tmem: TmemState,
    /// The HOST-configured colour-target height, in scanlines.
    ///
    /// **Not RDP state.** `SetColorImage` carries a width and no height, and
    /// the RDP has no register that supplies one -- the height comes from
    /// `RenderConfig`, the same value `configured_target_extent` records at
    /// `create` time. It lives here because the DECODER needs it and has no
    /// other route to it: `plan_raw_triangle` declares one write access per
    /// covered scanline, and a triangle whose YL reaches past the target's
    /// last row would otherwise declare byte ranges the target cannot hold.
    ///
    /// `None` means no `create` has run yet, in which case a raw triangle
    /// declares nothing at all rather than guessing a height -- the same
    /// "decode succeeds, journal stays silent" shape every other unavailable
    /// precondition in `plan_raw_triangle` takes.
    ///
    /// Measured, not reasoned: with the decoder capped only by installed
    /// RDRAM, WM2000 aborted after 280 VI swaps with "FillRectangle access
    /// #59 names a range outside its own color target's full extent". The
    /// defect predates the texture rung -- it was simply unreachable while
    /// the decoder refused every triangle the ROM emits.
    color_target_height: Option<u32>,
    /// The rows each tall colour image keys
    /// ([`crate::targets::ColorImageRows`]). Durable: the decoder raises an
    /// image's rows when a draw into it is scissored past the configured
    /// height, and later packets key the same image the same way.
    target_rows: crate::targets::ColorImageRows,
    /// Host-side planning context: `ColorTargetKey`s already resident in the
    /// backend's `ColorTargetRegistry` (or written by an earlier member of the
    /// same `plan_raw_dpc_task_batch`), so brand-new target guest-RDRAM seed
    /// reads are emitted only once for genuinely non-resident targets. Never
    /// holds two overlapping keys, matching the registry it mirrors. It does
    /// not replay capacity eviction: the registry pins every key the planned
    /// transaction writes (`ColorTargetRegistry::pin_transaction_targets`),
    /// so a key this set calls resident stays resident until written.
    known_resident_targets: Vec<crate::targets::ColorTargetKey>,
}

impl Default for RdpState {
    fn default() -> Self {
        Self {
            other_mode: OtherMode::POWER_ON,
            color_image: None,
            z_image: None,
            fill_color: None,
            env_color: Color4::default(),
            prim_color: PrimColor::default(),
            blend_color: Color4::default(),
            fog_color: Color4::default(),
            convert: None,
            key_r: None,
            key_gb: None,
            prim_depth: None,
            combine: CombineParams::POWER_ON,
            scissor: None,
            tmem: TmemState::default(),
            color_target_height: None,
            target_rows: crate::targets::ColorImageRows::default(),
            known_resident_targets: Vec::new(),
        }
    }
}

impl RdpState {
    /// Records the host-configured colour-target height. Called once from
    /// `create_inner`, from the same `RenderConfig` that fills
    /// `configured_target_extent`, so the decoder's row bound and the
    /// executor's extent cannot disagree.
    pub(crate) fn set_color_target_height(&mut self, height: u32) {
        self.color_target_height = Some(height);
    }

    /// The rows the current colour image keys: the host-configured height,
    /// raised to the rows recorded for this image in
    /// [`crate::targets::ColorImageRows`].
    pub(crate) fn color_target_height(&self) -> Option<u32> {
        let configured = self.color_target_height?;
        Some(match self.color_image {
            Some(image) => self.target_rows.rows(image, configured),
            None => configured,
        })
    }

    /// The host-configured colour-target height, before any image raises it.
    pub(crate) const fn configured_color_target_height(&self) -> Option<u32> {
        self.color_target_height
    }

    pub(crate) const fn target_rows(&self) -> &crate::targets::ColorImageRows {
        &self.target_rows
    }

    pub(crate) fn set_target_rows(&mut self, value: crate::targets::ColorImageRows) {
        self.target_rows = value;
    }

    pub(crate) fn set_known_resident_targets(
        &mut self,
        targets: Vec<crate::targets::ColorTargetKey>,
    ) {
        self.known_resident_targets = targets;
    }

    /// Replays one planned member's touch order: each written key supersedes
    /// every overlapping known key, exactly as publication will.
    /// Returns true if a superseded resident has bytes outside its replacement.
    pub(crate) fn record_resident_targets(
        &mut self,
        targets: &[crate::targets::ColorTargetKey],
    ) -> bool {
        let mut partial_alias = false;
        for &target in targets {
            partial_alias |= self.partially_supersedes_resident(target);
            self.known_resident_targets.retain(|known| {
                *known == target
                    || !crate::targets::physical_ranges_overlap(known.range(), target.range())
            });
            if !self.known_resident_targets.contains(&target) {
                self.known_resident_targets.push(target);
            }
        }
        partial_alias
    }

    pub(crate) fn partially_supersedes_resident(
        &self,
        target: crate::targets::ColorTargetKey,
    ) -> bool {
        let range = target.range();
        self.known_resident_targets.iter().any(|known| {
            let old = known.range();
            (old.start().get() < range.start().get() || old.end() > range.end())
                && crate::targets::physical_ranges_overlap(old, range)
        })
    }

    pub(crate) fn clear_known_resident_targets(&mut self) {
        self.known_resident_targets.clear();
    }

    pub(crate) fn evict_resident_targets_overlapping(
        &mut self,
        range: fn64_render_ir::PhysicalRange,
    ) {
        self.known_resident_targets
            .retain(|key| !crate::targets::physical_ranges_overlap(key.range(), range));
    }

    pub(crate) fn is_known_resident_target(&self, key: &crate::targets::ColorTargetKey) -> bool {
        self.known_resident_targets.contains(key)
    }

    pub const fn other_mode(&self) -> OtherMode {
        self.other_mode
    }

    pub const fn color_image(&self) -> Option<ColorImage> {
        self.color_image
    }

    pub const fn z_image(&self) -> Option<ZImage> {
        self.z_image
    }

    pub const fn fill_color(&self) -> Option<FillColor> {
        self.fill_color
    }

    pub const fn env_color(&self) -> Color4 {
        self.env_color
    }

    pub const fn prim_color(&self) -> PrimColor {
        self.prim_color
    }

    pub const fn blend_color(&self) -> Color4 {
        self.blend_color
    }

    pub const fn fog_color(&self) -> Color4 {
        self.fog_color
    }

    pub(crate) const fn convert(&self) -> Option<SetConvertState> {
        self.convert
    }

    pub(crate) const fn key_r(&self) -> Option<SetKeyRState> {
        self.key_r
    }

    pub(crate) const fn key_gb(&self) -> Option<SetKeyGbState> {
        self.key_gb
    }

    pub const fn scissor(&self) -> Option<crate::targets::RdpScissorRect> {
        self.scissor
    }

    pub const fn prim_depth(&self) -> Option<PrimDepth> {
        self.prim_depth
    }

    pub const fn combine(&self) -> CombineParams {
        self.combine
    }

    pub const fn tmem(&self) -> &TmemState {
        &self.tmem
    }

    pub(crate) fn tmem_mut(&mut self) -> &mut TmemState {
        &mut self.tmem
    }

    pub(crate) fn fork_for_decode(&self) -> Self {
        Self {
            // Forked, not dropped: a scissor latched by an earlier packet
            // still governs this one, so a fork that reset it would
            // unscissor everything after the packet that set it.
            scissor: self.scissor,
            other_mode: self.other_mode,
            color_image: self.color_image,
            z_image: self.z_image,
            fill_color: self.fill_color,
            env_color: self.env_color,
            prim_color: self.prim_color,
            blend_color: self.blend_color,
            fog_color: self.fog_color,
            convert: self.convert,
            key_r: self.key_r,
            key_gb: self.key_gb,
            prim_depth: self.prim_depth,
            combine: self.combine,
            tmem: self.tmem.clone(),
            // Carried into the decode fork: it is what bounds
            // `plan_raw_triangle`'s row walk, and a fork that dropped it
            // would declare rows past the target's end.
            color_target_height: self.color_target_height,
            target_rows: self.target_rows,
            known_resident_targets: self.known_resident_targets.clone(),
        }
    }

    pub(crate) fn apply(&mut self, delta: &RdpStateDelta) {
        if let Some(value) = delta.other_mode {
            self.other_mode = value;
        }
        if let Some(value) = delta.color_image {
            self.color_image = Some(value);
        }
        if let Some(value) = delta.z_image {
            self.z_image = Some(value);
        }
        if let Some(value) = delta.fill_color {
            self.fill_color = Some(value);
        }
        if let Some(value) = delta.env_color {
            self.env_color = value;
        }
        if let Some(value) = delta.prim_color {
            self.prim_color = value;
        }
        if let Some(value) = delta.blend_color {
            self.blend_color = value;
        }
        if let Some(value) = delta.fog_color {
            self.fog_color = value;
        }
        if let Some(value) = delta.convert {
            self.convert = Some(value);
        }
        if let Some(value) = delta.key_r {
            self.key_r = Some(value);
        }
        if let Some(value) = delta.key_gb {
            self.key_gb = Some(value);
        }
        if let Some(value) = delta.prim_depth {
            self.prim_depth = Some(value);
        }
        if let Some(value) = delta.combine {
            self.combine = value;
        }
        if let Some(value) = delta.scissor {
            self.scissor = Some(value);
        }
        if let Some(value) = &delta.tmem {
            self.tmem = value.clone();
        }
        if let Some(value) = delta.target_rows {
            self.target_rows = value;
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RdpStateDelta {
    other_mode: Option<OtherMode>,
    color_image: Option<ColorImage>,
    z_image: Option<ZImage>,
    fill_color: Option<FillColor>,
    env_color: Option<Color4>,
    prim_color: Option<PrimColor>,
    blend_color: Option<Color4>,
    fog_color: Option<Color4>,
    convert: Option<SetConvertState>,
    key_r: Option<SetKeyRState>,
    key_gb: Option<SetKeyGbState>,
    prim_depth: Option<PrimDepth>,
    combine: Option<CombineParams>,
    /// `None` here means "this packet issued no `SetScissor`", which is a
    /// real distinction from `RdpState`'s own `None` ("none has ever been
    /// issued") -- the same split every other field in this struct makes.
    scissor: Option<crate::targets::RdpScissorRect>,
    tmem: Option<TmemState>,
    /// `None` when this packet raised no image's rows.
    target_rows: Option<crate::targets::ColorImageRows>,
}

impl RdpStateDelta {
    #[cfg(test)]
    pub const fn env_color(&self) -> Option<Color4> {
        self.env_color
    }

    #[cfg(test)]
    pub const fn prim_color(&self) -> Option<PrimColor> {
        self.prim_color
    }

    #[cfg(test)]
    pub const fn blend_color(&self) -> Option<Color4> {
        self.blend_color
    }

    #[cfg(test)]
    pub const fn fog_color(&self) -> Option<Color4> {
        self.fog_color
    }

    #[cfg(test)]
    pub const fn prim_depth(&self) -> Option<PrimDepth> {
        self.prim_depth
    }

    #[cfg(test)]
    pub const fn combine(&self) -> Option<CombineParams> {
        self.combine
    }

    pub(crate) fn set_scissor(&mut self, value: crate::targets::RdpScissorRect) {
        self.scissor = Some(value);
    }

    pub(crate) fn set_target_rows(&mut self, value: crate::targets::ColorImageRows) {
        self.target_rows = Some(value);
    }

    pub(crate) fn set_other_mode(&mut self, value: OtherMode) {
        self.other_mode = Some(value);
    }

    pub(crate) fn set_color_image(&mut self, value: ColorImage) {
        self.color_image = Some(value);
    }

    pub(crate) fn set_z_image(&mut self, value: ZImage) {
        self.z_image = Some(value);
    }

    pub(crate) fn set_fill_color(&mut self, value: FillColor) {
        self.fill_color = Some(value);
    }

    pub(crate) fn set_env_color(&mut self, value: Color4) {
        self.env_color = Some(value);
    }

    pub(crate) fn set_prim_color(&mut self, value: PrimColor) {
        self.prim_color = Some(value);
    }

    pub(crate) fn set_blend_color(&mut self, value: Color4) {
        self.blend_color = Some(value);
    }

    pub(crate) fn set_fog_color(&mut self, value: Color4) {
        self.fog_color = Some(value);
    }

    pub(crate) fn set_convert(&mut self, value: SetConvertState) {
        self.convert = Some(value);
    }

    pub(crate) fn set_key_r(&mut self, value: SetKeyRState) {
        self.key_r = Some(value);
    }

    pub(crate) fn set_key_gb(&mut self, value: SetKeyGbState) {
        self.key_gb = Some(value);
    }

    pub(crate) fn set_prim_depth(&mut self, value: PrimDepth) {
        self.prim_depth = Some(value);
    }

    pub(crate) fn set_combine(&mut self, value: CombineParams) {
        self.combine = Some(value);
    }

    pub(crate) fn set_tmem(&mut self, value: TmemState) {
        self.tmem = Some(value);
    }
}

/// Transaction-local state. Its distinct type makes cross-packet chaining an
/// explicit choice and prevents decode from masquerading as durable commit.
#[derive(Debug, PartialEq, Eq)]
#[cfg(test)]
pub struct StagedRdpState {
    state: RdpState,
    queue: QueueIdentity,
    submission_ordinal: u64,
    transaction_sequence: u64,
}

#[cfg(test)]
impl StagedRdpState {
    pub const fn other_mode(&self) -> OtherMode {
        self.state.other_mode()
    }

    pub const fn color_image(&self) -> Option<ColorImage> {
        self.state.color_image()
    }

    pub const fn fill_color(&self) -> Option<FillColor> {
        self.state.fill_color()
    }

    pub const fn env_color(&self) -> Color4 {
        self.state.env_color()
    }

    pub const fn prim_color(&self) -> PrimColor {
        self.state.prim_color()
    }

    pub const fn blend_color(&self) -> Color4 {
        self.state.blend_color()
    }

    pub const fn fog_color(&self) -> Color4 {
        self.state.fog_color()
    }

    pub const fn scissor(&self) -> Option<crate::targets::RdpScissorRect> {
        self.state.scissor()
    }

    pub const fn prim_depth(&self) -> Option<PrimDepth> {
        self.state.prim_depth()
    }

    pub const fn combine(&self) -> CombineParams {
        self.state.combine()
    }

    pub const fn tmem(&self) -> &TmemState {
        self.state.tmem()
    }

    pub const fn transaction_sequence(&self) -> u64 {
        self.transaction_sequence
    }

    pub(crate) fn from_transaction(
        state: RdpState,
        queue: QueueIdentity,
        submission_ordinal: u64,
        transaction_sequence: u64,
    ) -> Self {
        Self {
            state,
            queue,
            submission_ordinal,
            transaction_sequence,
        }
    }

    pub(crate) fn into_parts(self) -> (RdpState, QueueIdentity, u64, u64) {
        (
            self.state,
            self.queue,
            self.submission_ordinal,
            self.transaction_sequence,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// libultra's `G_CV_K0..K3` (175, -43, -89, 222) through Set Convert's
    /// matrix: neutral chroma keeps luma, saturated V clamps red high and
    /// floors green's negative product, and an unwritten register reads
    /// power-on zero, leaving gray.
    #[test]
    fn convert_texel_applies_the_set_convert_matrix_with_signed_floor_and_clamp() {
        let nine_bit = |k: i16| (k as u16) & 0x1ff;
        let registers = CombinerConstantRegisters {
            convert: Some(SetConvertState {
                k0: nine_bit(175),
                k1: nine_bit(-43),
                k2: nine_bit(-89),
                k3: nine_bit(222),
                k4: 0,
                k5: 0,
            }),
            ..CombinerConstantRegisters::default()
        };
        assert_eq!(registers.convert_texel([0x80, 0x80, 0x80, 0x7f]), [0x80, 0x80, 0x80, 0x7f]);
        assert_eq!(registers.convert_texel([0x80, 0x80, 0xff, 0xff]), [0xff, 39, 0x80, 0xff]);
        assert_eq!(registers.convert_texel([0x10, 0x00, 0x80, 0xff]), [0x10, 59, 0x00, 0xff]);
        assert_eq!(
            CombinerConstantRegisters::default().convert_texel([0x42, 0x00, 0xff, 0x11]),
            [0x42, 0x42, 0x42, 0x11]
        );
    }

    /// The HLE batch builder and the GPU rdp-raster schedule lowering both
    /// decline a triangle on this predicate. `Z_UPD` alone never runs the
    /// interpenetrating test, and `IM_RD` does not change the answer.
    #[test]
    fn interpenetrating_fallback_follows_z_cmp_under_both_image_read_values() {
        const Z_CMP: u32 = 0x0010;
        const Z_UPD: u32 = 0x0020;
        const IM_RD: u32 = 0x0040;
        const ZMODE_INTER: u32 = 1 << 10;
        for image_read in [0, IM_RD] {
            let check = |low: u32| {
                OtherMode::from_wire(0, low | image_read).compares_interpenetrating_depth()
            };
            assert!(check(ZMODE_INTER | Z_CMP), "Z_CMP, IM_RD={image_read:#x}");
            assert!(
                check(ZMODE_INTER | Z_CMP | Z_UPD),
                "Z_CMP|Z_UPD, IM_RD={image_read:#x}"
            );
            assert!(
                !check(ZMODE_INTER | Z_UPD),
                "Z_UPD only, IM_RD={image_read:#x}"
            );
            assert!(!check(ZMODE_INTER), "no depth, IM_RD={image_read:#x}");
            assert!(!check(Z_CMP | Z_UPD), "opaque, IM_RD={image_read:#x}");
            assert!(!check((3 << 10) | Z_CMP), "decal, IM_RD={image_read:#x}");
        }
    }

    /// The four RDP constant-color registers power up with defined contents,
    /// so a program that never issues `SetBlendColor`/`SetEnvColor`/
    /// `SetPrimColor`/`SetFogColor` still reads a real value -- zero.
    ///
    /// Both other lanes model exactly this. `fn64-render-reference`'s
    /// `gbi/state.rs:227` declares `blend_color: [u8; 4]` (not an `Option`)
    /// and `:387` initializes it to `[0; 4]`; RT64's own C++
    /// (`src/hle/rt64_state.cpp:126-131`) zero-initializes `primColor`,
    /// `envColor`, `fogColor` and `blendColor` to `{0,0,0,0}` and only
    /// overwrites them on a change. Modelling the durable register as
    /// "absent" invents a state the hardware does not have.
    ///
    /// Derived by hand, not from the constructor: an RDP color register is
    /// four bytes of zero at power-on, so the packed wire word is
    /// `0x0000_0000` and the alpha byte the `Threshold` comparator reads is
    /// `0`.
    #[test]
    fn the_four_constant_color_registers_power_up_zeroed_rather_than_absent() {
        let state = RdpState::default();
        assert_eq!(state.blend_color(), Color4::from_wire(0));
        assert_eq!(state.env_color(), Color4::from_wire(0));
        assert_eq!(state.fog_color(), Color4::from_wire(0));
        assert_eq!(state.prim_color(), PrimColor::from_wire(0, 0));
        assert_eq!(
            state.blend_color().rgba8()[3],
            0,
            "the power-on alpha byte is what a Threshold alpha-compare reads"
        );
    }

    /// A written register must still win. Without this the previous test
    /// could pass against a constant that ignores every `SetBlendColor`.
    #[test]
    fn a_written_constant_color_register_overrides_its_power_on_zero() {
        let mut state = RdpState::default();
        let mut delta = RdpStateDelta::default();
        delta.set_blend_color(Color4::from_wire(0x1122_3344));
        delta.set_env_color(Color4::from_wire(0x5566_7788));
        delta.set_fog_color(Color4::from_wire(0x99aa_bbcc));
        state.apply(&delta);
        assert_eq!(state.blend_color(), Color4::from_wire(0x1122_3344));
        assert_eq!(state.env_color(), Color4::from_wire(0x5566_7788));
        assert_eq!(state.fog_color(), Color4::from_wire(0x99aa_bbcc));
        assert_ne!(
            state.blend_color(),
            Color4::from_wire(0),
            "a written register must differ from the power-on value, or this test cannot \
             distinguish real tracking from a hardcoded zero"
        );
    }

    #[test]
    /// Hand-derived from the bit layout, not from the code under test:
    /// bit 15 is `en_tlut`, bit 14 is `tlut_type` (pinned RT64 `hle/rt64_rdp_tmem.cpp:176-185`
    /// ). With `en_tlut` clear the type bit
    /// is dead, so encodings 0 and 1 both mean the TLUT is off; with it set,
    /// `tlut_type` picks IA16 over RGBA16 (`rdp/rasterizer.c:76`).
    ///
    /// Retargeted from `..._without_normalization`, which pinned encoding 1
    /// as a refusal. See `docs/rt64/RT64-GUARD-AUDIT.md` finding A2.
    fn texture_lut_mode_decodes_two_independent_bits_not_a_reserved_enum() {
        assert_eq!(
            OtherMode::from_wire(0 << 14, u32::MAX).texture_lut_mode(),
            TextureLutMode::Disabled
        );
        assert_eq!(
            OtherMode::from_wire(1 << 14, 0).texture_lut_mode(),
            TextureLutMode::Disabled,
            "encoding 1 is en_tlut=0 with a dead tlut_type bit: the TLUT is simply off"
        );
        assert_eq!(
            OtherMode::from_wire(2 << 14, 0).texture_lut_mode(),
            TextureLutMode::Rgba16
        );
        assert_eq!(
            OtherMode::from_wire(3 << 14, 0).texture_lut_mode(),
            TextureLutMode::Ia16
        );
    }

    #[test]
    fn texture_lut_mode_ignores_unrelated_other_mode_bits() {
        let high = 0x00ff_ffff & !(0x3 << 14);
        assert_eq!(
            OtherMode::from_wire(high | (2 << 14), u32::MAX).texture_lut_mode(),
            TextureLutMode::Rgba16
        );
    }

    #[test]
    /// Retargeted from `reserved_texture_lut_encoding_is_a_public_typed_error`.
    /// Encoding 1 is no longer an error at all; it is the TLUT being off, and
    /// it must be *observably distinct* from the enabled encodings, so that a
    /// decoder that collapsed everything to one answer cannot pass.
    /// pinned RT64 `hle/rt64_rdp_tmem.cpp:176-185`.
    fn tlut_type_bit_alone_does_not_enable_the_table() {
        let type_bit_only = OtherMode::from_wire(1 << 14, 0);
        assert_eq!(type_bit_only.texture_lut_mode(), TextureLutMode::Disabled);
        // The same tlut_type bit *with* en_tlut set must select IA16, or the
        // "off" answer above would be indistinguishable from ignoring bit 14.
        assert_eq!(
            OtherMode::from_wire(3 << 14, 0).texture_lut_mode(),
            TextureLutMode::Ia16
        );
        assert_ne!(
            type_bit_only.texture_lut_mode(),
            OtherMode::from_wire(3 << 14, 0).texture_lut_mode()
        );
    }

    #[test]
    fn cycle_type_decodes_all_four_wire_encodings() {
        assert_eq!(
            OtherMode::from_wire(0 << 20, 0).cycle_type(),
            CycleType::OneCycle
        );
        assert_eq!(
            OtherMode::from_wire(1 << 20, 0).cycle_type(),
            CycleType::TwoCycle
        );
        assert_eq!(
            OtherMode::from_wire(2 << 20, 0).cycle_type(),
            CycleType::Copy
        );
        assert_eq!(
            OtherMode::from_wire(3 << 20, 0).cycle_type(),
            CycleType::Fill
        );
    }

    #[test]
    fn texture_filter_decodes_all_four_wire_encodings_including_reserved() {
        assert_eq!(
            OtherMode::from_wire(0 << 12, 0).texture_filter(),
            TextureFilter::Point
        );
        assert_eq!(
            OtherMode::from_wire(1 << 12, 0).texture_filter(),
            TextureFilter::Reserved
        );
        assert_eq!(
            OtherMode::from_wire(2 << 12, 0).texture_filter(),
            TextureFilter::Bilinear
        );
        assert_eq!(
            OtherMode::from_wire(3 << 12, 0).texture_filter(),
            TextureFilter::Average
        );
    }

    #[test]
    fn rgb_dither_decodes_all_four_wire_encodings() {
        assert_eq!(
            OtherMode::from_wire(0 << 6, 0).rgb_dither(),
            RgbDither::MagicSquare
        );
        assert_eq!(
            OtherMode::from_wire(1 << 6, 0).rgb_dither(),
            RgbDither::Bayer
        );
        assert_eq!(
            OtherMode::from_wire(2 << 6, 0).rgb_dither(),
            RgbDither::Noise
        );
        assert_eq!(
            OtherMode::from_wire(3 << 6, 0).rgb_dither(),
            RgbDither::Disabled
        );
    }

    #[test]
    fn alpha_dither_decodes_all_four_wire_encodings() {
        assert_eq!(
            OtherMode::from_wire(0 << 4, 0).alpha_dither(),
            AlphaDither::Pattern
        );
        assert_eq!(
            OtherMode::from_wire(1 << 4, 0).alpha_dither(),
            AlphaDither::InversePattern
        );
        assert_eq!(
            OtherMode::from_wire(2 << 4, 0).alpha_dither(),
            AlphaDither::Noise
        );
        assert_eq!(
            OtherMode::from_wire(3 << 4, 0).alpha_dither(),
            AlphaDither::Disabled
        );
    }

    #[test]
    fn combine_key_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).combine_key());
        assert!(OtherMode::from_wire(1 << 8, 0).combine_key());
        assert!(!OtherMode::from_wire(!(1 << 8), 0).combine_key());
    }

    #[test]
    fn texture_convert_decodes_all_eight_wire_encodings() {
        for value in 0u32..8 {
            assert_eq!(
                OtherMode::from_wire(value << 9, 0).texture_convert(),
                value as u8
            );
        }
    }

    #[test]
    fn texture_lod_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).texture_lod());
        assert!(OtherMode::from_wire(1 << 16, 0).texture_lod());
        assert!(!OtherMode::from_wire(!(1 << 16), 0).texture_lod());
    }

    #[test]
    fn texture_detail_decodes_all_four_wire_encodings() {
        for value in 0u32..4 {
            assert_eq!(
                OtherMode::from_wire(value << 17, 0).texture_detail(),
                value as u8
            );
        }
    }

    #[test]
    fn texture_perspective_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).texture_perspective());
        assert!(OtherMode::from_wire(1 << 19, 0).texture_perspective());
        assert!(!OtherMode::from_wire(!(1 << 19), 0).texture_perspective());
    }

    #[test]
    fn one_primitive_pipeline_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).one_primitive_pipeline());
        assert!(OtherMode::from_wire(1 << 23, 0).one_primitive_pipeline());
        assert!(!OtherMode::from_wire(!(1 << 23), 0).one_primitive_pipeline());
    }

    #[test]
    /// Hand-derived from the bit layout, not from the code under test: bit 0
    /// is `alpha_compare_en`, bit 1 is `dither_alpha_en` (pinned RT64
    /// `src/core/n64video/rdp.c:659-660`), and `rdp/blender.c`'s
    /// `alpha_compare` returns 1 unconditionally when bit 0 is clear. So
    /// encoding 2 (`dither_alpha_en` set, `alpha_compare_en` clear) is
    /// behaviourally `G_AC_NONE`, exactly like encoding 0.
    ///
    /// Retargeted from `..._including_reserved`, which pinned encoding 2 as a
    /// distinct `Reserved` variant. See `docs/rt64/RT64-GUARD-AUDIT.md` finding A3.
    fn alpha_compare_decodes_two_independent_bits_not_a_reserved_enum() {
        assert_eq!(
            OtherMode::from_wire(0, 0).alpha_compare(),
            AlphaCompare::None
        );
        assert_eq!(
            OtherMode::from_wire(0, 1).alpha_compare(),
            AlphaCompare::Threshold
        );
        assert_eq!(
            OtherMode::from_wire(0, 2).alpha_compare(),
            AlphaCompare::None,
            "encoding 2 clears alpha_compare_en; the dither bit alone never enables the compare"
        );
        assert_eq!(
            OtherMode::from_wire(0, 3).alpha_compare(),
            AlphaCompare::Dither
        );
        // Distinguishing check: the dither bit must still be live when the
        // enable bit is set, so "2 -> None" cannot be produced by a decoder
        // that simply ignores bit 1.
        assert_ne!(
            OtherMode::from_wire(0, 3).alpha_compare(),
            OtherMode::from_wire(0, 1).alpha_compare()
        );
    }

    #[test]
    fn primitive_depth_source_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).primitive_depth_source());
        assert!(OtherMode::from_wire(0, 1 << 2).primitive_depth_source());
        assert!(!OtherMode::from_wire(0, !(1 << 2)).primitive_depth_source());
    }

    #[test]
    fn antialias_enabled_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).antialias_enabled());
        assert!(OtherMode::from_wire(0, 0x0008).antialias_enabled());
        assert!(!OtherMode::from_wire(0, !0x0008).antialias_enabled());
    }

    #[test]
    fn depth_compare_enabled_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).depth_compare_enabled());
        assert!(OtherMode::from_wire(0, 0x0010).depth_compare_enabled());
        assert!(!OtherMode::from_wire(0, !0x0010).depth_compare_enabled());
    }

    #[test]
    fn depth_update_enabled_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).depth_update_enabled());
        assert!(OtherMode::from_wire(0, 0x0020).depth_update_enabled());
        assert!(!OtherMode::from_wire(0, !0x0020).depth_update_enabled());
    }

    #[test]
    fn image_read_enabled_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).image_read_enabled());
        assert!(OtherMode::from_wire(0, 0x0040).image_read_enabled());
        assert!(!OtherMode::from_wire(0, !0x0040).image_read_enabled());
    }

    #[test]
    fn clear_on_coverage_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).clear_on_coverage());
        assert!(OtherMode::from_wire(0, 0x0080).clear_on_coverage());
        assert!(!OtherMode::from_wire(0, !0x0080).clear_on_coverage());
    }

    #[test]
    fn coverage_destination_decodes_all_four_wire_encodings() {
        assert_eq!(
            OtherMode::from_wire(0, 0 << 8).coverage_destination(),
            CoverageDestination::Clamp
        );
        assert_eq!(
            OtherMode::from_wire(0, 1 << 8).coverage_destination(),
            CoverageDestination::Wrap
        );
        assert_eq!(
            OtherMode::from_wire(0, 2 << 8).coverage_destination(),
            CoverageDestination::Full
        );
        assert_eq!(
            OtherMode::from_wire(0, 3 << 8).coverage_destination(),
            CoverageDestination::Save
        );
    }

    #[test]
    fn depth_mode_decodes_all_four_wire_encodings() {
        assert_eq!(
            OtherMode::from_wire(0, 0 << 10).depth_mode(),
            DepthMode::Opaque
        );
        assert_eq!(
            OtherMode::from_wire(0, 1 << 10).depth_mode(),
            DepthMode::Interpenetrating
        );
        assert_eq!(
            OtherMode::from_wire(0, 2 << 10).depth_mode(),
            DepthMode::Translucent
        );
        assert_eq!(
            OtherMode::from_wire(0, 3 << 10).depth_mode(),
            DepthMode::Decal
        );
    }

    #[test]
    fn coverage_times_alpha_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).coverage_times_alpha());
        assert!(OtherMode::from_wire(0, 0x1000).coverage_times_alpha());
        assert!(!OtherMode::from_wire(0, !0x1000).coverage_times_alpha());
    }

    #[test]
    fn alpha_coverage_select_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).alpha_coverage_select());
        assert!(OtherMode::from_wire(0, 0x2000).alpha_coverage_select());
        assert!(!OtherMode::from_wire(0, !0x2000).alpha_coverage_select());
    }

    #[test]
    fn force_blend_is_a_single_isolated_bit() {
        assert!(!OtherMode::from_wire(0, 0).force_blend());
        assert!(OtherMode::from_wire(0, 0x4000).force_blend());
        assert!(!OtherMode::from_wire(0, !0x4000).force_blend());
    }

    #[test]
    fn blender_cycle_1_reads_bits_18_through_31() {
        let low = (0b01 << 30) | (0b10 << 26) | (0b11 << 22) | (0b01 << 18);
        assert_eq!(
            OtherMode::from_wire(0, low).blender_cycle_1(),
            BlenderCycle {
                color_a: 0b01,
                alpha_a: 0b10,
                color_b: 0b11,
                alpha_b: 0b01,
            }
        );
    }

    #[test]
    fn blender_cycle_2_reads_bits_16_through_29() {
        let low = (0b10 << 28) | (0b01 << 24) | (0b11 << 20) | (0b10 << 16);
        assert_eq!(
            OtherMode::from_wire(0, low).blender_cycle_2(),
            BlenderCycle {
                color_a: 0b10,
                alpha_a: 0b01,
                color_b: 0b11,
                alpha_b: 0b10,
            }
        );
    }

    #[test]
    fn blender_cycle_1_and_2_read_disjoint_non_overlapping_bit_ranges() {
        // cycle 1 and cycle 2 interleave: cycle_1 reads bits {30:31, 26:27,
        // 22:23, 18:19}, cycle_2 reads the shifted-down set {28:29, 24:25,
        // 20:21, 16:17}. Setting only bits 30:31 (cycle_1's color_a, not one
        // of cycle_2's bits) must leave every cycle-2 field at zero.
        let low = 0b11 << 30;
        assert_eq!(
            OtherMode::from_wire(0, low).blender_cycle_1(),
            BlenderCycle {
                color_a: 0b11,
                alpha_a: 0,
                color_b: 0,
                alpha_b: 0,
            }
        );
        assert_eq!(
            OtherMode::from_wire(0, low).blender_cycle_2(),
            BlenderCycle {
                color_a: 0,
                alpha_a: 0,
                color_b: 0,
                alpha_b: 0,
            }
        );
    }

    #[test]
    fn all_high_field_accessors_ignore_bits_outside_their_own_field() {
        // Set every high bit except the field under test, and confirm each
        // accessor still reports its zero encoding -- a hostile check that
        // no accessor accidentally reads a neighboring field's bits.
        assert_eq!(
            OtherMode::from_wire(!(0x3 << 20), 0).cycle_type(),
            CycleType::OneCycle
        );
        assert_eq!(
            OtherMode::from_wire(!(0x3 << 12), 0).texture_filter(),
            TextureFilter::Point
        );
        assert_eq!(
            OtherMode::from_wire(!(0x3 << 6), 0).rgb_dither(),
            RgbDither::MagicSquare
        );
        assert_eq!(
            OtherMode::from_wire(!(0x3 << 4), 0).alpha_dither(),
            AlphaDither::Pattern
        );
        assert_eq!(OtherMode::from_wire(!(0x7 << 9), 0).texture_convert(), 0);
        assert_eq!(OtherMode::from_wire(!(0x3 << 17), 0).texture_detail(), 0);
        assert_eq!(
            OtherMode::from_wire(!(0x3 << 14), 0).texture_lut_mode(),
            TextureLutMode::Disabled
        );
    }

    #[test]
    fn all_low_field_accessors_ignore_bits_outside_their_own_field() {
        assert_eq!(
            OtherMode::from_wire(0, !0x3).alpha_compare(),
            AlphaCompare::None
        );
        assert_eq!(
            OtherMode::from_wire(0, !(0x3 << 8)).coverage_destination(),
            CoverageDestination::Clamp
        );
        assert_eq!(
            OtherMode::from_wire(0, !(0x3 << 10)).depth_mode(),
            DepthMode::Opaque
        );
        // blender_cycle_1 reads bits 30:31, 26:27, 22:23, 18:19 (its own
        // four selectors, interleaved with cycle_2's bits at 28:29, 24:25,
        // 20:21, 16:17); clear exactly cycle_1's bits and confirm every
        // field reads zero, proving the accessor reads none of cycle_2's
        // interleaved bits.
        assert_eq!(
            OtherMode::from_wire(0, !0xcccc_0000).blender_cycle_1(),
            BlenderCycle {
                color_a: 0,
                alpha_a: 0,
                color_b: 0,
                alpha_b: 0,
            }
        );
        // blender_cycle_2 reads bits 28:29, 24:25, 20:21, 16:17.
        assert_eq!(
            OtherMode::from_wire(0, !0x3333_0000).blender_cycle_2(),
            BlenderCycle {
                color_a: 0,
                alpha_a: 0,
                color_b: 0,
                alpha_b: 0,
            }
        );
    }

    #[test]
    fn default_other_mode_matches_reference_reset_state() {
        // RT64's F3DEX2 reset state, same value the admitted reference's
        // `Default for OtherMode` documents at `hle/rt64_rsp.cpp:88-89`:
        // high=0x0008_0cff, low=0. This crate's `OtherMode` has no `Default`
        // impl of its own (callers always decode from a real `SetOtherModes`
        // wire pair via `from_wire`); this test instead characterizes what
        // that literal reset word decodes to through every new accessor, so
        // a future `Default` impl (or a caller seeding this exact value) has
        // a pinned expectation.
        let reset = OtherMode::from_wire(0x0008_0cff, 0);
        assert_eq!(reset.cycle_type(), CycleType::OneCycle);
        assert_eq!(reset.texture_filter(), TextureFilter::Point);
        assert_eq!(reset.rgb_dither(), RgbDither::Disabled);
        assert_eq!(reset.alpha_dither(), AlphaDither::Disabled);
        assert!(!reset.combine_key());
        assert_eq!(reset.texture_convert(), 6);
        assert_eq!(reset.texture_lut_mode(), TextureLutMode::Disabled);
        assert!(!reset.texture_lod());
        assert_eq!(reset.texture_detail(), 0);
        assert!(reset.texture_perspective());
        assert!(!reset.one_primitive_pipeline());
        let zero_low = OtherMode::from_wire(0x0008_0cff, 0);
        assert_eq!(zero_low.alpha_compare(), AlphaCompare::None);
        assert!(!zero_low.primitive_depth_source());
        assert!(!zero_low.antialias_enabled());
        assert!(!zero_low.depth_compare_enabled());
        assert!(!zero_low.depth_update_enabled());
        assert!(!zero_low.image_read_enabled());
        assert!(!zero_low.clear_on_coverage());
        assert_eq!(zero_low.coverage_destination(), CoverageDestination::Clamp);
        assert_eq!(zero_low.depth_mode(), DepthMode::Opaque);
        assert!(!zero_low.coverage_times_alpha());
        assert!(!zero_low.alpha_coverage_select());
        assert!(!zero_low.force_blend());
    }

    #[test]
    fn all_reserved_and_enum_variants_are_reachable_and_distinct() {
        // Loud structural guard: every enum this module defines must have
        // every listed variant actually reachable from some wire encoding,
        // so a future edit that collapses two encodings into one variant (or
        // silently drops a reserved encoding) fails a test instead of
        // shipping unnoticed.
        let filters = [
            TextureFilter::Point,
            TextureFilter::Reserved,
            TextureFilter::Bilinear,
            TextureFilter::Average,
        ];
        for (value, expected) in filters.iter().enumerate() {
            assert_eq!(
                OtherMode::from_wire((value as u32) << 12, 0).texture_filter(),
                *expected
            );
        }
        let compares = [
            AlphaCompare::None,
            AlphaCompare::Threshold,
            // Encoding 2 clears `alpha_compare_en` (pinned RT64 `shaders/RasterPS.hlsl:203-213`), so
            // it is `None`, not a fourth distinct mode.
            AlphaCompare::None,
            AlphaCompare::Dither,
        ];
        for (value, expected) in compares.iter().enumerate() {
            assert_eq!(
                OtherMode::from_wire(0, value as u32).alpha_compare(),
                *expected
            );
        }
    }

    #[test]
    fn color4_decodes_exact_rgba_byte_order_with_asymmetric_channel_values() {
        let color = Color4::from_wire(0x11223344);
        assert_eq!(color.value(), 0x11223344);
        assert_eq!(color.rgba8(), [0x11, 0x22, 0x33, 0x44]);
        let normalized = color.normalized();
        assert_eq!(normalized[0], 0x11 as f32 / 255.0);
        assert_eq!(normalized[1], 0x22 as f32 / 255.0);
        assert_eq!(normalized[2], 0x33 as f32 / 255.0);
        assert_eq!(normalized[3], 0x44 as f32 / 255.0);
    }

    #[test]
    fn color4_zero_and_max_boundaries_normalize_exactly() {
        let zero = Color4::from_wire(0);
        assert_eq!(zero.rgba8(), [0, 0, 0, 0]);
        assert_eq!(zero.normalized(), [0.0, 0.0, 0.0, 0.0]);

        let max = Color4::from_wire(u32::MAX);
        assert_eq!(max.rgba8(), [0xff, 0xff, 0xff, 0xff]);
        assert_eq!(max.normalized(), [1.0, 1.0, 1.0, 1.0]);
    }

    #[test]
    fn color4_swapping_word_endianness_changes_channel_assignment() {
        // A hostile check that the byte order is exactly RT64's
        // ((color >> 24) & 0xFF) = R .. ((color >> 0) & 0xFF) = A, not some
        // other permutation: reversing the word's byte order must reverse
        // the decoded channel order too.
        let forward = Color4::from_wire(0xAABBCCDD);
        let reversed = Color4::from_wire(0xDDCCBBAA);
        assert_eq!(forward.rgba8(), [0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(reversed.rgba8(), [0xDD, 0xCC, 0xBB, 0xAA]);
    }

    #[test]
    fn prim_lod_reads_lod_frac_from_full_byte_and_lod_min_from_five_bits() {
        // w0 bits 8:12 = lodMin (5 bits), bits 0:7 = lodFrac (full byte),
        // matching RT64's `p0(0, 8)` / `p0(8, 5)` exactly
        // (`src/gbi/rt64_gbi_rdp.cpp:102-103`).
        let w0 = (0x17 << 8) | 0xab;
        let lod = PrimLod::from_wire(w0);
        assert_eq!(lod.lod_frac(), 0xab);
        assert_eq!(lod.lod_min(), 0x17);
    }

    #[test]
    fn prim_lod_min_masks_to_five_bits_discarding_the_public_eighth_bit() {
        // RT64's own comment: "the RDP only uses 5 of them" -- bit 13 (the
        // 6th bit of the public 8-bit lodMin field) must be discarded, not
        // folded into the 5-bit value.
        let w0 = 0xff << 8;
        let lod = PrimLod::from_wire(w0);
        assert_eq!(lod.lod_min(), 0x1f);

        let w0_with_high_bit = 0x20 << 8; // bit 13 set, bits 8:12 clear
        let lod = PrimLod::from_wire(w0_with_high_bit);
        assert_eq!(lod.lod_min(), 0);
    }

    #[test]
    fn prim_lod_normalizes_by_256_and_32() {
        let lod = PrimLod::from_wire((16 << 8) | 128);
        assert_eq!(lod.lod_frac_normalized(), 128.0 / 256.0);
        assert_eq!(lod.lod_min_normalized(), 16.0 / 32.0);
    }

    #[test]
    fn prim_lod_zero_and_max_boundaries() {
        let zero = PrimLod::from_wire(0);
        assert_eq!(zero.lod_frac(), 0);
        assert_eq!(zero.lod_min(), 0);
        assert_eq!(zero.lod_frac_normalized(), 0.0);
        assert_eq!(zero.lod_min_normalized(), 0.0);

        let max = PrimLod::from_wire((0x1f << 8) | 0xff);
        assert_eq!(max.lod_frac(), 0xff);
        assert_eq!(max.lod_min(), 0x1f);
        assert_eq!(max.lod_frac_normalized(), 0xff as f32 / 256.0);
        assert_eq!(max.lod_min_normalized(), 0x1f as f32 / 32.0);
    }

    #[test]
    fn prim_color_combines_w0_lod_bytes_and_w1_color_independently() {
        let w0 = (0x0a << 8) | 0x3c;
        let w1 = 0x11223344;
        let prim = PrimColor::from_wire(w0, w1);
        assert_eq!(prim.lod().lod_frac(), 0x3c);
        assert_eq!(prim.lod().lod_min(), 0x0a);
        assert_eq!(prim.color().rgba8(), [0x11, 0x22, 0x33, 0x44]);
    }

    #[test]
    fn prim_color_unrelated_w0_bits_above_lod_min_do_not_leak_into_lod_fields() {
        // Bits 13:31 of w0 carry no PrimColor semantics; a hostile all-ones
        // w0 above the 5-bit lodMin field must not perturb lod_frac/lod_min.
        let hostile_w0 = 0xffff_e000; // bits 13:31 set, bits 0:12 clear
        let prim = PrimColor::from_wire(hostile_w0, 0);
        assert_eq!(prim.lod().lod_frac(), 0);
        assert_eq!(prim.lod().lod_min(), 0);
    }

    #[test]
    fn prim_depth_masks_z_to_fifteen_bits_and_dz_to_sixteen_bits() {
        // w1 bits 16:31 = z, bits 0:15 = dz, matching RT64's
        // `p1(16, 16)` / `p1(0, 16)` (`src/gbi/rt64_gbi_rdp.cpp:130-131`).
        // The z mask itself is only 15 bits (`z & 0x7FFFU`); bit 31 of w1
        // (the wire word's top bit) is discarded even though p1(16,16)
        // extracts it.
        let w1 = (0xffffu32 << 16) | 0x1234;
        let depth = PrimDepth::from_wire(w1);
        assert_eq!(depth.z(), 0x7fff);
        assert_eq!(depth.dz(), 0x1234);
    }

    #[test]
    fn prim_depth_masked_high_bit_is_hostile_and_must_be_discarded() {
        // Only the top bit of the 16-bit z field (wire bit 31) set; every
        // other z bit clear. This must decode to z()==0, not 0x8000.
        let w1 = 0x8000_0000;
        let depth = PrimDepth::from_wire(w1);
        assert_eq!(depth.z(), 0);
        assert_eq!(depth.dz(), 0);
    }

    #[test]
    fn prim_depth_zero_and_max_boundaries_normalize_exactly() {
        let zero = PrimDepth::from_wire(0);
        assert_eq!(zero.z(), 0);
        assert_eq!(zero.dz(), 0);
        assert_eq!(zero.z_normalized(), 0.0);
        assert_eq!(zero.dz_normalized(), 0.0);

        // Max representable z is 0x7FFF (15 bits), not 0xFFFF: set every
        // wire bit and confirm the top bit is discarded.
        let max_w1 = 0xffff_ffff;
        let max = PrimDepth::from_wire(max_w1);
        assert_eq!(max.z(), 0x7fff);
        assert_eq!(max.dz(), 0xffff);
        assert_eq!(max.z_normalized(), 0x7fff as f32 / 32767.0);
        assert_eq!(max.z_normalized(), 1.0);
        assert_eq!(max.dz_normalized(), 0xffff as f32 / 65535.0);
        assert_eq!(max.dz_normalized(), 1.0);
    }
}
