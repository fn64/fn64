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

use super::ops::OpInvocation;
use super::vu::{element_select, Products, Vec8, VuState};

/// `vs` and the element-selected `vt`.
#[inline(always)]
fn sources(state: &VuState, inv: &OpInvocation) -> (Vec8, Vec8) {
    (
        state.regs.r[inv.vs],
        element_select(&state.regs.r[inv.vt], inv.e),
    )
}

/// This op's product term for every lane of `vs` and the element-selected `vt`.
#[inline(always)]
fn product_terms(
    state: &VuState,
    inv: &OpInvocation,
    term: impl Fn(i16, i16) -> (i32, u16),
) -> Products {
    let (vs, vt_e) = sources(state, inv);
    Products::from_lanes(&vs, &vt_e, term)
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
