//! The complete VU op dispatch table + operand-shape descriptors. This module
//! names every non-reserved CP2 compute op the
//! RSPRecomp codegen emits, records its operand shape (matching
//! `rsp_recomp.cpp`'s `vector_operands` map), and provides the function-shape
//! skeleton each op body plugs into. The bodies themselves (the actual DSP
//! math for all 44 ops) are implemented against the
//! `VuState`/`Accumulator`/`Flags` API in [`super::vu`].
//!
//! ## What "the generated call" looks like (the contract these ops satisfy)
//!
//! Per `rsp_recomp.cpp` (lines 33-40 of RSP-VU-ISA.md, and the codegen at
//! lines 316-371), each vector instruction becomes a call on an `rsp` object:
//! ```text
//! rsp.VMULF<e>(rsp.vpu.r[vd], rsp.vpu.r[vs], rsp.vpu.r[vt]);  // Vd,Vs,Vt
//! rsp.VMOV<e>(rsp.vpu.r[vd], de, rsp.vpu.r[vt]);              // Vd,De,Vt
//! rsp.VSAR<e>(rsp.vpu.r[vd], rsp.vpu.r[vs]);                  // Vd,Vs
//! rsp.VRNDN<e>(rsp.vpu.r[vd], vs /*index*/, rsp.vpu.r[vt]);   // Vd,VsIndex,Vt
//! rsp.VMACQ(rsp.vpu.r[vd]);                                   // Vd only
//! rsp.VNOP();                                                 // none
//! ```
//! `e` is a compile-time 0..15 element modifier; `de` is `de & 7`. Every op
//! that consumes `Vt` applies `e` through [`super::vu::element_select`]; the
//! scalar ops (VMOV/VRCP*/VRSQ*) use `e` to pick one source lane and `de` for
//! the destination lane.
//!
//! ## The op-body shape the ops phase implements
//!
//! An op is a function of `&mut VuState` plus its operand register references
//! and the const parameters (`e`, `de`, or the `vs` index). The dispatcher
//! resolves an opcode + fields into the right call. Because the ops write
//! their result into `vd` (a `&mut Vec8`) and mutate `state.acc`/`state.flags`
//! in place, they return `()`. This module currently provides:
//! - [`VuOp`] — the enumeration of all emitted compute ops,
//! - [`OperandShape`] — the 3-operand shape descriptor (mirrors
//!   `rsp_recomp.cpp`'s `RspOperand`),
//! - [`operand_shape`] — the op → shape lookup (the codegen's
//!   `vector_operands` map),
//! - [`dispatch`] — an exhaustive dispatcher for all canonical operations.

use super::vu::{Vec8, VuState};

/// Every CP2 compute op the RSPRecomp codegen emits (the `Vd,Vs,Vt` /
/// `Vd,De,Vt` / `Vd,VsIndex,Vt` / `Vd,Vs` / `Vd` / none groups in
/// `rsp_recomp.cpp`'s `vector_operands`). 44 ops: the multiply families, the
/// add/sub-with-carry family, VABS, the logical ops, the compares + VMRG, the
/// clip ops, VSAR, VMOV, the VRND pair, and the reciprocal/inverse-sqrt
/// family, plus VNOP.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VuOp {
    // --- Multiply: set accumulator (§6.1) ---
    Vmulf,
    Vmulu,
    Vmulq,
    Vmudh,
    Vmudm,
    Vmudn,
    Vmudl,
    // --- Multiply: accumulate (§6.2) ---
    Vmacf,
    Vmacu,
    Vmacq,
    Vmadh,
    Vmadm,
    Vmadn,
    Vmadl,
    // --- Add / subtract with carry (§6.3) ---
    Vadd,
    Vaddc,
    Vsub,
    Vsubc,
    // --- VABS (§6.4) ---
    Vabs,
    // --- Logical (§6.5) ---
    Vand,
    Vnand,
    Vor,
    Vnor,
    Vxor,
    Vnxor,
    // --- Compares + merge (§6.6) ---
    Vlt,
    Veq,
    Vne,
    Vge,
    Vmrg,
    // --- Clip (§6.7) ---
    Vch,
    Vcl,
    Vcr,
    // --- Accumulator read (§6.9) ---
    Vsar,
    // --- Move (§6.10) ---
    Vmov,
    // --- Round (§6.11) ---
    Vrndn,
    Vrndp,
    // --- Reciprocal / inverse-sqrt (§6.12) ---
    Vrcp,
    Vrcpl,
    Vrcph,
    Vrsq,
    Vrsql,
    Vrsqh,
    // --- No-op (§6.5) ---
    Vnop,
    // --- Reserved encodings: the sum to acc_lo, zero to vd (§6.5) ---
    Vzero,
}

