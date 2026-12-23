//! The RSP Vector Unit register/accumulator/flag model, element-select, and
//! clamp helpers — the FOUNDATION every VU op builds on.
//!
//! This module is the stable interface the ops-phase agents call. It owns:
//! - the 32×8-lane `i16` vector register file (`VuRegs` / `VuState.regs`),
//! - the per-lane 48-bit signed accumulator (`Accumulator`, HI:MD and LO
//!   lane arrays),
//! - the `VCO` / `VCC` / `VCE` flag registers (`Flags`),
//! - the reciprocal/inverse-sqrt div latch (`div_in` / `div_out`) VRCP*/VRSQ*
//!   thread through,
//! - `element_select` (the `e` broadcast/rotate shuffle), and
//! - the three clamp modes (`clamp_signed`, `clamp_unsigned`,
//!   `clamp_unsigned_low`) and accumulator slice read/write helpers.
//!
//! See `RSP-VU-ISA.md` §1–§5 for the behavioral spec these implement. All of
//! it is safe, portable Rust over `[i16; 8]` lanes.
//!
//! The per-instruction ops work on whole lane arrays with branch-free bodies
//! so the compiler vectorizes them; this crate forbids `unsafe`, which rules
//! out `std::arch` intrinsics. `tests/rsp_vu_differential.rs` holds the scalar
//! reference they are checked against.

/// One RSP vector register: 8 lanes of signed 16-bit, lane 0 = most-
/// significant halfword (big-endian lane order, RSP-VU-ISA.md §1).
pub type Vec8 = [i16; 8];

/// Number of vector registers (V0..V31).
pub const NUM_VREGS: usize = 32;
/// Lanes per vector register.
pub const LANES: usize = 8;

/// The 32-entry vector register file. Ops read `regs.r[vs]` / `regs.r[vt]`
/// and write `regs.r[vd]`, matching the RSPRecomp generated call shape
/// `rsp.VOP<e>(rsp.vpu.r[vd], rsp.vpu.r[vs], rsp.vpu.r[vt])`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VuRegs {
    /// `r[0..32]`, each an 8-lane `i16` vector. Public + named `r` so the
    /// generated-call analogue `vpu.r[n]` reads naturally at the op layer.
    pub r: [Vec8; NUM_VREGS],
}

impl Default for VuRegs {
    fn default() -> Self {
        VuRegs {
            r: [[0i16; LANES]; NUM_VREGS],
        }
    }
}

/// The 48-bit signed accumulator: one independent 48-bit lane per vector lane
/// (RSP-VU-ISA.md §2). Slices HI (bits 47..32), MD (bits 31..16), LO (bits
/// 15..0) are read via `read_hi`/`read_mid`/`read_lo` (each returns the raw
/// 16-bit slice) and the whole signed value via `signed`.
///
/// Stored as HI:MD and LO lane arrays. HI:MD wraps as an `i32` exactly where
/// the 48-bit value wraps, and the ops that only replace LO touch one array.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Accumulator {
    hi_mid: [i32; LANES],
    lo: [u16; LANES],
}

impl Accumulator {
    /// The signed 48-bit value of a lane (sign-extended from bit 47).
    #[inline]
    pub fn signed(&self, lane: usize) -> i64 {
        (i64::from(self.hi_mid[lane]) << 16) | i64::from(self.lo[lane])
    }

    /// Overwrite a lane's full 48-bit accumulator (used by `VMULx`/`VMUDx`
    /// which SET the accumulator). Only the low 48 bits are retained.
    #[inline]
    pub fn set(&mut self, lane: usize, value: i64) {
        self.hi_mid[lane] = (value >> 16) as i32;
        self.lo[lane] = value as u16;
    }

    /// Add into a lane's 48-bit accumulator (used by `VMACx`/`VMADx` which
    /// ACCUMULATE). Wraps within 48 bits.
    #[inline]
    pub fn add(&mut self, lane: usize, delta: i64) {
        self.set(lane, self.signed(lane).wrapping_add(delta));
    }

