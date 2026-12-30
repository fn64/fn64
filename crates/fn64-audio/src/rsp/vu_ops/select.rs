//! The RSP VU "select" op family: the signed/equality compares (`VLT`, `VEQ`,
//! `VNE`, `VGE`), the VCC-driven merge (`VMRG`), the clip ops (`VCH`, `VCL`,
//! `VCR`), and the named VCC/VCO/VCE register-slice accessors
//! (`VCCL`/`VCCH`/`VCOL`/`VCOH`/`VCE`).
//!
//! Implemented per `RSP-VU-ISA.md` §6.6 (compares + merge), §6.7 (clip), and
//! §6.8 (the register-slice names). Each op computes its predicates for all
//! lanes, then selects; no GPL implementation read.
//!
//! ## Shared skeleton (compares + merge, §6.6)
//!
//! Each compare sets `VCC.low[i]` per lane, writes the selected source into
//! both `vd[i]` and `acc_lo[i]`, and — for `VLT/VEQ/VNE/VGE` — clears both VCO
//! bytes for the lane afterward. `VCC.high[i]` is forced to 0 by the compares.
//! `VMRG` selects by the existing `VCC.low`, leaves VCC and VCE alone, and
//! clears both VCO bytes.
//!
//! ## Clip skeleton (§6.7)
//!
//! `VCH` sets VCO(carry+ne), both VCC bytes, and VCE in one shot with a
//! sign-dependent branch and the `s == -t-1` extension. `VCL` consumes the
//! flags VCH left and refines the result via an unsigned 16-bit compare plus the
//! VCE extension, then clears VCO and VCE. `VCR` is a one-shot signed-range clip
//! (note the `~t` = `-t-1` ones-complement selection) that also clears VCO/VCE.
//! These are the subtlest ops in the ISA (§7); each branch is pinned by a
//! dedicated test below.

use super::{fast_lane_flags, fast_pack_lane_flags, select_vt_fast};
use crate::rsp::ops::{OpInvocation, OpStatus, VuOp};
use crate::rsp::vu::{blend, lanes, mask, Flags, LaneMask, Vec8, VuState, LANES};

// ---------------------------------------------------------------------------
// §6.8 — VCC/VCO/VCE register-slice named accessors
//
// These are NOT distinct RSP opcodes; per RSP-VU-ISA.md §6.8 the `-L`/`-H`
// suffixes just name the low/high byte of VCC/VCO (and VCE the whole 8-bit
// extension register). They carry no per-lane arithmetic — they are byte-level
// read/write accessors onto the `Flags` struct. `CFC2`/`CTC2` (the scalar-side
// control-register moves) use these to read/write the flag registers.
// ---------------------------------------------------------------------------

/// The VCO low byte — the 8 carry/borrow bits (one per lane). "VCOL".
#[inline]
pub fn read_vcol(flags: &Flags) -> u8 {
    (flags.vco & 0xFF) as u8
}
/// Write the VCO low byte (carry/borrow bits), leaving the ne byte intact.
#[inline]
pub fn write_vcol(flags: &mut Flags, value: u8) {
    flags.vco = (flags.vco & 0xFF00) | value as u16;
}

/// The VCO high byte — the 8 "not-equal" (ne) bits (one per lane). "VCOH".
#[inline]
pub fn read_vcoh(flags: &Flags) -> u8 {
    (flags.vco >> 8) as u8
}
/// Write the VCO high byte (ne bits), leaving the carry byte intact.
#[inline]
pub fn write_vcoh(flags: &mut Flags, value: u8) {
    flags.vco = (flags.vco & 0x00FF) | ((value as u16) << 8);
}

/// The VCC low byte — the 8 primary compare/clip-low bits. "VCCL".
#[inline]
pub fn read_vccl(flags: &Flags) -> u8 {
    (flags.vcc & 0xFF) as u8
}
/// Write the VCC low byte (primary compare/clip-low), leaving the high byte.
#[inline]
pub fn write_vccl(flags: &mut Flags, value: u8) {
    flags.vcc = (flags.vcc & 0xFF00) | value as u16;
}

/// The VCC high byte — the 8 secondary compare/clip-high bits. "VCCH".
#[inline]
pub fn read_vcch(flags: &Flags) -> u8 {
    (flags.vcc >> 8) as u8
}
/// Write the VCC high byte (secondary compare/clip-high), leaving the low byte.
#[inline]
pub fn write_vcch(flags: &mut Flags, value: u8) {
    flags.vcc = (flags.vcc & 0x00FF) | ((value as u16) << 8);
}