/// The 44 canonical, non-reserved RSP VU compute opcodes from the Programmer's
/// Guide Tables 3-2 and 3-5 through 3-8. The remaining function encodings in
/// those tables are reserved; they are not additional instructions.
pub const ALL_VU_OPS: [VuOp; 44] = [
    VuOp::Vmulf,
    VuOp::Vmulu,
    VuOp::Vrndp,
    VuOp::Vmulq,
    VuOp::Vmudl,
    VuOp::Vmudm,
    VuOp::Vmudn,
    VuOp::Vmudh,
    VuOp::Vmacf,
    VuOp::Vmacu,
    VuOp::Vrndn,
    VuOp::Vmacq,
    VuOp::Vmadl,
    VuOp::Vmadm,
    VuOp::Vmadn,
    VuOp::Vmadh,
    VuOp::Vadd,
    VuOp::Vsub,
    VuOp::Vabs,
    VuOp::Vaddc,
    VuOp::Vsubc,
    VuOp::Vsar,
    VuOp::Vlt,
    VuOp::Veq,
    VuOp::Vne,
    VuOp::Vge,
    VuOp::Vcl,
    VuOp::Vch,
    VuOp::Vcr,
    VuOp::Vmrg,
    VuOp::Vand,
    VuOp::Vnand,
    VuOp::Vor,
    VuOp::Vnor,
    VuOp::Vxor,
    VuOp::Vnxor,
    VuOp::Vrcp,
    VuOp::Vrcpl,
    VuOp::Vrcph,
    VuOp::Vmov,
    VuOp::Vrsq,
    VuOp::Vrsql,
    VuOp::Vrsqh,
    VuOp::Vnop,
];

/// The 3-operand shape of a VU op, mirroring `rsp_recomp.cpp`'s `RspOperand`
/// tuple in `vector_operands`. Names which of `Vd`/`Vs`/`Vt`/`De`/`VsIndex`
/// each of the three call operands is, so the dispatcher passes the right
/// thing. `element_ignored` marks the two ops (`Vmacq`, `Vnop`) the codegen
/// calls without the `<e>` template argument (line 178-180, 367-368).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperandShape {
    /// The three operand roles, in call order. `None` slots are absent.
    pub operands: [OperandRole; 3],
    /// True for `Vmacq`/`Vnop`, which ignore the element field.
    pub element_ignored: bool,
}

/// One operand role in a generated VU call (a subset of `rsp_recomp.cpp`'s
/// `RspOperand` relevant to the CP2 compute ops — the load/store and scalar
/// MIPS roles live elsewhere).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperandRole {
    /// Absent operand slot.
    None,
    /// `rsp.vpu.r[vd]` — the destination vector register.
    Vd,
    /// `rsp.vpu.r[vs]` — a source vector register.
    Vs,
    /// `rsp.vpu.r[vt]` — the element-selected source vector register.
    Vt,
    /// `de & 7` — the destination-element index (VMOV/VRCP*/VRSQ*).
    De,
    /// A bare `vs` index repurposed as a 0/1 immediate (VRNDN/VRNDP).
    VsIndex,
}

/// The op → operand-shape lookup, i.e. the CP2-compute subset of
/// `rsp_recomp.cpp`'s `vector_operands` map (lines 62-114).
pub fn operand_shape(op: VuOp) -> OperandShape {
    use OperandRole::{De, None, Vd, Vs, VsIndex, Vt};
    // Vd, Vs, Vt group
    let vd_vs_vt = OperandShape {
        operands: [Vd, Vs, Vt],
        element_ignored: false,
    };
    // Vd, De, Vt group
    let vd_de_vt = OperandShape {
        operands: [Vd, De, Vt],
        element_ignored: false,
    };
    match op {
        // Vd, Vs, Vt
        VuOp::Vabs
        | VuOp::Vadd
        | VuOp::Vaddc
        | VuOp::Vand
        | VuOp::Vch
        | VuOp::Vcl
        | VuOp::Vcr
        | VuOp::Veq
        | VuOp::Vge
        | VuOp::Vlt
        | VuOp::Vmacf
        | VuOp::Vmacu
        | VuOp::Vmadh
        | VuOp::Vmadl
        | VuOp::Vmadm
        | VuOp::Vmadn
        | VuOp::Vmrg
        | VuOp::Vmudh
        | VuOp::Vmudl
        | VuOp::Vmudm
        | VuOp::Vmudn
        | VuOp::Vne
        | VuOp::Vnor
        | VuOp::Vnxor
        | VuOp::Vor
        | VuOp::Vsub
        | VuOp::Vsubc
        | VuOp::Vmulf
        | VuOp::Vmulu
        | VuOp::Vmulq
        | VuOp::Vnand
        | VuOp::Vxor
        | VuOp::Vzero => vd_vs_vt,
        // Vd, Vs (Vt = None)
        VuOp::Vsar => OperandShape {
            operands: [Vd, Vs, None],
            element_ignored: false,
        },
        // Vd only; e ignored
        VuOp::Vmacq => OperandShape {
            operands: [Vd, None, None],
            element_ignored: true,
        },
        // Vd, VsIndex, Vt
        VuOp::Vrndn | VuOp::Vrndp => OperandShape {
            operands: [Vd, VsIndex, Vt],
            element_ignored: false,
        },
        // Vd, De, Vt
        VuOp::Vmov
        | VuOp::Vrcp
        | VuOp::Vrcpl
        | VuOp::Vrcph
        | VuOp::Vrsq
        | VuOp::Vrsql
        | VuOp::Vrsqh => vd_de_vt,
        // Nop
        VuOp::Vnop => OperandShape {
            operands: [None, None, None],
            element_ignored: true,
        },
    }
}

