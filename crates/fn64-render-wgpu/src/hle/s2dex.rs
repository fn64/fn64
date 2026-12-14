//! Strongly-typed pure `S2DEX` / `S2DEX2` sprite & background lowerer.
//!
//! Provenance: `uObjBg_t`, `uObjSprite_t`, `uObjTxtr_t` layouts, `G_BG_COPY`,
//! `G_OBJ_RECTANGLE`, `G_OBJ_LOADTXTR`, `G_OBJ_LDTX_RECT`, and
//! `G_OBJ_RENDERMODE` wire opcodes come from Nintendo's public `gs2dex.h` and
//! Programming Manual Chapter 25 ("S2DEX Microcode").
//!
//! Clean-room & atomicity invariants:
//! - Pure, read-only lowering into canonical raw RDP TMEM load + `TexRect`
//!   words (`0x24`, `0x26`, `0x30`, `0x32..=0x35`, `0x3d`).
//! - Any unsupported S2DEX feature (rotated `G_OBJ_SPRITE`, `G_BG_1CYC`
//!   scaling, wrapping Copy backgrounds, unsupported `G_OBJ_RENDERMODE` flags)
//!   declines cleanly with `Err(HleFallbackReason::UnsupportedGbiOpcode)` so
//!   the task falls back atomically to cached-IMEM LLE.

use fn64_render_ir::PhysicalAddress;
use fn64_runtime::{RdramAddr, RdramView};

use super::{HleFallbackReason, KnownGraphicsUcode, SegmentTable, SegmentedAddress};

const OBJ_BG_BYTES: usize = 40;
const OBJ_SPRITE_BYTES: usize = 24;
const OBJ_TXTR_BYTES: usize = 24;

const G_BGLT_LOADBLOCK: u16 = 0x0033;
const G_BGLT_LOADTILE: u16 = 0xfff4;
const G_BG_FLAG_FLIPS: u16 = 1;

const G_OBJLT_TXTRBLOCK: u32 = 0x0000_1033;
const G_OBJLT_TXTRTILE: u32 = 0x00fc_1034;
const G_OBJLT_TLUT: u32 = 0x0000_0030;

const G_OBJ_FLAG_FLIPS: u8 = 1 << 0;
const G_OBJ_FLAG_FLIPT: u8 = 1 << 4;

/// Validated `uObjTxtr_t` variant (`Block`, `Tile`, or `Tlut`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum S2dexObjTxtr {
    Block {
        image: PhysicalAddress,
        tmem: u16,
        tsize: u16,
        tline: u16,
    },
    Tile {
        image: PhysicalAddress,
        tmem: u16,
        twidth: u16,
        theight: u16,
    },
    Tlut {
        image: PhysicalAddress,
        phead: u16,
        pnum: u16,
    },
}