    /// The LO slice (bits 15..0) of a lane, as a raw 16-bit value.
    #[inline]
    pub fn read_lo(&self, lane: usize) -> u16 {
        self.lo[lane]
    }

    /// The MD slice (bits 31..16) of a lane, as a raw 16-bit value.
    #[inline]
    pub fn read_mid(&self, lane: usize) -> u16 {
        self.hi_mid[lane] as u16
    }

    /// The HI slice (bits 47..32) of a lane, as a raw 16-bit value.
    #[inline]
    pub fn read_hi(&self, lane: usize) -> u16 {
        (self.hi_mid[lane] >> 16) as u16
    }

    /// Write the LO slice of a lane, leaving MD/HI untouched. Used by the
    /// ALU/compare ops that write `acc_lo` as a side effect (RSP-VU-ISA.md
    /// §2, §6.3–§6.6).
    #[inline]
    pub fn write_lo(&mut self, lane: usize, value: u16) {
        self.lo[lane] = value;
    }

    /// [`Self::write_lo`] for every lane, from a register image.
    #[inline]
    pub(crate) fn write_lo_lanes(&mut self, values: &Vec8) {
        self.lo = values.map(|value| value as u16);
    }

    /// The signed 32-bit value `acc[47..16]` (the top 32 bits of the lane,
    /// i.e. HI:MD after dropping LO), used by the unsigned clamps
    /// (RSP-VU-ISA.md §4 mode 2, §6.2 VMADN/VMADL). Sign-extended from bit 47.
    #[inline]
    pub fn read_hi_mid_signed(&self, lane: usize) -> i32 {
        self.hi_mid[lane]
    }

    /// Replace every lane with its product term.
    #[inline(always)]
    pub(crate) fn set_products(&mut self, products: &Products) {
        self.hi_mid = products.hi_mid;
        self.lo = products.lo;
    }

    /// Add a product term into every lane, wrapping within 48 bits.
    #[inline(always)]
    pub(crate) fn add_products(&mut self, products: &Products) {
        for i in 0..LANES {
            let lo = u32::from(self.lo[i]) + u32::from(products.lo[i]);
            self.lo[i] = lo as u16;
            self.hi_mid[i] = self.hi_mid[i]
                .wrapping_add(products.hi_mid[i])
                .wrapping_add((lo >> 16) as i32);
        }
    }

    /// `clamp_signed(acc[47..16])` for every lane (RSP-VU-ISA.md §4 mode 1).
    #[inline(always)]
    pub(crate) fn clamped_signed(&self) -> Vec8 {
        self.hi_mid
            .map(|value| value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
    }

    /// [`clamp_unsigned`] of `acc[47..16]` for every lane.
    #[inline(always)]
    pub(crate) fn clamped_unsigned(&self) -> Vec8 {
        self.hi_mid.map(|value| {
            let in_range = if value > i32::from(i16::MAX) { -1 } else { value as i16 };
            if value < 0 { 0 } else { in_range }
        })
    }

    /// [`clamp_unsigned_low`] for every lane.
    #[inline(always)]
    pub(crate) fn clamped_low(&self) -> Vec8 {
        lanes(|i| {
            let value = self.hi_mid[i];
            let outside = if value < 0 { 0 } else { -1 };
            if value == i32::from(value as i16) { self.lo[i] as i16 } else { outside }
        })
    }

    /// LO of every lane as a register image, with no clamp.
    #[inline(always)]
    pub(crate) fn low_lanes(&self) -> Vec8 {
        self.lo.map(|value| value as i16)
    }
}

/// One 48-bit term per lane, split like [`Accumulator`].
pub(crate) struct Products {
    hi_mid: [i32; LANES],
    lo: [u16; LANES],
}

impl Products {
    /// Terms from each lane's `(acc[47..16], acc[15..0])` contribution.
    #[inline(always)]
    pub(crate) fn from_lanes(vs: &Vec8, vt: &Vec8, term: impl Fn(i16, i16) -> (i32, u16)) -> Self {
        let mut products = Self { hi_mid: [0; LANES], lo: [0; LANES] };
        for i in 0..LANES {
            (products.hi_mid[i], products.lo[i]) = term(vs[i], vt[i]);
        }
        products
    }
}

/// The three RSP flag registers: VCO (carry+ne), VCC (compare/clip lo+hi),
/// VCE (compare extension). See RSP-VU-ISA.md §3. Each is a small bitfield,
/// one bit per lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Flags {
    /// VCO: low byte = carry/borrow (one bit per lane), high byte = "not
    /// equal" (ne). Represented as `u16`, low byte carry, high byte ne.
    pub vco: u16,
    /// VCC: low byte = primary compare/clip-low, high byte = secondary
    /// compare/clip-high (one bit per lane each).
    pub vcc: u16,
    /// VCE: 8 bits, one per lane, the compare-extension bit set by VCH and
    /// consumed by VCL.
    pub vce: u8,
}

