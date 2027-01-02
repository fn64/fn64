//! Strongly-typed pure GBI 3D geometry lowerer (`Fast3D` / `F3DEX` / `F3DEX2`).
//!
//! Provenance: `G_MTX`, `G_POPMTX`, `G_MOVEMEM` (`G_MV_VIEWPORT`), `G_VTX`,
//! `G_SETGEOMETRYMODE`/`G_CLEARGEOMETRYMODE`/`G_GEOMETRYMODE`, `G_TEXTURE`,
//! `G_TRI1`, `G_TRI2`, `Mtx` 16.16 fixed-point layout, `Vp_t`, `Vtx_t`, and
//! raw RDP triangle edge/coefficient wire layouts come from Nintendo's public
//! `gbi.h`, public SGI *Nintendo 64 RDP Command Summary*, and
//! `docs/MICROCODE-DENOMINATOR.md`.
//!
//! Clean-room & atomicity invariants:
//! - Pure, read-only pass over `rdram` emitting canonical big-endian raw RDP
//!   triangle words (`0x08..=0x0f`).
//! - Any unsupported feature (texture generation, unknown `G_MOVEMEM` or
//!   `G_MOVEWORD` target, zero `G_MW_PERSPNORM`, out-of-bounds vertex/matrix/
//!   light read) returns `Err(HleFallbackReason::..)` so the task falls back
//!   atomically to cached-IMEM LLE.

use std::num::NonZeroU16;

use fn64_render_ir::PhysicalAddress;
use fn64_runtime::{RdramAddr, RdramView};

use crate::interpolation::scene::{LocalVertex, RawS15_16Matrix, ViewportBounds};
use crate::tmem::TileIndex;

use super::catalog::PresentationUcodeProfile;
use super::provenance::HleProvenanceObserver;
use super::widescreen::{
    classify_row_vector_projection, HleWidescreenRecorder, WidescreenGbiTriangle,
    WidescreenSourceVertex, WidescreenViewport,
};
use super::{
    HleFallbackReason, KnownGraphicsUcode, SegmentIndex, SegmentTable, SegmentedAddress,
};

/// Standard N64 RSP modelview matrix stack depth (legacy Fast3D/F3DEX = 10; F3DEX2 = 18).
const MAX_MODELVIEW_STACK_DEPTH_LEGACY: usize = 10;
const MAX_MODELVIEW_STACK_DEPTH_F3DEX2: usize = 18;
/// Maximum vertex cache slots (`Fast3D` = 16, `F3DEX`/`F3DEX2` = 32, `.Rej` = 64, `F3DZEX2` = 128).
const MAX_VERTEX_SLOTS: usize = 128;
/// Maximum RSP light slots (`0..=6` directional + `7` ambient, matching `gbi.h`).
const MAX_LIGHTS: usize = 8;
/// Byte size of one N64 `Light_t` / `LookAt` entry in RDRAM.
const LIGHT_STRIDE_BYTES: usize = 16;

/// Control-flow effect of handling one GBI geometry command.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum GbiCommandEffect {
    /// Opcode is not a geometry command; caller may dispatch elsewhere or reject.
    Unhandled,
    /// Command handled; advance to the next command in the display list.
    Continue,
    /// Command terminated the active display list (e.g. `G_CULLDL` culled).
    EndDisplayList,
    /// Command branched to a resolved physical display-list address (`G_BRANCH_Z`/`G_BRANCH_W`).
    BranchTo(u32),
}

/// Which frustum edge a `G_MOVEWORD(G_MW_CLIP)` command updates.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClipRatioEdge {
    NegX,
    NegY,
    PosX,
    PosY,
}

/// Validated public N64 `FRUSTRATIO_1..=6` clip ratio (`1..=6`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrustumClipRatio(u8);

impl FrustumClipRatio {
    pub(crate) const ONE: Self = Self(1);

    pub(crate) fn try_from_wire(offset: u16, value: u32) -> Option<(ClipRatioEdge, Self)> {
        if (value & 0xffff_0000) != 0 {
            return None;
        }
        let low = value as u16;
        match offset {
            // G_MWO_CLIP_RNX (0x04) / G_MWO_CLIP_RNY (0x0c): positive 1..=6
            0x04 | 0x0c => {
                let ratio = u8::try_from(low).ok()?;
                if !(1..=6).contains(&ratio) {
                    return None;
                }
                let edge = if offset == 0x04 {
                    ClipRatioEdge::NegX
                } else {
                    ClipRatioEdge::NegY
                };
                Some((edge, Self(ratio)))
            }
            // G_MWO_CLIP_RPX (0x14) / G_MWO_CLIP_RPY (0x1c): signed -6..=-1
            0x14 | 0x1c => {
                let signed = low as i16;
                if !(-6..=-1).contains(&signed) {
                    return None;
                }
                let edge = if offset == 0x14 {
                    ClipRatioEdge::PosX
                } else {
                    ClipRatioEdge::PosY
                };
                Some((edge, Self((-signed) as u8)))
            }
            _ => None,
        }
    }
}

/// Active `gSPClipRatio` frustum ratios (`G_MW_CLIP`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClipRatioState {
    neg_x: FrustumClipRatio,
    neg_y: FrustumClipRatio,
    pos_x: FrustumClipRatio,
    pos_y: FrustumClipRatio,
}

impl Default for ClipRatioState {
    fn default() -> Self {
        Self {
            neg_x: FrustumClipRatio::ONE,
            neg_y: FrustumClipRatio::ONE,
            pos_x: FrustumClipRatio::ONE,
            pos_y: FrustumClipRatio::ONE,
        }
    }
}

impl ClipRatioState {
    pub(crate) fn set(&mut self, edge: ClipRatioEdge, ratio: FrustumClipRatio) {
        match edge {
            ClipRatioEdge::NegX => self.neg_x = ratio,
            ClipRatioEdge::NegY => self.neg_y = ratio,
            ClipRatioEdge::PosX => self.pos_x = ratio,
            ClipRatioEdge::PosY => self.pos_y = ratio,
        }
    }

    #[inline]
    fn neg_x_f32(self) -> f32 {
        f32::from(self.neg_x.0)
    }

    #[inline]
    fn neg_y_f32(self) -> f32 {
        f32::from(self.neg_y.0)
    }

    #[inline]
    fn pos_x_f32(self) -> f32 {
        f32::from(self.pos_x.0)
    }

    #[inline]
    fn pos_y_f32(self) -> f32 {
        f32::from(self.pos_y.0)
    }

    /// Six-bit clip-box outcode against the active `gSPClipRatio` frustum
    /// volume (`[-neg_x*w, +pos_x*w] x [-neg_y*w, +pos_y*w] x [-w, +w]`),
    /// per Nintendo public *N64 Programming Manual*, Chapter 11.4.3.
    fn clip_box_outcode(self, clip: [f32; 4]) -> u8 {
        let mut bits = 0u8;
        for (idx, plane) in ClipPlane::ALL.iter().enumerate() {
            if plane.signed_distance(clip, self) < 0.0 {
                bits |= 1u8 << idx;
            }
        }
        bits
    }
}

/// Validated RSP light slot index (`0..8`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LightSlot(u8);

impl LightSlot {
    pub(crate) const fn try_new(raw: usize) -> Option<Self> {
        if raw < MAX_LIGHTS {
            Some(Self(raw as u8))
        } else {
            None
        }
    }

    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Validated directional light count (`0..=7`; slot `count` is the ambient light).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DirectionalLightCount(u8);

impl DirectionalLightCount {
    pub(crate) const fn try_new(count: usize) -> Option<Self> {
        if count < MAX_LIGHTS {
            Some(Self(count as u8))
        } else {
            None
        }
    }

    pub(crate) const fn count(self) -> usize {
        self.0 as usize
    }
}

/// Normalized linear RGB light color in `[0.0, 1.0]`.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub(crate) struct LightRgb([f32; 3]);

impl LightRgb {
    pub(crate) fn from_u8_rgb(r: u8, g: u8, b: u8) -> Self {
        Self([
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
        ])
    }

    pub(crate) fn from_rgba_word(rgba: u32) -> Self {
        let [r, g, b, _] = rgba.to_be_bytes();
        Self::from_u8_rgb(r, g, b)
    }

    pub(crate) const fn channels(self) -> [f32; 3] {
        self.0
    }
}

/// Signed `s8 / 127.0` light direction vector.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub(crate) struct LightDirection([f32; 3]);

impl LightDirection {
    pub(crate) fn from_signed_bytes(x: i8, y: i8, z: i8) -> Self {
        Self([
            f32::from(x) / 127.0,
            f32::from(y) / 127.0,
            f32::from(z) / 127.0,
        ])
    }

    pub(crate) const fn xyz(self) -> [f32; 3] {
        self.0
    }
}

/// One decoded RSP `Light_t` slot (direction + RGB color).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub(crate) struct DirectionalLight {
    dir: LightDirection,
    color: LightRgb,
}

/// Destination axis for `gSPLookAtX` / `gSPLookAtY`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum LookAtAxis {
    X,
    Y,
}

/// Retained `gSPLookAt` screen-space axes.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub(crate) struct LookAtState {
    x: Option<LightDirection>,
    y: Option<LightDirection>,
}

/// RSP directional + ambient lighting state (`G_MV_LIGHT`, `G_MW_NUMLIGHT`, `G_MW_LIGHTCOL`).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub(crate) struct LightingState {
    slots: [DirectionalLight; MAX_LIGHTS],
    num_directional: DirectionalLightCount,
    look_at: LookAtState,
}

impl LightingState {
    pub(crate) fn set_num_directional(&mut self, count: DirectionalLightCount) {
        self.num_directional = count;
    }

    pub(crate) fn set_slot(&mut self, slot: LightSlot, light: DirectionalLight) {
        self.slots[slot.index()] = light;
    }

    pub(crate) fn set_slot_color(&mut self, slot: LightSlot, rgb: LightRgb) {
        self.slots[slot.index()].color = rgb;
    }

    pub(crate) fn set_look_at(&mut self, axis: LookAtAxis, dir: LightDirection) {
        match axis {
            LookAtAxis::X => self.look_at.x = Some(dir),
            LookAtAxis::Y => self.look_at.y = Some(dir),
        }
    }

    /// Evaluates directional + ambient vertex lighting per Nintendo's public
    /// *N64 Programming Manual*, Chapter 11.7.3 and `gbi.h` (`gSPSetLights*`):
    /// `ambient + sum(max(N . L_model, 0) * light.col)` clamped to `[0, 1] * 255`.
    ///
    /// Hardware RSP DMEM stores the ambient color directly in slot `num_dir`
    /// (`gbi.h`: "the highest numbered light is always the ambient") with no
    /// separate ambient register; reading `self.slots[num_dir].color` matches
    /// RSP DMEM directly (whereas `fn64-render-reference` caches a separate
    /// `ambient` field on light-slot writes).
    pub(crate) fn light_vertex(self, modelview: Mat4, raw_normal: [i8; 3]) -> [f32; 3] {
        let n = normalize3([
            f32::from(raw_normal[0]) / 127.0,
            f32::from(raw_normal[1]) / 127.0,
            f32::from(raw_normal[2]) / 127.0,
        ]);
        let num_dir = self.num_directional.count();
        let mut c = self.slots[num_dir].color.channels();
        for light in &self.slots[..num_dir] {
            let ld = normalize3(modelview.rotate_dir(light.dir.xyz()));
            let ndotl = (n[0] * ld[0] + n[1] * ld[1] + n[2] * ld[2]).max(0.0);
            let col = light.color.channels();
            c[0] += ndotl * col[0];
            c[1] += ndotl * col[1];
            c[2] += ndotl * col[2];
        }
        [
            f32::from((c[0].clamp(0.0, 1.0) * 255.0) as u8),
            f32::from((c[1].clamp(0.0, 1.0) * 255.0) as u8),
            f32::from((c[2].clamp(0.0, 1.0) * 255.0) as u8),
        ]
    }