impl S2dexObjTxtr {
    pub(crate) fn read_from_rdram(
        rdram: &[u8],
        addr: PhysicalAddress,
        segments: &SegmentTable,
        ucode: KnownGraphicsUcode,
        opcode: u8,
    ) -> Result<Option<Self>, HleFallbackReason> {
        let start = addr.get() as usize;
        if !start.is_multiple_of(4) || start.checked_add(OBJ_TXTR_BYTES).is_none_or(|e| e > rdram.len()) {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: addr.get() });
        }
        let view = RdramView::from_storage(rdram);
        let word = |off: u32| view.read_u32(RdramAddr::from_offset(addr.get() + off));
        let half = |off: u32| view.read_u16(RdramAddr::from_offset(addr.get() + off));
        let raw_image = word(4);
        let Some(image) = segments.resolve(SegmentedAddress::from_wire(raw_image)) else {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: raw_image });
        };
        let sid = half(14);
        let flag = word(16);
        let mask = word(20);
        // Public S2DEX status-cache rule (`gs2dex.h` &
        // `fn64-render-reference/src/s2dex/object_ops.rs:1380`):
        // skip load iff `(status[sid / 4] & mask) == flag`.
        // - `mask == 0 && flag == 0`: always skips (status-independent no-op).
        // - `mask == 0 && flag != 0`: always loads (status-independent load).
        // - `mask != 0`: depends on persistent DMEM status -> decline cleanly.
        if !matches!(sid, 0 | 4 | 8 | 12) || mask != 0 {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        let parsed = match word(0) {
            G_OBJLT_TXTRBLOCK => Self::Block {
                image,
                tmem: half(8),
                tsize: half(10),
                tline: half(12),
            },
            G_OBJLT_TXTRTILE => Self::Tile {
                image,
                tmem: half(8),
                twidth: half(10),
                theight: half(12),
            },
            G_OBJLT_TLUT => {
                if half(12) != 0 {
                    return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
                }
                Self::Tlut {
                    image,
                    phead: half(8),
                    pnum: half(10),
                }
            }
            _ => return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode }),
        };
        if flag == 0 {
            return Ok(None);
        }
        Ok(Some(parsed))
    }

    pub(crate) fn emit_rdp_words(
        self,
        rdp_words: &mut Vec<u32>,
        ucode: KnownGraphicsUcode,
        opcode: u8,
    ) -> Result<(), HleFallbackReason> {
        match self {
            Self::Block {
                image,
                tmem,
                tsize,
                tline,
            } => {
                // Public gs2dex.h & fn64-render-reference/src/s2dex/object_ops.rs:1445:
                // `tsize` is 64-bit words minus 1; LoadBlock lrs = (tsize + 1) * 4 - 1.
                let high_s = (u32::from(tsize) + 1) * 4 - 1;
                if tmem >= 512 || high_s > 2047 {
                    return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
                }
                // SetTextureImage: fmt=RGBA(0), siz=16b(2), width=1 (encoded 0)
                rdp_words.push((0x3du32 << 24) | (2u32 << 19));
                rdp_words.push(image.get());
                // SetTile(tile=7): fmt=RGBA(0), siz=16b(2), line=0, tmem
                rdp_words.push((0x35u32 << 24) | (2u32 << 19) | u32::from(tmem & 0x1ff));
                rdp_words.push(7u32 << 24);
                // LoadSync
                rdp_words.push(0x26u32 << 24);
                rdp_words.push(0);
                // LoadBlock(tile=7, uls=0, ult=0, lrs=high_s, dxt=tline)
                rdp_words.push(0x33u32 << 24);
                rdp_words.push((7u32 << 24) | ((high_s & 0xfff) << 12) | u32::from(tline & 0xfff));
                Ok(())
            }
            Self::Tile {
                image,
                tmem,
                twidth,
                theight,
            } => {
                // Public gs2dex.h & fn64-render-reference/src/s2dex/object_ops.rs:1460:
                // `width_16 = twidth + 1`, `line = width_16 / 4`, `lrs = twidth * 4`, `lrt = theight`.
                let width_16 = u32::from(twidth) + 1;
                let line = width_16 / 4;
                let lrs = u32::from(twidth) * 4;
                if tmem >= 512 || line == 0 || line > 511 || width_16 > 1024 || lrs > 0xfff {
                    return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
                }
                // SetTextureImage: RGBA16, width = width_16 (encoded width_16 - 1 = twidth)
                rdp_words.push((0x3du32 << 24) | (2u32 << 19) | ((width_16 - 1) & 0xfff));
                rdp_words.push(image.get());
                // SetTile(tile=7): RGBA16, line, tmem
                rdp_words.push(
                    (0x35u32 << 24)
                        | (2u32 << 19)
                        | ((line & 0x1ff) << 9)
                        | u32::from(tmem & 0x1ff),
                );
                rdp_words.push(7u32 << 24);
                // LoadSync
                rdp_words.push(0x26u32 << 24);
                rdp_words.push(0);
                // LoadTile(tile=7, 0, 0, lrs=twidth*4, lrt=theight)
                rdp_words.push(0x34u32 << 24);
                rdp_words.push((7u32 << 24) | ((lrs & 0xfff) << 12) | u32::from(theight & 0xfff));
                Ok(())
            }
            Self::Tlut { image, phead, pnum } => {
                // Public gs2dex.h & fn64-render-reference/src/s2dex/object_ops.rs:1478:
                // `pnum` is entries minus 1, encoded at `<< 14` in LoadTlut w1.
                if phead < 256 || phead >= 512 || pnum > 255 {
                    return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
                }
                // SetTextureImage: RGBA16, width=1
                rdp_words.push((0x3du32 << 24) | (2u32 << 19));
                rdp_words.push(image.get());
                // SetTile(tile=7): RGBA16, tmem=phead
                rdp_words.push((0x35u32 << 24) | (2u32 << 19) | u32::from(phead & 0x1ff));
                rdp_words.push(7u32 << 24);
                // LoadSync
                rdp_words.push(0x26u32 << 24);
                rdp_words.push(0);
                // LoadTlut(tile=7, uls=0, ult=0, lrs=pnum<<2, lrt=0)
                rdp_words.push(0x30u32 << 24);
                rdp_words.push((7u32 << 24) | (u32::from(pnum) << 14));
                Ok(())
            }
        }
    }
}