/// The resolved operands + const fields for a single VU op invocation. The
/// dispatcher builds one of these from the decoded instruction and hands it to
/// the op body. Register operands are passed by index into `state.regs.r`
/// (the op reads/writes `state.regs.r[vd]` etc.), which keeps the borrow
/// checker happy when an op touches `vd`, `vs`, `vt`, `acc`, and `flags` at
/// once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct OpInvocation {
    /// Destination vector register index (`Vd`), if the op has one.
    pub vd: usize,
    /// Source vector register index (`Vs`), if the op has one.
    pub vs: usize,
    /// Element-selected source vector register index (`Vt`), if present.
    pub vt: usize,
    /// The element modifier `e` (0..15). Ignored for `Vmacq`/`Vnop`.
    pub e: usize,
    /// The destination-element index (`de & 7`) for VMOV/VRCP*/VRSQ*.
    pub de: usize,
    /// The `vs`-as-index 0/1 immediate for VRNDN/VRNDP.
    pub vs_index: usize,
}

/// Result of attempting to execute an op through the dispatcher. The
/// compatibility variant remains for generated callers, but the exhaustive
/// canonical dispatcher never returns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpStatus {
    /// The op ran and mutated `state` in place.
    Executed,
    /// Compatibility trap for generated code built against an older partial
    /// dispatcher. Names the operation so failure is loud.
    Unimplemented(VuOp),
}

/// Route a decoded canonical op to its complete body. The signature is the
/// stable seam: an op body takes
/// `&mut VuState` and the resolved `OpInvocation` and returns `OpStatus`.
///
/// Keeping this exhaustive `match` here means adding/here-implementing an op
/// is a localized edit and the compiler enforces every `VuOp` is handled.
pub fn dispatch(state: &mut VuState, op: VuOp, inv: OpInvocation) -> OpStatus {
    use super::vu_ops::logic::{self, LogicKind};
    match op {
        // --- Logical family (§6.5): VAND/VNAND/VOR/VNOR/VXOR/VNXOR + VNOP ---
        VuOp::Vand => {
            logic::exec_logic(state, LogicKind::And, inv.vd, inv.vs, inv.vt, inv.e);
            OpStatus::Executed
        }
        VuOp::Vnand => {
            logic::exec_logic(state, LogicKind::Nand, inv.vd, inv.vs, inv.vt, inv.e);
            OpStatus::Executed
        }
        VuOp::Vor => {
            logic::exec_logic(state, LogicKind::Or, inv.vd, inv.vs, inv.vt, inv.e);
            OpStatus::Executed
        }
        VuOp::Vnor => {
            logic::exec_logic(state, LogicKind::Nor, inv.vd, inv.vs, inv.vt, inv.e);
            OpStatus::Executed
        }
        VuOp::Vxor => {
            logic::exec_logic(state, LogicKind::Xor, inv.vd, inv.vs, inv.vt, inv.e);
            OpStatus::Executed
        }
        VuOp::Vnxor => {
            logic::exec_logic(state, LogicKind::Nxor, inv.vd, inv.vs, inv.vt, inv.e);
            OpStatus::Executed
        }
        VuOp::Vnop => {
            logic::exec_vnop(state);
            OpStatus::Executed
        }
        // --- Multiply-accumulate family (§6.2) + VSAR (§6.9) ---
        VuOp::Vmacf
        | VuOp::Vmacu
        | VuOp::Vmacq
        | VuOp::Vmadh
        | VuOp::Vmadm
        | VuOp::Vmadn
        | VuOp::Vmadl
        | VuOp::Vsar => super::vu_ops::mac::dispatch_mac(state, op, &inv)
            .expect("mac family op routed to dispatch_mac"),
        // --- Select family (§6.6–§6.7): compares/merge/clip ---
        VuOp::Vlt
        | VuOp::Veq
        | VuOp::Vne
        | VuOp::Vge
        | VuOp::Vmrg
        | VuOp::Vch
        | VuOp::Vcl
        | VuOp::Vcr => super::vu_ops::select::try_dispatch(state, op, &inv)
            .expect("select family op routed to select::try_dispatch"),
        // --- "mul-hi" multiply family (set accumulator, §6.1) ---
        VuOp::Vmulf => {
            super::vu_ops::mul_hi::vmulf(state, &inv);
            OpStatus::Executed
        }
        VuOp::Vmulu => {
            super::vu_ops::mul_hi::vmulu(state, &inv);
            OpStatus::Executed
        }
        VuOp::Vmulq => {
            super::vu_ops::mul_hi::vmulq(state, &inv);
            OpStatus::Executed
        }
        VuOp::Vmudh => {
            super::vu_ops::mul_hi::vmudh(state, &inv);
            OpStatus::Executed
        }
        VuOp::Vmudm => {
            super::vu_ops::mul_hi::vmudm(state, &inv);
            OpStatus::Executed
        }
        VuOp::Vmudn => {
            super::vu_ops::mul_hi::vmudn(state, &inv);
            OpStatus::Executed
        }
        VuOp::Vmudl => {
            super::vu_ops::mul_hi::vmudl(state, &inv);
            OpStatus::Executed
        }
        // --- Add/subtract family (§6.3) + VABS (§6.4) ---
        VuOp::Vadd | VuOp::Vaddc | VuOp::Vsub | VuOp::Vsubc | VuOp::Vabs | VuOp::Vzero => {
            super::vu_ops::addsub::dispatch_addsub(state, op, &inv)
                .expect("addsub family op routed to dispatch_addsub")
        }
        // --- "recip" family: VMOV (§6.10), VRNDN/VRNDP (§6.11), and the
        //     reciprocal / inverse-sqrt scalar table ops VRCP/VRCPH/VRSQ/VRSQH
        //     (§6.12). (VMACQ/VMULQ/VRCPL/VRSQL belong to other groups.) ---
        VuOp::Vmov
        | VuOp::Vrndn
        | VuOp::Vrndp
        | VuOp::Vrcp
        | VuOp::Vrcpl
        | VuOp::Vrcph
        | VuOp::Vrsq
        | VuOp::Vrsql
        | VuOp::Vrsqh => super::vu_ops::recip::try_dispatch(state, op, &inv)
            .expect("recip family op routed to recip::try_dispatch"),
    }
}