    /// Computes spherical reflection texcoords (`G_TEXTURE_GEN` /
    /// `G_TEXTURE_GEN_LINEAR`) in S10.5 pre-scale units (`0..=32768`, matching
    /// `fn64-render-reference/src/gbi/matrix.rs` and Nintendo's public *N64
    /// Programming Manual*, Chapter 11.7.5).
    pub(crate) fn generate_texcoords(
        self,
        modelview: Mat4,
        raw_normal: [i8; 3],
        linear: bool,
    ) -> (f32, f32) {
        let n = normalize3([
            f32::from(raw_normal[0]) / 127.0,
            f32::from(raw_normal[1]) / 127.0,
            f32::from(raw_normal[2]) / 127.0,
        ]);
        let lx_world = self
            .look_at
            .x
            .map_or([1.0, 0.0, 0.0], LightDirection::xyz);
        let ly_world = self
            .look_at
            .y
            .map_or([0.0, 1.0, 0.0], LightDirection::xyz);
        let lx = normalize3(modelview.rotate_dir(lx_world));
        let ly = normalize3(modelview.rotate_dir(ly_world));
        let dot_x = (n[0] * lx[0] + n[1] * lx[1] + n[2] * lx[2]).clamp(-1.0, 1.0);
        let dot_y = (n[0] * ly[0] + n[1] * ly[1] + n[2] * ly[2]).clamp(-1.0, 1.0);
        if linear {
            let s = (dot_x.acos() / std::f32::consts::PI) * 32768.0;
            let t = (dot_y.acos() / std::f32::consts::PI) * 32768.0;
            (s, t)
        } else {
            let s = (dot_x + 1.0) * 16384.0;
            let t = (dot_y + 1.0) * 16384.0;
            (s, t)
        }
    }
}

/// Signed `G_MW_FOG` multiplier (`fm`) and offset (`fo`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FogFactor {
    multiplier: i16,
    offset: i16,
}

impl FogFactor {
    pub(crate) const fn from_wire(w1: u32) -> Self {
        Self {
            multiplier: (w1 >> 16) as u16 as i16,
            offset: w1 as u16 as i16,
        }
    }

    pub(crate) fn alpha_for_ndc_z(self, ndc_z: f32) -> f32 {
        let raw = (ndc_z * f32::from(self.multiplier) + f32::from(self.offset)).clamp(0.0, 255.0);
        f32::from(raw as u8)
    }
}

/// Non-zero `G_MW_PERSPNORM` `.16` perspective normalization scale.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct PerspNormScale(NonZeroU16);

impl PerspNormScale {
    pub(crate) const fn try_from_wire(w1: u32) -> Option<Self> {
        if (w1 & 0xffff_0000) != 0 {
            return None;
        }
        match NonZeroU16::new(w1 as u16) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
}

/// Strongly-typed decoded `G_MOVEWORD` target across Fast3D, F3DEX, F3DEX2, and S2DEX.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum GbiMoveWordTarget {
    Segment {
        index: SegmentIndex,
        base: PhysicalAddress,
    },
    ClipRatio {
        edge: ClipRatioEdge,
        ratio: FrustumClipRatio,
    },
    NumLights(DirectionalLightCount),
    LightColor {
        slot: LightSlot,
        rgb: LightRgb,
    },
    Fog(FogFactor),
    PerspNorm(PerspNormScale),
    ForceMtx,
    ModifyVtxPoint {
        slot: u8,
        field: u8,
        value: u32,
    },
}

impl GbiMoveWordTarget {
    pub(crate) fn decode(
        ucode: KnownGraphicsUcode,
        w0: u32,
        w1: u32,
        opcode: u8,
    ) -> Result<Self, HleFallbackReason> {
        let f3dex2 = ucode.uses_f3dex2_encoding();
        let (index, offset) = if f3dex2 {
            (((w0 >> 16) & 0xff) as u8, (w0 & 0xffff) as u16)
        } else {
            ((w0 & 0xff) as u8, ((w0 >> 8) & 0xffff) as u16)
        };
        let unsupported = || HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode };
        match index {
            // G_MW_SEGMENT (0x06)
            0x06 => {
                if !offset.is_multiple_of(4) || offset >= 64 {
                    return Err(unsupported());
                }
                let seg = SegmentIndex::try_new((offset / 4) as u8).ok_or_else(unsupported)?;
                let base = PhysicalAddress::try_new(w1 & 0x00ff_ffff)
                    .map_err(|_| HleFallbackReason::DisplayListOutOfBounds { pc: w1 })?;
                Ok(Self::Segment { index: seg, base })
            }
            // G_MW_NUMLIGHT (0x02)
            0x02 if !matches!(ucode, KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2) => {
                if offset != 0 {
                    return Err(unsupported());
                }
                let count = if f3dex2 {
                    if !w1.is_multiple_of(24) {
                        return Err(unsupported());
                    }
                    DirectionalLightCount::try_new((w1 / 24) as usize).ok_or_else(unsupported)?
                } else {
                    if (w1 & 0x8000_0000) == 0 || !(w1 & 0x7fff_ffff).is_multiple_of(32) {
                        return Err(unsupported());
                    }
                    let n = ((w1 & 0x7fff_ffff) / 32) as usize;
                    if !(2..=8).contains(&n) {
                        return Err(unsupported());
                    }
                    DirectionalLightCount::try_new(n - 1).ok_or_else(unsupported)?
                };
                Ok(Self::NumLights(count))
            }
            // G_MW_CLIP (0x04)
            0x04 if !matches!(ucode, KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2) => {
                let (edge, ratio) =
                    FrustumClipRatio::try_from_wire(offset, w1).ok_or_else(unsupported)?;
                Ok(Self::ClipRatio { edge, ratio })
            }
            // G_MW_FOG (0x08)
            0x08 if !matches!(ucode, KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2) => {
                if offset != 0 {
                    return Err(unsupported());
                }
                Ok(Self::Fog(FogFactor::from_wire(w1)))
            }
            // G_MW_LIGHTCOL (0x0a)
            0x0a if !matches!(ucode, KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2) => {
                let stride = if f3dex2 { 24usize } else { 32usize };
                let off = usize::from(offset);
                let word = off % stride;
                if !matches!(word, 0 | 4) {
                    return Err(unsupported());
                }
                let slot = LightSlot::try_new(off / stride).ok_or_else(unsupported)?;
                Ok(Self::LightColor {
                    slot,
                    rgb: LightRgb::from_rgba_word(w1),
                })
            }
            // G_MW_FORCEMTX (F3DEX2 0x0c) / G_MW_POINTS (legacy Fast3D/F3DEX 0x0c)
            0x0c if !matches!(ucode, KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2) => {
                if f3dex2 {
                    if offset != 0 {
                        return Err(unsupported());
                    }
                    Ok(Self::ForceMtx)
                } else {
                    let slot = offset / 40;
                    let field = (offset % 40) as u8;
                    if slot >= MAX_VERTEX_SLOTS as u16
                        || !matches!(field, 0x10 | 0x14 | 0x18 | 0x1c)
                    {
                        return Err(unsupported());
                    }
                    Ok(Self::ModifyVtxPoint {
                        slot: slot as u8,
                        field,
                        value: w1,
                    })
                }
            }
            // G_MW_PERSPNORM (0x0e)
            0x0e if !matches!(ucode, KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2) => {
                if offset != 0 {
                    return Err(unsupported());
                }
                let scale = PerspNormScale::try_from_wire(w1).ok_or_else(unsupported)?;
                Ok(Self::PerspNorm(scale))
            }
            _ => Err(unsupported()),
        }
    }
}

/// Six-bit homogeneous frustum clip code retained per vertex for `G_CULLDL`
/// (always against `[-w, w]`, independent of `gSPClipRatio`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct HomogeneousClipCode(u8);

impl HomogeneousClipCode {
    const NEG_X: u8 = 0x01;
    const POS_X: u8 = 0x02;
    const NEG_Y: u8 = 0x04;
    const POS_Y: u8 = 0x08;
    const NEG_Z: u8 = 0x10;
    const POS_Z: u8 = 0x20;

    fn from_clip([x, y, z, w]: [f32; 4]) -> Self {
        let mut bits = 0u8;
        if x < -w {
            bits |= Self::NEG_X;
        }
        if x > w {
            bits |= Self::POS_X;
        }
        if y < -w {
            bits |= Self::NEG_Y;
        }
        if y > w {
            bits |= Self::POS_Y;
        }
        if z < -w {
            bits |= Self::NEG_Z;
        }
        if z > w {
            bits |= Self::POS_Z;
        }
        Self(bits)
    }

    const fn bits(self) -> u8 {
        self.0
    }
}

/// Homogeneous frustum clip planes for Sutherland-Hodgman polygon clipping,
/// scaled on X/Y by the active `G_MW_CLIP` `ClipRatioState` (`FRUSTRATIO_1..=6`)
/// per Nintendo's public *N64 Programming Manual*, Chapter 11.4.3.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ClipPlane {
    NegX,
    PosX,
    NegY,
    PosY,
    NegZ,
    PosZ,
}

impl ClipPlane {
    const ALL: [Self; 6] = [
        Self::NegX,
        Self::PosX,
        Self::NegY,
        Self::PosY,
        Self::NegZ,
        Self::PosZ,
    ];

    #[inline]
    fn signed_distance(self, [x, y, z, w]: [f32; 4], ratio: ClipRatioState) -> f32 {
        match self {
            Self::NegX => ratio.neg_x_f32() * w + x,
            Self::PosX => ratio.pos_x_f32() * w - x,
            Self::NegY => ratio.neg_y_f32() * w + y,
            Self::PosY => ratio.pos_y_f32() * w - y,
            Self::NegZ => w + z,
            Self::PosZ => w - z,
        }
    }
}

#[inline]
fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-6 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 0.0]
    }
}

/// Validated GBI vertex cache slot index (`0..16` for Fast3D, `0..32` for F3DEX/F3DEX2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct GbiVertexSlot(u8);

impl GbiVertexSlot {
    pub(crate) const fn try_new_with_limit(limit: u8, raw: u8) -> Option<Self> {
        if raw < limit && (raw as usize) < MAX_VERTEX_SLOTS {
            Some(Self(raw))
        } else {
            None
        }
    }

    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Validated inclusive vertex-slot range (`start < end_inclusive`) for `G_CULLDL`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CullDlRange {
    start: GbiVertexSlot,
    end_inclusive: GbiVertexSlot,
}

impl CullDlRange {
    pub(crate) fn try_new_with_limit(
        limit: u8,
        start: usize,
        end_inclusive: usize,
        allow_equal: bool,
    ) -> Option<Self> {
        if allow_equal {
            if start > end_inclusive {
                return None;
            }
        } else if start >= end_inclusive {
            return None;
        }
        let s = GbiVertexSlot::try_new_with_limit(limit, u8::try_from(start).ok()?)?;
        let e = GbiVertexSlot::try_new_with_limit(limit, u8::try_from(end_inclusive).ok()?)?;
        Some(Self {
            start: s,
            end_inclusive: e,
        })
    }
}

/// Typed triple of vertex slots forming one GBI triangle (`G_TRI1` / `G_TRI2` / `G_QUAD`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TriangleVertexTriple(
    pub(crate) GbiVertexSlot,
    pub(crate) GbiVertexSlot,
    pub(crate) GbiVertexSlot,
);

impl TriangleVertexTriple {
    /// Applies the legacy Fast3D/F3DEX `G_TRI1` provoking-vertex flag (`0..=2`),
    /// rotating the triple so the flagged vertex becomes `v0` (matching
    /// `fn64-render-reference::gbi::wire::normalize_legacy_triangle_word`).
    pub(crate) const fn rotate_by_legacy_flag(self, flag: u8) -> Option<Self> {
        match flag {
            0 => Some(self),
            1 => Some(Self(self.1, self.2, self.0)),
            2 => Some(Self(self.2, self.0, self.1)),
            _ => None,
        }
    }
}

/// Target stack for `G_MTX`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum MatrixStackTarget {
    ModelView,
    Projection,
}

/// Load vs. multiply mode for `G_MTX`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum MatrixLoadMode {
    Load,
    Multiply,
}

/// Push policy for `G_MTX` on the modelview stack.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum MatrixPushPolicy {
    Push,
    NoPush,
}

/// Row-major 4×4 matrix matching N64 RSP hardware `[row][col]` layout
/// (`clip = v_row * M * P`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Mat4([[f32; 4]; 4]);

impl Mat4 {
    pub(crate) const fn rows(self) -> [[f32; 4]; 4] {
        self.0
    }

    pub(crate) const fn identity() -> Self {
        Self([
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ])
    }

    pub(crate) fn mul(self, rhs: Self) -> Self {
        let mut out = [[0.0f32; 4]; 4];
        for (r, out_row) in out.iter_mut().enumerate() {
            for (c, cell) in out_row.iter_mut().enumerate() {
                let mut sum = 0.0;
                for k in 0..4 {
                    sum += self.0[r][k] * rhs.0[k][c];
                }
                *cell = sum;
            }
        }
        Self(out)
    }

