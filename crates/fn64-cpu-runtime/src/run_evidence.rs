//! Per-run CPU evidence for the single host thread driving guest execution.
//! Source: docs/UNIVERSAL-RUNTIME-PLAN.md, CPU dispatch and generation admission.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{BlockExit, BlockRun, CpuFault, CpuFaultKind, ExecutionKey, RecompContext};

#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct CpuRunCounts {
    pub verified_aot_entries: u64,
    pub verified_indirect_transfers: u64,
    pub unsupported_destinations: u64,
    pub generation_misses: u64,
    pub generation_misses_after_dma: u64,
    pub code_replacements: u64,
    pub dev_interpreter_entries: u64,
    pub dynamic_mapped_entries: u64,
    pub unidentified_runner_entries: u64,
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
}

thread_local! {
    static RUN: RefCell<Option<RunState>> = const { RefCell::new(None) };
}

/// Wrap one guest run (one program and generation catalog). The scope
/// spans guest coroutine switches, including contexts created mid-run.
/// Nested scopes would hide fallback from the outer gate and are rejected.
pub fn measure_cpu_run<T>(run: impl FnOnce() -> T) -> (T, CpuRunReceipt) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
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
    let _reset = Reset;
    let result = run();
    let counts = RUN.take().expect("CPU measurement ended early").counts;
    let build = crate::static_execution_build_receipt_v2();
    let mode = if build.production_aot && !build.dev_interpreter && !build.dynamic_mapped_runtime {
        CpuRunMode::StrictProduction
    } else {
        CpuRunMode::Diagnostic
    };
    (result, CpuRunReceipt { mode, counts })
}

#[inline]
pub(crate) fn observe(f: impl FnOnce(&mut RunState)) {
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

#[derive(Default, Debug)]
pub(crate) struct Provenance {
    pub indirect: Option<(u64, u32)>,
    failed_fetch: Option<FailedFetch>,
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
    indirect: Option<(u64, u32)>,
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
            | CpuFaultKind::StaleInstructionIdentity { .. } => {}
            _ => return,
        }
        state.counts.unsupported_destinations += 1;
    });
}

// The live dispatcher tries a closed catalog before giving up on an
// unmapped fetch. Only the same context, run and fault may reclaim it.
pub(crate) fn generation_retry(ctx: &mut RecompContext, fault: CpuFault, activated: bool) {
    if let Some(failed) = ctx.provenance.failed_fetch.take() {
        observe(|state| {
            if failed.run == state.id && failed.fault == fault {
                state.counts.unsupported_destinations -= 1;
                if activated {
                    ctx.provenance.indirect = failed.indirect;
                }
            }
        });
    }
}

pub(crate) fn issued(target: u32) -> Option<(u64, u32)> {
    let mut pending = None;
    observe(|state| pending = Some((state.id, target)));
    pending
}

/// Take provenance before calling the runner. The target can itself end
/// with another indirect transfer, including a jump back to the same PC.
pub(crate) fn generated(
    ctx: &mut RecompContext,
    entry: ExecutionKey,
    identified: bool,
    run: impl FnOnce(&mut RecompContext) -> BlockRun,
) -> BlockRun {
    ctx.provenance.failed_fetch = None;
    let pending = ctx.provenance.indirect.take();
    let result = run(ctx);
    if let BlockExit::Fault(fault) | BlockExit::ExecutableWriteFault(fault) = result.exit {
        unsupported(ctx, fault);
    }
    if result.instructions == 0 {
        if matches!(
            result.exit,
            BlockExit::ImageChanged { .. } | BlockExit::Checkpoint(_)
        ) {
            ctx.provenance.indirect = pending;
        }
        return result;
    }
    observe(|state| {
        if identified {
            state.counts.verified_aot_entries += 1;
            if pending == Some((state.id, entry.pc.get())) {
                state.counts.verified_indirect_transfers += 1;
            }
        } else {
            state.counts.unidentified_runner_entries += 1;
        }
    });
    result
}

impl RunState {
    // Keep the last verified owner across invalidation. A successful retry
    // can enter the replacement at a different PC within the same image.
    pub fn activate_image(&mut self, image: Range<u32>, id: crate::GenerationId) {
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
        assert_eq!(
            receipt.counts(),
            &CpuRunCounts {
                verified_aot_entries: 142,
                verified_indirect_transfers: 70,
                unsupported_destinations: 1,
                ..Default::default()
            }
        );
        println!("{}", serde_json::to_string(&receipt).unwrap());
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
}