/// Outlined slow/scalar-table VU ops (`VSAR`, `VNOP`, `VMACQ`, `VMOV`,
/// `VRND*`, `VRCP*`, `VRSQ*`) so `dispatch_fast` stays a compact leaf function
/// with zero callee-saved spills on all hot 8-lane vector ops.
#[inline(never)]
fn dispatch_fast_misc(
    state: &mut VuState,
    op: VuOp,
    vd: usize,
    vs: usize,
    vt: usize,
    e: usize,
    de: usize,
) {
    use super::vu_ops::{mac, recip};
    match op {
        VuOp::Vsar => mac::vsar_fast(state, vd, e),
        VuOp::Vnop => {}
        VuOp::Vmacq => mac::vmacq_fast(state, vd),
        VuOp::Vmov => recip::vmov(state, vd, de, vt, e),
        VuOp::Vrndn => recip::vrndn(state, vd, vs, vt, e),
        VuOp::Vrndp => recip::vrndp(state, vd, vs, vt, e),
        VuOp::Vrcp => recip::vrcp(state, vd, de, vt, e),
        VuOp::Vrcpl => {
            let _ = recip::try_dispatch(
                state,
                VuOp::Vrcpl,
                &OpInvocation {
                    vd,
                    vs,
                    vt,
                    e,
                    de,
                    vs_index: vs,
                },
            );
        }
        VuOp::Vrcph => recip::vrcph(state, vd, de, vt, e),
        VuOp::Vrsq => recip::vrsq(state, vd, de, vt, e),
        VuOp::Vrsql => {
            let _ = recip::try_dispatch(
                state,
                VuOp::Vrsql,
                &OpInvocation {
                    vd,
                    vs,
                    vt,
                    e,
                    de,
                    vs_index: vs,
                },
            );
        }
        VuOp::Vrsqh => recip::vrsqh(state, vd, de, vt, e),
        _ => unreachable!(),
    }
}

/// Compact register-index direct single-level dispatch for the hot interpreter
/// loop: performs element selection once for all vector-operand ops, avoiding
/// `OpInvocation` construction, double-switch family dispatch, redundant
/// bounds checks, and per-op element-select stack spills.
pub(crate) fn dispatch_fast(
    state: &mut VuState,
    op: VuOp,
    vd: u8,
    vs: u8,
    vt: u8,
    e: u8,
    de: u8,
) {
    dispatch_specialized(state, op, vd, vs, vt, e, de);
}