    pub(crate) fn transform_point(self, x: f32, y: f32, z: f32) -> [f32; 4] {
        let v = [x, y, z, 1.0];
        let mut out = [0.0f32; 4];
        for (c, dst) in out.iter_mut().enumerate() {
            let mut sum = 0.0;
            for r in 0..4 {
                sum += v[r] * self.0[r][c];
            }
            *dst = sum;
        }
        out
    }

    /// Rotates a world/eye-space direction into model space using the upper 3×3
    /// transpose (`M * d_col`), matching `fn64-render-reference::gbi::matrix::rotate_dir`.
    #[inline]
    pub(crate) fn rotate_dir(self, d: [f32; 3]) -> [f32; 3] {
        [
            self.0[0][0] * d[0] + self.0[0][1] * d[1] + self.0[0][2] * d[2],
            self.0[1][0] * d[0] + self.0[1][1] * d[1] + self.0[1][2] * d[2],
            self.0[2][0] * d[0] + self.0[2][1] * d[1] + self.0[2][2] * d[2],
        ]
    }

    /// Reads an N64 fixed-point 16.16 `Mtx` (64 bytes) via swizzled `RdramView`.
    pub(crate) fn read_from_rdram(rdram: &[u8], addr: PhysicalAddress) -> Option<Self> {
        Self::read_from_rdram_with_raw(rdram, addr).map(|(m, _)| m)
    }

    /// Reads an N64 fixed-point 16.16 `Mtx` (64 bytes) once, returning both
    /// the float row-vector matrix and the exact signed S15.16 raw bits.
    pub(crate) fn read_from_rdram_with_raw(
        rdram: &[u8],
        addr: PhysicalAddress,
    ) -> Option<(Self, RawS15_16Matrix)> {
        let start = addr.get() as usize;
        if !start.is_multiple_of(2) || start.checked_add(64)? > rdram.len() {
            return None;
        }
        let view = RdramView::from_storage(rdram);
        let mut m = [[0.0f32; 4]; 4];
        let mut raw = [[0i32; 4]; 4];
        for r in 0..4 {
            for c in 0..4 {
                let elem = (r * 4 + c) as u32;
                let int_part =
                    view.read_u16(RdramAddr::from_offset(addr.get() + elem * 2)) as i16 as i32;
                let frac_part =
                    view.read_u16(RdramAddr::from_offset(addr.get() + 32 + elem * 2)) as i32;
                let fixed = (int_part << 16) | frac_part;
                raw[r][c] = fixed;
                m[r][c] = fixed as f32 / 65536.0;
            }
        }
        Some((Self(m), RawS15_16Matrix { rows: raw }))
    }
}

/// N64 RSP modelview + projection matrix stack.
#[derive(Clone, Debug)]
pub(crate) struct MatrixStack {
    modelview: Vec<Mat4>,
    projection: Mat4,
    mvp: Mat4,
}

impl Default for MatrixStack {
    fn default() -> Self {
        Self {
            modelview: vec![Mat4::identity()],
            projection: Mat4::identity(),
            mvp: Mat4::identity(),
        }
    }
}

impl MatrixStack {
    fn recompute_mvp(&mut self) {
        let mv = *self
            .modelview
            .last()
            .expect("modelview stack always has at least one entry");
        self.mvp = mv.mul(self.projection);
    }

    pub(crate) const fn projection(&self) -> Mat4 {
        self.projection
    }

    pub(crate) fn apply(
        &mut self,
        target: MatrixStackTarget,
        load_mode: MatrixLoadMode,
        push_policy: MatrixPushPolicy,
        mtx: Mat4,
        max_depth: usize,
    ) -> Result<(), HleFallbackReason> {
        match target {
            MatrixStackTarget::Projection => {
                self.projection = match load_mode {
                    MatrixLoadMode::Load => mtx,
                    MatrixLoadMode::Multiply => mtx.mul(self.projection),
                };
            }
            MatrixStackTarget::ModelView => {
                let current = *self
                    .modelview
                    .last()
                    .expect("modelview stack always has at least one entry");
                let next = match load_mode {
                    MatrixLoadMode::Load => mtx,
                    MatrixLoadMode::Multiply => mtx.mul(current),
                };
                match push_policy {
                    MatrixPushPolicy::Push => {
                        if self.modelview.len() >= max_depth {
                            return Err(HleFallbackReason::MatrixStackOverflow);
                        }
                        self.modelview.push(next);
                    }
                    MatrixPushPolicy::NoPush => {
                        *self
                            .modelview
                            .last_mut()
                            .expect("modelview stack always has at least one entry") = next;
                    }
                }
            }
        }
        self.recompute_mvp();
        Ok(())
    }

    pub(crate) fn force_mvp(&mut self, mtx: Mat4) {
        self.mvp = mtx;
    }

    pub(crate) fn pop_modelview(
        &mut self,
        count: u32,
        ucode: KnownGraphicsUcode,
        opcode: u8,
    ) -> Result<(), HleFallbackReason> {
        let count = count as usize;
        if count >= self.modelview.len() {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        self.modelview.truncate(self.modelview.len() - count);
        self.recompute_mvp();
        Ok(())
    }

    pub(crate) const fn mvp(&self) -> Mat4 {
        self.mvp
    }

    pub(crate) fn modelview(&self) -> Mat4 {
        *self
            .modelview
            .last()
            .expect("modelview stack always has at least one entry")
    }
}

/// N64 RSP viewport transform (`Vp_t`, 16 bytes: X/Y in 14.2 quarter-pixels,
/// Z in integer `G_MAXZ / 2` units per Programming Manual Ch. 11.4 & `gbi.h`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct ViewportTransform {
    pub(crate) sx: f32,
    pub(crate) sy: f32,
    pub(crate) sz: f32,
    pub(crate) tx: f32,
    pub(crate) ty: f32,
    pub(crate) tz: f32,
}

impl ViewportTransform {
    pub(crate) fn read_from_rdram(rdram: &[u8], addr: PhysicalAddress) -> Option<Self> {
        Self::read_from_rdram_with_bounds(rdram, addr).map(|(vp, _)| vp)
    }

    pub(crate) fn read_from_rdram_with_bounds(
        rdram: &[u8],
        addr: PhysicalAddress,
    ) -> Option<(Self, ViewportBounds)> {
        let start = addr.get() as usize;
        if !start.is_multiple_of(2) || start.checked_add(16)? > rdram.len() {
            return None;
        }
        let view = RdramView::from_storage(rdram);
        let half_i16 = |off: u32| view.read_u16(RdramAddr::from_offset(addr.get() + off)) as i16;
        let sx_q2 = half_i16(0);
        let sy_q2 = half_i16(2);
        let sz = half_i16(4);
        let tx_q2 = half_i16(8);
        let ty_q2 = half_i16(10);
        let tz = half_i16(12);
        let vp = Self {
            sx: f32::from(sx_q2) / 4.0,
            sy: f32::from(sy_q2) / 4.0,
            // Z scale/trans are already in G_MAXZ/2 units (0..=511), not quarter-pixels;
            // RSP shifts left by 5 (* 32) to produce 15-bit RDP Z in [0, 32767].
            sz: f32::from(sz),
            tx: f32::from(tx_q2) / 4.0,
            ty: f32::from(ty_q2) / 4.0,
            tz: f32::from(tz),
        };
        let bounds = ViewportBounds {
            sx_q2,
            sy_q2,
            sz,
            tx_q2,
            ty_q2,
            tz,
        };
        Some((vp, bounds))
    }
}

/// Strongly-typed N64 RSP geometry mode flags.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GeometryModeFlags(u32);

impl GeometryModeFlags {
    // Common across Fast3D/F3DEX/F3DEX2
    const ZBUFFER: u32 = 0x0000_0001;
    const SHADE_LEGACY: u32 = 0x0000_0004;
    const SHADING_SMOOTH_LEGACY: u32 = 0x0000_0200;
    const CULL_FRONT_LEGACY: u32 = 0x0000_1000;
    const CULL_BACK_LEGACY: u32 = 0x0000_2000;
    const FOG: u32 = 0x0001_0000;
    const LIGHTING: u32 = 0x0002_0000;
    const TEXTURE_GEN: u32 = 0x0004_0000;
    const TEXTURE_GEN_LINEAR: u32 = 0x0008_0000;

    // F3DEX2 remapped bits
    const CULL_FRONT_F3DEX2: u32 = 0x0000_0200;
    const CULL_BACK_F3DEX2: u32 = 0x0000_0400;
    const SHADING_SMOOTH_F3DEX2: u32 = 0x0020_0000;

    pub(crate) fn set(&mut self, bits: u32) {
        self.0 |= bits;
    }

    pub(crate) fn clear(&mut self, bits: u32) {
        self.0 &= !bits;
    }

    pub(crate) fn update_f3dex2(&mut self, clear_mask: u32, set_bits: u32) {
        self.0 = (self.0 & clear_mask) | set_bits;
    }

    pub(crate) const fn zbuffer(self) -> bool {
        (self.0 & Self::ZBUFFER) != 0
    }

    pub(crate) const fn shade(self) -> bool {
        (self.0 & Self::SHADE_LEGACY) != 0
    }

    pub(crate) const fn smooth_shading(self, f3dex2: bool) -> bool {
        if f3dex2 {
            (self.0 & Self::SHADING_SMOOTH_F3DEX2) != 0
        } else {
            (self.0 & Self::SHADING_SMOOTH_LEGACY) != 0
        }
    }

    pub(crate) const fn cull_front(self, f3dex2: bool) -> bool {
        let bit = if f3dex2 {
            Self::CULL_FRONT_F3DEX2
        } else {
            Self::CULL_FRONT_LEGACY
        };
        (self.0 & bit) != 0
    }

    pub(crate) const fn cull_back(self, f3dex2: bool) -> bool {
        let bit = if f3dex2 {
            Self::CULL_BACK_F3DEX2
        } else {
            Self::CULL_BACK_LEGACY
        };
        (self.0 & bit) != 0
    }

    pub(crate) const fn lighting(self) -> bool {
        (self.0 & Self::LIGHTING) != 0
    }

    pub(crate) const fn fog(self) -> bool {
        (self.0 & Self::FOG) != 0
    }

    pub(crate) const fn texture_gen(self) -> bool {
        (self.0 & Self::TEXTURE_GEN) != 0
    }

    pub(crate) const fn texture_gen_linear(self) -> bool {
        (self.0 & Self::TEXTURE_GEN_LINEAR) != 0
    }

    pub(crate) const fn requires_lle_fallback(self) -> bool {
        (self.0 & (Self::TEXTURE_GEN | Self::TEXTURE_GEN_LINEAR)) != 0
    }
}

/// Strongly-typed `G_TEXTURE` state.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextureScaleState {
    pub(crate) enabled: bool,
    pub(crate) max_level: u8,
    pub(crate) tile: TileIndex,
    pub(crate) scale_s: u16,
    pub(crate) scale_t: u16,
}

impl Default for TextureScaleState {
    fn default() -> Self {
        Self {
            enabled: false,
            max_level: 0,
            tile: TileIndex::try_new(0).expect("tile 0 is always valid"),
            scale_s: 0xffff,
            scale_t: 0xffff,
        }
    }
}

/// Cached transformed vertex produced by `G_VTX`.
#[derive(Copy, Clone, Debug)]
struct TransformedVertex {
    clip: [f32; 4],
    clip_code: HomogeneousClipCode,
    screen_x: f32,
    screen_y: f32,
    screen_z: f32,
    z_screen_fixed: u32,
    inv_w: f32,
    s_texel_q5: f32,
    t_texel_q5: f32,
    rgba: [f32; 4],
}

/// Homogeneous clip-space vertex carried through Sutherland-Hodgman clipping.
#[derive(Copy, Clone, Debug)]
struct ClipVertex {
    clip: [f32; 4],
    s_texel_q5: f32,
    t_texel_q5: f32,
    rgba: [f32; 4],
}

impl ClipVertex {
    fn from_transformed(v: TransformedVertex) -> Self {
        Self {
            clip: v.clip,
            s_texel_q5: v.s_texel_q5,
            t_texel_q5: v.t_texel_q5,
            rgba: v.rgba,
        }
    }