/// Validated `uObjSprite_t` (24 bytes).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct S2dexObjSprite {
    pub(crate) obj_x: i16,
    pub(crate) scale_w: u16,
    pub(crate) image_w: u16,
    pub(crate) obj_y: i16,
    pub(crate) scale_h: u16,
    pub(crate) image_h: u16,
    pub(crate) image_stride: u16,
    pub(crate) image_adrs: u16,
    pub(crate) image_fmt: u8,
    pub(crate) image_siz: u8,
    pub(crate) image_pal: u8,
    pub(crate) image_flags: u8,
}

impl S2dexObjSprite {
    pub(crate) fn read_from_rdram(
        rdram: &[u8],
        addr: PhysicalAddress,
    ) -> Result<Self, HleFallbackReason> {
        let start = addr.get() as usize;
        if !start.is_multiple_of(2)
            || start.checked_add(OBJ_SPRITE_BYTES).is_none_or(|e| e > rdram.len())
        {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: addr.get() });
        }
        let view = RdramView::from_storage(rdram);
        let half = |off: u32| view.read_u16(RdramAddr::from_offset(addr.get() + off));
        let byte = |off: u32| view.read_u8(RdramAddr::from_offset(addr.get() + off));
        Ok(Self {
            obj_x: half(0) as i16,
            scale_w: half(2),
            image_w: half(4),
            obj_y: half(8) as i16,
            scale_h: half(10),
            image_h: half(12),
            image_stride: half(16),
            image_adrs: half(18),
            image_fmt: byte(20),
            image_siz: byte(21),
            image_pal: byte(22),
            image_flags: byte(23),
        })
    }

    pub(crate) fn emit_rdp_words(
        self,
        is_copy_cycle: bool,
        rdp_words: &mut Vec<u32>,
        ucode: KnownGraphicsUcode,
        opcode: u8,
    ) -> Result<(), HleFallbackReason> {
        if self.scale_w == 0
            || self.scale_h == 0
            || self.image_w == 0
            || self.image_h == 0
            || self.image_adrs >= 512
            || self.image_fmt > 4
            || self.image_siz > 3
            || (self.image_flags & !(G_OBJ_FLAG_FLIPS | G_OBJ_FLAG_FLIPT)) != 0
        {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        // Negative origin or sub-pixel coordinates decline cleanly to LLE.
        if self.obj_x < 0 || self.obj_y < 0 {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        let ulx_q = self.obj_x as u32;
        let uly_q = self.obj_y as u32;
        // image_w / image_h are U10.5 texels; scale_w / scale_h are U5.10 (1024 = 1.0x).
        // Screen span in quarter-pixels = (image_w / 32) * (1024 / scale_w) * 4 = image_w * 128 / scale_w.
        let width_q = (u64::from(self.image_w) * 128) / u64::from(self.scale_w);
        let height_q = (u64::from(self.image_h) * 128) / u64::from(self.scale_h);
        if width_q == 0 || height_q == 0 {
            return Ok(());
        }
        let lrx_q = ulx_q.saturating_add(width_q as u32);
        let lry_q = uly_q.saturating_add(height_q as u32);
        if lrx_q > 0xfff || lry_q > 0xfff {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        let (lrx_wire, lry_wire) = if is_copy_cycle {
            (lrx_q.saturating_sub(4), lry_q.saturating_sub(4))
        } else {
            (lrx_q, lry_q)
        };

        let flip_s = (self.image_flags & G_OBJ_FLAG_FLIPS) != 0;
        let flip_t = (self.image_flags & G_OBJ_FLAG_FLIPT) != 0;

        // S10.5 start coordinates and S5.10 gradients.
        let (s_start, dsdx) = if flip_s {
            let s = i32::from(self.image_w) - 32;
            let step = -(i32::from(self.scale_w) * if is_copy_cycle { 4 } else { 1 });
            (s, step)
        } else {
            let step = i32::from(self.scale_w) * if is_copy_cycle { 4 } else { 1 };
            (0, step)
        };
        let (t_start, dtdy) = if flip_t {
            let t = i32::from(self.image_h) - 32;
            (t, -i32::from(self.scale_h))
        } else {
            (0, i32::from(self.scale_h))
        };
        if s_start < i32::from(i16::MIN)
            || s_start > i32::from(i16::MAX)
            || t_start < i32::from(i16::MIN)
            || t_start > i32::from(i16::MAX)
            || dsdx < i32::from(i16::MIN)
            || dsdx > i32::from(i16::MAX)
            || dtdy < i32::from(i16::MIN)
            || dtdy > i32::from(i16::MAX)
        {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }

        // SetTile(tile=0): clamp S & T (standard S2DEX perimeter clamp).
        let set_tile_w0 = (0x35u32 << 24)
            | (u32::from(self.image_fmt & 0x7) << 21)
            | (u32::from(self.image_siz & 0x3) << 19)
            | (u32::from(self.image_stride & 0x1ff) << 9)
            | u32::from(self.image_adrs & 0x1ff);
        let set_tile_w1 = (u32::from(self.image_pal & 0xf) << 20)
            | (2u32 << 18) // clamp T
            | (2u32 << 8); // clamp S
        rdp_words.push(set_tile_w0);
        rdp_words.push(set_tile_w1);

        // SetTileSize(tile=0, 0, 0, (image_w/32 - 1)*4, (image_h/32 - 1)*4)
        let max_s_q = u32::from(self.image_w / 32).saturating_sub(1) * 4;
        let max_t_q = u32::from(self.image_h / 32).saturating_sub(1) * 4;
        rdp_words.push(0x32u32 << 24);
        rdp_words.push(((max_s_q & 0xfff) << 12) | (max_t_q & 0xfff));

        // TextureRectangle (0x24) on tile 0
        rdp_words.push((0x24u32 << 24) | ((lrx_wire & 0xfff) << 12) | (lry_wire & 0xfff));
        rdp_words.push(((ulx_q & 0xfff) << 12) | (uly_q & 0xfff));
        rdp_words.push((u32::from(s_start as i16 as u16) << 16) | u32::from(t_start as i16 as u16));
        rdp_words.push((u32::from(dsdx as i16 as u16) << 16) | u32::from(dtdy as i16 as u16));
        Ok(())
    }
}

/// Validated `uObjBg_t` (40 bytes) for `G_BG_COPY`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct S2dexBgCopyRect {
    pub(crate) image_x: u16,
    pub(crate) image_w: u16,
    pub(crate) frame_x: i16,
    pub(crate) frame_w: u16,
    pub(crate) image_y: u16,
    pub(crate) image_h: u16,
    pub(crate) frame_y: i16,
    pub(crate) frame_h: u16,
    pub(crate) image_ptr: PhysicalAddress,
    pub(crate) image_load: u16,
    pub(crate) image_fmt: u8,
    pub(crate) image_siz: u8,
    pub(crate) image_pal: u16,
    pub(crate) image_flip: u16,
}

impl S2dexBgCopyRect {
    pub(crate) fn read_from_rdram(
        rdram: &[u8],
        addr: PhysicalAddress,
        segments: &SegmentTable,
    ) -> Result<Self, HleFallbackReason> {
        let start = addr.get() as usize;
        if !start.is_multiple_of(4)
            || start.checked_add(OBJ_BG_BYTES).is_none_or(|e| e > rdram.len())
        {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: addr.get() });
        }
        let view = RdramView::from_storage(rdram);
        let word = |off: u32| view.read_u32(RdramAddr::from_offset(addr.get() + off));
        let half = |off: u32| view.read_u16(RdramAddr::from_offset(addr.get() + off));
        let byte = |off: u32| view.read_u8(RdramAddr::from_offset(addr.get() + off));
        let raw_ptr = word(16);
        let Some(image_ptr) = segments.resolve(SegmentedAddress::from_wire(raw_ptr)) else {
            return Err(HleFallbackReason::DisplayListOutOfBounds { pc: raw_ptr });
        };
        Ok(Self {
            image_x: half(0),
            image_w: half(2),
            frame_x: half(4) as i16,
            frame_w: half(6),
            image_y: half(8),
            image_h: half(10),
            frame_y: half(12) as i16,
            frame_h: half(14),
            image_ptr,
            image_load: half(20),
            image_fmt: byte(22),
            image_siz: byte(23),
            image_pal: half(24),
            image_flip: half(26),
        })
    }

    /// Lowers a non-wrapping `G_BG_COPY` background into tiled `LoadTile` +
    /// `TextureRectangle` strips. Wrapping or flipped backgrounds decline
    /// cleanly to LLE.
    pub(crate) fn emit_rdp_words(
        self,
        is_copy_cycle: bool,
        rdp_words: &mut Vec<u32>,
        ucode: KnownGraphicsUcode,
        opcode: u8,
    ) -> Result<(), HleFallbackReason> {
        // Only admit non-flipped, non-negative, non-wrapping whole-pixel rects
        // for RGBA16 / CI8 / IA16 / I8 in this HLE slice.
        if (self.image_flip & G_BG_FLAG_FLIPS) != 0
            || self.frame_x < 0
            || self.frame_y < 0
            || (self.frame_x & 0x3) != 0
            || (self.frame_y & 0x3) != 0
            || (self.frame_w & 0x3) != 0
            || (self.frame_h & 0x3) != 0
            || (self.image_x & 0x1f) != 0
            || (self.image_y & 0x1f) != 0
            || (self.image_w & 0x3) != 0
            || (self.image_h & 0x3) != 0
            || !matches!(self.image_load, G_BGLT_LOADBLOCK | G_BGLT_LOADTILE)
            || !matches!(self.image_siz, 1 | 2)
            || self.image_fmt > 4
            || self.image_pal > 7
        {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        let img_x = u32::from(self.image_x / 32);
        let img_y = u32::from(self.image_y / 32);
        let img_w = u32::from(self.image_w / 4);
        let img_h = u32::from(self.image_h / 4);
        let frm_x = (self.frame_x as u32) / 4;
        let frm_y = (self.frame_y as u32) / 4;
        let frm_w = u32::from(self.frame_w / 4);
        let frm_h = u32::from(self.frame_h / 4);
        if frm_w == 0 || frm_h == 0 {
            return Ok(());
        }
        if img_w == 0
            || img_h == 0
            || img_x + frm_w > img_w
            || img_y + frm_h > img_h
            || img_w > 1024
            || (frm_x + frm_w) * 4 > 0xfff
            || (frm_y + frm_h) * 4 > 0xfff
            || (img_x + frm_w) * 4 > 0xfff
            || (img_y + frm_h) * 4 > 0xfff
        {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }

        let bpp_bytes: u32 = if self.image_siz == 2 { 2 } else { 1 };
        let row_bytes = frm_w * bpp_bytes;
        let line_words = row_bytes.div_ceil(8);
        if line_words == 0 || line_words > 511 {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        // Leave top 2 KiB free for TLUT when CI8; otherwise use full 4 KiB TMEM.
        let tmem_budget_words: u32 = if self.image_fmt == 2 { 256 } else { 512 };
        let rows_per_strip = (tmem_budget_words / line_words).max(1);
        if rows_per_strip == 0 || line_words > tmem_budget_words {
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }

        // SetTextureImage once for the source image.
        rdp_words.push(
            (0x3du32 << 24)
                | (u32::from(self.image_fmt & 0x7) << 21)
                | (u32::from(self.image_siz & 0x3) << 19)
                | ((img_w - 1) & 0xfff),
        );
        rdp_words.push(self.image_ptr.get());

        // SetTile(tile=0): tmem=0, line=line_words, clamp S/T
        let set_tile_w0 = (0x35u32 << 24)
            | (u32::from(self.image_fmt & 0x7) << 21)
            | (u32::from(self.image_siz & 0x3) << 19)
            | ((line_words & 0x1ff) << 9);
        let set_tile_w1 = (u32::from(self.image_pal & 0xf) << 20) | (2u32 << 18) | (2u32 << 8);
        rdp_words.push(set_tile_w0);
        rdp_words.push(set_tile_w1);

        let mut row_off = 0u32;
        while row_off < frm_h {
            let strip_h = (frm_h - row_off).min(rows_per_strip);
            let uls_q = img_x * 4;
            let ult_q = (img_y + row_off) * 4;
            let lrs_q = (img_x + frm_w - 1) * 4;
            let lrt_q = (img_y + row_off + strip_h - 1) * 4;

            // LoadSync + LoadTile(tile=0)
            rdp_words.push(0x26u32 << 24);
            rdp_words.push(0);
            rdp_words.push((0x34u32 << 24) | ((uls_q & 0xfff) << 12) | (ult_q & 0xfff));
            rdp_words.push(((lrs_q & 0xfff) << 12) | (lrt_q & 0xfff));

            // TextureRectangle (0x24) for this strip
            let dst_ulx_q = frm_x * 4;
            let dst_uly_q = (frm_y + row_off) * 4;
            let dst_lrx_q = (frm_x + frm_w) * 4 - if is_copy_cycle { 4 } else { 0 };
            let dst_lry_q = (frm_y + row_off + strip_h) * 4 - if is_copy_cycle { 4 } else { 0 };
            let s_start = (img_x * 32) as i16;
            let t_start = ((img_y + row_off) * 32) as i16;
            let dsdx: i16 = if is_copy_cycle { 4096 } else { 1024 };
            let dtdy: i16 = 1024;

            rdp_words.push((0x24u32 << 24) | ((dst_lrx_q & 0xfff) << 12) | (dst_lry_q & 0xfff));
            rdp_words.push(((dst_ulx_q & 0xfff) << 12) | (dst_uly_q & 0xfff));
            rdp_words.push((u32::from(s_start as u16) << 16) | u32::from(t_start as u16));
            rdp_words.push((u32::from(dsdx as u16) << 16) | u32::from(dtdy as u16));

            row_off += strip_h;
        }
        Ok(())
    }
}

/// Pure S2DEX / S2DEX2 command state for one admitted HLE task.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct S2dexState {
    obj_render_mode: u32,
}

