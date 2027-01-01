//! Per-run CPU evidence for the single host thread driving guest execution.
//! Source: docs/UNIVERSAL-RUNTIME-PLAN.md, CPU dispatch and generation admission.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    BankId, BlockExit, BlockRun, CodeOrigin, CpuFault, CpuFaultKind, ExecutionKey, GuestPc,
    NativeCounts, RecompContext,
};

#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct CpuRunCounts {
    pub verified_aot_entries: u64,
    pub verified_indirect_transfers: u64,
    pub unsupported_destinations: u64,
    /// Entries that a runner of native turns left to the dynamic lane.
    pub declined_turns: u64,
    pub generation_misses: u64,
    pub generation_misses_after_dma: u64,
    pub code_replacements: u64,
    pub dev_interpreter_entries: u64,
    pub dynamic_mapped_entries: u64,
    pub unidentified_runner_entries: u64,
    pub native: NativeCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CpuRunMode {
    StrictProduction,
    Diagnostic,
}

/// Issued only by [`measure_cpu_run`]. Mode describes the linked artifact,
/// including Cargo feature unification. Counters describe actual dispatches.
#[derive(Debug, serde::Serialize)]
pub struct CpuRunReceipt {
    mode: CpuRunMode,
    counts: CpuRunCounts,
}

impl CpuRunReceipt {
    pub fn mode(&self) -> CpuRunMode {
        self.mode
    }

    pub fn counts(&self) -> &CpuRunCounts {
        &self.counts
    }
}

#[derive(Default)]
pub(crate) struct RunState {
    id: u64,
    pub counts: CpuRunCounts,
    pub dma_words: Vec<bool>,
    pub images: Vec<(Range<u32>, crate::GenerationId)>,
    pub adopted_generations: BTreeSet<crate::GenerationId>,
}

thread_local! {
    static RUN: RefCell<Option<RunState>> = const { RefCell::new(None) };
    static RUN_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Wrap one guest run (one program and generation catalog). The scope
/// spans guest coroutine switches, including contexts created mid-run.
/// Nested scopes would hide fallback from the outer gate and are rejected.
pub fn measure_cpu_run<T>(run: impl FnOnce() -> T) -> (T, CpuRunReceipt) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            RUN_ACTIVE.set(false);
            RUN.take();
        }
    }
    RUN.with_borrow_mut(|slot| {
        assert!(slot.is_none(), "nested CPU measurement");
        *slot = Some(RunState {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            ..Default::default()
        });
    });
    RUN_ACTIVE.set(true);
    let _reset = Reset;
    let result = run();
    RUN_ACTIVE.set(false);
    let counts = RUN.take().expect("CPU measurement ended early").counts;
    let build = crate::static_execution_build_receipt_v2();
    let mode = if build.production_aot && !build.dev_interpreter && !build.dynamic_mapped_runtime {
        CpuRunMode::StrictProduction
    } else {
        CpuRunMode::Diagnostic
    };
    (result, CpuRunReceipt { mode, counts })
}

#[inline(always)]
pub(crate) fn is_observing() -> bool {
    RUN_ACTIVE.get()
}

#[inline]
pub(crate) fn observe(f: impl FnOnce(&mut RunState)) {
    if !RUN_ACTIVE.get() {
        return;
    }
    RUN.with_borrow_mut(|slot| {
        if let Some(state) = slot {
            f(state);
        }
    });
}

pub(crate) fn dma_write(start: u32, len: u32) {
    observe(|state| {
        if state.dma_words.is_empty() {
            state.dma_words.resize(crate::runtime::RDRAM_LEN / 4, false);
        }
        let first = (start as usize / 4).min(state.dma_words.len());
        let end = (start as usize + len as usize)
            .div_ceil(4)
            .min(state.dma_words.len());
        state.dma_words[first..end].fill(true);
    });
}

pub(crate) fn rejected(ctx: &mut RecompContext, run: BlockRun) -> BlockRun {
    if let BlockExit::Fault(fault) = run.exit {
        unsupported(ctx, fault);
    }
    run
}

/// Shared sorted static host target PCs and optional dynamic-blocked KSEG0 PCs
/// installed into [`Provenance`] so local bank chaining can follow guest calls
/// and transfers directly while exiting on any static or dynamic host target.
#[derive(Clone, Debug)]
pub(crate) struct LocalCallHosts {
    static_pcs: std::sync::Arc<[u32]>,
    static_min: u32,
    static_max: u32,
    dynamic_pcs: Option<std::sync::Arc<[u32]>>,
    dyn_min: u32,
    dyn_max: u32,
}

