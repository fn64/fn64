//! Per-family VU op bodies. Each op group lives in its OWN submodule here (to
//! keep parallel implementation work collision-free); the dispatcher in
//! [`super::ops`] routes each [`super::ops::VuOp`] to the matching body.
//!
//! Submodules:
//! - [`addsub`] — the add/subtract family `VADD`/`VADDC`/`VSUB`/`VSUBC`/`VABS`
//!   plus the unused-but-defined `VZERO` pseudo (RSP-VU-ISA.md §6.3–§6.5).
//! - [`logic`] — the bitwise family `VAND`/`VNAND`/`VOR`/`VNOR`/`VXOR`/`VNXOR`
//!   plus `VNOP` (RSP-VU-ISA.md §6.5).
//! - [`mac`] — the multiply-accumulate family `VMACF`/`VMACQ`/`VMADH`/`VMADM`/
//!   `VMADN`/`VMADL` plus the accumulator reader `VSAR` (RSP-VU-ISA.md §6.2,
//!   §6.9).
//! - [`select`] — the compares/merge/clip family `VLT`/`VEQ`/`VNE`/`VGE`/
//!   `VMRG`/`VCH`/`VCL`/`VCR` plus the VCC/VCO/VCE register-slice accessors
//!   (RSP-VU-ISA.md §6.6–§6.8).

pub mod addsub;
pub mod logic;
pub mod mac;
pub mod mul_hi;
pub mod recip;
pub mod select;

use super::vu::{LaneMask, Products, Vec8};

/// 4 KiB constant lookup table mapping any 8-bit VCO/VCC/VCE flag byte directly
/// to an 8-lane `-1`/`0` `i16` mask in one 128-bit load, avoiding outlined
/// bit-expansion calls on every compare/clip/carry op.
static LANE_FLAGS_LUT: [LaneMask; 256] = {
    let mut table = [[0i16; 8]; 256];
    let mut byte = 0usize;
    while byte < 256 {
        let mut lane = 0usize;
        while lane < 8 {
            table[byte][lane] = if (byte & (1 << lane)) != 0 { -1 } else { 0 };
            lane += 1;
        }
        byte += 1;
    }
    table
};

/// Single-load expansion of an 8-bit flag byte into an 8-lane `-1`/`0` mask.
#[inline(always)]
pub(crate) fn fast_lane_flags(byte: u8) -> LaneMask {
    LANE_FLAGS_LUT[usize::from(byte)]
}

/// Inline branch-free reduction of an 8-lane `-1`/`0` mask back into a flag byte.
#[inline(always)]
pub(crate) fn fast_pack_lane_flags(mask: &LaneMask) -> u8 {
    let mut byte = 0i16;
    for (i, &lane) in mask.iter().enumerate() {
        byte |= lane & (1 << i);
    }
    byte as u8
}

/// Fast value-returning element selector with zero outlined calls and zero
/// stack spills across all 16 element modifiers (`e = 0..=15`).
#[inline(always)]
pub(crate) fn select_vt_fast(vt: &Vec8, e: usize) -> Vec8 {
    let e = e & 0xF;
    if e <= 1 {
        *vt
    } else if e >= 8 {
        [vt[e - 8]; 8]
    } else if e >= 4 {
        let d = e & 3;
        let lo = vt[d];
        let hi = vt[d + 4];
        [lo, lo, lo, lo, hi, hi, hi, hi]
    } else if e == 2 {
        [vt[0], vt[0], vt[2], vt[2], vt[4], vt[4], vt[6], vt[6]]
    } else {
        [vt[1], vt[1], vt[3], vt[3], vt[5], vt[5], vt[7], vt[7]]
    }
}

/// Product term helper over already-loaded `vs` and element-selected `vt_e`.
#[inline(always)]
fn product_terms_vecs(
    vs_v: &Vec8,
    vt_e: &Vec8,
    term: impl Fn(i16, i16) -> (i32, u16),
) -> Products {
    Products::from_lanes(vs_v, vt_e, term)
}

/// Per-lane product terms shared by the set and accumulate families, as
/// `(acc[47..16], acc[15..0])` (RSP-VU-ISA.md §6.1, §6.2). No product needs
/// more than 32 bits before its shift, so none is formed wider than that.
mod terms {
    /// `2 * s * t`, signed.
    #[inline(always)]
    pub(super) fn fraction(s: i16, t: i16) -> (i32, u16) {
        let p = i32::from(s) * i32::from(t);
        (p >> 15, (p << 1) as u16)
    }

    /// `2 * s * t + 0x8000`, signed. `-1.0 * -1.0` exceeds 32 bits once
    /// doubled, so the upper slice rounds before the doubling shift.
    #[inline(always)]
    pub(super) fn rounded_fraction(s: i16, t: i16) -> (i32, u16) {
        let p = i32::from(s) * i32::from(t);
        ((p + 0x4000) >> 15, ((p << 1) as u16).wrapping_add(0x8000))
    }

    /// `(s * t) << 16`, signed.
    #[inline(always)]
    pub(super) fn high(s: i16, t: i16) -> (i32, u16) {
        (i32::from(s) * i32::from(t), 0)
    }

    /// `s * t` with `s` signed and `t` unsigned.
    #[inline(always)]
    pub(super) fn mid_signed_unsigned(s: i16, t: i16) -> (i32, u16) {
        let p = i32::from(s) * i32::from(t as u16);
        (p >> 16, p as u16)
    }

    /// `s * t` with `s` unsigned and `t` signed.
    #[inline(always)]
    pub(super) fn mid_unsigned_signed(s: i16, t: i16) -> (i32, u16) {
        let p = i32::from(s as u16) * i32::from(t);
        (p >> 16, p as u16)
    }

    /// `(s * t) >> 16`, unsigned.
    #[inline(always)]
    pub(super) fn low(s: i16, t: i16) -> (i32, u16) {
        let p = u32::from(s as u16) * u32::from(t as u16);
        (0, (p >> 16) as u16)
    }
}