impl S2dexState {
    pub(crate) fn handle_command(
        &mut self,
        ucode: KnownGraphicsUcode,
        opcode: u8,
        w0: u32,
        w1: u32,
        rdram: &[u8],
        segments: &SegmentTable,
        is_copy_cycle: bool,
        rdp_words: &mut Vec<u32>,
    ) -> Result<bool, HleFallbackReason> {
        let is_s2dex2 = match ucode {
            KnownGraphicsUcode::S2dEx => false,
            KnownGraphicsUcode::S2dEx2 => true,
            _ => return Ok(false),
        };

        let op_bg_copy = if is_s2dex2 { 0x0a } else { 0x02 };
        let op_obj_rect = if is_s2dex2 { 0x01 } else { 0x03 };
        let op_obj_loadtxtr = if is_s2dex2 { 0x05 } else { 0xc1 };
        let op_obj_ldtx_rect = if is_s2dex2 { 0x07 } else { 0xc3 };
        let op_obj_rendermode = if is_s2dex2 { 0x0b } else { 0xb1 };

        // Public gs2dex.h & fn64-render-reference/src/s2dex/object_draw.rs exact
        // 24-bit w0 payload check (`BG_COPY`/`OBJ_RECTANGLE` = 0,
        // `OBJ_LOADTXTR` = 23, `OBJ_LDTX_RECT` = 47).
        let check_w0_payload = |expected: u32| -> Result<(), HleFallbackReason> {
            if (w0 & 0x00ff_ffff) != expected {
                return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
            }
            Ok(())
        };

        if opcode == op_obj_rendermode {
            check_w0_payload(0)?;
            // Only admit zero/default render mode flags (no shrink/widen/bilerp offset).
            if w1 != 0 {
                return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
            }
            self.obj_render_mode = w1;
            return Ok(true);
        }

        if opcode == op_bg_copy {
            check_w0_payload(0)?;
            let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
            };
            let bg = S2dexBgCopyRect::read_from_rdram(rdram, addr, segments)?;
            bg.emit_rdp_words(is_copy_cycle, rdp_words, ucode, opcode)?;
            return Ok(true);
        }