impl LocalCallHosts {
    #[inline]
    pub(crate) fn new(
        static_pcs: std::sync::Arc<[u32]>,
        dynamic_pcs: Option<std::sync::Arc<[u32]>>,
    ) -> Self {
        let (static_min, static_max) = match (static_pcs.first(), static_pcs.last()) {
            (Some(&first), Some(&last)) => (first, last),
            _ => (u32::MAX, 0),
        };
        let (dyn_min, dyn_max) = match dynamic_pcs
            .as_deref()
            .and_then(|s| Some((*s.first()?, *s.last()?)))
        {
            Some(pair) => pair,
            None => (u32::MAX, 0),
        };
        Self {
            static_pcs,
            static_min,
            static_max,
            dynamic_pcs,
            dyn_min,
            dyn_max,
        }
    }

    #[inline]
    pub(crate) fn contains_dynamic(&self, pc: u32) -> bool {
        if pc < self.dyn_min || pc > self.dyn_max {
            return false;
        }
        self.dynamic_pcs
            .as_deref()
            .is_some_and(|pcs| pcs.binary_search(&pc).is_ok())
    }

    #[inline]
    pub(crate) fn overlaps_dynamic(&self, lo: u32, hi: u32) -> bool {
        if hi <= self.dyn_min || lo > self.dyn_max {
            return false;
        }
        let Some(pcs) = self.dynamic_pcs.as_deref() else {
            return false;
        };
        let idx = pcs.partition_point(|&pc| pc < lo);
        pcs.get(idx).is_some_and(|&pc| pc < hi)
    }

    #[inline]
    pub(crate) fn contains_call_host(&self, pc: u32) -> bool {
        if pc >= self.static_min
            && pc <= self.static_max
            && self.static_pcs.binary_search(&pc).is_ok()
        {
            return true;
        }
        self.contains_dynamic(pc)
    }
}

/// Per-target cleanliness hooks for local bank chaining when dynamic
/// host-binding dirty-line tracking is armed.
#[derive(Clone, Copy, Debug)]
pub struct LocalTargetCheck {
    pub line_clean: fn(u32) -> bool,
    pub span_clean: fn(u32, u32) -> bool,
    /// When `true`, only call edges (`Call` / `JumpLink` / `ResolveCall`)
    /// require `line_clean`; non-call transfers and intra-shard spans in the
    /// range cannot stand in for a dynamic block and skip dirty-line checks.
    pub calls_only: bool,
}

#[derive(Default, Debug)]
pub(crate) struct Provenance {
    pub c_runner: bool,
    pub turn_used_c_runner: bool,
    pub dispatch_any_c_runner: bool,
    pub dispatch_non_c_runner: bool,
    pub local_range: Range<u32>,
    pub local_call_hosts: Option<LocalCallHosts>,
    pub local_target_check: Option<LocalTargetCheck>,
    pub local_native_images_disjoint: bool,
    pub extra_turns: u32,
    pub indirect: Option<PendingTransfer>,
    interrupted: Option<PendingTransfer>,
    failed_fetch: Option<FailedFetch>,
}

#[derive(Debug)]
pub(crate) struct PendingTransfer {
    run: u64,
    pc: GuestPc,
    bank: Option<BankId>,
}

impl PendingTransfer {
    fn matches(&self, entry: ExecutionKey) -> bool {
        self.pc == entry.pc && self.bank.is_none_or(|bank| bank == entry.bank)
    }
}

impl Provenance {
    // A jump may cross banks. Pin the resolved destination before the host
    // can deliver an interrupt or remap the same virtual address.
    pub fn resolved(&mut self, entry: ExecutionKey) {
        self.indirect = self
            .indirect
            .take()
            .filter(|pending| pending.matches(entry));
        if let Some(pending) = &mut self.indirect {
            pending.bank = Some(entry.bank);
        }
    }

    pub fn interrupt(&mut self, pc: GuestPc) {
        self.interrupted = self
            .indirect
            .take()
            .filter(|pending| pending.pc == pc && pending.bank.is_some());
    }

    pub fn return_to_epc(&mut self, epc: u32) {
        self.indirect = self
            .interrupted
            .take()
            .filter(|pending| pending.pc.get() == epc);
    }

    pub fn abandon_interrupt(&mut self) {
        self.interrupted = None;
    }
}