/// One predicate per lane: 0 where it is false, -1 where it is true. Masks as
/// wide as the lanes they govern vectorize; `bool` lanes do not.
pub(crate) type LaneMask = [i16; LANES];

/// Build a register image lane by lane.
#[inline(always)]
pub(crate) fn lanes(value: impl Fn(usize) -> i16) -> Vec8 {
    let mut out = [0; LANES];
    for (i, lane) in out.iter_mut().enumerate() {
        *lane = value(i);
    }
    out
}

/// Build a predicate lane by lane.
#[inline(always)]
pub(crate) fn mask(predicate: impl Fn(usize) -> bool) -> LaneMask {
    lanes(|i| if predicate(i) { -1 } else { 0 })
}

/// `mask ? on : off` for every lane.
#[inline(always)]
pub(crate) fn blend(mask: &LaneMask, on: &Vec8, off: &Vec8) -> Vec8 {
    lanes(|i| (on[i] & mask[i]) | (off[i] & !mask[i]))
}

/// The eight lane bits of one flag byte, lane 0 in bit 0.
#[inline(always)]
pub(crate) fn lane_flags(byte: u8) -> LaneMask {
    let mut lanes = [0; LANES];
    lane_flags_into(byte, &mut lanes);
    lanes
}

/// Outlined for the reason [`element_select_into`] is.
#[inline(never)]
fn lane_flags_into(byte: u8, out: &mut LaneMask) {
    let bits = i16::from(byte);
    *out = mask(|i| bits & (1 << i) != 0);
}

/// Pack a predicate back into a flag byte. Inverse of [`lane_flags`].
///
/// Outlined for the reason [`element_select_into`] is: this reduction reads
/// lanes one by one, and inlined it would make its op compute them that way.
#[inline(never)]
pub(crate) fn pack_lane_flags(mask: &LaneMask) -> u8 {
    let mut byte = 0i16;
    for (i, lane) in mask.iter().enumerate() {
        byte |= lane & (1 << i);
    }
    byte as u8
}

/// Read/write helpers for a single lane's bit in a byte-packed flag field.
#[inline]
fn get_bit(field: u16, lane: usize) -> bool {
    (field >> lane) & 1 != 0
}
#[inline]
fn set_bit(field: &mut u16, lane: usize, value: bool) {
    let mask = 1u16 << lane;
    if value {
        *field |= mask;
    } else {
        *field &= !mask;
    }
}

impl Flags {
    // --- VCO: carry (low byte) / ne (high byte) ---

    /// VCO carry bit for `lane` (low byte). Written by `VADDC`/`VSUBC`, read
    /// as carry-in by `VADD`/`VSUB` and by the compares/clips.
    #[inline]
    pub fn vco_carry(&self, lane: usize) -> bool {
        get_bit(self.vco, lane)
    }
    #[inline]
    pub fn set_vco_carry(&mut self, lane: usize, value: bool) {
        set_bit(&mut self.vco, lane, value);
    }