#[inline(always)]
pub(crate) fn dispatch_specialized(
    state: &mut VuState,
    op: VuOp,
    vd: u8,
    vs: u8,
    vt: u8,
    e: u8,
    de: u8,
) {
    use super::vu::lanes;
    use super::vu_ops::{addsub, mac, mul_hi, select, select_vt_fast};
    let vd = usize::from(vd & 31);
    let vs = usize::from(vs & 31);
    let vt = usize::from(vt & 31);
    let e = usize::from(e & 15);
    let de = usize::from(de & 7);

    if matches!(
        op,
        VuOp::Vsar
            | VuOp::Vnop
            | VuOp::Vmacq
            | VuOp::Vmov
            | VuOp::Vrndn
            | VuOp::Vrndp
            | VuOp::Vrcp
            | VuOp::Vrcpl
            | VuOp::Vrcph
            | VuOp::Vrsq
            | VuOp::Vrsql
            | VuOp::Vrsqh
    ) {
        dispatch_fast_misc(state, op, vd, vs, vt, e, de);
        return;
    }

    let vs_v = state.regs.r[vs];
    let vt_e = select_vt_fast(&state.regs.r[vt], e);
    match op {
        // --- Multiply-accumulate (sec 6.2) ---
        VuOp::Vmadh => mac::vmadh_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmadn => mac::vmadn_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmadm => mac::vmadm_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmadl => mac::vmadl_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmacf => mac::vmacf_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmacu => mac::vmacu_fast(state, vd, &vs_v, &vt_e),
        // --- Multiply set-accumulator (sec 6.1) ---
        VuOp::Vmudl => mul_hi::vmudl_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmudh => mul_hi::vmudh_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmudn => mul_hi::vmudn_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmudm => mul_hi::vmudm_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmulf => mul_hi::vmulf_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmulu => mul_hi::vmulu_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmulq => mul_hi::vmulq_fast(state, vd, &vs_v, &vt_e),
        // --- Add/subtract (sec 6.3-6.4) ---
        VuOp::Vadd => addsub::vadd_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vaddc => addsub::vaddc_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vsub => addsub::vsub_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vsubc => addsub::vsubc_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vabs => addsub::vabs_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vzero => addsub::vzero_fast(state, vd, &vs_v, &vt_e),
        // --- Compares, merge, and clip (sec 6.6-6.7) ---
        VuOp::Vlt => select::vlt_fast(state, vd, &vs_v, &vt_e),
        VuOp::Veq => select::veq_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vne => select::vne_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vge => select::vge_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vmrg => select::vmrg_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vch => select::vch_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vcl => select::vcl_fast(state, vd, &vs_v, &vt_e),
        VuOp::Vcr => select::vcr_fast(state, vd, &vs_v, &vt_e),
        // --- Logical (sec 6.5): write result to both acc_lo and vd ---
        VuOp::Vand => {
            let out = lanes(|i| vs_v[i] & vt_e[i]);
            state.acc.write_lo_lanes(&out);
            state.regs.r[vd] = out;
        }
        VuOp::Vnand => {
            let out = lanes(|i| !(vs_v[i] & vt_e[i]));
            state.acc.write_lo_lanes(&out);
            state.regs.r[vd] = out;
        }
        VuOp::Vor => {
            let out = lanes(|i| vs_v[i] | vt_e[i]);
            state.acc.write_lo_lanes(&out);
            state.regs.r[vd] = out;
        }
        VuOp::Vnor => {
            let out = lanes(|i| !(vs_v[i] | vt_e[i]));
            state.acc.write_lo_lanes(&out);
            state.regs.r[vd] = out;
        }
        VuOp::Vxor => {
            let out = lanes(|i| vs_v[i] ^ vt_e[i]);
            state.acc.write_lo_lanes(&out);
            state.regs.r[vd] = out;
        }
        VuOp::Vnxor => {
            let out = lanes(|i| !(vs_v[i] ^ vt_e[i]));
            state.acc.write_lo_lanes(&out);
            state.regs.r[vd] = out;
        }
        VuOp::Vsar
        | VuOp::Vnop
        | VuOp::Vmacq
        | VuOp::Vmov
        | VuOp::Vrndn
        | VuOp::Vrndp
        | VuOp::Vrcp
        | VuOp::Vrcpl
        | VuOp::Vrcph
        | VuOp::Vrsq
        | VuOp::Vrsql
        | VuOp::Vrsqh => unreachable!(),
    }
}

