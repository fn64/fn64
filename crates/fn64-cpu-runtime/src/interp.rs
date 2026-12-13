//! Dynamic-MIPS adapter over the lane-neutral semantic kernel.

#[cfg(feature = "dev-interpreter")]
pub use crate::semantic::{
    run_bank, run_bank_with_memory_port, run_bank_with_mmio, AlignedDirectWordAddress,
    CartridgeReadOutcome, CartridgeStoreOutcome, CartridgeWordPort, MemoryPort, MmioOutcome,
    MmioPort, NoMmio, UnsupportedOp,
};

#[cfg(any(test, feature = "dev-interpreter"))]
pub(crate) use crate::semantic::run_instruction_unit_with_memory_port;
pub(crate) use crate::semantic::run_predecoded_instruction_unit_with_memory_port;