    fn lerp(a: Self, b: Self, t: f32) -> Self {
        let mix = |x: f32, y: f32| x + (y - x) * t;
        Self {
            clip: [
                mix(a.clip[0], b.clip[0]),
                mix(a.clip[1], b.clip[1]),
                mix(a.clip[2], b.clip[2]),
                mix(a.clip[3], b.clip[3]),
            ],
            s_texel_q5: mix(a.s_texel_q5, b.s_texel_q5),
            t_texel_q5: mix(a.t_texel_q5, b.t_texel_q5),
            rgba: [
                mix(a.rgba[0], b.rgba[0]),
                mix(a.rgba[1], b.rgba[1]),
                mix(a.rgba[2], b.rgba[2]),
                mix(a.rgba[3], b.rgba[3]),
            ],
        }
    }
}

/// Pure GBI 3D geometry state for one admitted HLE task.
#[derive(Clone, Debug)]
pub(crate) struct GbiGeometryState {
    ucode: KnownGraphicsUcode,
    vertex_cache_limit: u8,
    is_f3dzex2: bool,
    no_near_clip: bool,
    presentation_extensions: bool,
    matrices: MatrixStack,
    pending_forced_mvp: Option<Mat4>,
    viewport: Option<ViewportTransform>,
    geometry_mode: GeometryModeFlags,
    texture: TextureScaleState,
    clip_ratio: ClipRatioState,
    lighting: LightingState,
    fog: FogFactor,
    persp_norm: Option<PerspNormScale>,
    vertices: [Option<TransformedVertex>; MAX_VERTEX_SLOTS],
    matrix_loads_3d: u32,
    vertices_3d_loaded: u32,
}

impl GbiGeometryState {
    pub(crate) fn new(ucode: KnownGraphicsUcode) -> Self {
        let profile = PresentationUcodeProfile::standard(ucode);
        Self {
            ucode,
            vertex_cache_limit: profile.vertex_cache_limit,
            is_f3dzex2: false,
            no_near_clip: false,
            presentation_extensions: false,
            matrices: MatrixStack::default(),
            pending_forced_mvp: None,
            viewport: None,
            geometry_mode: GeometryModeFlags::default(),
            texture: TextureScaleState::default(),
            clip_ratio: ClipRatioState::default(),
            lighting: LightingState::default(),
            fog: FogFactor::default(),
            persp_norm: None,
            vertices: [None; MAX_VERTEX_SLOTS],
            matrix_loads_3d: 0,
            vertices_3d_loaded: 0,
        }
    }

    pub(crate) fn new_for_presentation(profile: PresentationUcodeProfile) -> Self {
        Self {
            ucode: profile.ucode,
            vertex_cache_limit: profile.vertex_cache_limit,
            is_f3dzex2: profile.is_f3dzex2,
            no_near_clip: profile.no_near_clip,
            presentation_extensions: true,
            matrices: MatrixStack::default(),
            pending_forced_mvp: None,
            viewport: None,
            geometry_mode: GeometryModeFlags::default(),
            texture: TextureScaleState::default(),
            clip_ratio: ClipRatioState::default(),
            lighting: LightingState::default(),
            fog: FogFactor::default(),
            persp_norm: None,
            vertices: [None; MAX_VERTEX_SLOTS],
            matrix_loads_3d: 0,
            vertices_3d_loaded: 0,
        }
    }

    pub(crate) fn switch_profile(&mut self, profile: PresentationUcodeProfile) {
        self.ucode = profile.ucode;
        self.vertex_cache_limit = profile.vertex_cache_limit;
        self.is_f3dzex2 = profile.is_f3dzex2;
        self.no_near_clip = profile.no_near_clip;
    }

    fn max_modelview_depth(&self) -> usize {
        if self.ucode.uses_f3dex2_encoding() {
            MAX_MODELVIEW_STACK_DEPTH_F3DEX2
        } else {
            MAX_MODELVIEW_STACK_DEPTH_LEGACY
        }
    }

    pub(crate) fn apply_force_mtx(&mut self, opcode: u8) -> Result<(), HleFallbackReason> {
        let Some(mtx) = self.pending_forced_mvp.take() else {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        };
        self.matrices.force_mvp(mtx);
        Ok(())
    }