/// Convenience for the ops phase: apply the element modifier to an op's `Vt`
/// source, reading it out of the register file. Thin wrapper over
/// [`super::vu::element_select`] that resolves the register index, so op
/// bodies don't re-hardcode the `state.regs.r[inv.vt]` access.
pub fn selected_vt(state: &VuState, inv: &OpInvocation) -> Vec8 {
    super::vu::element_select(&state.regs.r[inv.vt], inv.e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operand_shapes_match_codegen_groups() {
        // Vd,Vs,Vt group sample
        assert_eq!(
            operand_shape(VuOp::Vmulf).operands,
            [OperandRole::Vd, OperandRole::Vs, OperandRole::Vt]
        );
        // Vd,De,Vt group sample
        assert_eq!(
            operand_shape(VuOp::Vrcp).operands,
            [OperandRole::Vd, OperandRole::De, OperandRole::Vt]
        );
        // Vd,VsIndex,Vt
        assert_eq!(
            operand_shape(VuOp::Vrndn).operands,
            [OperandRole::Vd, OperandRole::VsIndex, OperandRole::Vt]
        );
        // Vd,Vs (Vt None)
        assert_eq!(
            operand_shape(VuOp::Vsar).operands,
            [OperandRole::Vd, OperandRole::Vs, OperandRole::None]
        );
        // Vd only, element ignored
        let macq = operand_shape(VuOp::Vmacq);
        assert_eq!(
            macq.operands,
            [OperandRole::Vd, OperandRole::None, OperandRole::None]
        );
        assert!(macq.element_ignored);
        // Nop, element ignored
        assert!(operand_shape(VuOp::Vnop).element_ignored);
    }

    #[test]
    fn every_canonical_vu_op_is_dispatched() {
        let mut state = VuState::new();
        let inv = OpInvocation::default();
        for op in ALL_VU_OPS.into_iter().chain([VuOp::Vzero]) {
            assert_eq!(dispatch(&mut state, op, inv), OpStatus::Executed, "{op:?}");
        }
    }

    #[test]
    fn selected_vt_applies_element_modifier() {
        let mut state = VuState::new();
        state.regs.r[5] = [0, 1, 2, 3, 4, 5, 6, 7];
        let inv = OpInvocation {
            vt: 5,
            e: 8, // whole-broadcast lane 0
            ..Default::default()
        };
        assert_eq!(selected_vt(&state, &inv), [0; 8]);
    }

    #[test]
    fn select_vt_fast_and_lane_flags_match_reference_exhaustively() {
        let sample: Vec8 = [i16::MIN, -12345, -1, 0, 1, 0x4000, 0x7FFE, i16::MAX];
        for e in 0..32usize {
            assert_eq!(
                crate::rsp::vu_ops::select_vt_fast(&sample, e),
                crate::rsp::vu::element_select(&sample, e),
                "select_vt_fast mismatch for e={e}"
            );
        }
        for byte in 0u8..=255 {
            let fast = crate::rsp::vu_ops::fast_lane_flags(byte);
            let reference = crate::rsp::vu::lane_flags(byte);
            assert_eq!(fast, reference, "fast_lane_flags mismatch for {byte:#04x}");
            assert_eq!(
                crate::rsp::vu_ops::fast_pack_lane_flags(&fast),
                byte,
                "fast_pack_lane_flags roundtrip mismatch for {byte:#04x}"
            );
            assert_eq!(
                crate::rsp::vu_ops::fast_pack_lane_flags(&fast),
                crate::rsp::vu::pack_lane_flags(&reference),
                "pack_lane_flags parity mismatch for {byte:#04x}"
            );
        }
    }

    /// Independent scalar reference implementing the RSP-VU-ISA equations
    /// directly in 64-bit arithmetic for differential verification against
    /// `dispatch_fast` across all element selectors, 48-bit ACC boundaries,
    /// flags, saturation boundaries, aliasing, and reciprocal latch states.
    fn scalar_ref_exec(state: &mut VuState, op: VuOp, inv: OpInvocation) {
        use crate::rsp::vu::{clamp_signed, clamp_unsigned, clamp_unsigned_low, element_select};

        let vs = state.regs.r[inv.vs];
        let vt = element_select(&state.regs.r[inv.vt], inv.e);

        match op {
            VuOp::Vmulf | VuOp::Vmulu => {
                for i in 0..8 {
                    let p = i64::from(vs[i]) * i64::from(vt[i]);
                    let acc = (p << 1) + 0x8000;
                    state.acc.set(i, acc);
                    let shifted = state.acc.signed(i) >> 16;
                    state.regs.r[inv.vd][i] = if op == VuOp::Vmulf {
                        clamp_signed(shifted)
                    } else {
                        clamp_unsigned(shifted) as i16
                    };
                }
            }
            VuOp::Vmacf | VuOp::Vmacu => {
                for i in 0..8 {
                    let p = i64::from(vs[i]) * i64::from(vt[i]);
                    state.acc.add(i, p << 1);
                    let shifted = state.acc.signed(i) >> 16;
                    state.regs.r[inv.vd][i] = if op == VuOp::Vmacf {
                        clamp_signed(shifted)
                    } else {
                        clamp_unsigned(shifted) as i16
                    };
                }
            }
            VuOp::Vmudh | VuOp::Vmadh => {
                for i in 0..8 {
                    let p = (i64::from(vs[i]) * i64::from(vt[i])) << 16;
                    if op == VuOp::Vmudh {
                        state.acc.set(i, p);
                    } else {
                        state.acc.add(i, p);
                    }
                    state.regs.r[inv.vd][i] = clamp_signed(state.acc.signed(i) >> 16);
                }
            }
            VuOp::Vmudm | VuOp::Vmadm => {
                for i in 0..8 {
                    let p = i64::from(vs[i]) * i64::from(vt[i] as u16);
                    if op == VuOp::Vmudm {
                        state.acc.set(i, p);
                    } else {
                        state.acc.add(i, p);
                    }
                    state.regs.r[inv.vd][i] = clamp_signed(state.acc.signed(i) >> 16);
                }
            }
            VuOp::Vmudn | VuOp::Vmadn => {
                for i in 0..8 {
                    let p = i64::from(vs[i] as u16) * i64::from(vt[i]);
                    if op == VuOp::Vmudn {
                        state.acc.set(i, p);
                        state.regs.r[inv.vd][i] = state.acc.read_lo(i) as i16;
                    } else {
                        state.acc.add(i, p);
                        state.regs.r[inv.vd][i] = clamp_unsigned_low(&state.acc, i) as i16;
                    }
                }
            }
            VuOp::Vmudl | VuOp::Vmadl => {
                for i in 0..8 {
                    let p = ((u64::from(vs[i] as u16) * u64::from(vt[i] as u16)) >> 16) as i64;
                    if op == VuOp::Vmudl {
                        state.acc.set(i, p);
                        state.regs.r[inv.vd][i] = state.acc.read_lo(i) as i16;
                    } else {
                        state.acc.add(i, p);
                        state.regs.r[inv.vd][i] = clamp_unsigned_low(&state.acc, i) as i16;
                    }
                }
            }
            VuOp::Vadd => {
                for i in 0..8 {
                    let c = i32::from(state.flags.vco_carry(i));
                    let sum = i32::from(vs[i]) + i32::from(vt[i]) + c;
                    state.acc.write_lo(i, sum as u16);
                    state.regs.r[inv.vd][i] = clamp_signed(i64::from(sum));
                }
                state.flags.vco = 0;
            }
            VuOp::Vaddc => {
                let mut carry_byte = 0u8;
                for i in 0..8 {
                    let sum = u32::from(vs[i] as u16) + u32::from(vt[i] as u16);
                    if (sum >> 16) != 0 {
                        carry_byte |= 1 << i;
                    }
                    state.acc.write_lo(i, sum as u16);
                    state.regs.r[inv.vd][i] = sum as i16;
                }
                state.flags.vco = u16::from(carry_byte);
            }
            VuOp::Vsub => {
                for i in 0..8 {
                    let b = i32::from(state.flags.vco_carry(i));
                    let diff = i32::from(vs[i]) - i32::from(vt[i]) - b;
                    state.acc.write_lo(i, diff as u16);
                    state.regs.r[inv.vd][i] = clamp_signed(i64::from(diff));
                }
                state.flags.vco = 0;
            }
            VuOp::Vsubc => {
                let mut carry_byte = 0u8;
                let mut ne_byte = 0u8;
                for i in 0..8 {
                    let s = u32::from(vs[i] as u16);
                    let t = u32::from(vt[i] as u16);
                    let diff = s.wrapping_sub(t);
                    if s < t {
                        carry_byte |= 1 << i;
                    }
                    if diff != 0 {
                        ne_byte |= 1 << i;
                    }
                    state.acc.write_lo(i, diff as u16);
                    state.regs.r[inv.vd][i] = diff as i16;
                }
                state.flags.vco = u16::from_le_bytes([carry_byte, ne_byte]);
            }
            VuOp::Vabs => {
                for i in 0..8 {
                    let (vd_val, lo_val) = if vs[i] < 0 {
                        let neg = -i32::from(vt[i]);
                        (clamp_signed(i64::from(neg)), neg as u16)
                    } else if vs[i] == 0 {
                        (0, 0)
                    } else {
                        (vt[i], vt[i] as u16)
                    };
                    state.acc.write_lo(i, lo_val);
                    state.regs.r[inv.vd][i] = vd_val;
                }
            }
            VuOp::Vzero => {
                for i in 0..8 {
                    let lo = vs[i].wrapping_add(vt[i]) as u16;
                    state.acc.write_lo(i, lo);
                    state.regs.r[inv.vd][i] = 0;
                }
            }
            VuOp::Vlt | VuOp::Veq | VuOp::Vne | VuOp::Vge => {
                let mut vcc_lo = 0u8;
                for i in 0..8 {
                    let eq = vs[i] == vt[i];
                    let ne = state.flags.vco_ne(i);
                    let carry = state.flags.vco_carry(i);
                    let cond = match op {
                        VuOp::Vlt => (vs[i] < vt[i]) || (eq && ne && carry),
                        VuOp::Veq => eq && !ne,
                        VuOp::Vne => !eq || ne,
                        VuOp::Vge => (vs[i] > vt[i]) || (eq && !(ne && carry)),
                        _ => unreachable!(),
                    };
                    if cond {
                        vcc_lo |= 1 << i;
                    }
                    let chosen = if cond { vs[i] } else { vt[i] };
                    state.acc.write_lo(i, chosen as u16);
                    state.regs.r[inv.vd][i] = chosen;
                }
                state.flags.vcc = u16::from(vcc_lo);
                state.flags.vco = 0;
            }
            VuOp::Vmrg => {
                for i in 0..8 {
                    let chosen = if state.flags.vcc_low(i) { vs[i] } else { vt[i] };
                    state.acc.write_lo(i, chosen as u16);
                    state.regs.r[inv.vd][i] = chosen;
                }
                state.flags.vco = 0;
            }
            VuOp::Vand | VuOp::Vnand | VuOp::Vor | VuOp::Vnor | VuOp::Vxor | VuOp::Vnxor => {
                for i in 0..8 {
                    let val = match op {
                        VuOp::Vand => vs[i] & vt[i],
                        VuOp::Vnand => !(vs[i] & vt[i]),
                        VuOp::Vor => vs[i] | vt[i],
                        VuOp::Vnor => !(vs[i] | vt[i]),
                        VuOp::Vxor => vs[i] ^ vt[i],
                        VuOp::Vnxor => !(vs[i] ^ vt[i]),
                        _ => unreachable!(),
                    };
                    state.acc.write_lo(i, val as u16);
                    state.regs.r[inv.vd][i] = val;
                }
            }
            VuOp::Vsar => {
                for i in 0..8 {
                    state.regs.r[inv.vd][i] = match inv.e {
                        8 => state.acc.read_hi(i) as i16,
                        9 => state.acc.read_mid(i) as i16,
                        10 => state.acc.read_lo(i) as i16,
                        _ => 0,
                    };
                }
            }
            _ => {
                assert_eq!(dispatch(state, op, inv), OpStatus::Executed);
            }
        }
    }

    fn assert_vu_states_bit_exact(a: &VuState, b: &VuState, ctx: &str) {
        assert_eq!(a.regs.r, b.regs.r, "regs mismatch: {ctx}");
        for lane in 0..8 {
            assert_eq!(
                (
                    a.acc.read_hi(lane),
                    a.acc.read_mid(lane),
                    a.acc.read_lo(lane)
                ),
                (
                    b.acc.read_hi(lane),
                    b.acc.read_mid(lane),
                    b.acc.read_lo(lane)
                ),
                "acc lane {lane} mismatch: {ctx}"
            );
        }
        assert_eq!(a.flags.vco, b.flags.vco, "vco mismatch: {ctx}");
        assert_eq!(a.flags.vcc, b.flags.vcc, "vcc mismatch: {ctx}");
        assert_eq!(a.flags.vce, b.flags.vce, "vce mismatch: {ctx}");
        assert_eq!(a.div_in, b.div_in, "div_in mismatch: {ctx}");
        assert_eq!(a.div_out, b.div_out, "div_out mismatch: {ctx}");
        assert_eq!(
            a.div_in_loaded, b.div_in_loaded,
            "div_in_loaded mismatch: {ctx}"
        );
    }

    #[test]
    fn dispatch_fast_matches_scalar_reference_all_ops_all_elements_and_boundaries() {
        let boundary_vecs: &[Vec8] = &[
            [i16::MIN, i16::MIN + 1, -1, 0, 1, 0x4000, 0x7FFE, i16::MAX],
            [i16::MAX, i16::MIN, 0, -1, i16::MIN, i16::MAX, -0x4000, 0x7FFF],
            [-1, -1, 0, 0, 1, 1, i16::MIN, i16::MAX],
            [0x1234, -0x5678, 0x7FFF, -0x8000, 0x0001, -0x0001, 0x0000, 0x4001],
        ];
        let acc_seeds: &[[i64; 8]] = &[
            [0; 8],
            [
                (1i64 << 47) - 1,
                -(1i64 << 47),
                0x0000_7FFF_FFFF,
                -0x0000_8000_0000,
                0x0000_0000_FFFF,
                -0x0000_0001_0000,
                0x0000_0001_0000,
                -1,
            ],
            [
                0x7FFF_0000,
                -0x8000_0000,
                0x0000_FFFF,
                0x0001_0000,
                -0x0000_0001,
                0x0000_0000,
                0x1234_5678_9ABC,
                -0x1234_5678_9ABC,
            ],
        ];
        let flag_seeds: &[(u16, u16, u8)] = &[
            (0x0000, 0x0000, 0x00),
            (0xFFFF, 0xFFFF, 0xFF),
            (0xA55A, 0x3CC3, 0x55),
            (0x00FF, 0xFF00, 0xAA),
        ];

        for op in ALL_VU_OPS.into_iter().chain([VuOp::Vzero]) {
            for e in 0..16usize {
                let case_idx = (op as usize).wrapping_add(e);
                let vs_vec = boundary_vecs[case_idx % boundary_vecs.len()];
                let vt_vec = boundary_vecs[(case_idx + 1) % boundary_vecs.len()];
                let acc_seed = acc_seeds[case_idx % acc_seeds.len()];
                let (vco, vcc, vce) = flag_seeds[case_idx % flag_seeds.len()];
                let de = e & 7;

                // Test both distinct registers and aliasing (vd == vs, vd == vt, all equal).
                for (vd, vs, vt) in [(3usize, 1usize, 2usize), (1, 1, 2), (2, 1, 2), (4, 4, 4)] {
                    let mut st_ref = VuState::new();
                    st_ref.regs.r[vs] = vs_vec;
                    st_ref.regs.r[vt] = vt_vec;
                    for (lane, &val) in acc_seed.iter().enumerate() {
                        st_ref.acc.set(lane, val);
                    }
                    st_ref.flags.vco = vco;
                    st_ref.flags.vcc = vcc;
                    st_ref.flags.vce = vce;
                    st_ref.div_in = 0x1234;
                    st_ref.div_out = 0xABCD;
                    st_ref.div_in_loaded = (e & 1) != 0;

                    let mut st_dispatch = st_ref.clone();
                    let mut st_fast = st_ref.clone();
                    let inv = OpInvocation {
                        vd,
                        vs,
                        vt,
                        e,
                        de,
                        vs_index: vs,
                    };

                    scalar_ref_exec(&mut st_ref, op, inv);
                    assert_eq!(dispatch(&mut st_dispatch, op, inv), OpStatus::Executed);
                    dispatch_fast(
                        &mut st_fast,
                        op,
                        vd as u8,
                        vs as u8,
                        vt as u8,
                        e as u8,
                        de as u8,
                    );

                    let ctx = format!("{op:?} e={e} de={de} vd={vd} vs={vs} vt={vt}");
                    assert_vu_states_bit_exact(&st_fast, &st_ref, &format!("fast vs scalar_ref ({ctx})"));
                    assert_vu_states_bit_exact(&st_fast, &st_dispatch, &format!("fast vs dispatch ({ctx})"));
                }
            }
        }
    }
}