/// The whole 8-bit VCE (compare-extension) register. "VCE".
#[inline]
pub fn read_vce(flags: &Flags) -> u8 {
    flags.vce
}
/// Write the whole 8-bit VCE register.
#[inline]
pub fn write_vce(flags: &mut Flags, value: u8) {
    flags.vce = value;
}

// ---------------------------------------------------------------------------
// §6.6 — Compares (VLT/VEQ/VNE/VGE) and merge (VMRG)
// ---------------------------------------------------------------------------

/// The two predicates of VCO or VCC, low byte first.
#[inline(always)]
fn unpack(field: u16) -> (LaneMask, LaneMask) {
    let [low, high] = field.to_le_bytes();
    (fast_lane_flags(low), fast_lane_flags(high))
}

#[inline(always)]
fn pack(low: &LaneMask, high: &LaneMask) -> u16 {
    u16::from_le_bytes([fast_pack_lane_flags(low), fast_pack_lane_flags(high)])
}

/// Write `selected ? on : off` to `vd` and `acc_lo`.
#[inline(always)]
fn write_selected_idx(
    state: &mut VuState,
    vd: usize,
    selected: &LaneMask,
    on: &Vec8,
    off: &Vec8,
) {
    let result = blend(selected, on, off);
    state.acc.write_lo_lanes(&result);
    state.regs.r[vd & 31] = result;
}

/// Shared body for the four compares: compute `cond` per lane, set `VCC.low`,
/// clear `VCC.high`, write `cond ? vs : vt_e` into `vd` and `acc_lo`, and clear
/// both VCO bytes. `equal_case` receives `(ne, carry)` and decides the lanes
/// where the operands are equal; `unequal_case` decides the others.
#[inline(always)]
fn compare_vecs(
    state: &mut VuState,
    vd: usize,
    vs_v: &Vec8,
    vt_e: &Vec8,
    unequal_case: impl Fn(i16, i16) -> bool,
    equal_case: impl Fn(i16, i16) -> i16,
) {
    let (carry, ne) = unpack(state.flags.vco);
    let equal = mask(|i| vs_v[i] == vt_e[i]);
    let unequal_case = mask(|i| unequal_case(vs_v[i], vt_e[i]));
    let equal_case = lanes(|i| equal_case(ne[i], carry[i]));
    let cond = blend(&equal, &equal_case, &unequal_case);
    write_selected_idx(state, vd, &cond, vs_v, vt_e);
    state.flags.vcc = u16::from(fast_pack_lane_flags(&cond));
    state.flags.vco = 0;
}

/// `VLT` — set-if-less-than (signed). §6.6.
/// `cond = (vs < vt) || (eq && ne && carry)` — the equal-but-flagged case
/// reproduces the RSP's exact behavior after a preceding `VSUBC`.
#[inline(always)]
pub(crate) fn vlt_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    compare_vecs(state, vd, vs_v, vt_e, |a, b| a < b, |ne, carry| ne & carry);
}

pub fn vlt(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    vlt_fast(state, inv.vd, &vs_v, &vt_e);
}

/// `VEQ` — set-if-equal. §6.6. `cond = eq && !ne`.
#[inline(always)]
pub(crate) fn veq_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    let ne = fast_lane_flags((state.flags.vco >> 8) as u8);
    let equal = mask(|i| vs_v[i] == vt_e[i]);
    let cond = lanes(|i| equal[i] & !ne[i]);
    write_selected_idx(state, vd, &cond, vs_v, vt_e);
    state.flags.vcc = u16::from(fast_pack_lane_flags(&cond));
    state.flags.vco = 0;
}

pub fn veq(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    veq_fast(state, inv.vd, &vs_v, &vt_e);
}

/// `VNE` — set-if-not-equal. §6.6. `cond = !eq || ne`.
#[inline(always)]
pub(crate) fn vne_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    let ne = fast_lane_flags((state.flags.vco >> 8) as u8);
    let not_equal = mask(|i| vs_v[i] != vt_e[i]);
    let cond = lanes(|i| not_equal[i] | ne[i]);
    write_selected_idx(state, vd, &cond, vs_v, vt_e);
    state.flags.vcc = u16::from(fast_pack_lane_flags(&cond));
    state.flags.vco = 0;
}

pub fn vne(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    vne_fast(state, inv.vd, &vs_v, &vt_e);
}

