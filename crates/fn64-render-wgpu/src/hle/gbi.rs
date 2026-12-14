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
//! - Any unsupported feature (lighting, texgen, fog, frustum/near-plane
//!   clipping, unknown `G_MOVEMEM` target, out-of-bounds vertex/matrix read)
//!   returns `Err(HleFallbackReason::..)` so the task falls back atomically to
//!   cached-IMEM LLE.

use fn64_render_ir::PhysicalAddress;
use fn64_runtime::{RdramAddr, RdramView};

use crate::tmem::TileIndex;

use super::{HleFallbackReason, KnownGraphicsUcode, SegmentTable, SegmentedAddress};

/// Standard N64 RSP modelview matrix stack depth.
const MAX_MODELVIEW_STACK_DEPTH: usize = 10;
/// Maximum vertex cache slots (`F3DEX`/`F3DEX2` = 32; `Fast3D` = 16).
const MAX_VERTEX_SLOTS: usize = 32;

/// Validated GBI vertex cache slot index (`0..16` for Fast3D, `0..32` for F3DEX/F3DEX2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct GbiVertexSlot(u8);

impl GbiVertexSlot {
    pub(crate) const fn try_new(ucode: KnownGraphicsUcode, raw: u8) -> Option<Self> {
        let limit = match ucode {
            KnownGraphicsUcode::Fast3D => 16,
            KnownGraphicsUcode::F3dEx | KnownGraphicsUcode::F3dEx2 => 32,
            KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2 => return None,
        };
        if raw < limit {
            Some(Self(raw))
        } else {
            None
        }
    }

    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Typed triple of vertex slots forming one GBI triangle (`G_TRI1` / `G_TRI2`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TriangleVertexTriple(
    pub(crate) GbiVertexSlot,
    pub(crate) GbiVertexSlot,
    pub(crate) GbiVertexSlot,
);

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

    /// Reads an N64 fixed-point 16.16 `Mtx` (64 bytes) via swizzled `RdramView`.
    pub(crate) fn read_from_rdram(rdram: &[u8], addr: PhysicalAddress) -> Option<Self> {
        let start = addr.get() as usize;
        if !start.is_multiple_of(2) || start.checked_add(64)? > rdram.len() {
            return None;
        }
        let view = RdramView::from_storage(rdram);
        let mut m = [[0.0f32; 4]; 4];
        for (r, row) in m.iter_mut().enumerate() {
            for (c, cell) in row.iter_mut().enumerate() {
                let elem = (r * 4 + c) as u32;
                let int_part =
                    view.read_u16(RdramAddr::from_offset(addr.get() + elem * 2)) as i16 as i32;
                let frac_part =
                    view.read_u16(RdramAddr::from_offset(addr.get() + 32 + elem * 2)) as i32;
                *cell = ((int_part << 16) | frac_part) as f32 / 65536.0;
            }
        }
        Some(Self(m))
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

    pub(crate) fn apply(
        &mut self,
        target: MatrixStackTarget,
        load_mode: MatrixLoadMode,
        push_policy: MatrixPushPolicy,
        mtx: Mat4,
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
                        if self.modelview.len() >= MAX_MODELVIEW_STACK_DEPTH {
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
        let start = addr.get() as usize;
        if !start.is_multiple_of(2) || start.checked_add(16)? > rdram.len() {
            return None;
        }
        let view = RdramView::from_storage(rdram);
        let half = |off: u32| view.read_u16(RdramAddr::from_offset(addr.get() + off)) as i16 as f32;
        Some(Self {
            sx: half(0) / 4.0,
            sy: half(2) / 4.0,
            // Z scale/trans are already in G_MAXZ/2 units (0..=511), not quarter-pixels;
            // RSP shifts left by 5 (* 32) to produce 15-bit RDP Z in [0, 32767].
            sz: half(4),
            tx: half(8) / 4.0,
            ty: half(10) / 4.0,
            tz: half(12),
        })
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

    pub(crate) const fn requires_lle_fallback(self) -> bool {
        (self.0 & (Self::LIGHTING | Self::FOG | Self::TEXTURE_GEN | Self::TEXTURE_GEN_LINEAR)) != 0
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
    screen_x: f32,
    screen_y: f32,
    screen_z: f32,
    inv_w: f32,
    s_raw: i16,
    t_raw: i16,
    rgba: [f32; 4],
}

/// Pure GBI 3D geometry state for one admitted HLE task.
#[derive(Clone, Debug)]
pub(crate) struct GbiGeometryState {
    ucode: KnownGraphicsUcode,
    matrices: MatrixStack,
    viewport: Option<ViewportTransform>,
    geometry_mode: GeometryModeFlags,
    texture: TextureScaleState,
    vertices: [Option<TransformedVertex>; MAX_VERTEX_SLOTS],
}

impl GbiGeometryState {
    pub(crate) fn new(ucode: KnownGraphicsUcode) -> Self {
        Self {
            ucode,
            matrices: MatrixStack::default(),
            viewport: None,
            geometry_mode: GeometryModeFlags::default(),
            texture: TextureScaleState::default(),
            vertices: [None; MAX_VERTEX_SLOTS],
        }
    }

    pub(crate) fn handle_command(
        &mut self,
        opcode: u8,
        w0: u32,
        w1: u32,
        rdram: &[u8],
        segments: &SegmentTable,
        texture_perspective: bool,
        rdp_words: &mut Vec<u32>,
    ) -> Result<bool, HleFallbackReason> {
        let f3dex2 = self.ucode.uses_f3dex2_encoding();
        if matches!(
            self.ucode,
            KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2
        ) {
            return Ok(false);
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
                    self.load_vertices(v0, count, w1, rdram, segments, opcode)?;
                    Ok(true)
                }
                // G_TRI1 (F3DEX2 0x05)
                0x05 => {
                    let tri = self.decode_tri_indices_div2(w0, opcode)?;
                    self.emit_triangle(tri, texture_perspective, rdp_words, opcode)?;
                    Ok(true)
                }
                // G_TRI2 (F3DEX2 0x06)
                0x06 => {
                    let tri1 = self.decode_tri_indices_div2(w0, opcode)?;
                    let tri2 = self.decode_tri_indices_div2(w1, opcode)?;
                    self.emit_triangle(tri1, texture_perspective, rdp_words, opcode)?;
                    self.emit_triangle(tri2, texture_perspective, rdp_words, opcode)?;
                    Ok(true)
                }
                // G_TEXTURE (F3DEX2 0xd7)
                0xd7 => {
                    self.apply_texture(w0, w1);
                    Ok(true)
                }
                // G_POPMTX (F3DEX2 0xd8)
                0xd8 => {
                    if w1 % 64 != 0 {
                        return Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        });
                    }
                    self.matrices
                        .pop_modelview(w1 / 64, self.ucode, opcode)?;
                    Ok(true)
                }
                // G_GEOMETRYMODE (F3DEX2 0xd9)
                0xd9 => {
                    self.geometry_mode
                        .update_f3dex2(w0 & 0x00ff_ffff, w1);
                    Ok(true)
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
                    let Some(mtx) = Mat4::read_from_rdram(rdram, addr) else {
                        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                    };
                    self.matrices.apply(target, load, push, mtx)?;
                    Ok(true)
                }
                // G_MOVEMEM (F3DEX2 0xdc): G_MV_VIEWPORT = 0x08, offset = 0
                0xdc => {
                    let idx = (w0 & 0xff) as u8;
                    let offset = ((w0 >> 8) & 0xff) * 8;
                    if idx == 0x08 && offset == 0 {
                        let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        let Some(vp) = ViewportTransform::read_from_rdram(rdram, addr) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        self.viewport = Some(vp);
                        Ok(true)
                    } else {
                        Err(HleFallbackReason::UnsupportedGbiOpcode {
                            ucode: self.ucode,
                            opcode,
                        })
                    }
                }
                _ => Ok(false),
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
                    let Some(mtx) = Mat4::read_from_rdram(rdram, addr) else {
                        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                    };
                    self.matrices.apply(target, load, push, mtx)?;
                    Ok(true)
                }
                // G_MOVEMEM (0x03): G_MV_VIEWPORT = 0x80
                0x03 => {
                    let idx = ((w0 >> 16) & 0xff) as u8;
                    if idx == 0x80 {
                        let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        let Some(vp) = ViewportTransform::read_from_rdram(rdram, addr) else {
                            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                        };
                        self.viewport = Some(vp);
                        Ok(true)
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
                    self.load_vertices(v0, count, w1, rdram, segments, opcode)?;
                    Ok(true)
                }
                // G_TRI2 (F3DEX 0xb1)
                0xb1 if self.ucode == KnownGraphicsUcode::F3dEx => {
                    let tri1 = self.decode_tri_indices_div2(w0, opcode)?;
                    let tri2 = self.decode_tri_indices_div2(w1, opcode)?;
                    self.emit_triangle(tri1, texture_perspective, rdp_words, opcode)?;
                    self.emit_triangle(tri2, texture_perspective, rdp_words, opcode)?;
                    Ok(true)
                }
                // G_CLEARGEOMETRYMODE (0xb6)
                0xb6 => {
                    self.geometry_mode.clear(w1);
                    Ok(true)
                }
                // G_SETGEOMETRYMODE (0xb7)
                0xb7 => {
                    self.geometry_mode.set(w1);
                    Ok(true)
                }
                // G_TEXTURE (0xbb)
                0xbb => {
                    self.apply_texture(w0, w1);
                    Ok(true)
                }
                // G_POPMTX (0xbd)
                0xbd => {
                    self.matrices.pop_modelview(1, self.ucode, opcode)?;
                    Ok(true)
                }
                // G_TRI1 (0xbf)
                0xbf => {
                    let tri = match self.ucode {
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
                                GbiVertexSlot::try_new(self.ucode, a / 10),
                                GbiVertexSlot::try_new(self.ucode, b / 10),
                                GbiVertexSlot::try_new(self.ucode, c / 10),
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
                    self.emit_triangle(tri, texture_perspective, rdp_words, opcode)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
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
            GbiVertexSlot::try_new(self.ucode, a >> 1),
            GbiVertexSlot::try_new(self.ucode, b >> 1),
            GbiVertexSlot::try_new(self.ucode, c >> 1),
        ) else {
            return Err(HleFallbackReason::UnsupportedGbiOpcode {
                ucode: self.ucode,
                opcode,
            });
        };
        Ok(TriangleVertexTriple(va, vb, vc))
    }

    fn load_vertices(
        &mut self,
        v0: usize,
        count: usize,
        seg_addr: u32,
        rdram: &[u8],
        segments: &SegmentTable,
        opcode: u8,
    ) -> Result<(), HleFallbackReason> {
        if self.geometry_mode.requires_lle_fallback() {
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
        if GbiVertexSlot::try_new(self.ucode, last_slot).is_none() {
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

        for i in 0..count {
            let off = base_addr.get() + (i as u32) * 16;
            let x = view.read_u16(RdramAddr::from_offset(off)) as i16 as f32;
            let y = view.read_u16(RdramAddr::from_offset(off + 2)) as i16 as f32;
            let z = view.read_u16(RdramAddr::from_offset(off + 4)) as i16 as f32;
            let s_raw = view.read_u16(RdramAddr::from_offset(off + 8)) as i16;
            let t_raw = view.read_u16(RdramAddr::from_offset(off + 10)) as i16;
            let r = view.read_u8(RdramAddr::from_offset(off + 12)) as f32;
            let g = view.read_u8(RdramAddr::from_offset(off + 13)) as f32;
            let b = view.read_u8(RdramAddr::from_offset(off + 14)) as f32;
            let a = view.read_u8(RdramAddr::from_offset(off + 15)) as f32;

            let clip = mvp.transform_point(x, y, z);
            let inv_w = if clip[3].abs() > 1e-12 {
                1.0 / clip[3]
            } else {
                0.0
            };
            let ndc_x = clip[0] * inv_w;
            let ndc_y = clip[1] * inv_w;
            let ndc_z = clip[2] * inv_w;
            let screen_x = vp.tx + ndc_x * vp.sx;
            let screen_y = vp.ty - ndc_y * vp.sy;
            let screen_z = (vp.tz + ndc_z * vp.sz) * 32.0;

            self.vertices[v0 + i] = Some(TransformedVertex {
                clip,
                screen_x,
                screen_y,
                screen_z,
                inv_w,
                s_raw,
                t_raw,
                rgba: [r, g, b, a],
            });
        }
        Ok(())
    }

    fn emit_triangle(
        &self,
        tri: TriangleVertexTriple,
        texture_perspective: bool,
        rdp_words: &mut Vec<u32>,
        opcode: u8,
    ) -> Result<(), HleFallbackReason> {
        if self.geometry_mode.requires_lle_fallback() {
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

        // Decline cleanly to LLE if any vertex requires frustum/near-plane
        // clipping (w <= 0 or outside [-w, w]).
        for v in [v0, v1, v2] {
            let w = v.clip[3];
            if !w.is_finite()
                || w <= 0.0
                || v.clip[0].abs() > w
                || v.clip[1].abs() > w
                || v.clip[2] < -w
                || v.clip[2] > w
            {
                return Err(HleFallbackReason::UnsupportedGbiOpcode {
                    ucode: self.ucode,
                    opcode,
                });
            }
        }

        // Screen-space signed area (y grows downward on N64 framebuffer).
        let area = (v1.screen_x - v0.screen_x) * (v2.screen_y - v0.screen_y)
            - (v2.screen_x - v0.screen_x) * (v1.screen_y - v0.screen_y);
        let f3dex2 = self.ucode.uses_f3dex2_encoding();
        let cull_front = self.geometry_mode.cull_front(f3dex2);
        let cull_back = self.geometry_mode.cull_back(f3dex2);
        if area == 0.0 {
            return Ok(());
        }
        if cull_front && cull_back {
            return Ok(());
        }
        // Standard N64 CCW front-face in Y-up NDC becomes negative area in Y-down screen space.
        let is_front = area < 0.0;
        if (is_front && cull_front) || (!is_front && cull_back) {
            return Ok(());
        }

        let shaded = self.geometry_mode.shade();
        let smooth = self.geometry_mode.smooth_shading(f3dex2);
        let textured = self.texture.enabled;
        let depth = self.geometry_mode.zbuffer();

        // Quantize vertex screen Y to N64 11.2 quarter-pixel grid.
        let quant_y = |y: f32| -> i16 { (y * 4.0).floor().clamp(-2048.0, 2047.0) as i16 };
        let mut verts = [v0, v1, v2];
        if !smooth && shaded {
            let flat_rgba = v0.rgba;
            verts[1].rgba = flat_rgba;
            verts[2].rgba = flat_rgba;
        }
        // Sort by unquantized Y ascending: vh (top), vm (mid), vl (bottom).
        verts.sort_by(|a, b| a.screen_y.total_cmp(&b.screen_y));
        let [vh, vm, vl] = verts;

        let yh = quant_y(vh.screen_y);
        let ym = quant_y(vm.screen_y);
        let yl = quant_y(vl.screen_y);
        if yl <= yh {
            return Ok(());
        }

        // Unquantized edge slopes (matching hardware RSP setup).
        let dy_hl = vl.screen_y - vh.screen_y;
        if dy_hl <= 1e-6 {
            return Ok(());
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
                let s_texels = f32::from(v.s_raw) * scale_s / 32.0;
                let t_texels = f32::from(v.t_raw) * scale_t / 32.0;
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

        Ok(())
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