    /// VCO "not equal" bit for `lane` (high byte, so lane + 8).
    #[inline]
    pub fn vco_ne(&self, lane: usize) -> bool {
        get_bit(self.vco, lane + 8)
    }
    #[inline]
    pub fn set_vco_ne(&mut self, lane: usize, value: bool) {
        set_bit(&mut self.vco, lane + 8, value);
    }

    // --- VCC: compare/clip low (low byte) / high (high byte) ---

    /// VCC low bit for `lane` (primary compare / clip-low).
    #[inline]
    pub fn vcc_low(&self, lane: usize) -> bool {
        get_bit(self.vcc, lane)
    }
    #[inline]
    pub fn set_vcc_low(&mut self, lane: usize, value: bool) {
        set_bit(&mut self.vcc, lane, value);
    }

    /// VCC high bit for `lane` (secondary compare / clip-high).
    #[inline]
    pub fn vcc_high(&self, lane: usize) -> bool {
        get_bit(self.vcc, lane + 8)
    }
    #[inline]
    pub fn set_vcc_high(&mut self, lane: usize, value: bool) {
        set_bit(&mut self.vcc, lane + 8, value);
    }

    // --- VCE: 8-bit compare extension ---

    /// VCE bit for `lane`.
    #[inline]
    pub fn vce(&self, lane: usize) -> bool {
        (self.vce >> lane) & 1 != 0
    }
    #[inline]
    pub fn set_vce(&mut self, lane: usize, value: bool) {
        let mask = 1u8 << lane;
        if value {
            self.vce |= mask;
        } else {
            self.vce &= !mask;
        }
    }

    /// Clear both VCO bytes for a lane (compares/clips do this after
    /// consuming the flags — RSP-VU-ISA.md §6.3, §6.6, §6.7).
    #[inline]
    pub fn clear_vco_lane(&mut self, lane: usize) {
        self.set_vco_carry(lane, false);
        self.set_vco_ne(lane, false);
    }
}

/// The complete VU state the op impls operate on: register file, accumulator,
/// flags, and the reciprocal/inverse-sqrt div latch. This is the single
/// `&mut self` an op receives (plus the operand register references the
/// generated call passes).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct VuState {
    /// The 32-register vector file. Named `regs` here; the generated-call
    /// analogue accesses `vpu.r[n]` — an adapter layer maps `rsp.vpu.r` onto
    /// `state.regs.r` in the ops/dispatch phase.
    pub regs: VuRegs,
    /// The 48-bit-per-lane accumulator.
    pub acc: Accumulator,
    /// VCO/VCC/VCE flags.
    pub flags: Flags,
    /// The 16-bit "high input" latch for the two-instruction VRCP/VRSQ
    /// sequence: `VRCPH`/`VRSQH` write it (the high 16 of the 32-bit
    /// operand), the following `VRCPL`/`VRSQL` consumes it. See
    /// RSP-VU-ISA.md §6.12.
    pub div_in: u16,
    /// Whether `div_in` currently holds a latched high half (set by a
    /// preceding `…H`, cleared after the paired `…L`/single op consumes it).
    /// The single-precision `VRCP`/`VRSQ` form treats the high half as 0.
    pub div_in_loaded: bool,
    /// The 16-bit "high output" latch: the high 16 of the last computed
    /// reciprocal/inverse-sqrt result, emitted by the next `VRCPH`/`VRSQH`.
    pub div_out: u16,
}

impl VuState {
    /// Fresh zeroed VU state.
    pub fn new() -> Self {
        VuState::default()
    }
}

// ---------------------------------------------------------------------------
// Element selection (RSP-VU-ISA.md §5)
// ---------------------------------------------------------------------------