// Copying registers cannot duplicate a transfer or reclaim one miss twice.
impl Clone for Provenance {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Debug)]
struct FailedFetch {
    run: u64,
    fault: CpuFault,
    indirect: Option<PendingTransfer>,
}

pub(crate) fn unsupported(ctx: &mut RecompContext, fault: CpuFault) {
    let indirect = ctx.provenance.indirect.take();
    ctx.provenance.failed_fetch = None;
    observe(|state| {
        match fault.kind {
            CpuFaultKind::UnknownBank
            | CpuFaultKind::UnmappedPc { .. }
            | CpuFaultKind::UnmappedPhysicalInstruction { .. } => {
                ctx.provenance.failed_fetch = Some(FailedFetch {
                    run: state.id,
                    fault,
                    indirect,
                });
            }
            CpuFaultKind::AmbiguousPc { .. }
            | CpuFaultKind::MissingAotEntry
            | CpuFaultKind::UnbackedTransferTarget { .. }
            | CpuFaultKind::GuardedUnmappedTransfer { .. }
            | CpuFaultKind::StaleInstructionIdentity { .. } => {}
            _ => return,
        }
        state.counts.unsupported_destinations += 1;
    });
}

// The live dispatcher tries a closed catalog before giving up on an
// unmapped fetch. Only the same context, run and fault may reclaim it.
pub(crate) fn generation_retry(
    ctx: &mut RecompContext,
    fault: CpuFault,
    activated: Option<ExecutionKey>,
) {
    if let Some(failed) = ctx.provenance.failed_fetch.take() {
        observe(|state| {
            if failed.run == state.id && failed.fault == fault {
                state.counts.unsupported_destinations -= 1;
                if let Some(entry) = activated {
                    ctx.provenance.indirect = failed.indirect;
                    ctx.provenance.resolved(entry);
                }
            }
        });
    }
}

pub(crate) fn issued(target: u32) -> Option<PendingTransfer> {
    let mut pending = None;
    observe(|state| {
        pending = Some(PendingTransfer {
            run: state.id,
            pc: GuestPc::new(target),
            bank: None,
        })
    });
    pending
}

/// Record how many guarded overlay/capture images were staged for the active
/// run measurement. No-op outside [`measure_cpu_run`].
pub fn record_staged_images(count: u64) {
    observe(|state| {
        state.counts.native.staged_images += count;
    });
}

/// Take provenance before calling the runner. The target can itself end
/// with another indirect transfer, including a jump back to the same PC.
pub(crate) fn generated(
    ctx: &mut RecompContext,
    entry: ExecutionKey,
    identified: bool,
    run: impl FnOnce(&mut RecompContext) -> BlockRun,
) -> BlockRun {
    generated_with_origin(ctx, entry, identified, CodeOrigin::ProvenResident, run)
}

/// [`generated`] with explicit [`CodeOrigin`] accounting so proven resident
/// code, resident gaps, proven overlays, and boot-captured images are never
/// conflated in [`CpuRunCounts::native`].
pub(crate) fn generated_with_origin(
    ctx: &mut RecompContext,
    entry: ExecutionKey,
    identified: bool,
    origin: CodeOrigin,
    run: impl FnOnce(&mut RecompContext) -> BlockRun,
) -> BlockRun {
    ctx.provenance.failed_fetch = None;
    let pending = ctx
        .provenance
        .indirect
        .take()
        .filter(|pending| pending.matches(entry));
    let result = run(ctx);
    let declined = result.instructions == 0
        && matches!(result.exit, BlockExit::Fault(CpuFault { at, kind: CpuFaultKind::MissingAotEntry }) if at == entry);
    if declined {
        ctx.provenance.indirect = pending;
        observe(|state| state.counts.declined_turns += 1);
        return result;
    }
    if matches!(result.exit, BlockExit::ImageChanged { .. }) {
        observe(|state| state.counts.native.image_changed_exits += 1);
    }
    if let BlockExit::Fault(fault) | BlockExit::ExecutableWriteFault(fault) = result.exit {
        unsupported(ctx, fault);
    }
    if result.instructions == 0 {
        if matches!(
            result.exit,
            BlockExit::ImageChanged { .. } | BlockExit::Checkpoint(_)
        ) {
            ctx.provenance.indirect = pending;
            if let BlockExit::Checkpoint(next) = result.exit {
                ctx.provenance.resolved(next);
            }
        }
        return result;
    }
    observe(|state| {
        let origin_counts = state.counts.native.origin_mut(origin);
        origin_counts.instructions += u64::from(result.instructions);
        let turns = 1 + u64::from(ctx.provenance.extra_turns);
        origin_counts.entries += turns;
        if identified {
            state.counts.verified_aot_entries += turns;
            if pending.is_some_and(|pending| pending.run == state.id) {
                state.counts.verified_indirect_transfers += 1;
            }
        } else {
            state.counts.unidentified_runner_entries += turns;
        }
    });
    result
}

