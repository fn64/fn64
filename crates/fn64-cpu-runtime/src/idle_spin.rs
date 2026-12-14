//! The guest idle loop as a value.
//!
//! `j self` / `b self` (`beq $zero,$zero,-1`) is the cooperative idle
//! boundary (N64Recomp MIT `recompilation.cpp:489-496`): every lane exits it
//! with [`BlockExit::Yield`] after its delay slot. When that delay slot is a
//! `nop`, one more iteration changes nothing but time and COP0 Random, so the
//! runner may retire many iterations in one checkpoint, as long as it stops
//! before the first instant a per-iteration run could observe anything else.
//! [`InertIdleSpin`] is the proof that the loop has that shape, wherever the
//! TLB maps it; the stopping
//! rule belongs to whoever owns the clock.

use crate::decoder::{decode, Instruction};
use crate::execution::{BlockExit, ExecutionKey};
use crate::runtime::{Rdram, RecompContext};

/// Instructions one `branch; delay` iteration retires.
pub const IDLE_SPIN_ITERATION_INSTRUCTIONS: u32 = 2;

/// `instr` at `pc` is the unconditional branch-to-self the lanes treat as the
/// cooperative idle boundary.
pub fn is_self_pause(instr: &Instruction, pc: u32) -> bool {
    match *instr {
        Instruction::J { target } => {
            (pc.wrapping_add(4) & 0xF000_0000) | (target << 2) == pc
        }
        Instruction::Beq { rs: 0, rt: 0, off } => {
            pc.wrapping_add(4).wrapping_add((off as i32 as u32) << 2) == pc
        }
        _ => false,
    }
}

/// A `Yield` exit at a branch-to-self whose delay slot is `nop`: repeating
/// the iteration leaves every register, memory byte, and device untouched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InertIdleSpin {
    at: ExecutionKey,
}

impl InertIdleSpin {
    /// Re-reads both words from guest memory rather than trusting the exit:
    /// the proof must hold for the bytes the next iteration would execute.
    /// Each address goes through the context's current TLB with the
    /// side-effect-free diagnostic lookup, then to backed physical RDRAM; a
    /// spin whose words miss the TLB, leave RDRAM, or sit in a device window
    /// is not classified, because reading it could trap or touch a device.
    pub fn classify(exit: BlockExit, ctx: &RecompContext, mem: &Rdram<'_>) -> Option<Self> {
        let BlockExit::Yield(at) = exit else {
            return None;
        };
        let word = |vaddr: u32| {
            let physical = ctx.translate_instruction_address_diagnostic_v1(vaddr).ok()?;
            mem.physical_rdram_word(physical.get())
        };
        let pc = at.pc.get();
        let branch = decode(word(pc)?);
        let delay = decode(word(pc.wrapping_add(4))?);
        (is_self_pause(&branch, pc) && delay == Instruction::Nop).then_some(Self { at })
    }

    pub fn at(self) -> ExecutionKey {
        self.at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{BankId, GuestPc};

    const PC: u32 = 0x8000_0400;
    const B_SELF: u32 = 0x1000_FFFF;
    const J_SELF: u32 = 0x0800_0100;
    const NOP: u32 = 0;

    fn classify(branch: u32, delay: u32, exit: impl FnOnce(ExecutionKey) -> BlockExit) -> bool {
        let mut storage = vec![0u8; 0x1000];
        let mut mem = Rdram::new(&mut storage);
        mem.store_w(0xffff_ffff_0000_0000 | u64::from(PC), branch);
        mem.store_w(0xffff_ffff_0000_0000 | u64::from(PC + 4), delay);
        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(PC));
        InertIdleSpin::classify(exit(key), &RecompContext::new(), &mem)
            .is_some_and(|spin| spin.at() == key)
    }

    #[test]
    fn a_branch_to_self_over_a_nop_is_inert() {
        assert!(classify(B_SELF, NOP, BlockExit::Yield));
        assert!(classify(J_SELF, NOP, BlockExit::Yield));
    }

    #[test]
    fn a_delay_slot_with_an_effect_is_not_inert() {
        // addiu $t0,$t0,1 counts iterations; batching would lose them.
        assert!(!classify(B_SELF, 0x2508_0001, BlockExit::Yield));
        // lw $t0,0($a0) may read MMIO, which can have side effects.
        assert!(!classify(B_SELF, 0x8C88_0000, BlockExit::Yield));
    }

    #[test]
    fn only_an_unconditional_branch_to_itself_is_an_idle_spin() {
        // bne $zero,$zero,self never loops; beq $zero,$zero,+1 leaves.
        assert!(!classify(0x1400_FFFF, NOP, BlockExit::Yield));
        assert!(!classify(0x1000_0001, NOP, BlockExit::Yield));
        // beq $t0,$t1,self is a conditional wait, not an idle boundary.
        assert!(!classify(0x1109_FFFF, NOP, BlockExit::Yield));
    }

    /// Map the 4 KiB page at `0x7000_0000` to physical 0, valid and global.
    fn kuseg_page_at_physical_zero() -> RecompContext {
        let mut ctx = RecompContext::new();
        ctx.cop0_index = 0;
        ctx.cop0_page_mask = 0;
        ctx.cop0_entry_hi = 0x7000_0000;
        ctx.cop0_entry_lo0 = 0b11;
        ctx.cop0_entry_lo1 = 0b01;
        ctx.tlbwi_record();
        ctx
    }

    #[test]
    fn a_tlb_mapped_spin_is_read_through_the_tlb() {
        let mut storage = vec![0u8; 0x1000];
        let mut mem = Rdram::new(&mut storage);
        mem.store_w(0xffff_ffff_0000_0000 | u64::from(PC), B_SELF);
        let mapped = 0x7000_0000 | (PC & 0xfff);
        // `beq $zero,$zero,-1` is position-independent; a `j self` is not.
        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(mapped));
        let ctx = kuseg_page_at_physical_zero();
        assert_eq!(
            InertIdleSpin::classify(BlockExit::Yield(key), &ctx, &mem).map(InertIdleSpin::at),
            Some(key)
        );
        assert_eq!(
            InertIdleSpin::classify(BlockExit::Yield(key), &RecompContext::new(), &mem),
            None,
            "a TLB miss is not read"
        );
    }

    #[test]
    fn a_spin_outside_backed_rdram_is_not_read() {
        let mut storage = vec![0u8; 0x1000];
        let mem = Rdram::new(&mut storage);
        let ctx = kuseg_page_at_physical_zero();
        for pc in [0x0040_0000, 0xC000_0000, 0xA400_0000, 0xB000_0000, 0x807F_FFFC] {
            let key = ExecutionKey::new(BankId::new(1), GuestPc::new(pc));
            assert_eq!(InertIdleSpin::classify(BlockExit::Yield(key), &ctx, &mem), None, "{pc:#x}");
        }
    }

    #[test]
    fn only_a_yield_exit_names_an_idle_spin() {
        assert!(!classify(B_SELF, NOP, BlockExit::Checkpoint));
        assert!(!classify(B_SELF, NOP, BlockExit::Transfer));
    }
}
