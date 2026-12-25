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
//!
//! A delay slot that only counts (`ADDIU r,r,1` / `DADDIU r,r,1`) has a
//! closed form too, but unlike `nop` it leaves guest-visible proof of how many
//! iterations ran. [`AdmittedCounterLoop`] is therefore not a classification
//! of bytes: only the dynamic unit catalog can issue one, and only for a
//! standalone pair it already holds.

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
    physical: [u32; 2],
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
            let physical = ctx
                .translate_instruction_address_diagnostic_v1(vaddr)
                .ok()?;
            Some((
                physical.get(),
                decode(mem.physical_rdram_word(physical.get())?),
            ))
        };
        let pc = at.pc.get();
        let (first, branch) = word(pc)?;
        let (second, delay) = word(pc.wrapping_add(4))?;
        (is_self_pause(&branch, pc) && delay == Instruction::Nop).then_some(Self {
            at,
            physical: [first, second],
        })
    }

    /// A repeated pair may skip fetching only when each repetition would
    /// charge the same cost and leave both tags unchanged.
    pub fn repeated_fetch_stalls(self) -> Option<u32> {
        use crate::cpi::{
            fetch_is_uncached, lines_resident, ICacheLine, UNCACHED_FETCH_EXTRA_CYCLES,
        };
        let pc = self.at.pc.get();
        match (fetch_is_uncached(pc), fetch_is_uncached(pc.wrapping_add(4))) {
            (true, true) => Some(IDLE_SPIN_ITERATION_INSTRUCTIONS * UNCACHED_FETCH_EXTRA_CYCLES),
            (false, false) => {
                let resident = |va, pa| lines_resident(va, &[ICacheLine::new(pa)]);
                let [first, second] = self.physical;
                (resident(pc, first) && resident(pc.wrapping_add(4), second)).then_some(0)
            }
            _ => None,
        }
    }

    pub fn at(self) -> ExecutionKey {
        self.at
    }
}

/// The integer width a counting delay slot adds in.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CounterWidth {
    /// `ADDIU`: 32-bit wrapping sum, sign-extended to 64 bits.
    Word,
    /// `DADDIU`: 64-bit wrapping sum.
    Doubleword,
}

/// `ADDIU r,r,1` or `DADDIU r,r,1` with `r != $zero`.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CounterIncrement {
    register: std::num::NonZeroU8,
    width: CounterWidth,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl CounterIncrement {
    pub fn from_instruction(instr: &Instruction) -> Option<Self> {
        let (rt, rs, width) = match *instr {
            Instruction::Addiu { rt, rs, imm: 1 } => (rt, rs, CounterWidth::Word),
            Instruction::Daddiu { rt, rs, imm: 1 } => (rt, rs, CounterWidth::Doubleword),
            _ => return None,
        };
        (rt == rs).then_some(())?;
        Some(Self {
            register: std::num::NonZeroU8::new(rt)?,
            width,
        })
    }

    /// The register effect of `iterations` consecutive executions.
    fn apply(self, iterations: std::num::NonZeroU32, ctx: &mut RecompContext) {
        let register = self.register.get();
        match self.width {
            CounterWidth::Word => {
                let sum = ctx.r_u32(register).wrapping_add(iterations.get());
                ctx.set_r32(register, sum as i32);
            }
            CounterWidth::Doubleword => {
                let sum = ctx
                    .r_u64(register)
                    .wrapping_add(u64::from(iterations.get()));
                ctx.set_r(register, sum);
            }
        }
    }
}