/// The source lane `vt` reads for destination lane `i` under element modifier
/// `e` (0..15). Reproduces the shuffle table in RSP-VU-ISA.md §5:
/// - `e = 0 | 1`  → identity (`src = i`)
/// - `e = 2 | 3`  → quarter broadcast (keep the pair, pick lo/hi by `e & 1`)
/// - `e = 4..=7`  → half broadcast (keep the group of 4, pick by `e & 3`)
/// - `e = 8..=15` → whole broadcast of lane `e - 8`
#[inline]
pub fn element_source(e: usize, i: usize) -> usize {
    match e & 0xF {
        0 | 1 => i,
        2 | 3 => (i & !1) | (e & 1),
        4..=7 => (i & !3) | (e & 3),
        _ => (e & 0xF) - 8, // 8..=15
    }
}

/// Produce the element-selected view of `vt` for modifier `e`: for each lane
/// `i`, `out[i] = vt[element_source(e, i)]`. This is the ONE helper every
/// `Vt`-consuming op calls (RSP-VU-ISA.md §5).
///
#[inline]
pub fn element_select(vt: &Vec8, e: usize) -> Vec8 {
    let mut selected = [0; LANES];
    element_select_into(vt, e, &mut selected);
    selected
}

/// Outlined, and returning through memory, so the op bodies see one opaque
/// vector. Inlined, its branches would hand them eight separate lane values,
/// which the compiler does not regroup, and every op would compile to scalar
/// code. One arm per modifier shape keeps each shuffle a constant permute.
#[inline(never)]
fn element_select_into(vt: &Vec8, e: usize, selected: &mut Vec8) {
    let quarter = |k: usize| lanes(|i| vt[(i & 6) + k]);
    let half = |k: usize| lanes(|i| vt[(i & 4) + k]);
    *selected = match e & 0xF {
        0 | 1 => *vt,
        2 => quarter(0),
        3 => quarter(1),
        4 => half(0),
        5 => half(1),
        6 => half(2),
        7 => half(3),
        whole => [vt[whole - 8]; LANES],
    };
}

/// The single source lane a scalar op (VRCP/VRSQ/VMOV) reads from `vt` for a
/// given element field `e`. Scalar VMOV/VRCP/VRSQ instructions interpret the
/// field as a direct element number, independent of the destination element
/// (`de`), so the source is simply `e & 7` rather than the arithmetic-op
/// element-selection shuffle.
#[inline]
pub fn scalar_source_lane(e: usize, _de: usize) -> usize {
    e & 7
}

// ---------------------------------------------------------------------------
// Clamp / saturation modes (RSP-VU-ISA.md §4)
// ---------------------------------------------------------------------------

/// Signed clamp of a wide value to `i16` range `[-32768, 32767]`
/// (RSP-VU-ISA.md §4 mode 1). Returns the clamped value as `i16`.
#[inline]
pub fn clamp_signed(value: i64) -> i16 {
    if value > i16::MAX as i64 {
        i16::MAX
    } else if value < i16::MIN as i64 {
        i16::MIN
    } else {
        value as i16
    }
}

/// Unsigned fractional clamp used by `VMULU`/`VMACU`. Their signed product is
/// interpreted as an unsigned fraction: negative accumulators clamp to zero,
/// positive values whose MD sign bit is set clamp to `0xFFFF`, and the
/// remaining positive range returns MD. This is the HI/MD sign test in
/// CEN64's `rsp_vmacf_vmacu`, not an ordinary 0..=65535 integer clamp.
#[inline]
pub fn clamp_unsigned(value: i64) -> u16 {
    if value < 0 {
        0x0000
    } else if value > i16::MAX as i64 {
        0xFFFF
    } else {
        (value & 0xFFFF) as u16
    }
}

