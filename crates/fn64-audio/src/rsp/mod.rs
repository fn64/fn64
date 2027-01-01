//! The clean-room RSP scalar/VU execution framework the audio ucode runs on.
//!
//! This is the complete framework the 44 canonical VU op bodies build on. It
//! replaces BOTH GPL
//! headers the RSPRecomp-generated audio-ucode C `#include`s
//! (`librecomp/rsp.hpp` + `librecomp/rsp_vu_impl.hpp`, `rsp_recomp.cpp` lines
//! 1179-1180) with our own clean-room, spec-derived implementation, per
//! `RSP-VU-ISA.md`. No GPL implementation was read.
//!
//! Modules:
//! - [`dmem`] — the 0x1000-byte RSP DMEM + the `RSP_MEM_*` swizzled accessors
//!   (the `^2`/`^3` byte-lane XOR, same pattern as fn64-runtime's rdram).
//! - [`context`] — [`RspContext`] (scalar regs r1..r31, DMA addrs,
//!   jump/resume, [`RspExitReason`]), matching the generated
//!   `RspExitReason(rdram, ucode_addr)` signature.
//! - [`vu`] — [`VuState`]: the 32×8-lane register file, the 48-bit
//!   accumulator, VCO/VCC/VCE flags, the div latch, element-select, and the
//!   clamp helpers. **This is the API the op impls call.**
//! - [`tables`] — the generated VRCP/VRSQ 512-entry seed ROMs (with
//!   spot-check tests against known hardware entries).
//! - [`ops`] — the op enum + operand-shape descriptors + exhaustive dispatch.
//! - [`interpreter`] — the instruction-by-instruction reference and cached
//!   runner. Each IMEM image selects safe Rust handlers for straight-line
//!   operations and memoizes exact relative pipeline transitions. Dispatch
//!   stops at the existing budget, branch, CP0 and host-service boundaries.
//!
//! VU lanes use portable integer Rust. Fixed opcodes and element-selection
//! patterns let the compiler vectorize their arithmetic without target intrinsics.

pub mod context;
pub mod dmem;
pub mod interpreter;
pub mod ops;
pub mod pipeline;
pub mod recomp;
pub mod tables;
pub mod vu;
pub mod vu_ops;

// Re-export the recompiler's decoder/emitter/runtime at the `rsp` level so
// both `crate::rsp::decode` (in-tree tests) and `fn64_audio::rsp::decode`
// (the generated ucode crate) resolve to the same items.
pub use recomp::{decode, emit, runtime};

pub use context::{RspContext, RspExitReason};
pub use dmem::{Dmem, DMEM_MASK, DMEM_SIZE};
pub use interpreter::{
    run_cached_imem, run_imem, CachedImemProgram, ImemCacheLookup, ImemProgramCache,
    InterpreterResult,
};
pub use pipeline::{rsp_cycles_to_master, OpTiming, RspPipeline, Slot};
pub use ops::{dispatch, operand_shape, OpInvocation, OpStatus, OperandRole, OperandShape, VuOp};
pub use tables::{rcp_rom, rcp_seed, rsq_rom, rsq_seed, RCP_ROM_LEN, RSQ_ROM_LEN};
pub use vu::{
    clamp_signed, clamp_unsigned, clamp_unsigned_low, element_select, element_source,
    scalar_source_lane, Accumulator, Flags, Vec8, VuRegs, VuState, LANES, NUM_VREGS,
};