/// `VGE` — set-if-greater-or-equal (signed). §6.6.
/// `cond = (vs > vt) || (eq && !(ne && carry))`.
#[inline(always)]
pub(crate) fn vge_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    compare_vecs(state, vd, vs_v, vt_e, |a, b| a > b, |ne, carry| !(ne & carry));
}

pub fn vge(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    vge_fast(state, inv.vd, &vs_v, &vt_e);
}

/// `VMRG` — merge/select by `VCC.low`. §6.6.
/// `vd[i] = acc_lo[i] = VCC.low[i] ? vs[i] : vt_e[i]`. Clears VCO.
#[inline(always)]
pub(crate) fn vmrg_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    let selected = fast_lane_flags(read_vccl(&state.flags));
    write_selected_idx(state, vd, &selected, vs_v, vt_e);
    state.flags.vco = 0;
}

pub fn vmrg(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    vmrg_fast(state, inv.vd, &vs_v, &vt_e);
}

// ---------------------------------------------------------------------------
// §6.7 — Clip ops (VCH / VCL / VCR)
//
// These follow the documented RSP clip algorithm. `s`/`t` are the signed 16-bit
// operands; the sign-dependent branch is keyed on whether the operands have
// opposite signs (`(s ^ t) < 0`). A sum of opposite-signed `i16`s cannot
// overflow, so the opposite-sign predicates stay in 16 bits; they are ignored
// on same-sign lanes, where the sum may wrap.
// ---------------------------------------------------------------------------

/// The lane comparisons the clip ops choose between.
struct ClipCompares {
    opposite: LaneMask,
    vt_negative: LaneMask,
    signed_ge: LaneMask,
    unsigned_ge: LaneMask,
    differs: LaneMask,
    sum_zero: LaneMask,
    sum_minus_one: LaneMask,
    sum_negative: LaneMask,
    sum_no_carry: LaneMask,
}

impl ClipCompares {
    #[inline(always)]
    fn new(vs: &Vec8, vt: &Vec8) -> Self {
        let mut compares = Self {
            opposite: [0; LANES],
            vt_negative: [0; LANES],
            signed_ge: [0; LANES],
            unsigned_ge: [0; LANES],
            differs: [0; LANES],
            sum_zero: [0; LANES],
            sum_minus_one: [0; LANES],
            sum_negative: [0; LANES],
            sum_no_carry: [0; LANES],
        };
        compares.fill(vs, vt);
        compares
    }

    /// Outlined so the ops see whole masks: folded into the selections that
    /// consume them, the comparisons compile lane by lane.
    #[inline(never)]
    fn fill(&mut self, vs: &Vec8, vt: &Vec8) {
        let sum = lanes(|i| vs[i].wrapping_add(vt[i]));
        self.opposite = mask(|i| (vs[i] ^ vt[i]) < 0);
        self.vt_negative = mask(|i| vt[i] < 0);
        self.signed_ge = mask(|i| vs[i] >= vt[i]);
        self.unsigned_ge = mask(|i| vs[i] as u16 >= vt[i] as u16);
        self.differs = mask(|i| vs[i] != vt[i]);
        self.sum_zero = mask(|i| sum[i] == 0);
        self.sum_minus_one = mask(|i| sum[i] == -1);
        self.sum_negative = mask(|i| sum[i] < 0);
        self.sum_no_carry = mask(|i| sum[i] as u16 >= vs[i] as u16);
    }
}

/// `VCH` — clip, high half. Sets VCO(carry+ne), both VCC bytes, and VCE. §6.7.
#[inline]
pub(crate) fn vch_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    let c = ClipCompares::new(vs_v, vt_e);
    let opposite = c.opposite;
    // `s == -t - 1`, the boundary VCL extends the comparison across.
    let vce = lanes(|i| opposite[i] & c.sum_minus_one[i]);
    // Opposite signs: clear at the two exact boundaries `-t` and `-t - 1`.
    let off_boundary = lanes(|i| !(c.sum_zero[i] | c.sum_minus_one[i]));
    let ne = blend(&opposite, &off_boundary, &c.differs);
    let sum_not_positive = lanes(|i| c.sum_zero[i] | c.sum_negative[i]);
    let clip_low = blend(&opposite, &sum_not_positive, &c.vt_negative);
    let clip_high = blend(&opposite, &c.vt_negative, &c.signed_ge);
    let clip = blend(&opposite, &clip_low, &clip_high);
    let bound = blend(&opposite, &lanes(|i| vt_e[i].wrapping_neg()), vt_e);
    write_selected_idx(state, vd, &clip, &bound, vs_v);
    state.flags.vco = pack(&opposite, &ne);
    state.flags.vcc = pack(&clip_low, &clip_high);
    state.flags.vce = fast_pack_lane_flags(&vce);
}