/// The low-slice clamp used by `VMADN`/`VMADL`. LO is returned only when HI is
/// a sign extension of MD. Otherwise negative overflow clamps to zero and
/// positive overflow to `0xFFFF` (SGI guide's `Clamp_Signed(ACC15..0)`,
/// independently structured as CEN64's `rsp_uclamp_acc`).
#[inline]
pub fn clamp_unsigned_low(acc: &Accumulator, lane: usize) -> u16 {
    let hi = acc.read_hi(lane) as i16;
    let mid = acc.read_mid(lane) as i16;
    if hi == (mid >> 15) {
        acc.read_lo(lane)
    } else if hi < 0 {
        0
    } else {
        0xFFFF
    }
}

fn64_runtime::state_struct!(VuRegs { r });
fn64_runtime::state_struct!(Accumulator { hi_mid, lo });
fn64_runtime::state_struct!(Flags { vco, vcc, vce });
fn64_runtime::state_struct!(VuState { regs, acc, flags, div_in, div_in_loaded, div_out });

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_identity_e0_and_e1() {
        let vt = [10, 20, 30, 40, 50, 60, 70, 80];
        assert_eq!(element_select(&vt, 0), vt);
        assert_eq!(element_select(&vt, 1), vt);
    }

    #[test]
    fn element_select_agrees_with_element_source_for_every_modifier() {
        let vt = [10, 11, 12, 13, 14, 15, 16, 17];
        for e in 0..32 {
            let expected = core::array::from_fn(|i| vt[element_source(e, i)]);
            assert_eq!(element_select(&vt, e), expected, "e={e}");
        }
    }

    #[test]
    fn lane_flags_round_trip_every_byte() {
        for byte in 0..=u8::MAX {
            let lanes = lane_flags(byte);
            assert!((0..8).all(|i| lanes[i] == -i16::from((byte >> i) & 1)));
            assert_eq!(pack_lane_flags(&lanes), byte);
        }
    }

    #[test]
    fn element_quarter_broadcast() {
        let vt = [0, 1, 2, 3, 4, 5, 6, 7];
        // e=2 (0q): pairs (0,0,2,2,4,4,6,6)
        assert_eq!(element_select(&vt, 2), [0, 0, 2, 2, 4, 4, 6, 6]);
        // e=3 (1q): pairs (1,1,3,3,5,5,7,7)
        assert_eq!(element_select(&vt, 3), [1, 1, 3, 3, 5, 5, 7, 7]);
    }

    #[test]
    fn element_half_broadcast() {
        let vt = [0, 1, 2, 3, 4, 5, 6, 7];
        // e=4 (0h): (0,0,0,0,4,4,4,4)
        assert_eq!(element_select(&vt, 4), [0, 0, 0, 0, 4, 4, 4, 4]);
        // e=5 (1h): (1,1,1,1,5,5,5,5)
        assert_eq!(element_select(&vt, 5), [1, 1, 1, 1, 5, 5, 5, 5]);
        // e=6 (2h): (2,2,2,2,6,6,6,6)
        assert_eq!(element_select(&vt, 6), [2, 2, 2, 2, 6, 6, 6, 6]);
        // e=7 (3h): (3,3,3,3,7,7,7,7)
        assert_eq!(element_select(&vt, 7), [3, 3, 3, 3, 7, 7, 7, 7]);
    }

    #[test]
    fn element_whole_broadcast() {
        let vt = [0, 1, 2, 3, 4, 5, 6, 7];
        for lane in 0..8 {
            let e = 8 + lane;
            assert_eq!(element_select(&vt, e), [vt[lane]; 8], "e={e}");
        }
    }

    #[test]
    fn accumulator_set_and_slices() {
        let mut acc = Accumulator::default();
        // 0x1234_5678_9ABC across HI:MD:LO
        acc.set(0, 0x1234_5678_9ABC);
        assert_eq!(acc.read_hi(0), 0x1234);
        assert_eq!(acc.read_mid(0), 0x5678);
        assert_eq!(acc.read_lo(0), 0x9ABC);
        assert_eq!(acc.signed(0), 0x1234_5678_9ABC);
    }

    #[test]
    fn accumulator_negative_sign_extends() {
        let mut acc = Accumulator::default();
        // -1 in 48-bit two's complement is 0xFFFF_FFFF_FFFF.
        acc.set(0, -1);
        assert_eq!(acc.read_hi(0), 0xFFFF);
        assert_eq!(acc.read_mid(0), 0xFFFF);
        assert_eq!(acc.read_lo(0), 0xFFFF);
        assert_eq!(acc.signed(0), -1);
    }

    #[test]
    fn accumulator_add_wraps_within_48_bits() {
        let mut acc = Accumulator::default();
        acc.set(0, 0x7FFF_FFFF_FFFF); // max positive 48-bit
        acc.add(0, 1); // overflow to min negative
        assert_eq!(acc.signed(0), -(1i64 << 47));
    }

    #[test]
    fn accumulator_write_lo_preserves_hi_mid() {
        let mut acc = Accumulator::default();
        acc.set(0, 0x1111_2222_3333);
        acc.write_lo(0, 0xBEEF);
        assert_eq!(acc.read_hi(0), 0x1111);
        assert_eq!(acc.read_mid(0), 0x2222);
        assert_eq!(acc.read_lo(0), 0xBEEF);
    }

    #[test]
    fn clamp_signed_saturates() {
        assert_eq!(clamp_signed(0x7FFF), 0x7FFF);
        assert_eq!(clamp_signed(0x8000), i16::MAX);
        assert_eq!(clamp_signed(-0x8000), i16::MIN);
        assert_eq!(clamp_signed(-0x8001), i16::MIN);
        assert_eq!(clamp_signed(100), 100);
    }

    #[test]
    fn clamp_unsigned_rule() {
        assert_eq!(clamp_unsigned(-1), 0x0000);
        assert_eq!(clamp_unsigned(0x1234), 0x1234);
        assert_eq!(clamp_unsigned(0x7FFF), 0x7FFF);
        assert_eq!(clamp_unsigned(0x8000), 0xFFFF);
    }

    #[test]
    fn clamp_unsigned_low_decides_by_hi_mid() {
        let mut acc = Accumulator::default();
        // A sign-extended negative accumulator is in range and returns LO.
        acc.set(0, -1);
        assert_eq!(clamp_unsigned_low(&acc, 0), 0xFFFF);
        // Positive and negative HI/MD sign mismatches clamp outward.
        acc.set(0, 0x1_0000_0000); // top32 = 0x1_0000
        assert_eq!(clamp_unsigned_low(&acc, 0), 0xFFFF);
        acc.set(0, -(0x8001i64 << 16));
        assert_eq!(clamp_unsigned_low(&acc, 0), 0x0000);
        // in range -> raw acc_lo
        acc.set(0, 0x0000_1234_5678); // top32 = 0x1234, lo = 0x5678
        assert_eq!(clamp_unsigned_low(&acc, 0), 0x5678);
    }

    #[test]
    fn flags_vco_carry_and_ne_are_independent_bytes() {
        let mut f = Flags::default();
        f.set_vco_carry(3, true);
        f.set_vco_ne(3, true);
        assert!(f.vco_carry(3));
        assert!(f.vco_ne(3));
        assert!(!f.vco_carry(4));
        f.clear_vco_lane(3);
        assert!(!f.vco_carry(3));
        assert!(!f.vco_ne(3));
    }

    #[test]
    fn flags_vcc_low_high_and_vce() {
        let mut f = Flags::default();
        f.set_vcc_low(0, true);
        f.set_vcc_high(7, true);
        f.set_vce(2, true);
        assert!(f.vcc_low(0));
        assert!(f.vcc_high(7));
        assert!(!f.vcc_high(0));
        assert!(f.vce(2));
        assert!(!f.vce(3));
    }
}