impl RunState {
    // Keep the last verified owner across invalidation. A successful retry
    // can enter the replacement at a different PC within the same image.
    pub fn activate_image(
        &mut self,
        image: Range<u32>,
        id: crate::GenerationId,
        origin: CodeOrigin,
        newly_activated: bool,
        retired_origins: &[CodeOrigin],
    ) {
        let mut replaced = false;
        let mut suffix = None;
        self.images.retain_mut(|(old, owner)| {
            if old.end <= image.start || image.end <= old.start {
                return true;
            }
            replaced |= *owner != id;
            if old.start < image.start {
                if old.end > image.end {
                    suffix = Some((image.end..old.end, *owner));
                }
                old.end = image.start;
                return true;
            }
            old.start = image.end;
            old.start < old.end
        });
        self.images.extend(suffix);
        self.images.push((image, id));
        self.counts.code_replacements += u64::from(replaced);
        if newly_activated {
            self.counts.native.origin_mut(origin).activations += 1;
        }
        if self.adopted_generations.insert(id) {
            self.counts.native.adopted_images += 1;
        }
        self.retire_images(retired_origins);
    }

    pub fn retire_images(&mut self, retired_origins: &[CodeOrigin]) {
        for &origin in retired_origins {
            self.counts.native.origin_mut(origin).retirements += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BankId, BlockProgram, CodeBank, GeneratedBankRunner, GuestPc, InstructionBudget,
        ProgramArtifactIdentity, Rdram,
    };

    #[test]
    fn unbacked_transfer_is_counted_and_cannot_be_reclaimed() {
        use crate::UnbackedFetchRegion::{AbsentDevice, NoDevice};

        let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
        for (region, target) in [(NoDevice, 0x83F0_23F4), (AbsentDevice, 0x8600_1000)] {
            let fault = CpuFault {
                at: ExecutionKey::new(entry.bank, GuestPc::new(target)),
                kind: CpuFaultKind::UnbackedTransferTarget { region },
            };
            for exit in [BlockExit::Fault(fault), BlockExit::ExecutableWriteFault(fault)] {
                let mut ctx = RecompContext::new();
                let (_, receipt) = measure_cpu_run(|| {
                    generated(&mut ctx, entry, true, |_| BlockRun::new(exit, 2));
                    generation_retry(&mut ctx, fault, Some(entry));
                });
                assert_eq!(receipt.counts().unsupported_destinations, 1);
            }
        }
    }

    #[test]
    fn guarded_unmapped_transfer_is_counted_and_cannot_be_reclaimed() {
        let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
        let fault = CpuFault {
            at: ExecutionKey::new(entry.bank, GuestPc::new(0x8040_1200)),
            kind: CpuFaultKind::GuardedUnmappedTransfer {
                transfer_pc: GuestPc::new(0x8000_1008),
                link_register: Some(31),
                delay_slot_executed: true,
            },
        };
        for exit in [BlockExit::Fault(fault), BlockExit::ExecutableWriteFault(fault)] {
            let mut ctx = RecompContext::new();
            let (_, receipt) = measure_cpu_run(|| {
                generated(&mut ctx, entry, true, |_| BlockRun::new(exit, 2));
                generation_retry(&mut ctx, fault, Some(entry));
            });
            assert_eq!(receipt.counts().unsupported_destinations, 1);
        }
    }

    /// A runner of native turns leaves an entry to the dynamic lane by refusing it
    /// before it retires anything. That is not a destination nobody supports, and
    /// the transfer that led there is still unresolved.
    #[test]
    fn a_declined_turn_is_no_unsupported_destination_and_keeps_provenance() {
        let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
        let refusal = |at| {
            BlockExit::Fault(CpuFault {
                at,
                kind: CpuFaultKind::MissingAotEntry,
            })
        };
        let mut ctx = RecompContext::new();
        let (_, receipt) = measure_cpu_run(|| {
            ctx.record_indirect_transfer(10, 0x8000_0000, 8, entry.pc.get(), None);
            generated(&mut ctx, entry, true, |_| BlockRun::new(refusal(entry), 0));
            generated(&mut ctx, entry, true, |_| {
                BlockRun::new(BlockExit::Yield(entry), 1)
            });
        });
        let mut expected_native = NativeCounts::default();
        expected_native.origin_mut(CodeOrigin::ProvenResident).entries = 1;
        expected_native
            .origin_mut(CodeOrigin::ProvenResident)
            .instructions = 1;
        assert_eq!(
            receipt.counts(),
            &CpuRunCounts {
                verified_aot_entries: 1,
                verified_indirect_transfers: 1,
                declined_turns: 1,
                native: expected_native,
                ..Default::default()
            }
        );
        // The same fault about another entry, or after work, is not a refusal.
        let elsewhere = ExecutionKey::new(entry.bank, GuestPc::new(0x8000_2000));
        for (at, retired) in [(elsewhere, 0), (entry, 2)] {
            let (_, receipt) = measure_cpu_run(|| {
                generated(&mut ctx, entry, true, |_| {
                    BlockRun::new(refusal(at), retired)
                });
            });
            let counts = receipt.counts();
            assert_eq!((counts.unsupported_destinations, counts.declined_turns), (1, 0));
        }
    }

    #[test]
    fn cpu_receipt_rejects_nesting_and_resets_on_unwind() {
        let nested = std::panic::catch_unwind(|| measure_cpu_run(|| measure_cpu_run(|| ())));
        assert!(nested.is_err());
        assert_eq!(measure_cpu_run(|| ()).1.counts(), &CpuRunCounts::default());
    }

    #[test]
    fn cpu_receipt_verified_indirect_requires_an_entered_identified_target() {
        let bank = BankId::new(1);
        let pc = GuestPc::new(0x8000_0040);
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::new(bank, pc, vec![0x0100_0008, 0, 0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    |entry, _, ctx, _| {
                        if entry.pc.get() == 0x8000_0040 {
                            let target = ctx.r_u32(8);
                            ctx.record_indirect_transfer(
                                entry.bank.get(),
                                entry.pc.get(),
                                8,
                                target,
                                None,
                            );
                            BlockRun::new(
                                BlockExit::ResolveTransfer {
                                    source_bank: entry.bank,
                                    target_pc: GuestPc::new(target),
                                },
                                2,
                            )
                        } else {
                            BlockRun::new(BlockExit::Yield(entry), 1)
                        }
                    },
                    ProgramArtifactIdentity::new([1; 32]),
                ),
            )
            .unwrap();
        let mut ctx = RecompContext::new();
        let mut dispatch = |target: u32, budget| {
            ctx.set_r32(8, target as i32);
            program
                .dispatch(
                    ExecutionKey::new(bank, pc),
                    InstructionBudget::new(budget).unwrap(),
                    &mut ctx,
                    &mut Rdram::new(&mut []),
                    &mut |source, target| program.code().resolve_transfer(source, target),
                )
                .unwrap()
                .exit
        };
        let (_, receipt) = measure_cpu_run(|| {
            for _ in 0..70 {
                assert!(matches!(dispatch(0x8000_0048, 3), BlockExit::Yield(_)));
            }
            assert!(matches!(dispatch(0x8000_0048, 2), BlockExit::Checkpoint(_)));
            assert!(matches!(dispatch(0x8000_004c, 3), BlockExit::Fault(_)));
        });
        let mut expected_native = NativeCounts::default();
        expected_native.origin_mut(CodeOrigin::ProvenResident).entries = 142;
        expected_native
            .origin_mut(CodeOrigin::ProvenResident)
            .instructions = 214;
        assert_eq!(
            receipt.counts(),
            &CpuRunCounts {
                verified_aot_entries: 142,
                verified_indirect_transfers: 70,
                unsupported_destinations: 1,
                native: expected_native,
                ..Default::default()
            }
        );
        println!("{}", serde_json::to_string(&receipt).unwrap());
    }

    const SOURCE: ExecutionKey = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
    const TARGET: ExecutionKey = ExecutionKey::new(SOURCE.bank, GuestPc::new(0x8000_1008));
    const VECTOR: ExecutionKey = ExecutionKey::new(BankId::new(2), GuestPc::new(0x8000_0180));

    fn run_interrupt_bank(
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        _: &mut Rdram<'_>,
    ) -> BlockRun {
        if entry == VECTOR {
            return BlockRun::new(
                BlockExit::ResolveTransfer {
                    source_bank: entry.bank,
                    target_pc: GuestPc::new(ctx.exception_return_pc()),
                },
                1,
            );
        }
        if budget.get() < 2 {
            return BlockRun::new(BlockExit::Checkpoint(entry), 0);
        }
        if entry == SOURCE {
            let pc = ctx.r_u32(8);
            ctx.record_indirect_transfer(entry.bank.get(), entry.pc.get(), 8, pc, None);
            return BlockRun::new(
                BlockExit::ResolveTransfer {
                    source_bank: entry.bank,
                    target_pc: GuestPc::new(pc),
                },
                2,
            );
        }
        if entry.pc == TARGET.pc {
            ctx.set_r32(2, ctx.r_u32(2) as i32 + 1);
        }
        BlockRun::new(
            BlockExit::Transfer(ExecutionKey::new(entry.bank, TARGET.pc)),
            2,
        )
    }

    fn interrupt_program(alias: bool) -> BlockProgram {
        use crate::CodeSpan;
        let mut program = BlockProgram::new();
        let target = vec![0x1000_ffff, 0x2442_0001]; // loop, increment v0 in delay slot
        let mut handler = vec![CodeSpan::new(VECTOR.bank, VECTOR.pc, vec![0x4200_0018]).unwrap()];
        if alias {
            handler.push(CodeSpan::new(VECTOR.bank, TARGET.pc, target.clone()).unwrap());
        }
        let mut words = vec![0x0100_0008, 0]; // jr t0, nop
        words.extend(target);
        words.extend([0x1000_fffd, 0]); // direct branch back to TARGET
        for code in [
            CodeBank::new(SOURCE.bank, SOURCE.pc, words).unwrap(),
            CodeBank::from_spans(VECTOR.bank, handler).unwrap(),
        ] {
            let bank = code.id();
            program
                .register(
                    code,
                    GeneratedBankRunner::new_with_artifact_identity(
                        bank,
                        run_interrupt_bank,
                        ProgramArtifactIdentity::new([bank.get() as u8; 32]),
                    ),
                )
                .unwrap();
        }
        program
    }

    fn checkpoint(
        program: &BlockProgram,
        ctx: &mut RecompContext,
        entry: ExecutionKey,
        budget: u32,
    ) -> ExecutionKey {
        let dispatched = program
            .dispatch(
                entry,
                InstructionBudget::new(budget).unwrap(),
                ctx,
                &mut Rdram::new(&mut []),
                &mut |bank, pc| program.code().resolve_transfer(bank, pc),
            )
            .unwrap();
        let BlockExit::Checkpoint(next) = dispatched.exit else {
            panic!("{dispatched:?}")
        };
        next
    }

    fn interrupt_before_target(
        program: &BlockProgram,
        ctx: &mut RecompContext,
        target: ExecutionKey,
    ) {
        use crate::{enter_pending_interrupt, CpuInterruptLine};
        let timer = CpuInterruptLine::TIMER;
        ctx.write_cop0(12, timer.cause_bit() | 1);
        ctx.set_r32(8, target.pc.get() as i32);
        let next = checkpoint(program, ctx, SOURCE, 2);
        assert_eq!(next, target);
        assert_eq!(ctx.indirect_transfer_observations().len(), 1);
        assert_eq!(ctx.r_u32(2), 0);
        timer.set_level(ctx, true);
        let vector = enter_pending_interrupt(ctx, next.pc).unwrap();
        assert_eq!(
            program.code().resolve_transfer(next.bank, vector),
            Ok(VECTOR)
        );
        assert_eq!(ctx.cop0_epc, target.pc.sign_extended());
        timer.set_level(ctx, false);
    }

    #[test]
    fn cpu_receipt_interrupt_eret_then_zero_progress_retry_counts_once() {
        let execute = || {
            let program = interrupt_program(false);
            let mut ctx = RecompContext::new();
            interrupt_before_target(&program, &mut ctx, TARGET);
            assert_eq!(checkpoint(&program, &mut ctx, VECTOR, 2), TARGET);
            assert_eq!(ctx.cop0_status & 2, 0);
            assert_eq!(ctx.r_u32(2), 0);
            assert_eq!(checkpoint(&program, &mut ctx, TARGET, 4), TARGET);
            assert_eq!(ctx.r_u32(2), 2);
            (
                ctx.evidence_snapshot_v1(),
                program.copy_execution_destinations(),
            )
        };
        let (measured, receipt) = measure_cpu_run(execute);
        assert_eq!(measured, execute());
        assert_eq!(
            measured
                .1
                .iter()
                .map(|o| (o.destination, o.instructions))
                .collect::<Vec<_>>(),
            [
                (SOURCE, 2),
                (VECTOR, 1),
                (TARGET, 0),
                (TARGET, 2),
                (TARGET, 2)
            ]
        );
        let mut expected_native = NativeCounts::default();
        expected_native.origin_mut(CodeOrigin::ProvenResident).entries = 4;
        expected_native
            .origin_mut(CodeOrigin::ProvenResident)
            .instructions = 7;
        assert_eq!(
            receipt.counts(),
            &CpuRunCounts {
                verified_aot_entries: 4,
                verified_indirect_transfers: 1,
                native: expected_native,
                ..Default::default()
            }
        );
    }

    #[test]
    fn cpu_receipt_eret_diversion_or_other_bank_cannot_claim_reused_pc() {
        for alias in [false, true] {
            let program = interrupt_program(alias);
            let (_, receipt) = measure_cpu_run(|| {
                let mut ctx = RecompContext::new();
                interrupt_before_target(&program, &mut ctx, TARGET);
                if !alias {
                    ctx.write_cop0(14, TARGET.pc.get() + 8);
                }
                let next = checkpoint(&program, &mut ctx, VECTOR, 1);
                if alias {
                    assert_eq!(next, ExecutionKey::new(VECTOR.bank, TARGET.pc));
                } else {
                    assert_eq!(next.pc.get(), TARGET.pc.get() + 8);
                }
                checkpoint(&program, &mut ctx, next, if alias { 2 } else { 4 });
                assert_eq!(ctx.r_u32(2), 1);
            });
            assert_eq!(
                receipt.counts().verified_indirect_transfers,
                0,
                "alias={alias}"
            );
        }
    }

    #[test]
    fn cpu_receipt_vector_at_target_is_not_the_interrupted_entry() {
        let program = interrupt_program(false);
        let (_, receipt) = measure_cpu_run(|| {
            let mut ctx = RecompContext::new();
            interrupt_before_target(&program, &mut ctx, VECTOR);
            ctx.write_cop0(14, TARGET.pc.get());
            assert_eq!(checkpoint(&program, &mut ctx, VECTOR, 3), TARGET);
            assert_eq!(ctx.r_u32(2), 1);
        });
        assert_eq!(receipt.counts().verified_aot_entries, 3);
        assert_eq!(receipt.counts().verified_indirect_transfers, 0);
    }

    #[test]
    fn cpu_receipt_abandoned_exception_cannot_reclaim_target() {
        for error_return in [false, true] {
            let program = interrupt_program(false);
            let (_, receipt) = measure_cpu_run(|| {
                let mut ctx = RecompContext::new();
                interrupt_before_target(&program, &mut ctx, TARGET);
                if error_return {
                    ctx.write_cop0(30, TARGET.pc.get());
                    ctx.write_cop0(12, ctx.cop0_status | 4);
                } else {
                    ctx.write_cop0(12, ctx.cop0_status & !2);
                    ctx.write_cop0(12, ctx.cop0_status | 2);
                }
                assert_eq!(checkpoint(&program, &mut ctx, VECTOR, 3), TARGET);
                assert_eq!(ctx.r_u32(2), 1);
            });
            assert_eq!(receipt.counts().verified_indirect_transfers, 0);
        }
    }

    #[test]
    fn cpu_receipt_interrupt_cannot_cross_measurements() {
        let program = interrupt_program(false);
        let mut ctx = RecompContext::new();
        let (_, first) = measure_cpu_run(|| interrupt_before_target(&program, &mut ctx, TARGET));
        let (_, second) = measure_cpu_run(|| checkpoint(&program, &mut ctx, VECTOR, 3));
        assert_eq!(ctx.r_u32(2), 1);
        for receipt in [first, second] {
            assert_eq!(receipt.counts().verified_indirect_transfers, 0);
        }
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[test]
    fn cpu_receipt_separates_dynamic_mapped_from_dev_interpreter() {
        let mut catalog = crate::fetch::DynamicMappedUnitCatalogV1::new([1; 32]).unwrap();
        let mut storage = [0u8; 128];
        let (_, receipt) = measure_cpu_run(|| {
            catalog
                .activate_and_run(
                    ExecutionKey::new(BankId::new(7), GuestPc::new(0x8000_0040)),
                    InstructionBudget::new(2).unwrap(),
                    &mut RecompContext::new(),
                    &mut Rdram::new(&mut storage),
                    |_| false,
                )
                .unwrap();
        });
        assert_eq!(receipt.counts().dynamic_mapped_entries, 1);
        assert_eq!(receipt.counts().dev_interpreter_entries, 0);
        assert_eq!(receipt.mode(), CpuRunMode::Diagnostic);
    }

    #[cfg(feature = "dev-interpreter")]
    #[test]
    fn cpu_receipt_diagnostic_counts_only_admitted_interpreter_entries() {
        use crate::{FallbackProgram, PhysicalCodeBank};
        let bank = BankId::new(7);
        let pc = GuestPc::new(0x8000_0040);
        let mut ctx = RecompContext::new();
        let mut mem = Rdram::new(&mut []);
        let budget = InstructionBudget::new(2).unwrap();
        let entry = ExecutionKey::new(bank, pc);
        let (_, receipt) = measure_cpu_run(|| {
            let mut program = FallbackProgram::new();
            program
                .register_dynamic_mips(CodeBank::new(bank, pc, vec![0x0100_0008, 0]).unwrap())
                .unwrap();
            let hole = ExecutionKey::new(bank, GuestPc::new(pc.get() + 8));
            assert_eq!(
                program.run(hole, budget, &mut ctx, &mut mem).instructions,
                0
            );
            assert_eq!(
                program.run(entry, budget, &mut ctx, &mut mem).instructions,
                2
            );
            let mut mapped = BlockProgram::new();
            mapped
                .register_physical_code(
                    PhysicalCodeBank::new(bank, 0x40, vec![0x2402_0001]).unwrap(),
                )
                .unwrap();
            assert_eq!(
                mapped.run(entry, budget, &mut ctx, &mut mem).instructions,
                1
            );
        });
        assert_eq!(receipt.mode(), CpuRunMode::Diagnostic);
        assert_eq!(
            receipt.counts(),
            &CpuRunCounts {
                dev_interpreter_entries: 2,
                unsupported_destinations: 1,
                ..Default::default()
            }
        );
        println!("{}", serde_json::to_string(&receipt).unwrap());
        assert_eq!(measure_cpu_run(|| ()).1.counts(), &CpuRunCounts::default());
    }

    #[test]
    fn a_gap_turn_is_not_proven_resident() {
        const PROVEN_PC: GuestPc = GuestPc::new(0x8000_1000);
        const GAP_PC: GuestPc = GuestPc::new(0x8000_1010);
        let bank = BankId::new(1);
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::from_spans(
                    bank,
                    vec![
                        crate::CodeSpan::new(bank, PROVEN_PC, vec![0x2402_0001]).unwrap(),
                        crate::CodeSpan::new(bank, GAP_PC, vec![0x2402_0002, 0x2402_0003]).unwrap(),
                    ],
                )
                .unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    |entry, _, _, _| {
                        let count = if entry.pc == GAP_PC { 2 } else { 1 };
                        BlockRun::new(BlockExit::Yield(entry), count)
                    },
                    ProgramArtifactIdentity::new([9; 32]),
                ),
            )
            .unwrap();
        program.set_resident_gaps(bank, vec![GAP_PC.get()..GAP_PC.get() + 8]);

        let mut ctx = RecompContext::new();
        let mut mem = Rdram::new(&mut []);
        let budget = InstructionBudget::new(4).unwrap();
        let (_, receipt) = measure_cpu_run(|| {
            program.run(ExecutionKey::new(bank, GAP_PC), budget, &mut ctx, &mut mem);
        });
        let native = &receipt.counts().native;
        assert_eq!(native.origin(CodeOrigin::ProvenResident).instructions, 0);
        assert_eq!(native.origin(CodeOrigin::ProvenResident).entries, 0);
        assert_eq!(native.origin(CodeOrigin::ResidentGap).instructions, 2);
        assert_eq!(native.origin(CodeOrigin::ResidentGap).entries, 1);
        assert_eq!(native.proven_instructions(), 0);
        assert_eq!(native.guarded_instructions(), 2);

        let (_, both) = measure_cpu_run(|| {
            program.run(ExecutionKey::new(bank, PROVEN_PC), budget, &mut ctx, &mut mem);
            program.run(ExecutionKey::new(bank, GAP_PC), budget, &mut ctx, &mut mem);
        });
        let native = &both.counts().native;
        assert_eq!(native.origin(CodeOrigin::ProvenResident).instructions, 1);
        assert_eq!(native.origin(CodeOrigin::ResidentGap).instructions, 2);
        assert_eq!(native.total_instructions(), 3);
    }
}