pub fn vch(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    vch_fast(state, inv.vd, &vs_v, &vt_e);
}

/// `VCL` — clip, low half. Consumes the VCO/VCC/VCE state a prior `VCH` left,
/// refines VCC via an unsigned 16-bit compare + the VCE extension, then clears
/// VCO and VCE. §6.7 / §7.
#[inline]
pub(crate) fn vcl_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    let (carry, ne) = unpack(state.flags.vco);
    let (old_low, old_high) = unpack(state.flags.vcc);
    let vce = fast_lane_flags(state.flags.vce);
    let c = ClipCompares::new(vs_v, vt_e);
    // The hardware compares the wrapping sum with unsigned-saturating `s + t`,
    // which agree without a carry out and for the special 0x1ffff sum. VCE
    // selects OR versus AND with the zero test (Programmer's Guide pp. 72-73;
    // independently cross-checked against CEN64's vector algorithm).
    let refined_low = blend(
        &vce,
        &lanes(|i| c.sum_zero[i] | c.sum_no_carry[i]),
        &lanes(|i| c.sum_zero[i] & c.sum_no_carry[i]),
    );
    // `ne` set: VCC stays as VCH left it. Otherwise only the half belonging to
    // this lane's VCH branch is refined.
    let clip_low = blend(&lanes(|i| carry[i] & !ne[i]), &refined_low, &old_low);
    let clip_high = blend(&lanes(|i| !carry[i] & !ne[i]), &c.unsigned_ge, &old_high);
    let clip = blend(&carry, &clip_low, &clip_high);
    let bound = blend(&carry, &lanes(|i| vt_e[i].wrapping_neg()), vt_e);
    write_selected_idx(state, vd, &clip, &bound, vs_v);
    state.flags.vcc = pack(&clip_low, &clip_high);
    state.flags.vco = 0;
    state.flags.vce = 0;
}

pub fn vcl(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    vcl_fast(state, inv.vd, &vs_v, &vt_e);
}

/// `VCR` — clip range (one-shot signed; no VCE, no VCO). §6.7.
/// Note the `~t` (`-t-1`, ones-complement) selection — distinct from VCH's
/// `-t`. Sets both VCC bytes; clears VCO and VCE.
#[inline]
pub(crate) fn vcr_fast(state: &mut VuState, vd: usize, vs_v: &Vec8, vt_e: &Vec8) {
    let c = ClipCompares::new(vs_v, vt_e);
    let opposite = c.opposite;
    // Opposite signs: `s <= -t - 1`, i.e. a negative sum.
    let clip_low = blend(&opposite, &c.sum_negative, &c.vt_negative);
    let clip_high = blend(&opposite, &c.vt_negative, &c.signed_ge);
    let clip = blend(&opposite, &clip_low, &clip_high);
    let bound = blend(&opposite, &lanes(|i| !vt_e[i]), vt_e);
    write_selected_idx(state, vd, &clip, &bound, vs_v);
    state.flags.vcc = pack(&clip_low, &clip_high);
    state.flags.vco = 0;
    state.flags.vce = 0;
}

pub fn vcr(state: &mut VuState, inv: &OpInvocation) {
    let vs_v = state.regs.r[inv.vs];
    let vt_e = select_vt_fast(&state.regs.r[inv.vt], inv.e);
    let _ = state.regs.r[inv.vd];
    vcr_fast(state, inv.vd, &vs_v, &vt_e);
}