/// A standalone `branch-to-self; count` pair the dynamic unit catalog held,
/// under the live words and TLB, when it issued this value. Dispatching the
/// pair again would reuse that unit: it could neither fault nor admit
/// anything. Issued only by
/// [`DynamicMappedUnitCatalogV1::admitted_counter_loop`](crate::DynamicMappedUnitCatalogV1::admitted_counter_loop).
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmittedCounterLoop {
    pub(crate) unit_index: crate::dynamic_store::UnitIndex,
    pub(crate) entry: ExecutionKey,
    pub(crate) identity: crate::fetch::DynamicMappedUnitIdentityV1,
    pub(crate) instructions: [crate::execution::InstructionWordIdentity; 2],
    pub(crate) increment: CounterIncrement,
    pub(crate) iteration_stall_cycles: u32,
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl AdmittedCounterLoop {
    pub fn unit_index(&self) -> crate::dynamic_store::UnitIndex {
        self.unit_index
    }

    pub fn entry(&self) -> ExecutionKey {
        self.entry
    }

    pub fn identity(&self) -> crate::fetch::DynamicMappedUnitIdentityV1 {
        self.identity
    }

    pub fn instruction_identities(&self) -> &[crate::execution::InstructionWordIdentity; 2] {
        &self.instructions
    }

    /// Cycles one iteration charges: its instructions plus its fetch stalls.
    pub fn iteration_cycles(&self) -> u32 {
        IDLE_SPIN_ITERATION_INSTRUCTIONS + self.iteration_stall_cycles
    }

    /// Commit `iterations` further executions: the counter, COP0 Random, the
    /// stall account, and run evidence. Returns the instructions retired.
    pub fn retire(self, iterations: std::num::NonZeroU32, ctx: &mut RecompContext) -> u32 {
        let overflow = "counter loop batch exceeds the 32-bit cycle account";
        let instructions = iterations
            .get()
            .checked_mul(IDLE_SPIN_ITERATION_INSTRUCTIONS)
            .expect(overflow);
        let stall = iterations
            .get()
            .checked_mul(self.iteration_stall_cycles)
            .expect(overflow);
        self.increment.apply(iterations, ctx);
        ctx.advance_cop0_random(instructions);
        crate::charge_cpu_stall_cycles(stall);
        crate::run_evidence::observe(|state| {
            state.counts.dynamic_mapped_entries += u64::from(iterations.get());
        });
        instructions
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
    fn a_cached_spin_needs_both_lines_resident_without_refilling_them() {
        use crate::cpi::{block_fetch_cost, icache_tags, reset_icache};
        let mut storage = vec![0u8; 0x1000];
        let mut mem = Rdram::new(&mut storage);
        let pc = PC + 28;
        mem.store_w(0xffff_ffff_0000_0000 | u64::from(pc), B_SELF);
        let key = ExecutionKey::new(BankId::new(1), GuestPc::new(pc));
        let spin =
            InertIdleSpin::classify(BlockExit::Yield(key), &RecompContext::new(), &mem).unwrap();
        for offset in [0, 4] {
            reset_icache();
            block_fetch_cost(pc + offset, 0x41c + offset, 1);
            let before = icache_tags();
            assert_eq!(spin.repeated_fetch_stalls(), None);
            assert_eq!(icache_tags(), before);
            block_fetch_cost(pc, 0x41c, 2);
            assert_eq!(spin.repeated_fetch_stalls(), Some(0));
        }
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

#[cfg(all(
    test,
    any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")
))]
mod admitted_counter_loop_tests {
    use super::*;
    use crate::cpi::{reset_icache, UNCACHED_FETCH_EXTRA_CYCLES};
    use crate::execution::{BankId, GuestPc, InstructionBudget};
    use crate::{DynamicMappedErrorV1, DynamicMappedUnitCatalogV1};
    use std::num::{NonZeroU32, NonZeroUsize};

    /// Mid-page, so a block entered at the word before runs into the loop.
    const LOOP_PC: u32 = 0x8000_2040;
    const B_SELF: u32 = 0x1000_FFFF;
    const J_SELF: u32 = 0x0800_0810;
    const ADDIU_T0: u32 = 0x2508_0001;
    const DADDIU_T0: u32 = 0x6508_0001;
    const T0: u8 = 8;
    const SOURCE: BankId = BankId::new(1);

    struct Bench {
        storage: Vec<u8>,
        catalog: DynamicMappedUnitCatalogV1,
        ctx: RecompContext,
    }

    impl Bench {
        fn new(branch: u32, delay: u32, capacity: usize) -> Self {
            reset_icache();
            crate::take_mmio_stall_cycles();
            let mut bench = Self {
                storage: vec![0; 0x8000],
                catalog: DynamicMappedUnitCatalogV1::new_with_capacity(
                    [0x5a; 32],
                    NonZeroUsize::new(capacity).unwrap(),
                )
                .unwrap(),
                ctx: RecompContext::new(),
            };
            bench.put(LOOP_PC, branch);
            bench.put(LOOP_PC + 4, delay);
            bench
        }

        fn put(&mut self, pc: u32, word: u32) {
            Rdram::new(&mut self.storage).store_w(0xffff_ffff_0000_0000 | u64::from(pc), word);
        }

        fn run(
            &mut self,
            bank: BankId,
            pc: u32,
            reserved: impl FnMut(BankId) -> bool,
        ) -> Result<ExecutionKey, DynamicMappedErrorV1> {
            let mut mem = Rdram::new(&mut self.storage);
            let run = self
                .catalog
                .activate_and_run_basic_block_view(
                    ExecutionKey::new(bank, GuestPc::new(pc)),
                    InstructionBudget::new(64).unwrap(),
                    &mut self.ctx,
                    &mut mem,
                    |_| false,
                    reserved,
                )?
                .run;
            match run.exit {
                BlockExit::Yield(at) => Ok(at),
                exit => panic!("expected an idle yield, got {exit:?}"),
            }
        }

        fn witness(&mut self, at: ExecutionKey) -> Option<AdmittedCounterLoop> {
            let mem = Rdram::new(&mut self.storage);
            self.catalog
                .admitted_counter_loop(at, &self.ctx, &mem, |_| false)
        }
    }

    /// Everything one iteration can move.
    fn observe(ctx: &RecompContext) -> (crate::runtime::RecompContextEvidenceSnapshotV1, u32) {
        (ctx.evidence_snapshot_v1(), ctx.cop0_random())
    }

    fn assert_batch_equals_single_steps(delay: u32, pc: u32, start: u64) {
        for iterations in [1, 2, 3, 31, 32, 33, 257] {
            for wired in [0, 7, 31] {
                let mut single = Bench::new(B_SELF, delay, 8);
                let mut batched = Bench::new(B_SELF, delay, 8);
                for bench in [&mut single, &mut batched] {
                    bench.ctx.set_r(T0, start);
                    bench.ctx.write_cop0(6, wired);
                }
                let at = single.run(SOURCE, pc, |_| false).unwrap();
                assert_eq!(batched.run(SOURCE, pc, |_| false).unwrap(), at);
                crate::take_mmio_stall_cycles();

                for _ in 0..iterations {
                    assert_eq!(single.run(at.bank, pc, |_| false).unwrap(), at);
                }
                let single_stall = crate::take_mmio_stall_cycles();

                let witness = batched.witness(at).expect("the pair is admitted");
                let retired =
                    witness.retire(NonZeroU32::new(iterations).unwrap(), &mut batched.ctx);
                let batched_stall = crate::take_mmio_stall_cycles();

                assert_eq!(retired, 2 * iterations);
                assert_eq!(batched_stall, single_stall);
                assert_eq!(
                    witness.iteration_cycles() * iterations,
                    retired + single_stall
                );
                assert_eq!(observe(&batched.ctx), observe(&single.ctx));
            }
        }
    }

    #[test]
    fn addiu_batches_match_single_steps_across_the_sign_boundary() {
        for start in [
            0,
            0x7FFF_FFF0,
            0x7FFF_FFFE,
            0xFFFF_FFFF_FFFF_FFF0,
            0x1234_5678_7FFF_FFFE,
        ] {
            assert_batch_equals_single_steps(ADDIU_T0, LOOP_PC, start);
        }
        let mut bench = Bench::new(B_SELF, ADDIU_T0, 8);
        bench.ctx.set_r(T0, 0x7FFF_FFFE);
        let at = bench.run(SOURCE, LOOP_PC, |_| false).unwrap();
        assert_eq!(bench.ctx.r(T0), 0x7FFF_FFFF);
        bench
            .witness(at)
            .unwrap()
            .retire(NonZeroU32::MIN, &mut bench.ctx);
        assert_eq!(bench.ctx.r(T0), 0xFFFF_FFFF_8000_0000);
    }

    /// The next iteration raises Reserved Instruction, so nothing may be batched.
    #[test]
    fn a_daddiu_loop_is_not_batched_where_the_mode_reserves_it() {
        const MAPPED_LOOP: u32 = 0x0040_2040;
        const USER: u32 = 0b10 << 3;
        const UX: u32 = 1 << 5;
        for (delay, batched) in [(ADDIU_T0, [true, true]), (DADDIU_T0, [false, true])] {
            let mut bench = Bench::new(B_SELF, delay, 8);
            bench.ctx.initialize_invalid_tlb_entries();
            bench.ctx.tlb_entries.write(
                0,
                crate::TlbEntryRaw {
                    page_mask: 0,
                    entry_hi: 0x0040_2000,
                    entry_lo0: 0x2 << 6 | 0b111,
                    entry_lo1: 0x3 << 6 | 0b111,
                },
            );
            let at = bench.run(SOURCE, MAPPED_LOOP, |_| false).unwrap();
            assert!(bench.witness(at).is_some(), "{delay:#x} in kernel mode");
            for (status, batched) in [USER, USER | UX].into_iter().zip(batched) {
                bench.ctx.cop0_status = status;
                assert_eq!(
                    bench.witness(at).is_some(),
                    batched,
                    "{delay:#x} {status:#x}"
                );
            }
        }
    }

    #[test]
    fn daddiu_batches_match_single_steps_across_the_wrap_boundary() {
        for start in [
            0,
            0x7FFF_FFFE,
            0xFFFF_FFFE,
            i64::MAX as u64 - 3,
            u64::MAX - 3,
        ] {
            assert_batch_equals_single_steps(DADDIU_T0, LOOP_PC, start);
        }
        let mut bench = Bench::new(B_SELF, DADDIU_T0, 8);
        bench.ctx.set_r(T0, u64::MAX - 1);
        let at = bench.run(SOURCE, LOOP_PC, |_| false).unwrap();
        bench
            .witness(at)
            .unwrap()
            .retire(NonZeroU32::MIN, &mut bench.ctx);
        assert_eq!(bench.ctx.r(T0), 0);
    }

    #[test]
    fn uncached_batches_charge_every_fetch() {
        let uncached = LOOP_PC | 0x2000_0000;
        assert_batch_equals_single_steps(ADDIU_T0, uncached, 0x7FFF_FFF0);
        assert_batch_equals_single_steps(DADDIU_T0, uncached, u64::MAX - 3);
        let mut bench = Bench::new(B_SELF, ADDIU_T0, 8);
        let at = bench.run(SOURCE, uncached, |_| false).unwrap();
        assert_eq!(
            bench.witness(at).unwrap().iteration_cycles(),
            2 + 2 * UNCACHED_FETCH_EXTRA_CYCLES
        );
    }

    #[test]
    fn only_a_self_branch_over_a_unit_increment_of_one_register_is_a_counter_loop() {
        assert!({
            let mut bench = Bench::new(J_SELF, ADDIU_T0, 8);
            let at = bench.run(SOURCE, LOOP_PC, |_| false).unwrap();
            bench.witness(at).is_some()
        });
        for delay in [
            0x0000_0000, // nop: InertIdleSpin's
            0x2508_0002, // addiu $t0,$t0,2
            0x2508_FFFF, // addiu $t0,$t0,-1
            0x2509_0001, // addiu $t1,$t0,1
            0x2400_0001, // addiu $zero,$zero,1
            0x6400_0001, // daddiu $zero,$zero,1
            0x2108_0001, // addi $t0,$t0,1: traps on overflow
            0x6108_0001, // daddi $t0,$t0,1: traps on overflow
        ] {
            let mut bench = Bench::new(B_SELF, delay, 8);
            let at = bench.run(SOURCE, LOOP_PC, |_| false).unwrap();
            assert_eq!(bench.witness(at), None, "{delay:#010x}");
        }
        // beq $t0,$t1,self is a wait on a condition, not an idle boundary.
        let mut bench = Bench::new(0x1109_FFFF, ADDIU_T0, 8);
        let at = ExecutionKey::new(SOURCE, GuestPc::new(LOOP_PC));
        assert_eq!(bench.witness(at), None);
    }

    #[test]
    fn a_longer_block_ending_in_the_loop_does_not_admit_it() {
        let mut bench = Bench::new(B_SELF, ADDIU_T0, 1);
        let longer = bench.run(SOURCE, LOOP_PC - 4, |_| false).unwrap();
        assert_eq!(longer.pc, GuestPc::new(LOOP_PC));
        assert_eq!(bench.catalog.admitted_len(), 1, "it took the only slot");
        assert_eq!(bench.witness(longer), None);
        assert_eq!(bench.catalog.admitted_len(), 1, "asking admits nothing");
        assert_eq!(bench.ctx.r(T0), 1, "only the longer block's own increment");

        let pair = bench.run(longer.bank, LOOP_PC, |_| false).unwrap();
        assert_eq!(bench.ctx.r(T0), 2);
        assert!(bench.witness(pair).is_some());
        bench.run(SOURCE, LOOP_PC - 4, |_| false).unwrap();
        assert_eq!(bench.witness(pair), None, "the longer block evicted it");
    }

    #[test]
    fn a_pair_whose_bank_became_reserved_is_not_a_counter_loop() {
        let mut bench = Bench::new(B_SELF, ADDIU_T0, 8);
        let at = bench.run(SOURCE, LOOP_PC, |_| false).unwrap();
        assert!(bench.witness(at).is_some());
        let mem = Rdram::new(&mut bench.storage);
        let refused = bench
            .catalog
            .admitted_counter_loop(at, &bench.ctx, &mem, |bank| bank == at.bank);
        assert_eq!(refused, None);
    }

    #[test]
    fn changed_words_need_their_own_admission() {
        let mut bench = Bench::new(B_SELF, ADDIU_T0, 8);
        let word = bench.run(SOURCE, LOOP_PC, |_| false).unwrap();
        bench.put(LOOP_PC + 4, DADDIU_T0);
        assert_eq!(bench.witness(word), None);
        let doubleword = bench.run(word.bank, LOOP_PC, |_| false).unwrap();
        assert_ne!(doubleword.bank, word.bank);
        assert!(bench.witness(doubleword).is_some());
        assert_eq!(
            bench.witness(word),
            None,
            "the old unit's bank names other words"
        );
        bench.put(LOOP_PC, 0);
        assert_eq!(bench.witness(doubleword), None);
    }

    #[test]
    fn a_mapped_loop_is_read_through_the_live_tlb() {
        let mut bench = Bench::new(B_SELF, ADDIU_T0, 8);
        bench.ctx.initialize_invalid_tlb_entries();
        bench.ctx.tlb_entries.write(
            0,
            crate::runtime::TlbEntryRaw {
                page_mask: 0,
                entry_hi: 0x0000_2000,
                entry_lo0: ((0x2000u32 >> 12) << 6) | 0b11,
                entry_lo1: ((0x3000u32 >> 12) << 6) | 0b11,
            },
        );
        let at = bench.run(SOURCE, 0x0000_2040, |_| false).unwrap();
        assert!(bench.witness(at).is_some());
        let mut changed = bench.ctx.tlb_entries[0];
        changed.entry_lo0 &= !0b10;
        bench.ctx.tlb_entries.write(0, changed);
        assert_eq!(bench.witness(at), None, "an invalidated page would fault");
        let mut changed = bench.ctx.tlb_entries[0];
        changed.entry_lo0 = ((0x3000u32 >> 12) << 6) | 0b11;
        bench.ctx.tlb_entries.write(0, changed);
        assert_eq!(bench.witness(at), None, "a remapped page is other code");
    }

    #[test]
    fn a_cold_fetch_line_runs_singly_first() {
        let mut bench = Bench::new(B_SELF, ADDIU_T0, 8);
        let at = bench.run(SOURCE, LOOP_PC, |_| false).unwrap();
        reset_icache();
        assert_eq!(bench.witness(at), None);
        bench.run(at.bank, LOOP_PC, |_| false).unwrap();
        assert!(bench.witness(at).is_some());
    }
}