    pub(crate) fn modify_vertex(
        &mut self,
        slot: u8,
        field: u8,
        value: u32,
        opcode: u8,
    ) -> Result<(), HleFallbackReason> {
        let Some(vs) = GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, slot) else {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        };
        let Some(v) = self.vertices[vs.index()].as_mut() else {
            if self.presentation_extensions {
                return Ok(());
            }
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        };
        match field {
            // G_MWO_POINT_RGBA
            0x10 => {
                let [r, g, b, a] = value.to_be_bytes();
                v.rgba = [f32::from(r), f32::from(g), f32::from(b), f32::from(a)];
            }
            // G_MWO_POINT_ST
            0x14 => {
                let s = ((value >> 16) as u16) as i16;
                let t = (value as u16) as i16;
                v.s_texel_q5 = f32::from(s);
                v.t_texel_q5 = f32::from(t);
            }
            // G_MWO_POINT_XYSCREEN
            0x18 => {
                let x_q2 = ((value >> 16) as u16) as i16;
                let y_q2 = (value as u16) as i16;
                v.screen_x = f32::from(x_q2) / 4.0;
                v.screen_y = f32::from(y_q2) / 4.0;
                if let Some(vp) = self.viewport {
                    if vp.sx.abs() > 1e-6 && vp.sy.abs() > 1e-6 {
                        let w = v.clip[3];
                        v.clip[0] = ((v.screen_x - vp.tx) / vp.sx) * w;
                        v.clip[1] = ((vp.ty - v.screen_y) / vp.sy) * w;
                    }
                }
            }
            // G_MWO_POINT_ZSCREEN
            0x1c => {
                v.z_screen_fixed = value;
                v.screen_z = f32::from(((value >> 16) as u16) as i16);
            }
            _ => {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            }
        }
        Ok(())
    }

    /// Count of 3D `G_MTX` loads that participated in a display list with
    /// transformed 3D vertices (`G_VTX`). Returns `0` for pure-2D lists.
    pub(crate) const fn active_3d_matrix_count(&self) -> u32 {
        if self.vertices_3d_loaded > 0 {
            self.matrix_loads_3d
        } else {
            0
        }
    }

    pub(crate) fn set_clip_ratio(&mut self, edge: ClipRatioEdge, ratio: FrustumClipRatio) {
        self.clip_ratio.set(edge, ratio);
    }

    pub(crate) const fn clip_ratio(&self) -> ClipRatioState {
        self.clip_ratio
    }

    pub(crate) fn set_directional_light_count(&mut self, count: DirectionalLightCount) {
        self.lighting.set_num_directional(count);
    }

    pub(crate) fn set_light_color(&mut self, slot: LightSlot, rgb: LightRgb) {
        self.lighting.set_slot_color(slot, rgb);
    }

    pub(crate) fn set_fog_factor(&mut self, fog: FogFactor) {
        self.fog = fog;
    }

    pub(crate) fn set_persp_norm(&mut self, scale: PerspNormScale) {
        self.persp_norm = Some(scale);
    }

    fn read_light_record(
        rdram: &[u8],
        segments: &SegmentTable,
        seg_addr: u32,
    ) -> Result<DirectionalLight, HleFallbackReason> {
        let Some(addr) = segments.resolve(SegmentedAddress::from_wire(seg_addr)) else {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: seg_addr });
        };
        let start = addr.get() as usize;
        if start
            .checked_add(LIGHT_STRIDE_BYTES)
            .is_none_or(|end| end > rdram.len())
        {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: seg_addr });
        }
        let view = RdramView::from_storage(rdram);
        let base = addr.get();
        let color = LightRgb::from_u8_rgb(
            view.read_u8(RdramAddr::from_offset(base)),
            view.read_u8(RdramAddr::from_offset(base + 1)),
            view.read_u8(RdramAddr::from_offset(base + 2)),
        );
        let dir = LightDirection::from_signed_bytes(
            view.read_u8(RdramAddr::from_offset(base + 8)) as i8,
            view.read_u8(RdramAddr::from_offset(base + 9)) as i8,
            view.read_u8(RdramAddr::from_offset(base + 10)) as i8,
        );
        Ok(DirectionalLight { dir, color })
    }

    fn evaluate_cull_dl(
        &self,
        range: CullDlRange,
        opcode: u8,
    ) -> Result<GbiCommandEffect, HleFallbackReason> {
        let mut common = u8::MAX;
        for slot in &self.vertices[range.start.index()..=range.end_inclusive.index()] {
            let Some(v) = slot else {
                if self.presentation_extensions {
                    return Ok(GbiCommandEffect::Continue);
                }
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            };
            common &= v.clip_code.bits();
        }
        if common != 0 {
            Ok(GbiCommandEffect::EndDisplayList)
        } else {
            Ok(GbiCommandEffect::Continue)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_command(
        &mut self,
        opcode: u8,
        w0: u32,
        w1: u32,
        rdram: &[u8],
        segments: &SegmentTable,
        texture_perspective: bool,
        rdp_half_1: Option<u32>,
        rdp_words: &mut Vec<u32>,
        mut observer: Option<&mut HleProvenanceObserver>,
        mut widescreen: Option<&mut HleWidescreenRecorder>,
    ) -> Result<GbiCommandEffect, HleFallbackReason> {
        let f3dex2 = self.ucode.uses_f3dex2_encoding();
        if matches!(
            self.ucode,
            KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2
        ) {
            return Ok(GbiCommandEffect::Unhandled);
        }

        if f3dex2 {
            match opcode {
                // G_VTX (F3DEX2 0x01)
                0x01 => {
                    let count = ((w0 >> 12) & 0xff) as usize;
                    let v_end = ((w0 & 0xff) >> 1) as usize;
                    let Some(v0) = v_end.checked_sub(count) else {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    };
                    self.load_vertices(v0, count, w1, rdram, segments, opcode, observer)?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_MODIFYVTX (F3DEX2 0x02)
                0x02 => {
                    let field = ((w0 >> 16) & 0xff) as u8;
                    let encoded = (w0 & 0xffff) as usize;
                    if !encoded.is_multiple_of(2) {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    let slot = u8::try_from(encoded / 2).map_err(|_| {
                        HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        }
                    })?;
                    self.modify_vertex(slot, field, w1, opcode)?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_CULLDL (F3DEX2 0x03)
                0x03 => {
                    let encoded_start = (w0 & 0xffff) as usize;
                    let encoded_end = (w1 & 0xffff) as usize;
                    if !encoded_start.is_multiple_of(2) || !encoded_end.is_multiple_of(2) {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    let Some(range) = CullDlRange::try_new_with_limit(
                        self.vertex_cache_limit,
                        encoded_start / 2,
                        encoded_end / 2,
                        self.presentation_extensions,
                    ) else {
                        if self.presentation_extensions {
                            return Ok(GbiCommandEffect::Continue);
                        }
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    };
                    self.evaluate_cull_dl(range, opcode)
                }
                // G_BRANCH_Z (F3DEX2 0x04) / G_BRANCH_W (F3DZEX2 0x04)
                0x04 => self.evaluate_branch_z_or_w(w0, w1, segments, rdp_half_1, opcode),
                // G_TRI1 (F3DEX2 0x05)
                0x05 => {
                    let tri = self.decode_tri_indices_div2(w0, opcode)?;
                    self.emit_triangle(
                        tri,
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer,
                        widescreen,
                    )?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_TRI2 (F3DEX2 0x06) and G_QUAD (F3DEX2 0x07, identical wire layout)
                0x06 | 0x07 => {
                    let tri1 = self.decode_tri_indices_div2(w0, opcode)?;
                    let tri2 = self.decode_tri_indices_div2(w1, opcode)?;
                    self.emit_triangle(
                        tri1,
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer.as_deref_mut(),
                        widescreen.as_deref_mut(),
                    )?;
                    self.emit_triangle(
                        tri2,
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer,
                        widescreen,
                    )?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_TEXTURE (F3DEX2 0xd7)
                0xd7 => {
                    self.apply_texture(w0, w1);
                    Ok(GbiCommandEffect::Continue)
                }
                // G_POPMTX (F3DEX2 0xd8)
                0xd8 => {
                    if w1 % 64 != 0 {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    let count = w1 / 64;
                    self.matrices
                        .pop_modelview(count, self.ucode, opcode)?;
                    if let Some(obs) = observer {
                        obs.on_pop_matrix(count);
                    }
                    Ok(GbiCommandEffect::Continue)
                }
                // G_GEOMETRYMODE (F3DEX2 0xd9)
                0xd9 => {
                    self.geometry_mode
                        .update_f3dex2(w0 & 0x00ff_ffff, w1);
                    Ok(GbiCommandEffect::Continue)
                }
                // G_MTX (F3DEX2 0xda)
                0xda => {
                    let params = (w0 & 0xff) ^ 0x01;
                    let push = if (params & 0x01) != 0 {
                        MatrixPushPolicy::Push
                    } else {
                        MatrixPushPolicy::NoPush
                    };
                    let load = if (params & 0x02) != 0 {
                        MatrixLoadMode::Load
                    } else {
                        MatrixLoadMode::Multiply
                    };
                    let target = if (params & 0x04) != 0 {
                        MatrixStackTarget::Projection
                    } else {
                        MatrixStackTarget::ModelView
                    };
                    let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                    };
                    let max_depth = self.max_modelview_depth();
                    if let Some(obs) = observer {
                        let Some((mtx, raw)) = Mat4::read_from_rdram_with_raw(rdram, addr) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        self.matrices.apply(target, load, push, mtx, max_depth)?;
                        obs.on_matrix(target, load, push, addr, raw);
                    } else {
                        let Some(mtx) = Mat4::read_from_rdram(rdram, addr) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        self.matrices.apply(target, load, push, mtx, max_depth)?;
                    }
                    self.matrix_loads_3d = self.matrix_loads_3d.saturating_add(1);
                    Ok(GbiCommandEffect::Continue)
                }
                // G_MOVEMEM (F3DEX2 0xdc): G_MV_VIEWPORT = 0x08, G_MV_LIGHT = 0x0a, G_MV_MATRIX = 0x0e
                0xdc => {
                    let idx = (w0 & 0xff) as u8;
                    let ofs_div8 = ((w0 >> 8) & 0xff) as usize;
                    let length_div8_minus_one = ((w0 >> 19) & 0x1f) as usize;
                    if idx == 0x08 && ofs_div8 == 0 && length_div8_minus_one == 1 {
                        let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        if let Some(obs) = observer {
                            let Some((vp, bounds)) =
                                ViewportTransform::read_from_rdram_with_bounds(rdram, addr)
                            else {
                                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                            };
                            self.viewport = Some(vp);
                            obs.on_viewport(bounds);
                        } else {
                            let Some(vp) = ViewportTransform::read_from_rdram(rdram, addr) else {
                                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                            };
                            self.viewport = Some(vp);
                        }
                        Ok(GbiCommandEffect::Continue)
                    } else if idx == 0x0e && ofs_div8 == 0 && length_div8_minus_one == 7 {
                        let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        let Some(mtx) = Mat4::read_from_rdram(rdram, addr) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        self.pending_forced_mvp = Some(mtx);
                        Ok(GbiCommandEffect::Continue)
                    } else if idx == 0x0a {
                        if length_div8_minus_one != 1 {
                            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                ucode: self.ucode,
                                opcode,
                            });
                        }
                        let light = Self::read_light_record(rdram, segments, w1)?;
                        if ofs_div8 == 0 {
                            self.lighting.set_look_at(LookAtAxis::X, light.dir);
                        } else if ofs_div8 == 3 {
                            self.lighting.set_look_at(LookAtAxis::Y, light.dir);
                        } else if ofs_div8.is_multiple_of(3) {
                            let Some(slot) =
                                (ofs_div8 / 3).checked_sub(2).and_then(LightSlot::try_new)
                            else {
                                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                    ucode: self.ucode,
                                    opcode,
                                });
                            };
                            self.lighting.set_slot(slot, light);
                        } else {
                            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                ucode: self.ucode,
                                opcode,
                            });
                        }
                        Ok(GbiCommandEffect::Continue)
                    } else {
                        Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        })
                    }
                }
                _ => Ok(GbiCommandEffect::Unhandled),
            }
        } else {
            // Fast3D / F3DEX legacy opcodes
            match opcode {
                // G_MTX (0x01)
                0x01 => {
                    let flags = ((w0 >> 16) & 0xff) as u8;
                    let target = if (flags & 0x01) != 0 {
                        MatrixStackTarget::Projection
                    } else {
                        MatrixStackTarget::ModelView
                    };
                    let load = if (flags & 0x02) != 0 {
                        MatrixLoadMode::Load
                    } else {
                        MatrixLoadMode::Multiply
                    };
                    let push = if (flags & 0x04) != 0 {
                        MatrixPushPolicy::Push
                    } else {
                        MatrixPushPolicy::NoPush
                    };
                    let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                    };
                    let max_depth = self.max_modelview_depth();
                    if let Some(obs) = observer {
                        let Some((mtx, raw)) = Mat4::read_from_rdram_with_raw(rdram, addr) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        self.matrices.apply(target, load, push, mtx, max_depth)?;
                        obs.on_matrix(target, load, push, addr, raw);
                    } else {
                        let Some(mtx) = Mat4::read_from_rdram(rdram, addr) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        self.matrices.apply(target, load, push, mtx, max_depth)?;
                    }
                    self.matrix_loads_3d = self.matrix_loads_3d.saturating_add(1);
                    Ok(GbiCommandEffect::Continue)
                }
                // G_MOVEMEM (0x03): G_MV_VIEWPORT = 0x80, G_MV_LOOKATY = 0x82,
                // G_MV_LOOKATX = 0x84, G_MV_L0..=G_MV_L7 = 0x86..=0x94 (even);
                // every admitted legacy target transfers one 16-byte record.
                0x03 => {
                    let idx = ((w0 >> 16) & 0xff) as u8;
                    let length = w0 & 0xffff;
                    if length != 16 {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    if idx == 0x80 {
                        let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        if let Some(obs) = observer {
                            let Some((vp, bounds)) =
                                ViewportTransform::read_from_rdram_with_bounds(rdram, addr)
                            else {
                                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                            };
                            self.viewport = Some(vp);
                            obs.on_viewport(bounds);
                        } else {
                            let Some(vp) = ViewportTransform::read_from_rdram(rdram, addr) else {
                                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                            };
                            self.viewport = Some(vp);
                        }
                        Ok(GbiCommandEffect::Continue)
                    } else if idx == 0x82 {
                        let light = Self::read_light_record(rdram, segments, w1)?;
                        self.lighting.set_look_at(LookAtAxis::Y, light.dir);
                        Ok(GbiCommandEffect::Continue)
                    } else if idx == 0x84 {
                        let light = Self::read_light_record(rdram, segments, w1)?;
                        self.lighting.set_look_at(LookAtAxis::X, light.dir);
                        Ok(GbiCommandEffect::Continue)
                    } else if (0x86..=0x94).contains(&idx) && idx.is_multiple_of(2) {
                        let light = Self::read_light_record(rdram, segments, w1)?;
                        let slot = LightSlot::try_new(usize::from((idx - 0x86) / 2))
                            .expect("0x86..=0x94 even maps to slots 0..=7");
                        self.lighting.set_slot(slot, light);
                        Ok(GbiCommandEffect::Continue)
                    } else {
                        Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        })
                    }
                }
                // G_VTX (0x04)
                0x04 => {
                    let (v0, count) = match self.ucode {
                        KnownGraphicsUcode::Fast3D => {
                            let n = (((w0 >> 20) & 0x0f) + 1) as usize;
                            let v0 = ((w0 >> 16) & 0x0f) as usize;
                            (v0, n)
                        }
                        KnownGraphicsUcode::F3dEx => {
                            let n = ((w0 >> 10) & 0x3f) as usize;
                            let v0 = (((w0 >> 16) & 0xff) >> 1) as usize;
                            (v0, n)
                        }
                        _ => unreachable!(),
                    };
                    self.load_vertices(v0, count, w1, rdram, segments, opcode, observer)?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_BRANCH_Z (F3DEX 0xb0)
                0xb0 if self.ucode == KnownGraphicsUcode::F3dEx => {
                    self.evaluate_branch_z_or_w(w0, w1, segments, rdp_half_1, opcode)
                }
                // G_TRI2 (F3DEX 0xb1)
                0xb1 if self.ucode == KnownGraphicsUcode::F3dEx => {
                    let tri1 = self.decode_tri_indices_div2(w0, opcode)?;
                    let tri2 = self.decode_tri_indices_div2(w1, opcode)?;
                    self.emit_triangle(
                        tri1,
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer.as_deref_mut(),
                        widescreen.as_deref_mut(),
                    )?;
                    self.emit_triangle(
                        tri2,
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer,
                        widescreen,
                    )?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_MODIFYVTX (F3DEX 0xb2) or legacy G_RDPHALF_CONT no-op
                0xb2 if self.ucode == KnownGraphicsUcode::F3dEx => {
                    let field = ((w0 >> 16) & 0xff) as u8;
                    let encoded = (w0 & 0xffff) as usize;
                    if self.presentation_extensions && field == 0 && encoded == 0 {
                        return Ok(GbiCommandEffect::Continue);
                    }
                    if !encoded.is_multiple_of(2) {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    let slot = u8::try_from(encoded / 2).map_err(|_| {
                        HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        }
                    })?;
                    self.modify_vertex(slot, field, w1, opcode)?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_QUAD (F3DEX 0xb5): w1 encodes 4 vertex slots (v0, v1, v2, v3) as bytes * 2.
                0xb5 if self.ucode == KnownGraphicsUcode::F3dEx => {
                    let v0 = ((w1 >> 24) & 0xff) as u8;
                    let v1 = ((w1 >> 16) & 0xff) as u8;
                    let v2 = ((w1 >> 8) & 0xff) as u8;
                    let v3 = (w1 & 0xff) as u8;
                    if (v0 | v1 | v2 | v3) & 1 != 0 {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    let (Some(s0), Some(s1), Some(s2), Some(s3)) = (
                        GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, v0 >> 1),
                        GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, v1 >> 1),
                        GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, v2 >> 1),
                        GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, v3 >> 1),
                    ) else {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    };
                    self.emit_triangle(
                        TriangleVertexTriple(s0, s1, s2),
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer.as_deref_mut(),
                        widescreen.as_deref_mut(),
                    )?;
                    self.emit_triangle(
                        TriangleVertexTriple(s0, s2, s3),
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer,
                        widescreen,
                    )?;
                    Ok(GbiCommandEffect::Continue)
                }
                // G_CLEARGEOMETRYMODE (0xb6)
                0xb6 => {
                    self.geometry_mode.clear(w1);
                    Ok(GbiCommandEffect::Continue)
                }
                // G_SETGEOMETRYMODE (0xb7)
                0xb7 => {
                    self.geometry_mode.set(w1);
                    Ok(GbiCommandEffect::Continue)
                }
                // G_TEXTURE (0xbb)
                0xbb => {
                    self.apply_texture(w0, w1);
                    Ok(GbiCommandEffect::Continue)
                }
                // G_POPMTX (0xbd)
                0xbd => {
                    self.matrices.pop_modelview(1, self.ucode, opcode)?;
                    if let Some(obs) = observer {
                        obs.on_pop_matrix(1);
                    }
                    Ok(GbiCommandEffect::Continue)
                }
                // G_CULLDL (Fast3D / F3DEX 0xbe)
                0xbe => {
                    let (start, end) = match self.ucode {
                        KnownGraphicsUcode::Fast3D => {
                            let start_bytes = (w0 & 0x00ff_ffff) as usize;
                            let end_excl_bytes = w1 as usize;
                            if !start_bytes.is_multiple_of(40)
                                || !end_excl_bytes.is_multiple_of(40)
                                || end_excl_bytes == 0
                            {
                                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                    ucode: self.ucode,
                                    opcode,
                                });
                            }
                            (start_bytes / 40, (end_excl_bytes / 40) - 1)
                        }
                        KnownGraphicsUcode::F3dEx => {
                            if (w0 & 0x00ff_0000) != 0 || (w1 & 0xffff_0000) != 0 {
                                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                    ucode: self.ucode,
                                    opcode,
                                });
                            }
                            let s = (w0 & 0xffff) as usize;
                            let e = (w1 & 0xffff) as usize;
                            if !s.is_multiple_of(2) || !e.is_multiple_of(2) {
                                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                    ucode: self.ucode,
                                    opcode,
                                });
                            }
                            (s / 2, e / 2)
                        }
                        _ => unreachable!(),
                    };
                    let Some(range) = CullDlRange::try_new_with_limit(
                        self.vertex_cache_limit,
                        start,
                        end,
                        self.presentation_extensions,
                    ) else {
                        if self.presentation_extensions {
                            return Ok(GbiCommandEffect::Continue);
                        }
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    };
                    self.evaluate_cull_dl(range, opcode)
                }
                // G_TRI1 (0xbf): w1[31:24] carries the legacy flat-shading flag (0..=2).
                0xbf => {
                    let flag = (w1 >> 24) as u8;
                    let raw_tri = match self.ucode {
                        KnownGraphicsUcode::Fast3D => {
                            let a = ((w1 >> 16) & 0xff) as u8;
                            let b = ((w1 >> 8) & 0xff) as u8;
                            let c = (w1 & 0xff) as u8;
                            if a % 10 != 0 || b % 10 != 0 || c % 10 != 0 {
                                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                    ucode: self.ucode,
                                    opcode,
                                });
                            }
                            let (Some(va), Some(vb), Some(vc)) = (
                                GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, a / 10),
                                GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, b / 10),
                                GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, c / 10),
                            ) else {
                                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                    ucode: self.ucode,
                                    opcode,
                                });
                            };
                            TriangleVertexTriple(va, vb, vc)
                        }
                        KnownGraphicsUcode::F3dEx => self.decode_tri_indices_div2(w1, opcode)?,
                        _ => unreachable!(),
                    };
                    let Some(tri) = raw_tri.rotate_by_legacy_flag(flag) else {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    };
                    self.emit_triangle(
                        tri,
                        texture_perspective,
                        rdp_words,
                        opcode,
                        observer,
                        widescreen,
                    )?;
                    Ok(GbiCommandEffect::Continue)
                }
                _ => Ok(GbiCommandEffect::Unhandled),
            }
        }
    }

    fn evaluate_branch_z_or_w(
        &self,
        w0: u32,
        w1: u32,
        segments: &SegmentTable,
        rdp_half_1: Option<u32>,
        opcode: u8,
    ) -> Result<GbiCommandEffect, HleFallbackReason> {
        let should_branch = if self.is_f3dzex2 {
            // F3DZEX2 G_BRANCH_W: 7-bit slot at w0[7:1], compare clip_w < w1 as f32.
            let slot = ((w0 >> 1) & 0x7f) as usize;
            let Some(vs) = GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, slot as u8)
            else {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            };
            let Some(v) = self.vertices[vs.index()] else {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            };
            v.clip[3].is_finite() && v.clip[3] < (w1 as f32)
        } else {
            // Standard F3DEX/F3DEX2 G_BRANCH_Z: w0[23:12] = slot*5, w0[11:0] = slot*2.
            let encoded_v = ((w0 >> 12) & 0x0fff) as usize;
            let encoded_z = (w0 & 0x0fff) as usize;
            if !encoded_v.is_multiple_of(5) || !encoded_z.is_multiple_of(2) {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            }
            let slot = encoded_v / 5;
            if slot != encoded_z / 2 {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            }
            let Some(vs) = GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, slot as u8)
            else {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            };
            let Some(v) = self.vertices[vs.index()] else {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            };
            v.z_screen_fixed <= w1
        };
        if should_branch {
            let Some(target_wire) = rdp_half_1 else {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            };
            let Some(target) = segments.resolve(SegmentedAddress::from_wire(target_wire)) else {
                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: target_wire });
            };
            Ok(GbiCommandEffect::BranchTo(target.get()))
        } else {
            Ok(GbiCommandEffect::Continue)
        }
    }

    fn apply_texture(&mut self, w0: u32, w1: u32) {
        let enabled = (w0 & 0xff) != 0;
        let tile_raw = ((w0 >> 8) & 0x7) as u8;
        let max_level = ((w0 >> 11) & 0x7) as u8;
        let scale_s = ((w1 >> 16) & 0xffff) as u16;
        let scale_t = (w1 & 0xffff) as u16;
        self.texture = TextureScaleState {
            enabled,
            max_level,
            tile: TileIndex::try_new(tile_raw).expect("3-bit tile index is always valid"),
            scale_s,
            scale_t,
        };
    }

    fn decode_tri_indices_div2(
        &self,
        word: u32,
        opcode: u8,
    ) -> Result<TriangleVertexTriple, HleFallbackReason> {
        let a = ((word >> 16) & 0xff) as u8;
        let b = ((word >> 8) & 0xff) as u8;
        let c = (word & 0xff) as u8;
        if (a & 1) != 0 || (b & 1) != 0 || (c & 1) != 0 {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        }
        let (Some(va), Some(vb), Some(vc)) = (
            GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, a >> 1),
            GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, b >> 1),
            GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, c >> 1),
        ) else {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        };
        Ok(TriangleVertexTriple(va, vb, vc))
    }

    #[allow(clippy::too_many_arguments)]
    fn load_vertices(
        &mut self,
        v0: usize,
        count: usize,
        seg_addr: u32,
        rdram: &[u8],
        segments: &SegmentTable,
        opcode: u8,
        mut observer: Option<&mut HleProvenanceObserver>,
    ) -> Result<(), HleFallbackReason> {
        if !self.presentation_extensions && self.geometry_mode.requires_lle_fallback() {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        }
        let Some(vp) = self.viewport else {
            return Err(HleFallbackReason::UnconfiguredViewport);
        };
        if count == 0 {
            return Ok(());
        }
        let Some(end_slot) = v0.checked_add(count) else {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        };
        let last_slot = u8::try_from(end_slot - 1).map_err(|_| {
            HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            }
        })?;
        if GbiVertexSlot::try_new_with_limit(self.vertex_cache_limit, last_slot).is_none() {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        }
        let Some(base_addr) = segments.resolve(SegmentedAddress::from_wire(seg_addr)) else {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: seg_addr });
        };
        let byte_len = count.checked_mul(16).ok_or(HleFallbackReason::DisplayListOutOfBounds {
            pc: seg_addr,
        })?;
        let start = base_addr.get() as usize;
        if !start.is_multiple_of(2) || start.checked_add(byte_len).is_none_or(|e| e > rdram.len()) {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: seg_addr });
        }

        let view = RdramView::from_storage(rdram);
        let mvp = self.matrices.mvp();
        let modelview = self.matrices.modelview();
        self.vertices_3d_loaded = self
            .vertices_3d_loaded
            .saturating_add(count.min(u32::MAX as usize) as u32);
        let lighting_enabled = self.geometry_mode.lighting();
        let texgen_enabled = self.geometry_mode.texture_gen();
        let texgen_linear = self.geometry_mode.texture_gen_linear();
        let fog_enabled = self.geometry_mode.fog();
        let texture_enabled = self.texture.enabled;

        for i in 0..count {
            let off = base_addr.get() + (i as u32) * 16;
            let raw_x = view.read_u16(RdramAddr::from_offset(off)) as i16;
            let raw_y = view.read_u16(RdramAddr::from_offset(off + 2)) as i16;
            let raw_z = view.read_u16(RdramAddr::from_offset(off + 4)) as i16;
            let raw_s = view.read_u16(RdramAddr::from_offset(off + 8)) as i16;
            let raw_t = view.read_u16(RdramAddr::from_offset(off + 10)) as i16;
            let cn0 = view.read_u8(RdramAddr::from_offset(off + 12));
            let cn1 = view.read_u8(RdramAddr::from_offset(off + 13));
            let cn2 = view.read_u8(RdramAddr::from_offset(off + 14));
            let cn3 = view.read_u8(RdramAddr::from_offset(off + 15));

            let x = f32::from(raw_x);
            let y = f32::from(raw_y);
            let z = f32::from(raw_z);
            let (s_texel_q5, t_texel_q5) = if texgen_enabled {
                self.lighting.generate_texcoords(
                    modelview,
                    [cn0 as i8, cn1 as i8, cn2 as i8],
                    texgen_linear,
                )
            } else {
                (f32::from(raw_s), f32::from(raw_t))
            };

            let [r, g, b] = if lighting_enabled {
                self.lighting
                    .light_vertex(modelview, [cn0 as i8, cn1 as i8, cn2 as i8])
            } else {
                [f32::from(cn0), f32::from(cn1), f32::from(cn2)]
            };

            let clip = mvp.transform_point(x, y, z);
            let clip_code = HomogeneousClipCode::from_clip(clip);
            let safe_w = if clip[3].abs() > 1e-6 { clip[3] } else { 1e-6 };
            let inv_w = 1.0 / safe_w;
            let ndc_x = clip[0] * inv_w;
            let ndc_y = clip[1] * inv_w;
            let ndc_z = clip[2] * inv_w;
            let screen_x = vp.tx + ndc_x * vp.sx;
            let screen_y = vp.ty - ndc_y * vp.sy;
            let screen_z_unit = vp.tz + ndc_z * vp.sz;
            let screen_z = screen_z_unit * 32.0;
            let z_screen_fixed = ((f64::from(screen_z_unit) * 65536.0)
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
                as i32) as u32;
            let a = if fog_enabled {
                self.fog.alpha_for_ndc_z(ndc_z)
            } else {
                f32::from(cn3)
            };

            self.vertices[v0 + i] = Some(TransformedVertex {
                clip,
                clip_code,
                screen_x,
                screen_y,
                screen_z,
                z_screen_fixed,
                inv_w,
                s_texel_q5,
                t_texel_q5,
                rgba: [r, g, b, a],
            });
            if let Some(obs) = observer.as_deref_mut() {
                let in_frustum =
                    self.clip_ratio.clip_box_outcode(clip) == 0 && clip[3] > 1e-6;
                obs.on_vertex_load(
                    v0 + i,
                    LocalVertex {
                        position: [raw_x, raw_y, raw_z],
                        st: [raw_s, raw_t],
                        rgba_or_normal: [cn0, cn1, cn2, cn3],
                    },
                    lighting_enabled,
                    fog_enabled,
                    texture_enabled,
                    in_frustum,
                );
            }
        }
        Ok(())
    }

    fn project_clipped_vertex(
        &self,
        vp: ViewportTransform,
        cv: ClipVertex,
        opcode: u8,
    ) -> Result<Option<TransformedVertex>, HleFallbackReason> {
        let w = cv.clip[3];
        if !w.is_finite() {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        }
        // After 6-plane clipping (`w + z >= 0` and `w - z >= 0`), `w >= |z| >= 0`;
        // `w <= 1e-6` means the clipped polygon collapsed to the camera origin
        // (valid 0-pixel degenerate draw).
        if w <= 1e-6 {
            return Ok(None);
        }
        let inv_w = 1.0 / w;
        let ndc_x = cv.clip[0] * inv_w;
        let ndc_y = cv.clip[1] * inv_w;
        let ndc_z = cv.clip[2] * inv_w;
        if !ndc_x.is_finite() || !ndc_y.is_finite() || !ndc_z.is_finite() {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        }
        let mut rgba = cv.rgba;
        if self.geometry_mode.fog() {
            rgba[3] = self.fog.alpha_for_ndc_z(ndc_z);
        }
        let screen_z_unit = vp.tz + ndc_z * vp.sz;
        let z_screen_fixed = ((f64::from(screen_z_unit) * 65536.0)
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32) as u32;
        Ok(Some(TransformedVertex {
            clip: cv.clip,
            clip_code: HomogeneousClipCode::from_clip(cv.clip),
            screen_x: vp.tx + ndc_x * vp.sx,
            screen_y: vp.ty - ndc_y * vp.sy,
            screen_z: screen_z_unit * 32.0,
            z_screen_fixed,
            inv_w,
            s_texel_q5: cv.s_texel_q5,
            t_texel_q5: cv.t_texel_q5,
            rgba,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_triangle(
        &self,
        tri: TriangleVertexTriple,
        texture_perspective: bool,
        rdp_words: &mut Vec<u32>,
        opcode: u8,
        observer: Option<&mut HleProvenanceObserver>,
        widescreen: Option<&mut HleWidescreenRecorder>,
    ) -> Result<(), HleFallbackReason> {
        let rdp_start = rdp_words.len();
        let result =
            self.emit_triangle_inner(tri, texture_perspective, rdp_words, opcode, observer);
        if result.is_ok() {
            if let Some(rec) = widescreen {
                if let (Some(v0), Some(v1), Some(v2), Some(vp)) = (
                    self.vertices[tri.0.index()],
                    self.vertices[tri.1.index()],
                    self.vertices[tri.2.index()],
                    self.viewport,
                ) {
                    let f3dex2 = self.ucode.uses_f3dex2_encoding();
                    let flat_rgba = if self.geometry_mode.shade()
                        && !self.geometry_mode.smooth_shading(f3dex2)
                    {
                        Some(v0.rgba)
                    } else {
                        None
                    };
                    let mk = |v: TransformedVertex| WidescreenSourceVertex {
                        clip: v.clip,
                        s_texel_q5: v.s_texel_q5,
                        t_texel_q5: v.t_texel_q5,
                        rgba: v.rgba,
                    };
                    let projection_class = match classify_row_vector_projection(
                        self.matrices.projection().rows(),
                    ) {
                        super::widescreen::WidescreenProjectionClass::Perspective => {
                            super::widescreen::WidescreenProjectionClass::Perspective
                        }
                        super::widescreen::WidescreenProjectionClass::OrthographicOr2d => {
                            classify_row_vector_projection(self.matrices.mvp().rows())
                        }
                    };
                    rec.record_triangle(WidescreenGbiTriangle {
                        rdp_word_start: rdp_start,
                        rdp_word_end: rdp_words.len(),
                        verts: [mk(v0), mk(v1), mk(v2)],
                        flat_rgba,
                        viewport: WidescreenViewport {
                            sx: vp.sx,
                            sy: vp.sy,
                            sz: vp.sz,
                            tx: vp.tx,
                            ty: vp.ty,
                            tz: vp.tz,
                        },
                        projection_class,
                        fog: self.fog,
                        fog_enabled: self.geometry_mode.fog(),
                        cull_front: self.geometry_mode.cull_front(f3dex2),
                        cull_back: self.geometry_mode.cull_back(f3dex2),
                        shaded: self.geometry_mode.shade(),
                        textured: self.texture.enabled,
                        texture_perspective,
                        tile: self.texture.tile.get(),
                        max_level: self.texture.max_level,
                        texture_scale: [
                            f32::from(self.texture.scale_s) / 65536.0,
                            f32::from(self.texture.scale_t) / 65536.0,
                        ],
                    });
                }
            }
        }
        result
    }

    fn emit_triangle_inner(
        &self,
        tri: TriangleVertexTriple,
        texture_perspective: bool,
        rdp_words: &mut Vec<u32>,
        opcode: u8,
        mut observer: Option<&mut HleProvenanceObserver>,
    ) -> Result<(), HleFallbackReason> {
        if !self.presentation_extensions && self.geometry_mode.requires_lle_fallback() {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        }
        let (Some(v0), Some(v1), Some(v2)) = (
            self.vertices[tri.0.index()],
            self.vertices[tri.1.index()],
            self.vertices[tri.2.index()],
        ) else {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        };
        let Some(vp) = self.viewport else {
            return Err(HleFallbackReason::UnconfiguredViewport);
        };

        for v in [v0, v1, v2] {
            if !v.clip.iter().all(|c| c.is_finite()) {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            }
        }

        let f3dex2 = self.ucode.uses_f3dex2_encoding();
        let prim_idx = observer.as_deref_mut().and_then(|obs| {
            obs.begin_primitive(
                [tri.0.index(), tri.1.index(), tri.2.index()],
                0,
                self.geometry_mode.cull_front(f3dex2),
                self.geometry_mode.cull_back(f3dex2),
                self.geometry_mode.shade(),
                self.geometry_mode.smooth_shading(f3dex2),
                self.geometry_mode.zbuffer(),
                self.texture.enabled,
                [
                    f32::from(self.texture.scale_s) / 65536.0,
                    f32::from(self.texture.scale_t) / 65536.0,
                ],
            )
        });

        // Hardware RSP triangle clip box uses `gSPClipRatio` (`FRUSTRATIO_1..=6`)
        // on X/Y and `[-w, +w]` on Z (Nintendo public *N64 Programming Manual*,
        // Ch. 11.4.3 "Clipping and Scissoring"). Note: `G_CULLDL` independently
        // uses `v.clip_code` against `[-w, +w]`.
        let box0 = self.clip_ratio.clip_box_outcode(v0.clip);
        let box1 = self.clip_ratio.clip_box_outcode(v1.clip);
        let box2 = self.clip_ratio.clip_box_outcode(v2.clip);

        // Trivial reject: all three vertices lie outside the same clip-box plane.
        if (box0 & box1 & box2) != 0 {
            if let (Some(obs), Some(idx)) = (observer, prim_idx) {
                obs.finish_primitive(idx, false, true);
            }
            return Ok(());
        }

        let flat_rgba = if self.geometry_mode.shade() && !self.geometry_mode.smooth_shading(f3dex2)
        {
            Some(v0.rgba)
        } else {
            None
        };

        // Fast path: all three vertices lie strictly inside the `ClipRatio` box
        // with positive `w`. Emit the whole unclipped triangle (trimmed only by
        // the RDP scissor), matching both hardware RSP and `fn64-render-reference`.
        if (box0 | box1 | box2) == 0 && v0.clip[3] > 1e-6 && v1.clip[3] > 1e-6 && v2.clip[3] > 1e-6
        {
            let before = rdp_words.len();
            let hp = self.emit_in_frustum_triangle(
                [v0, v1, v2],
                flat_rgba,
                texture_perspective,
                rdp_words,
                observer.is_some(),
            );
            let after = rdp_words.len();
            if let (Some(obs), Some(idx)) = (observer, prim_idx) {
                if after > before {
                    obs.record_primitive_emitted_range(idx, before, after, 0, hp);
                }
                obs.finish_primitive(idx, false, after == before);
            }
            return Ok(());
        }

        // Homogeneous 6-plane Sutherland-Hodgman clipping against the active
        // `ClipRatio` volume + near/far Z planes (stack-allocated `[ClipVertex; 10]`,
        // at most 3 + 6 = 9 vertices after 6 planes). Implements hardware RSP
        // clipping per public *N64 Programming Manual* Ch. 11.4.3 (unlike
        // `fn64-render-reference::gbi::geometry::TriangleAdmission::ClipNear`,
        // which drops near-plane triangles whole).
        const MAX_CLIP_VERTS: usize = 10;
        let zero_cv = ClipVertex {
            clip: [0.0; 4],
            s_texel_q5: 0.0,
            t_texel_q5: 0.0,
            rgba: [0.0; 4],
        };
        let mut poly = [zero_cv; MAX_CLIP_VERTS];
        poly[0] = ClipVertex::from_transformed(v0);
        poly[1] = ClipVertex::from_transformed(v1);
        poly[2] = ClipVertex::from_transformed(v2);
        let mut count = 3usize;
        let mut next = [zero_cv; MAX_CLIP_VERTS];

        for plane in ClipPlane::ALL {
            if count < 3 {
                if let (Some(obs), Some(idx)) = (observer, prim_idx) {
                    obs.finish_primitive(idx, true, true);
                }
                return Ok(());
            }
            let mut next_count = 0usize;
            for i in 0..count {
                let a = poly[i];
                let b = poly[(i + 1) % count];
                let da = plane.signed_distance(a.clip, self.clip_ratio);
                let db = plane.signed_distance(b.clip, self.clip_ratio);
                let a_in = da >= 0.0;
                let b_in = db >= 0.0;
                if a_in {
                    if next_count >= MAX_CLIP_VERTS {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    next[next_count] = a;
                    next_count += 1;
                }
                if a_in != b_in {
                    let denom = da - db;
                    if denom.abs() > 1e-12 {
                        let t = (da / denom).clamp(0.0, 1.0);
                        if next_count >= MAX_CLIP_VERTS {
                            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                                ucode: self.ucode,
                                opcode,
                            });
                        }
                        next[next_count] = ClipVertex::lerp(a, b, t);
                        next_count += 1;
                    }
                }
            }
            poly[..next_count].copy_from_slice(&next[..next_count]);
            count = next_count;
        }

        if count < 3 {
            if let (Some(obs), Some(idx)) = (observer, prim_idx) {
                obs.finish_primitive(idx, true, true);
            }
            return Ok(());
        }

        let mut projected = [v0; MAX_CLIP_VERTS];
        for i in 0..count {
            let Some(pv) = self.project_clipped_vertex(vp, poly[i], opcode)? else {
                if let (Some(obs), Some(idx)) = (observer, prim_idx) {
                    obs.finish_primitive(idx, true, true);
                }
                return Ok(());
            };
            projected[i] = pv;
        }
        let mut emitted_any = false;
        for (fan_idx, i) in (1..(count - 1)).enumerate() {
            let before = rdp_words.len();
            let hp = self.emit_in_frustum_triangle(
                [projected[0], projected[i], projected[i + 1]],
                flat_rgba,
                texture_perspective,
                rdp_words,
                observer.is_some(),
            );
            let after = rdp_words.len();
            if after > before {
                emitted_any = true;
                if let (Some(obs), Some(idx)) = (observer.as_deref_mut(), prim_idx) {
                    obs.record_primitive_emitted_range(idx, before, after, fan_idx as u16, hp);
                }
            }
        }
        if let (Some(obs), Some(idx)) = (observer, prim_idx) {
            obs.finish_primitive(idx, true, !emitted_any);
        }
        Ok(())
    }

    fn emit_in_frustum_triangle(
        &self,
        mut verts: [TransformedVertex; 3],
        flat_rgba: Option<[f32; 4]>,
        texture_perspective: bool,
        rdp_words: &mut Vec<u32>,
        capture_high_precision: bool,
    ) -> Option<[crate::targets::RasterVertex; 3]> {
        let [v0, v1, v2] = verts;
        // Screen-space signed area (y grows downward on N64 framebuffer).
        let area = (v1.screen_x - v0.screen_x) * (v2.screen_y - v0.screen_y)
            - (v2.screen_x - v0.screen_x) * (v1.screen_y - v0.screen_y);
        let f3dex2 = self.ucode.uses_f3dex2_encoding();
        let cull_front = self.geometry_mode.cull_front(f3dex2);
        let cull_back = self.geometry_mode.cull_back(f3dex2);
        if area == 0.0 {
            return None;
        }
        if cull_front && cull_back {
            return None;
        }
        // Standard N64 CCW front-face in Y-up NDC becomes negative area in Y-down screen space.
        let is_front = area < 0.0;
        if (is_front && cull_front) || (!is_front && cull_back) {
            return None;
        }

        let shaded = self.geometry_mode.shade();
        let textured = self.texture.enabled;
        let depth = self.geometry_mode.zbuffer();

        // Quantize vertex screen Y to N64 11.2 quarter-pixel grid.
        let quant_y = |y: f32| -> i16 { (y * 4.0).floor().clamp(-2048.0, 2047.0) as i16 };
        if let Some(flat) = flat_rgba {
            verts[0].rgba = flat;
            verts[1].rgba = flat;
            verts[2].rgba = flat;
        }
        let unquantized_verts = verts;
        // Sort by unquantized Y ascending: vh (top), vm (mid), vl (bottom).
        verts.sort_by(|a, b| a.screen_y.total_cmp(&b.screen_y));
        let [vh, vm, vl] = verts;

        let yh = quant_y(vh.screen_y);
        let ym = quant_y(vm.screen_y);
        let yl = quant_y(vl.screen_y);
        if yl <= yh {
            return None;
        }

        // Unquantized edge slopes (matching hardware RSP setup).
        let dy_hl = vl.screen_y - vh.screen_y;
        if dy_hl <= 1e-6 {
            return None;
        }
        let dy_hm = vm.screen_y - vh.screen_y;
        let dy_ml = vl.screen_y - vm.screen_y;

        let dxhdy_f = (vl.screen_x - vh.screen_x) / dy_hl;
        let dxmdy_f = if dy_hm > 1e-6 {
            (vm.screen_x - vh.screen_x) / dy_hm
        } else {
            0.0
        };
        let dxldy_f = if dy_ml > 1e-6 {
            (vl.screen_x - vm.screen_x) / dy_ml
        } else {
            0.0
        };

        // Wire bit 23 is `lft` (left-major): true when the major edge (vh->vl)
        // walks the triangle's LEFT side (`x_major_at_ym < vm.screen_x`),
        // matching `raw_dpc::triangle_span::left_major`.
        let x_major_at_ym = vh.screen_x + dxhdy_f * dy_hm;
        let left_major = x_major_at_ym < vm.screen_x;

        // `raw_dpc::triangle_span::row_span` evaluates XH and XM from the
        // whole scanline `yh & !3`, and XL from `ym`. Adjust edge and plane
        // origins from unquantized `vh`/`vm` to those exact wire origins.
        let high_origin_y = f32::from(yh & !3) / 4.0;
        let mid_origin_y = f32::from(ym) / 4.0;
        let dy_high_origin = high_origin_y - vh.screen_y;
        let dy_mid_origin = mid_origin_y - vm.screen_y;

        let to_q16 = |val: f32| -> i32 {
            (val * 65536.0)
                .round()
                .clamp(i32::MIN as f32, i32::MAX as f32) as i32
        };

        let xh = to_q16(vh.screen_x + dxhdy_f * dy_high_origin);
        let xm = to_q16(vh.screen_x + dxmdy_f * dy_high_origin);
        let xl = to_q16(vm.screen_x + dxldy_f * dy_mid_origin);
        let dxhdy = to_q16(dxhdy_f);
        let dxmdy = to_q16(dxmdy_f);
        let dxldy = to_q16(dxldy_f);

        let rdp_op: u32 = 0x08
            | if shaded { 0x04 } else { 0 }
            | if textured { 0x02 } else { 0 }
            | if depth { 0x01 } else { 0 };
        let w0 = (rdp_op << 24)
            | (if left_major { 1u32 << 23 } else { 0 })
            | (u32::from(self.texture.max_level & 0x7) << 19)
            | (u32::from(self.texture.tile.get() & 0x7) << 16)
            | u32::from(yl as u16);
        let w1 = (u32::from(ym as u16) << 16) | u32::from(yh as u16);

        rdp_words.push(w0);
        rdp_words.push(w1);
        rdp_words.push(xl as u32);
        rdp_words.push(dxldy as u32);
        rdp_words.push(xh as u32);
        rdp_words.push(dxhdy as u32);
        rdp_words.push(xm as u32);
        rdp_words.push(dxmdy as u32);

        // Linear plane gradient helper over sorted (vh, vm, vl), with base
        // evaluated along the major edge at `high_origin_y` (`yh & !3`).
        let denom = (vm.screen_x - vh.screen_x) * (vl.screen_y - vh.screen_y)
            - (vl.screen_x - vh.screen_x) * (vm.screen_y - vh.screen_y);
        let plane_grads = |a_h: f32, a_m: f32, a_l: f32| -> (i32, i32, i32, i32) {
            if denom.abs() < 1e-6 {
                return (to_q16(a_h), 0, 0, 0);
            }
            let dadx = ((a_m - a_h) * (vl.screen_y - vh.screen_y)
                - (a_l - a_h) * (vm.screen_y - vh.screen_y))
                / denom;
            let dady = ((vm.screen_x - vh.screen_x) * (a_l - a_h)
                - (vl.screen_x - vh.screen_x) * (a_m - a_h))
                / denom;
            let dade = dady + dadx * dxhdy_f;
            let a_origin = a_h + dade * dy_high_origin;
            (to_q16(a_origin), to_q16(dadx), to_q16(dade), to_q16(dady))
        };

        if shaded {
            let r = plane_grads(vh.rgba[0], vm.rgba[0], vl.rgba[0]);
            let g = plane_grads(vh.rgba[1], vm.rgba[1], vl.rgba[1]);
            let b = plane_grads(vh.rgba[2], vm.rgba[2], vl.rgba[2]);
            let a = plane_grads(vh.rgba[3], vm.rgba[3], vl.rgba[3]);
            push_coefficient_block(rdp_words, [r, g, b, a]);
        }

        if textured {
            let scale_s = f32::from(self.texture.scale_s) / 65536.0;
            let scale_t = f32::from(self.texture.scale_t) / 65536.0;
            // GBI Vtx s,t are S10.5 texels; multiply by G_TEXTURE scale.
            let tex_st = |v: TransformedVertex| -> (f32, f32, f32) {
                let s_texels = v.s_texel_q5 * scale_s / 32.0;
                let t_texels = v.t_texel_q5 * scale_t / 32.0;
                if texture_perspective {
                    // Normalize inv_w relative to max inv_w so W stays in [0, 32767].
                    let max_inv_w = vh.inv_w.max(vm.inv_w).max(vl.inv_w).max(1e-9);
                    let w_norm = (v.inv_w / max_inv_w) * 32767.0;
                    let s_rdp = s_texels * 32.0 * (v.inv_w / max_inv_w);
                    let t_rdp = t_texels * 32.0 * (v.inv_w / max_inv_w);
                    (s_rdp, t_rdp, w_norm)
                } else {
                    (s_texels * 32.0, t_texels * 32.0, 32767.0)
                }
            };
            let (sh, th, wh) = tex_st(vh);
            let (sm, tm, wm) = tex_st(vm);
            let (sl, tl, wl) = tex_st(vl);
            let s = plane_grads(sh, sm, sl);
            let t = plane_grads(th, tm, tl);
            let w = plane_grads(wh, wm, wl);
            push_coefficient_block(rdp_words, [s, t, w, (0, 0, 0, 0)]);
        }

        if depth {
            let (z_base, dzdx, dzde, dzdy) = plane_grads(
                vh.screen_z.clamp(0.0, 32767.0),
                vm.screen_z.clamp(0.0, 32767.0),
                vl.screen_z.clamp(0.0, 32767.0),
            );
            rdp_words.push(z_base as u32);
            rdp_words.push(dzdx as u32);
            rdp_words.push(dzde as u32);
            rdp_words.push(dzdy as u32);
        }

        if !capture_high_precision {
            return None;
        }
        // Build presentation-only high-precision float vertices + 32-bit Z
        // directly from the unquantized `TransformedVertex`es without altering
        // any emitted guest RDP fixed-point words above.
        let scale_s = f32::from(self.texture.scale_s) / 65536.0;
        let scale_t = f32::from(self.texture.scale_t) / 65536.0;
        let mut projective = textured
            && texture_perspective
            && unquantized_verts
                .iter()
                .all(|v| v.inv_w.is_finite() && v.inv_w > 0.0);
        let w_min = if projective {
            let min_w = unquantized_verts
                .iter()
                .map(|v| 1.0 / v.inv_w)
                .fold(f32::INFINITY, f32::min);
            if !min_w.is_finite()
                || min_w <= 0.0
                || unquantized_verts.iter().any(|v| {
                    let w_abs = 1.0 / v.inv_w;
                    let w_norm = w_abs / min_w;
                    let inv = 1.0 / w_norm;
                    !w_norm.is_finite() || !inv.is_finite() || inv <= 1.0e-30
                })
            {
                projective = false;
                1.0
            } else {
                min_w
            }
        } else {
            1.0
        };
        let mut out = [crate::targets::RasterVertex {
            position: [0.0; 4],
            uv: [0.0; 2],
            color: [0.0; 4],
        }; 3];
        for (dst, v) in out.iter_mut().zip(unquantized_verts) {
            let z = if depth {
                v.screen_z.clamp(0.0, 32767.0) / 32768.0
            } else {
                0.0
            };
            let w_norm = if projective {
                (1.0 / v.inv_w) / w_min
            } else {
                1.0
            };
            let uv = if textured {
                [v.s_texel_q5 * scale_s, v.t_texel_q5 * scale_t]
            } else {
                [0.0, 0.0]
            };
            let color = if shaded {
                [
                    v.rgba[0] / 255.0,
                    v.rgba[1] / 255.0,
                    v.rgba[2] / 255.0,
                    v.rgba[3] / 255.0,
                ]
            } else {
                [0.0; 4]
            };
            *dst = crate::targets::RasterVertex {
                position: [v.screen_x, v.screen_y, z, w_norm],
                uv,
                color,
            };
            if dst
                .position
                .iter()
                .chain(&dst.uv)
                .chain(&dst.color)
                .any(|val| !val.is_finite())
            {
                return None;
            }
        }
        Some(out)
    }
}

/// Packs 4 `(base, dx, de, dy)` Q16.16 planes into the canonical 16-`u32`
/// (8 × 64-bit word) N64 RDP shade/texture coefficient block layout.
fn push_coefficient_block(rdp_words: &mut Vec<u32>, planes: [(i32, i32, i32, i32); 4]) {
    let pack_int = |a: i32, b: i32| -> u32 {
        (((a >> 16) as u16 as u32) << 16) | u32::from((b >> 16) as u16)
    };
    let pack_frac =
        |a: i32, b: i32| -> u32 { ((u32::from(a as u16)) << 16) | u32::from(b as u16) };

    // Integer base (words 0..2), Integer dx (words 2..4)
    rdp_words.push(pack_int(planes[0].0, planes[1].0));
    rdp_words.push(pack_int(planes[2].0, planes[3].0));
    rdp_words.push(pack_int(planes[0].1, planes[1].1));
    rdp_words.push(pack_int(planes[2].1, planes[3].1));
    // Fraction base (words 4..6), Fraction dx (words 6..8)
    rdp_words.push(pack_frac(planes[0].0, planes[1].0));
    rdp_words.push(pack_frac(planes[2].0, planes[3].0));
    rdp_words.push(pack_frac(planes[0].1, planes[1].1));
    rdp_words.push(pack_frac(planes[2].1, planes[3].1));
    // Integer de (words 8..10), Integer dy (words 10..12)
    rdp_words.push(pack_int(planes[0].2, planes[1].2));
    rdp_words.push(pack_int(planes[2].2, planes[3].2));
    rdp_words.push(pack_int(planes[0].3, planes[1].3));
    rdp_words.push(pack_int(planes[2].3, planes[3].3));
    // Fraction de (words 12..14), Fraction dy (words 14..16)
    rdp_words.push(pack_frac(planes[0].2, planes[1].2));
    rdp_words.push(pack_frac(planes[2].2, planes[3].2));
    rdp_words.push(pack_frac(planes[0].3, planes[1].3));
    rdp_words.push(pack_frac(planes[2].3, planes[3].3));
}

#[cfg(test)]
mod texgen_tests {
    use super::*;

    #[test]
    fn generate_texcoords_matches_reference_regular_and_linear_endpoints() {
        let lighting = LightingState::default();
        let identity = Mat4::identity();
        let to_texels = |raw_q5: f32, tex_scale_u16: u16| -> f32 {
            let scale = f32::from(tex_scale_u16) / 65536.0;
            raw_q5 * scale / 32.0
        };
        let scale_32px: u16 = 31 << 6;

        // Regular G_TEXTURE_GEN: dot in [-1, 0, +1] -> [0, 16384, 32768] pre-scale,
        // mapping with scale = 31 << 6 to [0.0, 15.5, 31.0] texels.
        let (s_neg, t_zero) = lighting.generate_texcoords(identity, [-127, 0, 0], false);
        assert!((s_neg - 0.0).abs() < 1e-3, "s_neg={s_neg}");
        assert!((t_zero - 16384.0).abs() < 1e-3, "t_zero={t_zero}");
        assert!((to_texels(s_neg, scale_32px) - 0.0).abs() < 1e-4);
        assert!((to_texels(t_zero, scale_32px) - 15.5).abs() < 1e-4);

        let (s_pos, t_zero2) = lighting.generate_texcoords(identity, [127, 0, 0], false);
        assert!((s_pos - 32768.0).abs() < 1e-3, "s_pos={s_pos}");
        assert!((t_zero2 - 16384.0).abs() < 1e-3, "t_zero2={t_zero2}");
        assert!((to_texels(s_pos, scale_32px) - 31.0).abs() < 1e-4);

        let (s_zero, t_pos) = lighting.generate_texcoords(identity, [0, 127, 0], false);
        assert!((s_zero - 16384.0).abs() < 1e-3, "s_zero={s_zero}");
        assert!((t_pos - 32768.0).abs() < 1e-3, "t_pos={t_pos}");
        assert!((to_texels(t_pos, scale_32px) - 31.0).abs() < 1e-4);

        // Linear G_TEXTURE_GEN_LINEAR: acos(dot)/pi * 32768 ->
        // dot=+1 -> 0, dot=0 -> 16384, dot=-1 -> 32768 (31.0 texels at scale 31<<6).
        let (ls_pos, lt_zero) = lighting.generate_texcoords(identity, [127, 0, 0], true);
        assert!((ls_pos - 0.0).abs() < 1e-2, "ls_pos={ls_pos}");
        assert!((lt_zero - 16384.0).abs() < 1e-2, "lt_zero={lt_zero}");
        assert!((to_texels(ls_pos, scale_32px) - 0.0).abs() < 1e-3);
        assert!((to_texels(lt_zero, scale_32px) - 15.5).abs() < 1e-3);

        let (ls_neg, lt_zero2) = lighting.generate_texcoords(identity, [-127, 0, 0], true);
        assert!((ls_neg - 32768.0).abs() < 1e-2, "ls_neg={ls_neg}");
        assert!((lt_zero2 - 16384.0).abs() < 1e-2, "lt_zero2={lt_zero2}");
        assert!((to_texels(ls_neg, scale_32px) - 31.0).abs() < 1e-3);

        let (ls_zero, lt_neg) = lighting.generate_texcoords(identity, [0, -127, 0], true);
        assert!((ls_zero - 16384.0).abs() < 1e-2, "ls_zero={ls_zero}");
        assert!((lt_neg - 32768.0).abs() < 1e-2, "lt_neg={lt_neg}");
        assert!((to_texels(lt_neg, scale_32px) - 31.0).abs() < 1e-3);
    }
}