/// Dispatch the "select" op family. Returns `Some(Executed)` for the ops this
/// module owns (`Vlt/Veq/Vne/Vge/Vmrg/Vch/Vcl/Vcr`), `None` for any other op so
/// the central dispatcher can try the next family. Wired into
/// [`crate::rsp::ops::dispatch`] for this group's opcodes only.
pub fn try_dispatch(state: &mut VuState, op: VuOp, inv: &OpInvocation) -> Option<OpStatus> {
    match op {
        VuOp::Vlt => vlt(state, inv),
        VuOp::Veq => veq(state, inv),
        VuOp::Vne => vne(state, inv),
        VuOp::Vge => vge(state, inv),
        VuOp::Vmrg => vmrg(state, inv),
        VuOp::Vch => vch(state, inv),
        VuOp::Vcl => vcl(state, inv),
        VuOp::Vcr => vcr(state, inv),
        _ => return None,
    }
    Some(OpStatus::Executed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsp::vu::VuState;

    fn inv(vd: usize, vs: usize, vt: usize) -> OpInvocation {
        OpInvocation {
            vd,
            vs,
            vt,
            e: 0,
            de: 0,
            vs_index: 0,
        }
    }

    // ---- §6.8 register-slice accessors ----

    #[test]
    fn vco_vcc_byte_accessors_roundtrip_and_are_independent() {
        let mut f = Flags::default();
        write_vcol(&mut f, 0xA5);
        write_vcoh(&mut f, 0x3C);
        write_vccl(&mut f, 0x0F);
        write_vcch(&mut f, 0xF0);
        write_vce(&mut f, 0x99);
        assert_eq!(read_vcol(&f), 0xA5);
        assert_eq!(read_vcoh(&f), 0x3C);
        assert_eq!(read_vccl(&f), 0x0F);
        assert_eq!(read_vcch(&f), 0xF0);
        assert_eq!(read_vce(&f), 0x99);
        // Writing the low byte must not disturb the high byte and vice-versa.
        write_vcol(&mut f, 0x11);
        assert_eq!(read_vcoh(&f), 0x3C, "VCOL write clobbered VCOH");
        write_vcch(&mut f, 0x22);
        assert_eq!(read_vccl(&f), 0x0F, "VCCH write clobbered VCCL");
    }

    // ---- §6.6 compares ----

    #[test]
    fn vlt_signed_less_than_and_selects_source() {
        // Lane 0: vs<vt -> cond true, picks vs. Lane 1: vs>vt -> false, picks vt.
        // Lane 2: signed-ness matters: -1 (0xFFFF) < 1, must be treated signed.
        let mut st = VuState::new();
        st.regs.r[1] = [3, 9, -1, 0, 0, 0, 0, 0]; // vs
        st.regs.r[2] = [5, 4, 1, 0, 0, 0, 0, 0]; // vt
        vlt(&mut st, &inv(3, 1, 2));
        assert_eq!(st.regs.r[3][0], 3, "3<5: pick vs");
        assert!(st.flags.vcc_low(0));
        assert_eq!(st.regs.r[3][1], 4, "9<4 false: pick vt");
        assert!(!st.flags.vcc_low(1));
        // If -1 were compared UNSIGNED (0xFFFF), it would be > 1 and cond false;
        // signed it is < 1 so cond true and picks vs (-1). This distinguishes
        // the signed compare from an unsigned one.
        assert_eq!(st.regs.r[3][2], -1, "signed -1 < 1: pick vs");
        assert!(st.flags.vcc_low(2), "signed compare, not unsigned");
        // acc_lo mirrors the result.
        assert_eq!(st.acc.read_lo(2), 0xFFFF);
    }

    #[test]
    fn vlt_equal_but_flagged_case_uses_vco() {
        // vs == vt. With ne+carry set, VLT's cond is true (picks vs); without,
        // cond is false (picks vt). Distinguishes the (eq && ne && carry) term.
        let mut st = VuState::new();
        st.regs.r[1] = [7, 7, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [7, 7, 0, 0, 0, 0, 0, 0];
        // Lane 0: ne+carry set -> cond true.
        st.flags.set_vco_ne(0, true);
        st.flags.set_vco_carry(0, true);
        // Lane 1: only ne set (no carry) -> cond false.
        st.flags.set_vco_ne(1, true);
        vlt(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vcc_low(0), "eq&&ne&&carry -> true");
        assert!(!st.flags.vcc_low(1), "eq&&ne&&!carry -> false");
        // VCO must be cleared afterward.
        assert!(!st.flags.vco_ne(0));
        assert!(!st.flags.vco_carry(0));
    }

    #[test]
    fn veq_uses_ne_flag() {
        // Equal lanes: cond = eq && !ne. Lane with ne set must NOT compare equal.
        let mut st = VuState::new();
        st.regs.r[1] = [5, 5, 6, 0, 0, 0, 0, 0];
        st.regs.r[2] = [5, 5, 7, 0, 0, 0, 0, 0];
        st.flags.set_vco_ne(1, true); // lane1 equal but ne set
        veq(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vcc_low(0), "equal, no ne -> true");
        assert!(!st.flags.vcc_low(1), "equal but ne -> false");
        assert!(!st.flags.vcc_low(2), "not equal -> false");
    }

    #[test]
    fn vne_uses_ne_flag() {
        // cond = !eq || ne. Equal lane with ne set is TRUE; equal without is false.
        let mut st = VuState::new();
        st.regs.r[1] = [5, 5, 6, 0, 0, 0, 0, 0];
        st.regs.r[2] = [5, 5, 7, 0, 0, 0, 0, 0];
        st.flags.set_vco_ne(1, true);
        vne(&mut st, &inv(3, 1, 2));
        assert!(!st.flags.vcc_low(0), "equal, no ne -> false");
        assert!(st.flags.vcc_low(1), "equal but ne -> true");
        assert!(st.flags.vcc_low(2), "not equal -> true");
    }

    #[test]
    fn vge_signed_greater_or_equal() {
        let mut st = VuState::new();
        // Lane0: 9>=4 true. Lane1: 2>=8 false. Lane2: equal with ne&carry ->
        // cond = eq && !(ne&&carry) = false.
        st.regs.r[1] = [9, 2, 5, 0, 0, 0, 0, 0];
        st.regs.r[2] = [4, 8, 5, 0, 0, 0, 0, 0];
        st.flags.set_vco_ne(2, true);
        st.flags.set_vco_carry(2, true);
        vge(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vcc_low(0));
        assert_eq!(st.regs.r[3][0], 9);
        assert!(!st.flags.vcc_low(1));
        assert_eq!(st.regs.r[3][1], 8);
        assert!(!st.flags.vcc_low(2), "equal but ne&&carry -> GE false");
    }

    #[test]
    fn vmrg_selects_by_vcc_low_and_clears_only_vco() {
        let mut st = VuState::new();
        st.regs.r[1] = [10, 11, 12, 13, 14, 15, 16, 17]; // vs
        st.regs.r[2] = [20, 21, 22, 23, 24, 25, 26, 27]; // vt
                                                         // VCC.low pattern: pick vs on even lanes.
        for i in 0..8 {
            st.flags.set_vcc_low(i, i % 2 == 0);
        }
        st.flags.vco = 0xA55A;
        st.flags.vce = 0x3C;
        let vcc_before = st.flags.vcc;
        vmrg(&mut st, &inv(3, 1, 2));
        assert_eq!(st.regs.r[3], [10, 21, 12, 23, 14, 25, 16, 27]);
        assert_eq!(st.acc.read_lo(0), 10);
        assert_eq!(st.acc.read_lo(1), 21);
        assert_eq!(st.flags.vcc, vcc_before, "VMRG must not change VCC");
        assert_eq!(st.flags.vce, 0x3C, "VMRG must not change VCE");
        assert_eq!(st.flags.vco, 0, "VMRG clears carry and not-equal");
    }

    #[test]
    fn vmrg_stops_a_stale_carry_from_reaching_vadd() {
        let mut st = VuState::new();
        st.regs.r[1] = [10; 8];
        st.regs.r[2] = [20; 8];
        st.flags.vco = 0x00FF;
        vmrg(&mut st, &inv(3, 1, 2));
        assert_eq!(
            crate::rsp::ops::dispatch(&mut st, VuOp::Vadd, inv(4, 1, 2)),
            OpStatus::Executed
        );
        assert_eq!(st.regs.r[4], [30; 8], "carry-in must be clear after VMRG");
    }

    #[test]
    fn compares_apply_element_modifier() {
        // e=8 broadcasts vt lane 0. VEQ vs=[5,7,..] vt lane0=5.
        let mut st = VuState::new();
        st.regs.r[1] = [5, 7, 5, 0, 0, 0, 0, 0];
        st.regs.r[2] = [5, 9, 9, 0, 0, 0, 0, 0];
        let mut i = inv(3, 1, 2);
        i.e = 8; // broadcast vt[0] = 5 to all lanes
        veq(&mut st, &i);
        assert!(st.flags.vcc_low(0), "5==5");
        assert!(!st.flags.vcc_low(1), "7!=5");
        assert!(st.flags.vcc_low(2), "5==5 (broadcast)");
    }

    // ---- §6.7 clip ops ----

    #[test]
    fn vch_opposite_sign_branch() {
        // s=3, t=-5 (opposite signs). sign path:
        //   carry=1; vce=(s==-t-1)=(3==4)=false; ne=!(s==-t||s==-t-1)=!(3==5||3==4)=true
        //   clip_low=(s+t<=0)=(-2<=0)=true -> vd=-t=5; vcc_high=(t<0)=true
        let mut st = VuState::new();
        st.regs.r[1] = [3, 0, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [-5i16, 0, 0, 0, 0, 0, 0, 0];
        vch(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vco_carry(0), "opposite signs -> carry");
        assert!(!st.flags.vce(0));
        assert!(st.flags.vco_ne(0));
        assert!(st.flags.vcc_low(0), "s+t<=0");
        assert!(st.flags.vcc_high(0), "t<0");
        assert_eq!(st.regs.r[3][0], 5, "clip to -t");
    }

    #[test]
    fn vch_vce_extension_boundary() {
        // s=4, t=-5: s == -t-1 (4 == 4) -> vce true, ne false, clip_low(s+t=-1<=0)=true,
        // vd = -t = 5.
        let mut st = VuState::new();
        st.regs.r[1] = [4, 0, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [-5i16, 0, 0, 0, 0, 0, 0, 0];
        vch(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vce(0), "s==-t-1 -> VCE");
        assert!(!st.flags.vco_ne(0), "boundary -> ne clear");
        assert_eq!(st.regs.r[3][0], 5);
    }

    #[test]
    fn vch_same_sign_branch() {
        // s=7, t=3 (same sign). same-sign path:
        //   carry=0; vce=0; ne=(s!=t)=true; clip_high=(s-t>=0)=(4>=0)=true -> vd=t=3
        //   vcc_low=(t<0)=false
        let mut st = VuState::new();
        st.regs.r[1] = [7, 0, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [3, 0, 0, 0, 0, 0, 0, 0];
        vch(&mut st, &inv(3, 1, 2));
        assert!(!st.flags.vco_carry(0), "same sign -> no carry");
        assert!(!st.flags.vce(0));
        assert!(st.flags.vco_ne(0));
        assert!(st.flags.vcc_high(0), "s-t>=0");
        assert!(!st.flags.vcc_low(0), "t>=0");
        assert_eq!(st.regs.r[3][0], 3, "clip to t");
    }

    #[test]
    fn vcl_same_sign_unsigned_compare() {
        // Prime a same-sign VCH (carry clear), then VCL refines VCC.high via
        // UNSIGNED compare. s=0x0002, t=0x0003 -> (u16)s < (u16)t -> ge false ->
        // vd = s. Flip clip via unsigned boundary distinguishes signed vs unsigned.
        let mut st = VuState::new();
        st.regs.r[1] = [2, 0, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [3, 0, 0, 0, 0, 0, 0, 0];
        // Emulate VCH same-sign leftovers: carry=0, ne=0 (so VCL recomputes).
        st.flags.set_vco_carry(0, false);
        st.flags.set_vco_ne(0, false);
        vcl(&mut st, &inv(3, 1, 2));
        assert!(!st.flags.vcc_high(0), "2 >= 3 unsigned is false");
        assert_eq!(st.regs.r[3][0], 2, "clip_high false -> s");
        // VCO/VCE cleared.
        assert!(!st.flags.vco_carry(0));
        assert!(!st.flags.vce(0));
    }

    #[test]
    fn vcl_ne_set_keeps_prior_vcc() {
        // carry clear, ne SET: VCL must keep VCC.high as-is, not recompute.
        // Set vcc_high true beforehand; s(=5) >= t(=2) unsigned is also true, so
        // to prove "keep, not recompute" set a case where recompute would DIFFER:
        // s=2,t=5 -> recompute would give false, but ne-set must keep prior true.
        let mut st = VuState::new();
        st.regs.r[1] = [2, 0, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [5, 0, 0, 0, 0, 0, 0, 0];
        st.flags.set_vco_carry(0, false);
        st.flags.set_vco_ne(0, true);
        st.flags.set_vcc_high(0, true); // prior VCH decision
        vcl(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vcc_high(0), "ne set -> keep prior VCC.high");
        assert_eq!(st.regs.r[3][0], 5, "clip_high kept true -> t");
    }

    #[test]
    fn vcl_opposite_sign_uses_vce_extension() {
        // carry set (opposite sign), ne clear. s=0x0003, t=0xFFFD (=-3).
        // sum = 3 + 0xFFFD = 0x10000 -> carry_out=1, sum_zero=(low16==0)=true.
        // Without VCE: new_low = sum_zero && !carry_out = true && false = false.
        // With VCE:    new_low = sum_zero || carry_out = true. This is exactly
        // where the VCE extension flips the clip decision.
        let mut st_novce = VuState::new();
        st_novce.regs.r[1] = [3, 0, 0, 0, 0, 0, 0, 0];
        st_novce.regs.r[2] = [-3i16, 0, 0, 0, 0, 0, 0, 0];
        st_novce.flags.set_vco_carry(0, true);
        st_novce.flags.set_vco_ne(0, false);
        st_novce.flags.set_vce(0, false);
        vcl(&mut st_novce, &inv(3, 1, 2));
        assert!(!st_novce.flags.vcc_low(0), "no VCE -> clip_low false");
        assert_eq!(st_novce.regs.r[3][0], 3, "clip_low false -> s");

        let mut st_vce = VuState::new();
        st_vce.regs.r[1] = [3, 0, 0, 0, 0, 0, 0, 0];
        st_vce.regs.r[2] = [-3i16, 0, 0, 0, 0, 0, 0, 0];
        st_vce.flags.set_vco_carry(0, true);
        st_vce.flags.set_vco_ne(0, false);
        st_vce.flags.set_vce(0, true);
        vcl(&mut st_vce, &inv(3, 1, 2));
        assert!(st_vce.flags.vcc_low(0), "VCE -> clip_low true");
        assert_eq!(st_vce.regs.r[3][0], 3, "clip to -t = 3");
    }

    #[test]
    fn vcl_vce_distinguishes_wrapped_zero_from_next_sum() {
        let mut st = VuState::new();
        st.regs.r[1] = [0x7FFF, 0x7FFF, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [-0x7FFF, -0x7FFE, 0, 0, 0, 0, 0, 0];
        for lane in 0..2 {
            st.flags.set_vco_carry(lane, true);
            st.flags.set_vco_ne(lane, false);
            st.flags.set_vce(lane, true);
        }
        vcl(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vcc_low(0), "0x7fff + 0x8001 wraps exactly to zero");
        assert!(!st.flags.vcc_low(1), "0x7fff + 0x8002 wraps to one");
        assert_eq!(st.regs.r[3][0], 0x7FFF);
        assert_eq!(st.regs.r[3][1], 0x7FFF);
    }

    #[test]
    fn vcr_uses_ones_complement_selection() {
        // Opposite sign: s=-10, t=5. clip_low = (s+t+1<=0) = (-4<=0) = true ->
        // vd = ~t = ~5 = -6 (NOT -t = -5). This distinguishes VCR's ~t from
        // VCH's -t: with -t the result would be -5.
        let mut st = VuState::new();
        st.regs.r[1] = [-10i16, 0, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [5, 0, 0, 0, 0, 0, 0, 0];
        vcr(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vcc_low(0), "s<=-t-1");
        assert_eq!(st.regs.r[3][0], -6, "VCR selects ~t = -t-1, not -t");
        assert!(!st.flags.vcc_high(0), "vcc_high = (t < 0); t=5 so false");
    }

    #[test]
    fn vcr_same_sign_branch_and_clears_vco() {
        // Same sign: s=8, t=3. clip_high = (s-t>=0)=true -> vd=t=3. VCO/VCE cleared.
        let mut st = VuState::new();
        st.regs.r[1] = [8, 0, 0, 0, 0, 0, 0, 0];
        st.regs.r[2] = [3, 0, 0, 0, 0, 0, 0, 0];
        st.flags.set_vco_carry(0, true); // should be cleared by VCR
        st.flags.set_vce(0, true);
        vcr(&mut st, &inv(3, 1, 2));
        assert!(st.flags.vcc_high(0));
        assert_eq!(st.regs.r[3][0], 3, "clip to t");
        assert!(!st.flags.vco_carry(0), "VCR clears VCO");
        assert!(!st.flags.vce(0), "VCR clears VCE");
    }

    // ---- guard: confirm the tests FAIL against the wrong mode (no green-on-bug) ----

    #[test]
    fn guard_vcr_ones_complement_vs_negate_are_distinguishable() {
        // Prove ~t (=-6) and -t (=-5) differ for the chosen inputs, so the
        // vcr_uses_ones_complement_selection test would fail if VCR used -t.
        let t: i16 = 5;
        assert_ne!(!t, -t, "test inputs must distinguish ~t from -t");
        assert_eq!(!t, -6);
        assert_eq!(-t, -5);
    }

    #[test]
    fn guard_vlt_signed_vs_unsigned_distinguishable() {
        // -1 as signed < 1, as unsigned (0xFFFF) > 1 — the lane-2 assertion in
        // vlt_signed_less_than_and_selects_source would flip if compared unsigned.
        let a: i16 = -1;
        let b: i16 = 1;
        assert!(a < b, "signed");
        assert!((a as u16) > (b as u16), "unsigned differs");
    }
}