        if opcode == op_obj_loadtxtr {
            check_w0_payload((OBJ_TXTR_BYTES - 1) as u32)?;
            let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
            };
            if let Some(txtr) =
                S2dexObjTxtr::read_from_rdram(rdram, addr, segments, ucode, opcode)?
            {
                txtr.emit_rdp_words(rdp_words, ucode, opcode)?;
            }
            return Ok(true);
        }

        if opcode == op_obj_rect {
            check_w0_payload(0)?;
            if self.obj_render_mode != 0 {
                return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
            }
            let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
            };
            let sprite = S2dexObjSprite::read_from_rdram(rdram, addr)?;
            sprite.emit_rdp_words(is_copy_cycle, rdp_words, ucode, opcode)?;
            return Ok(true);
        }

        if opcode == op_obj_ldtx_rect {
            check_w0_payload((OBJ_TXTR_BYTES + OBJ_SPRITE_BYTES - 1) as u32)?;
            if self.obj_render_mode != 0 {
                return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
            }
            let Some(addr) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
            };
            if let Some(txtr) =
                S2dexObjTxtr::read_from_rdram(rdram, addr, segments, ucode, opcode)?
            {
                txtr.emit_rdp_words(rdp_words, ucode, opcode)?;
            }
            let sprite_raw = addr.get().checked_add(OBJ_TXTR_BYTES as u32).ok_or(
                HleFallbackReason::DisplayListOutOfBounds { pc: w1 },
            )?;
            let Ok(sprite_addr) = PhysicalAddress::try_new(sprite_raw) else {
                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
            };
            let sprite = S2dexObjSprite::read_from_rdram(rdram, sprite_addr)?;
            sprite.emit_rdp_words(is_copy_cycle, rdp_words, ucode, opcode)?;
            return Ok(true);
        }

        Ok(false)
    }
}
