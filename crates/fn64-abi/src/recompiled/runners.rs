use super::*;

#[cfg(feature = "dynamic-mapped-runtime")]
mod exact_turns;
#[cfg(feature = "dynamic-mapped-runtime")]
pub(super) mod stepper;

/// Catalog-resolution and unified-dispatch failures raised while running a
/// canonical live block program. Each variant's rendered text is
/// byte-identical to the `format!`/`.to_string()` call it replaces; the
/// nested error values are stored pre-rendered (`String`) rather than as
/// typed `#[source]` fields because none of the call sites this replaces
/// exposed a `source()` before.
#[derive(Debug, thiserror::Error)]
pub(super) enum RunnersDispatchError {
    #[error("generation activation at {target_pc} failed: {error}")]
    GenerationActivationFailed { target_pc: GuestPc, error: String },
    #[error("activated target {target_pc} did not resolve: {fault}")]
    ActivatedTargetUnresolved { target_pc: GuestPc, fault: String },
    #[error("target {target_pc} does not resolve: {fault}")]
    TargetUnresolved { target_pc: GuestPc, fault: String },
    #[error("activated entry {target_pc} did not resolve: {fault}")]
    ActivatedEntryUnresolved { target_pc: GuestPc, fault: String },
    #[error("entry {target_pc} does not resolve: {fault}")]
    EntryUnresolved { target_pc: GuestPc, fault: String },
    #[error("call generation activation at {target_pc} failed: {error}")]
    CallGenerationActivationFailed { target_pc: GuestPc, error: String },
    #[error("activated call target {target_pc} did not resolve: {fault}")]
    ActivatedCallTargetUnresolved { target_pc: GuestPc, fault: String },
    #[error("call target {target_pc} does not resolve: {fault}")]
    CallTargetUnresolved { target_pc: GuestPc, fault: String },
    // Every variant below this line is constructed only from
    // `#[cfg(feature = "dynamic-mapped-runtime")]` code (the unified-catalog
    // resolvers and `dispatch_unified_catalog_slice`), so under plain
    // `recomp-rs` they are never constructed -- a hard `dead_code` error
    // under CI's `-D warnings`, found once CI started building the feature
    // (5.3b). Gating them mirrors the gating already on their constructors.
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("generation activation at {target_pc} is ambiguous: {error}")]
    GenerationActivationAmbiguous { target_pc: GuestPc, error: String },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("generation activation at {target_pc} did not produce an executable owner: {error}")]
    GenerationActivationNoOwner { target_pc: GuestPc, error: String },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("entry generation activation at {target_pc} is ambiguous: {error}")]
    EntryGenerationActivationAmbiguous { target_pc: GuestPc, error: String },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error(
        "entry generation activation at {target_pc} did not produce an executable owner: {error}"
    )]
    EntryGenerationActivationNoOwner { target_pc: GuestPc, error: String },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("unified catalog instruction count overflow")]
    UnifiedInstructionCountOverflow,
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("unified catalog block count overflow")]
    UnifiedBlockCountOverflow,
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("unified catalog consumed more than its slice budget")]
    UnifiedSliceBudgetExceeded,
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("static catalog dispatch failed at {entry}: {error}")]
    StaticCatalogDispatchFailed { entry: ExecutionKey, error: String },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error(
        "dynamic mapped unit at {attempted} executed {instructions} instructions with budget {budget}"
    )]
    DynamicMappedUnitOverBudget {
        attempted: ExecutionKey,
        instructions: u32,
        budget: u32,
    },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("dynamic fetch at {attempted} charged {attempted_instructions} instructions with budget {budget}")]
    DynamicFetchOverBudget {
        attempted: ExecutionKey,
        attempted_instructions: u32,
        budget: u32,
    },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("dynamic mapped activation at {attempted} failed: {error}")]
    DynamicMappedActivationFailed {
        attempted: ExecutionKey,
        error: String,
    },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("unified catalog continuing exit made no progress at {key}: {exit:?}")]
    UnifiedCatalogNoProgress { key: ExecutionKey, exit: BlockExit },
    #[cfg(feature = "dynamic-mapped-runtime")]
    #[error("{0}")]
    IndivisibleUnitExceedsBudget(String),
}

/// HostKernel's held-switch probe: under GuestKernel the guest's own
/// exception handler switches threads, through the RCP line probe instead.
/// Interleaving closed: a device deadline readies a higher priority while the
/// running thread is between `__osDisableInt` and `__osRestoreInt`; every
/// checkpoint of its loop lands masked, and the restore reopens IE and masks
/// it again with no checkpoint between, so the readied thread never ran.
pub(super) fn host_held_thread_switch() -> Option<fn64_cpu_runtime::HeldThreadSwitch> {
    matches!(
        with_executor(|executor| executor.kernel_authority_evidence_snapshot()),
        fn64_runtime::KernelAuthorityEvidenceSnapshot::HostKernel
    )
    .then_some(running_thread_outranked)
}

fn running_thread_outranked() -> bool {
    with_executor(|executor| executor.running_thread_outranked())
}

/// The IP2 probe a booting guest thread installs: the live MI level under
/// GuestKernel, and none under HostKernel, which owns RCP delivery. Kernel
/// authority is fixed before boot, so the choice holds for the session.
pub(super) fn guest_rcp_interrupt_line() -> Option<fn64_cpu_runtime::RcpInterruptLine> {
    matches!(
        with_executor(|executor| executor.kernel_authority_evidence_snapshot()),
        fn64_runtime::KernelAuthorityEvidenceSnapshot::GuestKernel
    )
    .then_some(crate::pi::cpu_interrupt_pending)
}

/// Bring the context's COP0 timing and interrupt lines up to the executor's
/// state; returns whether GuestKernel owns RCP delivery.
fn latch_authorized_interrupt_lines(ctx: &mut RsContext) -> bool {
    let (count, count_phase, compare, timer_pending, kernel_authority) =
        with_executor(|executor| {
            (
                executor.cp0_count(),
                executor.cp0_count_phase(),
                executor.cp0_compare(),
                executor.cp0_timer_pending(),
                executor.kernel_authority_evidence_snapshot(),
            )
        });
    ctx.synchronize_cop0_timing(count, count_phase, compare);
    CpuInterruptLine::TIMER.set_level(ctx, timer_pending);
    let guest_owns_rcp = matches!(
        kernel_authority,
        fn64_runtime::KernelAuthorityEvidenceSnapshot::GuestKernel
    );
    CpuInterruptLine::RCP.set_level(ctx, guest_owns_rcp && crate::pi::cpu_interrupt_pending());
    guest_owns_rcp
}

/// Issue ends the slice on either write, block on Count. No spin iterations
/// may be appended across that boundary. Block commits Count after its MTC0
/// (resetting the half-rate phase) and Compare as of its MTC0. Clear acknowledged IP7 before
/// the checkpoint suspends to prevent re-entry after ERET.
fn defer_timing_write(ctx: &mut RsContext, instructions: u32) -> bool {
    use fn64_runtime::executor::Cp0TimingWrite;
    let (count, compare) = ctx.take_cop0_timing_writes_with_cycles();
    if count.is_none() && compare.is_none() {
        return false;
    }
    with_executor(|executor| {
        if fn64_cpu_runtime::cpi::issue_timing() {
            let write = match (count, compare) {
                (Some(write), None) => Cp0TimingWrite::Count(write.value),
                (None, Some(write)) => Cp0TimingWrite::Compare(write.value),
                _ => unreachable!("each clock write ends its own slice"),
            };
            executor.defer_cp0_write(write, instructions, fn64_cpu_runtime::mmio_stall_cycles());
            true
        } else {
            if let Some(write) = count {
                executor.set_cp0_count_within_checkpoint(write.value, write.cycles);
            }
            if let Some(write) = compare {
                executor.write_cp0_compare_within_checkpoint(write.value, write.cycles);
            }
            count.is_some()
        }
    })
}

/// Whether an interrupt could switch threads at this checkpoint. Thread
/// dispatch reaches a running `OSThread` only through an RCP or timer
/// interrupt, so with both gated by Status the thread keeps the CPU.
fn checkpoint_preemption(ctx: &RsContext) -> fn64_runtime::CheckpointPreemption {
    if ctx.thread_switch_admissible() {
        fn64_runtime::CheckpointPreemption::Interruptible
    } else {
        fn64_runtime::CheckpointPreemption::Masked
    }
}

/// The HostKernel occurrence the next sample would accept, if any.
fn host_interrupt_acceptable(ctx: &RsContext) -> Option<fn64_runtime::InterruptOccurrence> {
    CpuInterruptLine::RCP
        .enabled_by_status(ctx)
        .then(crate::pi::host_interrupt_occurrence_ready)
        .flatten()
}

fn sample_authorized_pending_interrupt(ctx: &mut RsContext, resume_pc: GuestPc) -> Option<GuestPc> {
    super::machine_snapshot::checkpoint(ctx, resume_pc);
    // Exact interleaving: checkpoint suspension -> executor advances Count
    // and latches Compare/IP7 plus due RCP events -> coroutine resume -> this
    // sample -> exception entry before the resumed guest block. HostKernel
    // owns RCP-to-message delivery, so only GuestKernel may expose MI/IP2 to
    // guest exception code. Timer/IP7 remains architectural CPU state.
    let guest_owns_rcp = latch_authorized_interrupt_lines(ctx);
    fn64_runtime::rcp_trace::dispatch(resume_pc.get());
    let census_lines = fn64_runtime::timing_census::armed().then(|| {
        let admitted = |line: CpuInterruptLine| {
            ctx.cop0_cause & line.cause_bit() != 0 && line.enabled_by_status(ctx)
        };
        (
            admitted(CpuInterruptLine::TIMER),
            admitted(CpuInterruptLine::RCP),
        )
    });
    let guest_vector = enter_pending_interrupt(ctx, resume_pc);
    if guest_vector.is_some() && fn64_runtime::rcp_trace::active() {
        fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Interrupt {
            pc: resume_pc.get(),
            cause: ctx.cop0_cause,
            status: ctx.cop0_status,
        });
    }
    if let (Some(_), Some(lines)) = (guest_vector, census_lines) {
        note_guest_interrupt(lines);
    }
    if guest_vector.is_none() && !guest_owns_rcp {
        if let Some(occurrence) = host_interrupt_acceptable(ctx) {
            crate::suspend_active_coroutine(fn64_runtime::Yield::HostInterruptAccepted {
                occurrence,
                profile: fn64_runtime::HostKernelAdapterProfile::N64RecompLibultraV1,
                service_class: fn64_runtime::HostKernelServiceClass::DirectPifSi,
            });
        }
    }
    // This sample serves any interrupt-window request, including one another
    // coroutine left while this one was parked above.
    fn64_cpu_runtime::discard_interrupt_window_boundary();
    guest_vector
}

/// Census only: which asserted lines the guest exception entry just took.
fn note_guest_interrupt((timer, rcp): (bool, bool)) {
    use fn64_runtime::timing_census::TimingEvent;
    let at = with_executor(|executor| fn64_runtime::EmulatedInstant::new(executor.sim_time()));
    fn64_runtime::timing_census::note_lines(
        at,
        [
            timer.then_some(TimingEvent::GuestInterruptTimer),
            rcp.then_some(TimingEvent::GuestInterruptRcp),
        ],
    );
}

/// Whether [`sample_authorized_pending_interrupt`] would act at the next loop
/// turn with no further time passing. Probed on a copy, so the context the
/// checkpoint publishes is exactly the one a per-iteration run publishes.
fn authorized_interrupt_pending(ctx: &RsContext, resume_pc: GuestPc) -> bool {
    let mut probe = ctx.clone();
    let guest_owns_rcp = latch_authorized_interrupt_lines(&mut probe);
    enter_pending_interrupt(&mut probe, resume_pc).is_some()
        || (!guest_owns_rcp && host_interrupt_acceptable(&probe).is_some())
}

pub(super) fn run_block_program(
    live: &LiveBlockProgram,
    mut entry: ExecutionKey,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) {
    loop {
        if let Some(vector) = sample_authorized_pending_interrupt(ctx, entry.pc) {
            entry = live.resolve_transfer(entry.bank, vector).unwrap_or_else(|fault| {
                panic!(
                    "live BlockProgram interrupt vector {vector} from {entry} does not resolve: {fault:?}"
                )
            });
        }
        let mut resolver = LiveTransferResolver { live: live.clone() };
        let mut dispatched = {
            let program = live.program.borrow();
            program
                .dispatch_exposing_exceptions(entry, live.budget, ctx, mem, &mut resolver)
                .unwrap_or_else(|error| {
                    recompiled_gap_panic(format!(
                        "live BlockProgram dispatch failed at {entry}: {error}"
                    ))
                })
        };
        spin_telemetry::record_pc_turn(entry.pc.get(), dispatched.instructions, false);
        process_executable_writes(live, |offset| {
            mem.load_b(0xFFFF_FFFF_8000_0000u64 + u64::from(offset)) as u8
        });
        let image_changed_entry = match dispatched.exit {
            BlockExit::ImageChanged { at, miss } => Some(
                fn64_cpu_runtime::without_mmio_stall_charges(|| {
                    activate_fetch_generation(live, at, miss, |offset| {
                        mem.load_b(0xFFFF_FFFF_8000_0000u64 + u64::from(offset)) as u8
                    })
                })
                .unwrap_or_else(|error| recompiled_gap_panic(error.to_string())),
            ),
            _ => None,
        };
        let unresolved_generation_entry = match dispatched.exit {
            BlockExit::Fault(fault @ CpuFault {
                at,
                kind:
                    fn64_cpu_runtime::CpuFaultKind::UnknownBank
                    | fn64_cpu_runtime::CpuFaultKind::UnmappedPc { .. }
                    | fn64_cpu_runtime::CpuFaultKind::UnmappedPhysicalInstruction { .. },
            }) => live
                .precompiled_generations
                .borrow_mut()
                .as_mut()
                .and_then(|catalog| {
                    let activated = fn64_cpu_runtime::without_mmio_stall_charges(|| {
                        catalog.activate_for_fault_with(fault, ctx, |vaddr| {
                            mem.load_bu(0xffff_ffff_0000_0000u64 | u64::from(vaddr))
                        })
                    });
                    match activated {
                        Ok(resolution) => Some(resolution.entry),
                        Err(GenerationLookupError::UnmappedPc { .. }) => None,
                        Err(error) => recompiled_gap_panic(format!(
                            "closed AOT pack could not activate attempted fetch at {}: {error}",
                            at.pc
                        )),
                    }
                }),
            _ => None,
        };
        let executable_write_fault_entry = match dispatched.exit {
            BlockExit::ExecutableWriteFault(fault) => {
                assert!(
                    dispatched.instructions > 0,
                    "live BlockProgram returned {:?} without guest progress",
                    dispatched.exit
                );
                let vector = super::enter_guest_exception(fault, ctx, mem).unwrap_or_else(|| {
                    let destinations = live.program.borrow().copy_execution_destinations();
                    recompiled_gap_panic(format_non_architectural_fault_telemetry(
                        format!(
                            "live BlockProgram executable-write boundary retained a non-architectural fault: {fault:?}"
                        ),
                        &destinations,
                        ctx,
                    ))
                });
                Some(
                    live.resolve_transfer(fault.at.bank, vector)
                        .unwrap_or_else(|mapping_fault| {
                            recompiled_gap_panic(format!(
                                "live BlockProgram executable-write exception vector {vector} does not resolve after generation replacement: {mapping_fault:?}"
                            ))
                        }),
                )
            }
            _ => None,
        };
        if !defer_timing_write(ctx, dispatched.instructions) {
            retire_inert_idle_spin(&mut dispatched, live.budget, ctx, mem);
        }
        if dispatched.instructions > 0 {
            crate::suspend_active_coroutine(fn64_runtime::Yield::InstructionCheckpoint {
                instructions: dispatched.instructions,
                stall_cycles: fn64_cpu_runtime::take_mmio_stall_cycles(),
                preemption: checkpoint_preemption(ctx),
            });
        }
        match dispatched.exit {
            BlockExit::Checkpoint(next) | BlockExit::Yield(next) => {
                assert!(
                    dispatched.instructions > 0,
                    "live BlockProgram returned {:?} without guest progress",
                    dispatched.exit
                );
                entry = live
                    .resolve_transfer(next.bank, next.pc)
                    .unwrap_or_else(|fault| {
                        recompiled_gap_panic(format!(
                            "live BlockProgram checkpoint {next} no longer resolves: {fault:?}"
                        ))
                    });
            }
            BlockExit::ExecutableWrite {
                source_bank,
                resume,
            } => {
                assert!(
                    dispatched.instructions > 0,
                    "live BlockProgram returned {:?} without guest progress",
                    dispatched.exit
                );
                entry = live
                    .resolve_transfer(source_bank, resume.pc)
                    .unwrap_or_else(|fault| {
                        recompiled_gap_panic(format!(
                            "live BlockProgram executable-write resume {resume} no longer resolves after generation replacement: {fault:?}"
                        ))
                    });
            }
            BlockExit::ExecutableWriteResolveCall {
                source_bank,
                target_pc,
                resume,
            } => {
                assert!(
                    dispatched.instructions > 0,
                    "live BlockProgram returned {:?} without guest progress",
                    dispatched.exit
                );
                let mut resolver = LiveTransferResolver { live: live.clone() };
                match resolver.resolve_call(source_bank, target_pc, resume) {
                    Ok(CallResolution::Revalidate) => {
                        unreachable!("the live transfer resolver never asks to revalidate")
                    }
                    Ok(CallResolution::Guest(next)) => entry = next,
                    Ok(CallResolution::Host) => {
                        let host = fn64_cpu_runtime::resolve_host_function(target_pc.get())
                            .unwrap_or_else(|| {
                                recompiled_gap_panic(format!(
                                    "live BlockProgram requested unknown host call {:#010x}",
                                    target_pc.get()
                                ))
                            });
                        invoke_observed_block_host(target_pc, resume, host, ctx, mem);
                        entry = live
                            .resolve_transfer(source_bank, resume.pc)
                            .unwrap_or_else(|fault| {
                                recompiled_gap_panic(format!(
                                    "live BlockProgram executable-write host resume {resume} no longer resolves after generation replacement: {fault:?}"
                                ))
                            });
                    }
                    Err(fault) => recompiled_gap_panic(format!(
                        "live BlockProgram executable-write call target {target_pc} does not resolve after generation replacement: {fault:?}"
                    )),
                }
            }
            BlockExit::ExecutableWriteFault(_) => {
                entry = executable_write_fault_entry.unwrap_or_else(|| {
                    unreachable!(
                        "executable-write fault continuation was not prepared before suspension"
                    )
                });
            }
            BlockExit::ImageChanged { .. } => {
                entry = image_changed_entry.unwrap_or_else(|| {
                    unreachable!("image-change continuation was not prepared before suspension")
                });
            }
            BlockExit::HostCall { vram, resume } => {
                let host =
                    fn64_cpu_runtime::resolve_host_function(vram.get()).unwrap_or_else(|| {
                        recompiled_gap_panic(format!(
                            "live BlockProgram requested unknown host call {:#010x}",
                            vram.get()
                        ))
                    });
                invoke_observed_block_host(vram, resume, host, ctx, mem);
                entry = live
                    .resolve_transfer(resume.bank, resume.pc)
                    .unwrap_or_else(|fault| {
                        recompiled_gap_panic(format!(
                            "live BlockProgram host resume {resume} no longer resolves: {fault:?}"
                        ))
                    });
            }
            BlockExit::ThreadReturn => return,
            BlockExit::WideTransfer { .. } => wide_code_gap(ctx),
            BlockExit::Fault(_) if unresolved_generation_entry.is_some() => {
                entry = unresolved_generation_entry
                    .expect("attempted-fetch generation was checked above");
            }
            BlockExit::Fault(fault) => {
                assert!(
                    dispatched.instructions > 0,
                    "live BlockProgram returned {:?} without guest progress",
                    dispatched.exit
                );
                if park_host_scheduled_exception(None, fault, ctx, mem) {
                    unreachable!("parking a faulted host-scheduled thread does not return")
                }
                // Architectural exceptions (mid-function BREAK/SYSCALL and the
                // conditional traps, which the block emitter renders as
                // `BlockExit::Fault { kind: Exception }`) are vectored through
                // the installed handler exactly like the executable-write
                // boundary above: `enter_exception` commits EPC/EXL/Cause.BD
                // and returns the BEV-selected vector, then the handler bank is
                // resolved as an ordinary transfer. Only a genuinely
                // non-architectural fault (a real lane gap) stays loud.
                let fault_bank = fault.at.bank;
                let vector = super::enter_guest_exception(fault, ctx, mem).unwrap_or_else(|| {
                    let destinations = live.program.borrow().copy_execution_destinations();
                    recompiled_gap_panic(format_non_architectural_fault_telemetry(
                        format!(
                            "live BlockProgram stopped on non-architectural guest fault: {fault:?}"
                        ),
                        &destinations,
                        ctx,
                    ))
                });
                entry = live.resolve_transfer(fault_bank, vector).unwrap_or_else(|mapping_fault| {
                    recompiled_gap_panic(format!(
                        "live BlockProgram exception vector {vector} does not resolve: {mapping_fault:?}"
                    ))
                });
            }
            BlockExit::Transfer(_)
            | BlockExit::ResolveTransfer { .. }
            | BlockExit::ResolveCall { .. } => {
                unreachable!("BlockProgram::dispatch returned an internal transfer boundary")
            }
        }
    }
}

/// A build that holds only proven code has nothing to run there.
fn wide_code_gap(ctx: &RsContext) -> ! {
    let wide = ctx.wide_pc.expect("a wide transfer names its target");
    recompiled_gap_panic(format!(
        "jump to {:#018X}, which is no 32-bit address: only the dynamic lane runs code there",
        wide.get()
    ))
}

fn resolve_catalog_transfer_with_activation(
    live: &CanonicalLiveBlockProgramV1,
    source_bank: BankId,
    target_pc: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> Result<ExecutionKey, RunnersDispatchError> {
    live.sync_tlb_context(ctx);
    match live.resolve_transfer(source_bank, target_pc) {
        Ok(entry) => Ok(entry),
        Err(CpuFault {
            kind: CpuFaultKind::NoActiveGeneration,
            ..
        }) => {
            // TEMPORARY (generation-activation census, 2026-08-07). The
            // observer is a thread-local, so it must be installed on the
            // executor thread that actually activates. `install` is
            // `Once`-guarded and returns immediately when the census env var
            // is absent, which is every non-diagnostic run.
            super::snapshots::activation_census::install();
            live.activate_for_fetch(target_pc, ctx, mem).map_err(|error| {
                RunnersDispatchError::GenerationActivationFailed {
                    target_pc,
                    error: error.to_string(),
                }
            })?;
            live.resolve_transfer(source_bank, target_pc)
                .map_err(|fault| RunnersDispatchError::ActivatedTargetUnresolved {
                    target_pc,
                    fault: fault.to_string(),
                })
        }
        Err(fault) => Err(RunnersDispatchError::TargetUnresolved {
            target_pc,
            fault: fault.to_string(),
        }),
    }
}

fn resolve_catalog_entry_with_activation(
    live: &CanonicalLiveBlockProgramV1,
    target_pc: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> Result<ExecutionKey, RunnersDispatchError> {
    live.sync_tlb_context(ctx);
    match live.resolve_entry(target_pc) {
        Ok(entry) => Ok(entry),
        Err(CpuFault {
            kind: CpuFaultKind::NoActiveGeneration,
            ..
        }) => {
            live.activate_for_fetch(target_pc, ctx, mem).map_err(|error| {
                RunnersDispatchError::GenerationActivationFailed {
                    target_pc,
                    error: error.to_string(),
                }
            })?;
            live.resolve_entry(target_pc).map_err(|fault| {
                RunnersDispatchError::ActivatedEntryUnresolved {
                    target_pc,
                    fault: fault.to_string(),
                }
            })
        }
        Err(fault) => Err(RunnersDispatchError::EntryUnresolved {
            target_pc,
            fault: fault.to_string(),
        }),
    }
}

fn resolve_catalog_call_with_activation(
    live: &CanonicalLiveBlockProgramV1,
    source_bank: BankId,
    target_pc: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> Result<CatalogCallResolutionV1, RunnersDispatchError> {
    live.sync_tlb_context(ctx);
    match live.resolve_call(source_bank, target_pc) {
        Ok(resolution) => Ok(resolution),
        Err(CpuFault {
            kind: CpuFaultKind::NoActiveGeneration,
            ..
        }) => {
            live.activate_for_fetch(target_pc, ctx, mem).map_err(|error| {
                RunnersDispatchError::CallGenerationActivationFailed {
                    target_pc,
                    error: error.to_string(),
                }
            })?;
            live.resolve_call(source_bank, target_pc).map_err(|fault| {
                RunnersDispatchError::ActivatedCallTargetUnresolved {
                    target_pc,
                    fault: fault.to_string(),
                }
            })
        }
        Err(fault) => Err(RunnersDispatchError::CallTargetUnresolved {
            target_pc,
            fault: fault.to_string(),
        }),
    }
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnifiedCatalogTargetV1 {
    Static(ExecutionKey),
    Dynamic {
        source_bank: BankId,
        target_pc: GuestPc,
    },
    /// The context's `wide_pc`, whose low word this is. No catalog holds it.
    Wide(ExecutionKey),
}

#[cfg(feature = "dynamic-mapped-runtime")]
impl UnifiedCatalogTargetV1 {
    fn wide(
        live: &CanonicalLiveBlockProgramV1,
        source_bank: BankId,
        ctx: &RsContext,
        mem: &Rdram<'_>,
    ) -> Self {
        let wide = ctx.wide_pc.expect("a wide transfer names its target");
        trap_wide_host_function(live, wide, ctx, mem);
        Self::Wide(ExecutionKey::new(source_bank, wide.low()))
    }

    const fn key(self) -> ExecutionKey {
        match self {
            Self::Static(entry) | Self::Wide(entry) => entry,
            Self::Dynamic {
                source_bank,
                target_pc,
            } => ExecutionKey::new(source_bank, target_pc),
        }
    }
}

#[cfg(feature = "dynamic-mapped-runtime")]
fn dynamic_fallback_eligible(fault: CpuFault) -> bool {
    matches!(
        fault.kind,
        CpuFaultKind::UnknownBank
            | CpuFaultKind::UnmappedPc { .. }
            | CpuFaultKind::UnmappedPhysicalInstruction { .. }
            | CpuFaultKind::StaleInstructionIdentity { .. }
            | CpuFaultKind::MissingAotEntry
    )
}

/// Enter native code. Where it stands in for dynamic blocks, revalidate the host
/// bindings first, as the dynamic lane does before every block.
#[cfg(feature = "dynamic-mapped-runtime")]
fn static_target(
    live: &CanonicalLiveBlockProgramV1,
    entry: ExecutionKey,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> UnifiedCatalogTargetV1 {
    if live.stands_in_for_a_dynamic_block(entry.pc) {
        live.refresh_dynamic_host_bindings_at(entry.pc, ctx, mem);
    }
    UnifiedCatalogTargetV1::Static(entry)
}

#[cfg(feature = "dynamic-mapped-runtime")]
pub(super) fn resolve_unified_catalog_target(
    live: &CanonicalLiveBlockProgramV1,
    source_bank: BankId,
    target_pc: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> Result<UnifiedCatalogTargetV1, RunnersDispatchError> {
    live.sync_tlb_context(ctx);
    match live.probe_transfer(source_bank, target_pc) {
        Ok(Some(entry)) => Ok(static_target(live, entry, ctx, mem)),
        Err(CpuFault {
            kind: CpuFaultKind::NoActiveGeneration,
            ..
        }) => match live.activate_for_fetch(target_pc, ctx, mem) {
            Ok(entry) => Ok(static_target(live, entry, ctx, mem)),
            Err(
                GenerationLookupError::AotMiss(_)
                | GenerationLookupError::NoGenerationMatched { .. }
                | GenerationLookupError::UnmappedPc { .. },
            ) => {
                live.refresh_dynamic_host_bindings_at(target_pc, ctx, mem);
                Ok(UnifiedCatalogTargetV1::Dynamic {
                    source_bank,
                    target_pc,
                })
            }
            Err(error @ GenerationLookupError::AmbiguousLiveImage { .. }) => {
                Err(RunnersDispatchError::GenerationActivationAmbiguous {
                    target_pc,
                    error: error.to_string(),
                })
            }
            Err(error) => Err(RunnersDispatchError::GenerationActivationNoOwner {
                target_pc,
                error: error.to_string(),
            }),
        },
        Ok(None) => {
            live.refresh_dynamic_host_bindings_at(target_pc, ctx, mem);
            Ok(UnifiedCatalogTargetV1::Dynamic {
                source_bank,
                target_pc,
            })
        }
        Err(fault) => Err(RunnersDispatchError::TargetUnresolved {
            target_pc,
            fault: fault.to_string(),
        }),
    }
}

#[cfg(feature = "dynamic-mapped-runtime")]
fn resolve_unified_image_changed_target(
    live: &CanonicalLiveBlockProgramV1,
    rejected: ExecutionKey,
    exit: BlockExit,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> Result<UnifiedCatalogTargetV1, RunnersDispatchError> {
    // `rejected` just failed live-word verification against RDRAM. Try explicit
    // generation activation first; if no distinct generation matches the live
    // bytes, admit dynamically instead of re-selecting the same static entry.
    match live.activate_for_fetch(rejected.pc, ctx, mem) {
        Ok(entry) if entry != rejected => Ok(static_target(live, entry, ctx, mem)),
        Ok(entry) => Err(RunnersDispatchError::UnifiedCatalogNoProgress { key: entry, exit }),
        Err(
            GenerationLookupError::AotMiss(_)
            | GenerationLookupError::NoGenerationMatched { .. }
            | GenerationLookupError::UnmappedPc { .. },
        ) => {
            live.refresh_dynamic_host_bindings_at(rejected.pc, ctx, mem);
            Ok(UnifiedCatalogTargetV1::Dynamic {
                source_bank: rejected.bank,
                target_pc: rejected.pc,
            })
        }
        Err(error @ GenerationLookupError::AmbiguousLiveImage { .. }) => {
            Err(RunnersDispatchError::GenerationActivationAmbiguous {
                target_pc: rejected.pc,
                error: error.to_string(),
            })
        }
        Err(error) => Err(RunnersDispatchError::GenerationActivationNoOwner {
            target_pc: rejected.pc,
            error: error.to_string(),
        }),
    }
}

#[cfg(feature = "dynamic-mapped-runtime")]
pub(super) fn resolve_unified_catalog_entry(
    live: &CanonicalLiveBlockProgramV1,
    target_pc: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> Result<UnifiedCatalogTargetV1, RunnersDispatchError> {
    live.sync_tlb_context(ctx);
    match live.resolve_entry(target_pc) {
        Ok(entry) => Ok(static_target(live, entry, ctx, mem)),
        Err(
            fault @ CpuFault {
                kind: CpuFaultKind::NoActiveGeneration,
                ..
            },
        ) => match live.activate_for_fetch(target_pc, ctx, mem) {
            Ok(entry) => Ok(static_target(live, entry, ctx, mem)),
            Err(
                GenerationLookupError::AotMiss(_)
                | GenerationLookupError::NoGenerationMatched { .. }
                | GenerationLookupError::UnmappedPc { .. },
            ) => {
                live.refresh_dynamic_host_bindings_at(target_pc, ctx, mem);
                Ok(UnifiedCatalogTargetV1::Dynamic {
                    source_bank: fault.at.bank,
                    target_pc,
                })
            }
            Err(error @ GenerationLookupError::AmbiguousLiveImage { .. }) => {
                Err(RunnersDispatchError::EntryGenerationActivationAmbiguous {
                    target_pc,
                    error: error.to_string(),
                })
            }
            Err(error) => Err(RunnersDispatchError::EntryGenerationActivationNoOwner {
                target_pc,
                error: error.to_string(),
            }),
        },
        Err(fault) if dynamic_fallback_eligible(fault) => {
            live.refresh_dynamic_host_bindings_at(target_pc, ctx, mem);
            Ok(UnifiedCatalogTargetV1::Dynamic {
                source_bank: fault.at.bank,
                target_pc,
            })
        }
        Err(fault) => Err(RunnersDispatchError::EntryUnresolved {
            target_pc,
            fault: fault.to_string(),
        }),
    }
}

#[cfg(feature = "dynamic-mapped-runtime")]
enum UnifiedCatalogCallV1 {
    Host,
    Guest(UnifiedCatalogTargetV1),
}

#[cfg(feature = "dynamic-mapped-runtime")]
fn resolve_unified_catalog_call(
    live: &CanonicalLiveBlockProgramV1,
    source_bank: BankId,
    target_pc: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) -> Result<UnifiedCatalogCallV1, RunnersDispatchError> {
    live.refresh_dynamic_host_bindings_at(target_pc, ctx, mem);
    if let Some(host) = live.resolve_active_host(target_pc.get(), ctx) {
        let _ = host;
        return Ok(UnifiedCatalogCallV1::Host);
    }
    resolve_unified_catalog_target(live, source_bank, target_pc, ctx, mem)
        .map(UnifiedCatalogCallV1::Guest)
}

#[cfg(feature = "dynamic-mapped-runtime")]
fn checked_add_unified_work(
    instructions: &mut u32,
    blocks: &mut u32,
    added_instructions: u32,
    added_blocks: u32,
) -> Result<(), RunnersDispatchError> {
    let Some(total_instructions) = instructions.checked_add(added_instructions) else {
        return Err(RunnersDispatchError::UnifiedInstructionCountOverflow);
    };
    *instructions = total_instructions;
    let Some(total_blocks) = blocks.checked_add(added_blocks) else {
        return Err(RunnersDispatchError::UnifiedBlockCountOverflow);
    };
    *blocks = total_blocks;
    Ok(())
}

/// A host function answers to 32-bit addresses only. The guest's own copy of it
/// must not run unnoticed.
#[cfg(feature = "dynamic-mapped-runtime")]
fn trap_wide_host_function(
    live: &CanonicalLiveBlockProgramV1,
    wide: fn64_cpu_runtime::WidePc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    let Ok(physical) = ctx.translate_instruction_address(wide.get()) else {
        return; // The fetch raises it.
    };
    if physical.get() >= 0x2000_0000 {
        return;
    }
    let alias = GuestPc::new(0x8000_0000 | physical.get());
    live.refresh_dynamic_host_bindings_at(alias, ctx, mem);
    if live.resolve_active_host(alias.get(), ctx).is_some() {
        recompiled_gap_panic(format!(
            "code at {:#018X}, which is no 32-bit address, reached the host function {alias}",
            wide.get()
        ));
    }
}

/// One instruction of wide code, with its slot if it is a jump. The slice ends
/// there, so what it wrote is committed before the next instruction.
#[cfg(feature = "dynamic-mapped-runtime")]
fn run_wide_slice(
    live: &CanonicalLiveBlockProgramV1,
    source_bank: BankId,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> fn64_cpu_runtime::DispatchRun {
    fn64_cpu_runtime::note_external_rdram_writer();
    let run = fn64_cpu_runtime::with_mmio_turn(0, || {
        let _dispatch_guard = super::execution::TranslatedDispatchGuard::enter();
        fn64_cpu_runtime::run_wide_unit(source_bank, ctx, mem)
    });
    super::drain_cpu_executed_chain_or_wide_words();
    let exit = match run.exit {
        BlockExit::ResolveCall { .. } => stepper::destination(live, run.exit, ctx, mem),
        exit => exit,
    };
    let run = fn64_cpu_runtime::DispatchRun {
        exit,
        instructions: run.instructions,
        blocks: 1,
    };
    if dispatch_census::enabled() {
        dispatch_census::record_slice(&run);
    }
    run
}

#[cfg(feature = "dynamic-mapped-runtime")]
pub(super) fn dispatch_unified_catalog_slice(
    live: &CanonicalLiveBlockProgramV1,
    target: UnifiedCatalogTargetV1,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Result<fn64_cpu_runtime::DispatchRun, RunnersDispatchError> {
    dispatch_unified_catalog_slice_within(live, target, budget, None, ctx, mem)
}

#[cfg(all(test, feature = "turn-check"))]
thread_local! {
    pub(super) static REFERENCE_TURNS: Cell<bool> = const { Cell::new(false) };
    pub(super) static CHAINED_TURNS: Cell<u32> = const { Cell::new(0) };
}

/// [`dispatch_unified_catalog_slice`], or with `room` one span of the issue
/// clock: plain words that all end within so many cycles from now. A span may
/// run nothing, and it never raises an exception.
#[cfg(feature = "dynamic-mapped-runtime")]
pub(super) fn dispatch_unified_catalog_slice_within(
    live: &CanonicalLiveBlockProgramV1,
    mut target: UnifiedCatalogTargetV1,
    budget: InstructionBudget,
    room: Option<u32>,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> Result<fn64_cpu_runtime::DispatchRun, RunnersDispatchError> {
    let stall_at_entry = fn64_cpu_runtime::mmio_stall_cycles();
    let mut instructions = 0u32;
    let mut blocks = 0u32;
    let mut zero_progress_image_changed_pending = false;
    let mut deferred_dynamic_writes = false;
    let mut successor = None;
    let census = dispatch_census::enabled();
    #[cfg(not(feature = "turn-check"))]
    let static_pc_bounds = live.static_pc_bounds();
    #[cfg(not(feature = "turn-check"))]
    let fast_chain_eligible = !cfg!(debug_assertions)
        && room.is_none()
        && !fn64_cpu_runtime::cpi::issue_timing()
        && !crate::host::mapped_running_thread_global_pending()
        && !CanonicalLiveBlockProgramV1::dynamic_execution_telemetry_enabled()
        && !observed_code::enabled()
        && !spin_telemetry::enabled()
        && !crate::memory_rules::has_installed_rules()
        && !crate::extension::has_installed_extension();
    // While this thread was suspended or in a host call, writers holding a raw
    // RDRAM pointer could run without declaring anything.
    fn64_cpu_runtime::note_external_rdram_writer();
    macro_rules! finish_slice {
        ($run:expr) => {{
            let run = $run;
            drop(successor);
            if deferred_dynamic_writes {
                live.invalidate_pending_physical_writes(mem);
            }
            if census {
                dispatch_census::record_slice(&run);
            }
            return Ok(run);
        }};
    }

    loop {
        // A scan or TLB write inside this slice may have moved or mapped the
        // running-thread global.
        live.install_mapped_running_thread_global(ctx, mem.as_slice().len());
        if live.running_thread_publish_pending() {
            successor = None;
            live.publish_retargeted_running_thread(mem);
        }
        if let UnifiedCatalogTargetV1::Static(entry) = target {
            if live.dynamic_withheld_static_key.get() == Some(entry) {
                target = UnifiedCatalogTargetV1::Dynamic {
                    source_bank: entry.bank,
                    target_pc: entry.pc,
                };
            }
        }
        let Some(remaining) = budget.get().checked_sub(instructions) else {
            return Err(RunnersDispatchError::UnifiedSliceBudgetExceeded);
        };
        // Device-access stalls this slice incurs spend it like retired
        // instructions.
        let remaining = remaining
            .saturating_sub(fn64_cpu_runtime::mmio_stall_cycles().saturating_sub(stall_at_entry));
        // An interrupt-window request is served before the next block runs;
        // every way the loop picks its next block (resolved transfer, guest call, generation retry, dynamic fallback) passes here.
        if remaining < InstructionBudget::MIN
            || (instructions > 0 && fn64_cpu_runtime::take_interrupt_window_boundary())
            // Outside kernel mode the fetch of a native word raises.
            || (room.is_some()
                && matches!(target, UnifiedCatalogTargetV1::Static(_))
                && !ctx.in_kernel_mode())
        {
            finish_slice!(fn64_cpu_runtime::DispatchRun {
                exit: BlockExit::Checkpoint(target.key()),
                instructions,
                blocks,
            });
        }
        let turn_budget = InstructionBudget::new(remaining)
            .expect("unified catalog remaining budget was checked");
        let was_dynamic = matches!(target, UnifiedCatalogTargetV1::Dynamic { .. });
        let (write_epoch_before, ext_epoch_before) = if was_dynamic {
            (
                fn64_cpu_runtime::guest_write_epoch(),
                fn64_cpu_runtime::external_rdram_writer_epoch(),
            )
        } else {
            if deferred_dynamic_writes {
                live.invalidate_pending_physical_writes(mem);
                deferred_dynamic_writes = false;
            }
            (0, 0)
        };
        let run = match target {
            UnifiedCatalogTargetV1::Wide(entry) => {
                unreachable!("no catalog holds wide code at {entry}")
            }
            UnifiedCatalogTargetV1::Static(entry) => {
                ctx.begin_dispatch_c_runner_tracking();
                let dispatched = fn64_cpu_runtime::with_mmio_turn(instructions, || {
                    fn64_cpu_runtime::span::within(room, || {
                        live.dispatch_exposing_exceptions_at_budget(entry, turn_budget, ctx, mem)
                    })
                })
                .map_err(|error| RunnersDispatchError::StaticCatalogDispatchFailed {
                    entry,
                    error: error.to_string(),
                })?;
                checked_add_unified_work(
                    &mut instructions,
                    &mut blocks,
                    dispatched.instructions,
                    dispatched.blocks,
                )?;
                spin_telemetry::record_pc_turn(entry.pc.get(), dispatched.instructions, false);
                // Legacy generated code can call host functions that write RDRAM
                // raw; C-shard turns mark every CPU store in `page_epochs` and
                // return `BlockExit::HostCall` rather than invoking hosts inline.
                if !ctx.last_run_used_c_runner() {
                    fn64_cpu_runtime::note_external_rdram_writer();
                }
                fn64_cpu_runtime::BlockRun::new(dispatched.exit, dispatched.instructions)
            }
            UnifiedCatalogTargetV1::Dynamic {
                source_bank,
                target_pc,
            } => {
                let attempted = ExecutionKey::new(source_bank, target_pc);
                // A write-free transfer can keep the borrow. The next activation
                // still proves the direct mapping, catalog revision and page stamp.
                let (mut units, depth) = successor
                    .take()
                    .unwrap_or_else(|| (live.dynamic_units.borrow_mut(), 0u8));
                let catalog = units
                    .as_mut()
                    .expect("unified dynamic target exists without an installed dynamic catalog");
                #[cfg(not(feature = "turn-check"))]
                if fast_chain_eligible
                    && live.local_bindings_quiet()
                    && !live.mutation_state_needs_seal()
                    && live.dynamic_withheld_static_key.get().is_none()
                {
                    let revision = live.static_catalog_revision();
                    let has_active_hosts = live.has_active_host_bindings();
                    let _dispatch_guard = super::execution::TranslatedDispatchGuard::enter();
                    if let Some(chain) = catalog.run_proven_direct_chain(
                        attempted,
                        depth > 0,
                        turn_budget,
                        instructions,
                        static_pc_bounds,
                        has_active_hosts,
                        revision,
                        ctx,
                        mem,
                        |bank| live.reserves_bank(bank),
                        || {
                            !live.has_pending_attributed_executable_writes()
                                && live.pending_executable_writes_len() < 256
                        },
                    ) {
                        drop(_dispatch_guard);
                        if chain.instructions > remaining {
                            return Err(RunnersDispatchError::DynamicMappedUnitOverBudget {
                                attempted,
                                instructions: chain.instructions,
                                budget: remaining,
                            });
                        }
                        if chain.instructions == 0
                            && matches!(chain.exit, BlockExit::Checkpoint(_))
                            && !turn_budget
                                .can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
                        {
                            if instructions > 0 {
                                finish_slice!(fn64_cpu_runtime::DispatchRun {
                                    exit: BlockExit::Checkpoint(attempted),
                                    instructions,
                                    blocks,
                                });
                            }
                            return Err(RunnersDispatchError::IndivisibleUnitExceedsBudget(
                                fn64_cpu_runtime::DispatchError::IndivisibleUnitExceedsBudget {
                                    at: attempted,
                                    budget: turn_budget,
                                    required: InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS,
                                }
                                .to_string(),
                            ));
                        }
                        checked_add_unified_work(
                            &mut instructions,
                            &mut blocks,
                            chain.instructions,
                            chain.blocks,
                        )?;
                        if chain.deferred_writes {
                            deferred_dynamic_writes = true;
                        }
                        if chain.instructions > 0 {
                            zero_progress_image_changed_pending = false;
                        }
                        if chain.needs_reconcile || chain.external_writer_changed {
                            live.invalidate_pending_physical_writes(mem);
                            deferred_dynamic_writes = false;
                        } else {
                            live.assert_mutation_state_not_poisoned();
                        }
                        if chain.instructions == 0
                            && matches!(
                                chain.exit,
                                BlockExit::Transfer(_)
                                    | BlockExit::ResolveTransfer { .. }
                                    | BlockExit::WideTransfer { .. }
                                    | BlockExit::ResolveCall { .. }
                                    | BlockExit::ExecutableWrite { .. }
                                    | BlockExit::ExecutableWriteResolveCall { .. }
                                    | BlockExit::ExecutableWriteFault(_)
                            )
                        {
                            return Err(RunnersDispatchError::UnifiedCatalogNoProgress {
                                key: attempted,
                                exit: chain.exit,
                            });
                        }
                        match chain.exit {
                            BlockExit::ImageChanged { at, .. } => {
                                return Err(RunnersDispatchError::UnifiedCatalogNoProgress {
                                    key: at,
                                    exit: chain.exit,
                                });
                            }
                            BlockExit::Fault(CpuFault {
                                at,
                                kind: CpuFaultKind::NoActiveGeneration,
                            }) => {
                                let next = resolve_unified_catalog_target(
                                    live, at.bank, at.pc, ctx, mem,
                                )?;
                                if chain.instructions == 0
                                    && next == UnifiedCatalogTargetV1::Static(at)
                                {
                                    return Err(RunnersDispatchError::UnifiedCatalogNoProgress {
                                        key: at,
                                        exit: chain.exit,
                                    });
                                }
                                target = next;
                                continue;
                            }
                            BlockExit::Checkpoint(_)
                            | BlockExit::Yield(_)
                            | BlockExit::ThreadReturn
                            | BlockExit::WideTransfer { .. }
                            | BlockExit::ExecutableWrite { .. }
                            | BlockExit::ExecutableWriteResolveCall { .. }
                            | BlockExit::ExecutableWriteFault(_)
                            | BlockExit::Fault(_)
                            | BlockExit::HostCall { .. } => {
                                finish_slice!(fn64_cpu_runtime::DispatchRun {
                                    exit: chain.exit,
                                    instructions,
                                    blocks,
                                });
                            }
                            BlockExit::ResolveTransfer {
                                source_bank,
                                target_pc,
                            } => {
                                target = resolve_unified_catalog_target(
                                    live,
                                    source_bank,
                                    target_pc,
                                    ctx,
                                    mem,
                                )?;
                                continue;
                            }
                            BlockExit::Transfer(next) => {
                                target = resolve_unified_catalog_target(
                                    live, next.bank, next.pc, ctx, mem,
                                )?;
                                continue;
                            }
                            BlockExit::ResolveCall {
                                source_bank,
                                target_pc,
                                resume,
                            } => {
                                match resolve_unified_catalog_call(
                                    live,
                                    source_bank,
                                    target_pc,
                                    ctx,
                                    mem,
                                )? {
                                    UnifiedCatalogCallV1::Host => {
                                        finish_slice!(fn64_cpu_runtime::DispatchRun {
                                            exit: BlockExit::HostCall {
                                                vram: target_pc,
                                                resume,
                                            },
                                            instructions,
                                            blocks,
                                        });
                                    }
                                    UnifiedCatalogCallV1::Guest(next) => {
                                        target = next;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
                #[cfg(feature = "turn-check")]
                turn_tap::enter(
                    DynamicTurnStart {
                        attempted,
                        budget: turn_budget,
                        retired: instructions,
                    },
                    ctx,
                    mem,
                );
                let room = room.map(|room| {
                    room.saturating_sub(instructions + fn64_cpu_runtime::mmio_stall_cycles())
                });
                let result = fn64_cpu_runtime::with_mmio_turn(instructions, || {
                    let _dispatch_guard = super::execution::TranslatedDispatchGuard::enter();
                    let revision = live.static_catalog_revision();
                    let ends_block = |va: fn64_cpu_runtime::GuestVAddr| {
                        live.ends_dynamic_block(source_bank, va.to_guest_pc())
                    };
                    let reserved = |bank| live.reserves_bank(bank);
                    match room {
                        #[cfg(all(test, feature = "turn-check"))]
                        None if REFERENCE_TURNS.get() => catalog.activate_and_run_basic_block_view(
                            attempted,
                            turn_budget,
                            ctx,
                            mem,
                            ends_block,
                            reserved,
                        ),
                        None => catalog.activate_and_run_basic_block_view_at_revision(
                            attempted,
                            turn_budget,
                            ctx,
                            mem,
                            revision,
                            ends_block,
                            reserved,
                        ),
                        Some(room) => catalog.activate_and_run_span_view_at_revision(
                            attempted,
                            turn_budget,
                            room,
                            ctx,
                            mem,
                            revision,
                            ends_block,
                            reserved,
                        ),
                    }
                });
                #[cfg(feature = "turn-check")]
                turn_tap::leave(
                    result.as_ref().map(|view| DynamicTurnEnd {
                        entry: view.entry,
                        run: view.run,
                        admitted: view.unit_index.is_some(),
                    }),
                    ctx,
                    mem,
                );
                match result {
                    // The stepper takes the first word a span refuses.
                    Ok(ref refused) if room.is_some() && refused.run.instructions == 0 => {
                        finish_slice!(fn64_cpu_runtime::DispatchRun {
                            exit: BlockExit::Checkpoint(attempted),
                            instructions,
                            blocks,
                        });
                    }
                    Err(fn64_cpu_runtime::DynamicMappedErrorV1::Fetch { .. }) if room.is_some() => {
                        finish_slice!(fn64_cpu_runtime::DispatchRun {
                            exit: BlockExit::Checkpoint(attempted),
                            instructions,
                            blocks,
                        });
                    }
                    // Keep the activation view in the result slot through evidence recording.
                    Ok(ref dynamic) => {
                        if dynamic.run.instructions > remaining {
                            return Err(RunnersDispatchError::DynamicMappedUnitOverBudget {
                                attempted,
                                instructions: dynamic.run.instructions,
                                budget: remaining,
                            });
                        }
                        if dynamic.run.instructions == 0
                            && matches!(
                                dynamic.run.exit,
                                BlockExit::Checkpoint(at) if at == dynamic.entry
                            )
                            && !turn_budget
                                .can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
                        {
                            if instructions > 0 {
                                finish_slice!(fn64_cpu_runtime::DispatchRun {
                                    exit: BlockExit::Checkpoint(attempted),
                                    instructions,
                                    blocks,
                                });
                            }
                            return Err(RunnersDispatchError::IndivisibleUnitExceedsBudget(
                                fn64_cpu_runtime::DispatchError::IndivisibleUnitExceedsBudget {
                                    at: dynamic.entry,
                                    budget: turn_budget,
                                    required: InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS,
                                }
                                .to_string(),
                            ));
                        }
                        live.record_dynamic_block_execution_fast(attempted, dynamic);
                        super::note_dynamic_executed_block(dynamic);
                        observed_code::record_dynamic_block(attempted.pc, dynamic, ctx, mem);
                        if dynamic.run.instructions > 0
                            && live.dynamic_withheld_static_key.get() == Some(attempted)
                        {
                            live.dynamic_withheld_static_key.set(None);
                        }
                        checked_add_unified_work(
                            &mut instructions,
                            &mut blocks,
                            dynamic.run.instructions,
                            1,
                        )?;
                        spin_telemetry::record_pc_turn(
                            attempted.pc.get(),
                            dynamic.run.instructions,
                            true,
                        );
                        let run = dynamic.run;
                        let ext_unchanged =
                            fn64_cpu_runtime::external_rdram_writer_epoch() == ext_epoch_before;
                        let writes_deferrable = ext_unchanged
                            && !live.has_pending_attributed_executable_writes()
                            && !live.mutation_state_needs_seal()
                            && live.pending_executable_writes_len() < 256;
                        if fn64_cpu_runtime::guest_write_epoch() != write_epoch_before {
                            deferred_dynamic_writes = true;
                        }
                        let chain_target = match run.exit {
                            BlockExit::ResolveTransfer {
                                source_bank,
                                target_pc,
                            } => Some((source_bank, target_pc, false)),
                            BlockExit::ResolveCall {
                                source_bank,
                                target_pc,
                                ..
                            } => Some((source_bank, target_pc, true)),
                            _ => None,
                        };
                        if let Some((source_bank, target_pc, is_call)) = chain_target {
                            #[cfg(all(test, feature = "turn-check"))]
                            let depth = if REFERENCE_TURNS.get() { 64 } else { depth };
                            if depth < 64
                                && room.is_none()
                                && run.instructions != 0
                                && (0x8000_0000..0xc000_0000).contains(&target_pc.get())
                                && writes_deferrable
                                && live.dynamic_host_bindings_settled_at(target_pc, ctx, mem)
                                && (!is_call || live.resolve_active_host(target_pc.get(), ctx).is_none())
                                && matches!(live.probe_transfer(source_bank, target_pc), Ok(None))
                            {
                                ctx.settle_count_write_turn();
                                live.assert_mutation_state_not_poisoned();
                                zero_progress_image_changed_pending = false;
                                target = UnifiedCatalogTargetV1::Dynamic {
                                    source_bank,
                                    target_pc,
                                };
                                #[cfg(all(test, feature = "turn-check"))]
                                CHAINED_TURNS.set(CHAINED_TURNS.get() + 1);
                                successor = Some((units, depth + 1));
                                continue;
                            }
                        }
                        run
                    }
                    Err(fn64_cpu_runtime::DynamicMappedErrorV1::Fetch {
                        fault,
                        attempted_instructions,
                    }) => {
                        if attempted_instructions > remaining {
                            return Err(RunnersDispatchError::DynamicFetchOverBudget {
                                attempted,
                                attempted_instructions,
                                budget: remaining,
                            });
                        }
                        checked_add_unified_work(
                            &mut instructions,
                            &mut blocks,
                            attempted_instructions,
                            0,
                        )?;
                        finish_slice!(fn64_cpu_runtime::DispatchRun {
                            exit: BlockExit::Fault(fault),
                            instructions,
                            blocks,
                        });
                    }
                    Err(error) => {
                        return Err(RunnersDispatchError::DynamicMappedActivationFailed {
                            attempted,
                            error: error.to_string(),
                        });
                    }
                }
            }
        };

        ctx.settle_count_write_turn();

        // A device callback can copy into RDRAM without advancing the declared
        // write epoch or queuing a write. Such copies commit their own changes
        // and retire affected images. A dynamic turn that wrote only unwatched
        // data pages (no attributed executable write and no external writer)
        // defers reconciliation until slice exit or a non-dynamic transition;
        // dynamic code pages already observe `page_epochs` immediately via
        // `Rdram::code_page_stamp`. Static turns and the outer slice exit
        // always reconcile.
        let need_invalidate = !was_dynamic
            || fn64_cpu_runtime::external_rdram_writer_epoch() != ext_epoch_before
            || live.has_pending_attributed_executable_writes()
            || live.mutation_state_needs_seal()
            || live.pending_executable_writes_len() >= 256;
        if need_invalidate {
            live.invalidate_pending_physical_writes(mem);
            deferred_dynamic_writes = false;
        } else {
            // Preserve the poison trap on deferred/write-free dynamic turns now
            // that the redundant back-to-back `reconcile_before_dispatch` is gone.
            live.assert_mutation_state_not_poisoned();
        }

        if run.instructions > 0 {
            zero_progress_image_changed_pending = false;
        }

        if run.instructions == 0
            && matches!(
                run.exit,
                BlockExit::Transfer(_)
                    | BlockExit::ResolveTransfer { .. }
                    | BlockExit::WideTransfer { .. }
                    | BlockExit::ResolveCall { .. }
                    | BlockExit::ExecutableWrite { .. }
                    | BlockExit::ExecutableWriteResolveCall { .. }
                    | BlockExit::ExecutableWriteFault(_)
            )
        {
            return Err(RunnersDispatchError::UnifiedCatalogNoProgress {
                key: target.key(),
                exit: run.exit,
            });
        }

        match run.exit {
            BlockExit::Transfer(next) => {
                target = resolve_unified_catalog_target(live, next.bank, next.pc, ctx, mem)?;
            }
            BlockExit::ResolveTransfer {
                source_bank,
                target_pc,
            } => {
                target = resolve_unified_catalog_target(live, source_bank, target_pc, ctx, mem)?;
            }
            BlockExit::ResolveCall {
                source_bank,
                target_pc,
                resume,
            } => match resolve_unified_catalog_call(live, source_bank, target_pc, ctx, mem)? {
                UnifiedCatalogCallV1::Host => {
                    finish_slice!(fn64_cpu_runtime::DispatchRun {
                        exit: BlockExit::HostCall {
                            vram: target_pc,
                            resume,
                        },
                        instructions,
                        blocks,
                    });
                }
                UnifiedCatalogCallV1::Guest(next) => target = next,
            },
            exit @ (BlockExit::ExecutableWrite { .. }
            | BlockExit::ExecutableWriteResolveCall { .. }) => {
                // Interleaving closed: the writer mutates executable bytes,
                // publishes and suspends, another runnable guest thread may
                // run, then the writer resumes and resolves the new image.
                // Resolving here would collapse both sides of that scheduler
                // boundary into one unified slice.
                finish_slice!(fn64_cpu_runtime::DispatchRun {
                    exit,
                    instructions,
                    blocks,
                });
            }
            BlockExit::ImageChanged { at, .. } => {
                if was_dynamic || (run.instructions == 0 && zero_progress_image_changed_pending) {
                    return Err(RunnersDispatchError::UnifiedCatalogNoProgress {
                        key: at,
                        exit: run.exit,
                    });
                }
                if run.instructions == 0 {
                    zero_progress_image_changed_pending = true;
                }
                target = resolve_unified_image_changed_target(live, at, run.exit, ctx, mem)?;
            }
            BlockExit::Fault(CpuFault {
                at,
                kind: CpuFaultKind::NoActiveGeneration,
            }) => {
                let next = resolve_unified_catalog_target(live, at.bank, at.pc, ctx, mem)?;
                if run.instructions == 0 && next == UnifiedCatalogTargetV1::Static(at) {
                    return Err(RunnersDispatchError::UnifiedCatalogNoProgress {
                        key: at,
                        exit: run.exit,
                    });
                }
                target = next;
            }
            BlockExit::Fault(fault) if !was_dynamic && dynamic_fallback_eligible(fault) => {
                target = UnifiedCatalogTargetV1::Dynamic {
                    source_bank: fault.at.bank,
                    target_pc: fault.at.pc,
                };
            }
            exit => {
                finish_slice!(fn64_cpu_runtime::DispatchRun {
                    exit,
                    instructions,
                    blocks,
                });
            }
        }
    }
}

/// Retire further iterations of an inert idle spin in the checkpoint that
/// just exited it.
///
/// Exact interleaving preserved: run one checkpoint per iteration and every
/// checkpoint commits time, finds nothing due, and resumes this same thread
/// (no rival is runnable at its priority or above, and it is not an
/// idle-drain priority the host skips itself) until the first checkpoint
/// whose end reaches the horizon -- the earliest device, OS-timer, HostKernel
/// or Compare event. Nothing the thread can observe changes before then.
/// Ending this one checkpoint at that same first crossing, or earlier at the
/// slice budget, commits the identical event sequence at identical instants.
/// The batch must be decided after this slice's COP0 Count/Compare writes
/// reach the executor, or the Compare match it stops at is stale.
fn retire_inert_idle_spin(
    dispatched: &mut fn64_cpu_runtime::DispatchRun,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &Rdram<'_>,
) {
    use fn64_cpu_runtime::idle_spin::{InertIdleSpin, IDLE_SPIN_ITERATION_INSTRUCTIONS};
    let Some(spin) = InertIdleSpin::classify(dispatched.exit, ctx, mem) else {
        return;
    };
    let stalls = if fn64_cpu_runtime::cpi::issue_timing() {
        let Some(stalls) = spin.repeated_fetch_stalls() else {
            return;
        };
        stalls
    } else {
        0
    };
    let Some(iterations) = further_spin_iterations(
        dispatched,
        budget,
        ctx,
        spin.at().pc,
        IDLE_SPIN_ITERATION_INSTRUCTIONS + stalls,
    ) else {
        return;
    };
    if stalls != 0 {
        fn64_cpu_runtime::charge_cpu_stall_cycles(iterations.get() * stalls);
    }
    let extra = iterations.get() * IDLE_SPIN_ITERATION_INSTRUCTIONS;
    dispatched.instructions += extra;
    IDLE_INSTRUCTIONS.with(|n| n.set(n.get() + u64::from(extra)));
    ctx.advance_cop0_random(extra);
}

/// How many more `iteration_cycles`-cycle turns of the spin at `at` this
/// checkpoint may charge: up to the first one that reaches the horizon, or
/// the last whole one the slice budget fits. On the issue clock every turn ends
/// before the horizon, so the event finds the loop in a turn that really runs.
fn further_spin_iterations(
    dispatched: &fn64_cpu_runtime::DispatchRun,
    budget: InstructionBudget,
    ctx: &RsContext,
    at: GuestPc,
    iteration_cycles: u32,
) -> Option<std::num::NonZeroU32> {
    // Exact interleaving closed here: the slice that entered the spin also
    // unmasked an interrupt that is already latched (an MTC0 Status, an ERET,
    // a software Cause bit, a Compare already passed). One iteration later the
    // per-iteration run takes it at the top of the next turn; a batch would
    // take it a whole horizon late.
    if authorized_interrupt_pending(ctx, at) {
        dispatch_census::record_idle_spin(dispatch_census::IdleSpin::InterruptPending);
        return None;
    }
    let thread = crate::current_thread_id("inert idle spin");
    let Some(horizon) = crate::host::idle_spin_horizon(thread) else {
        dispatch_census::record_idle_spin(dispatch_census::IdleSpin::Declined);
        return None;
    };
    // The checkpoint after this call also charges the pending device stalls.
    let charged = dispatched
        .instructions
        .saturating_add(fn64_cpu_runtime::mmio_stall_cycles());
    let reached = crate::host::sim_time() + u64::from(charged);
    let distance = horizon.saturating_sub(reached);
    let wanted = if fn64_cpu_runtime::cpi::issue_timing() {
        distance.saturating_sub(1) / u64::from(iteration_cycles)
    } else {
        distance.div_ceil(u64::from(iteration_cycles))
    };
    let room = budget.get().saturating_sub(charged) / iteration_cycles;
    let iterations = u32::try_from(wanted).map_or(room, |wanted| wanted.min(room));
    let Some(iterations) = std::num::NonZeroU32::new(iterations) else {
        dispatch_census::record_idle_spin(dispatch_census::IdleSpin::AtHorizon);
        return None;
    };
    dispatch_census::record_idle_spin(dispatch_census::IdleSpin::Batched {
        iterations: iterations.get(),
    });
    Some(iterations)
}

/// Retire further iterations of a counting idle loop in the checkpoint of an
/// iteration that ran from the catalog. The stopping rule is
/// [`retire_inert_idle_spin`]'s; this decides whether the next iteration is
/// certain to repeat this one.
///
/// Exact interleaving closed: a longer block ends in the loop, and the
/// standalone pair it yields to is refused because a static program reserves
/// its bank, so the run stops with one increment. A batch
/// at that first yield would have counted iterations that never ran.
///
/// So the first two turns always run singly. The longer block's yield names
/// its own bank; the pair's first turn starts from that bank, and only its
/// second turn starts from the pair's own content-derived bank. A slice that
/// both started and ended there has already made the whole round trip --
/// yield, resolve, admission, execution -- that every further iteration
/// repeats, and the checks below confirm nothing it depends on has moved.
#[cfg(feature = "dynamic-mapped-runtime")]
fn retire_admitted_counter_loop(
    live: &CanonicalLiveBlockProgramV1,
    started_at: UnifiedCatalogTargetV1,
    dispatched: &mut fn64_cpu_runtime::DispatchRun,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &Rdram<'_>,
) {
    let BlockExit::Yield(at) = dispatched.exit else {
        return;
    };
    let round_trip = UnifiedCatalogTargetV1::Dynamic {
        source_bank: at.bank,
        target_pc: at.pc,
    };
    if started_at != round_trip {
        return;
    }
    let spin = live.dynamic_units.borrow().as_ref().and_then(|catalog| {
        catalog.admitted_counter_loop(at, ctx, mem, |bank| live.reserves_bank(bank))
    });
    let Some(spin) = spin else {
        return;
    };
    // A static entry or a host-binding scan at this PC would take the next
    // turn somewhere else.
    if !matches!(live.probe_transfer(at.bank, at.pc), Ok(None))
        || !live.dynamic_host_bindings_settled_at(at.pc, ctx, mem)
    {
        return;
    }
    let Some(iterations) =
        further_spin_iterations(dispatched, budget, ctx, at.pc, spin.iteration_cycles())
    else {
        return;
    };
    dispatched.instructions += spin.retire(iterations, ctx);
    #[cfg(feature = "turn-check")]
    turn_tap::note_counter_loop(iterations);
    live.record_admitted_counter_loop(&spin, iterations);
}

/// Diagnostic-only census of catalog dispatch granularity. Gated on
/// `FN64_DISPATCH_CENSUS`; it observes nothing the runtime consumes and takes
/// no part in any certified evidence value.
pub(super) mod dispatch_census {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[derive(Default)]
    pub(super) struct Census {
        /// Slices, keyed by the terminating exit's discriminant name.
        pub exits: BTreeMap<&'static str, u64>,
        /// Histogram of instructions retired per slice.
        pub slice_instructions: BTreeMap<u32, u64>,
        /// Histogram of inner turns (blocks) per slice.
        pub slice_blocks: BTreeMap<u32, u64>,
        /// Slice-terminating `(exit name, guest pc)` sites.
        pub sites: BTreeMap<(&'static str, u32), u64>,
        pub slices: u64,
        pub total_instructions: u64,
        pub total_blocks: u64,
        /// Inert idle-spin exits by outcome, and iterations batched.
        pub idle_spin: BTreeMap<&'static str, u64>,
        pub idle_spin_batched_iterations: u64,
    }

    pub(super) enum IdleSpin {
        /// Another thread could be scheduled at the next checkpoint, or the
        /// host's idle drain owns this priority.
        Declined,
        /// The next turn takes an interrupt that is already latched.
        InterruptPending,
        /// The exit already reached the next event or the slice budget.
        AtHorizon,
        Batched { iterations: u32 },
    }

    pub(super) fn record_idle_spin(outcome: IdleSpin) {
        if !enabled() {
            return;
        }
        CENSUS.with(|census| {
            let mut census = census.borrow_mut();
            let name = match outcome {
                IdleSpin::Declined => "declined",
                IdleSpin::InterruptPending => "interrupt_pending",
                IdleSpin::AtHorizon => "at_horizon",
                IdleSpin::Batched { iterations } => {
                    census.idle_spin_batched_iterations += u64::from(iterations);
                    "batched"
                }
            };
            *census.idle_spin.entry(name).or_default() += 1;
        });
    }

    thread_local! {
        pub(super) static CENSUS: RefCell<Census> = RefCell::new(Census::default());
    }

    pub(super) fn reset_for_session() {
        CENSUS.with(|census| *census.borrow_mut() = Census::default());
    }

    /// Read the environment once. This is consulted at every dispatch, so an
    /// uncached `env::var_os` would allocate and scan the environment millions
    /// of times on a long route even with the census disabled.
    pub(super) fn enabled() -> bool {
        use std::sync::OnceLock;
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| crate::diag_env::diag_env_present("FN64_DISPATCH_CENSUS"))
    }

    pub(super) fn exit_name(exit: &fn64_cpu_runtime::BlockExit) -> &'static str {
        use fn64_cpu_runtime::BlockExit as E;
        match exit {
            E::Transfer(_) => "Transfer",
            E::ResolveTransfer { .. } => "ResolveTransfer",
            E::WideTransfer { .. } => "WideTransfer",
            E::ResolveCall { .. } => "ResolveCall",
            E::HostCall { .. } => "HostCall",
            E::ExecutableWrite { .. } => "ExecutableWrite",
            E::ExecutableWriteResolveCall { .. } => "ExecutableWriteResolveCall",
            E::ExecutableWriteFault(_) => "ExecutableWriteFault",
            E::ImageChanged { .. } => "ImageChanged",
            E::Checkpoint(_) => "Checkpoint",
            E::Yield(_) => "Yield",
            E::ThreadReturn => "ThreadReturn",
            E::Fault(_) => "Fault",
        }
    }

    /// The guest PC a slice's terminating exit names, so a hot exit can be
    /// attributed to the code that produced it.
    fn exit_pc(exit: &fn64_cpu_runtime::BlockExit) -> u32 {
        use fn64_cpu_runtime::BlockExit as E;
        match exit {
            E::Transfer(key) | E::Checkpoint(key) | E::Yield(key) => key.pc.get(),
            E::ResolveTransfer { target_pc, .. }
            | E::ResolveCall { target_pc, .. }
            | E::ExecutableWriteResolveCall { target_pc, .. } => target_pc.get(),
            E::HostCall { vram, .. } => vram.get(),
            E::ExecutableWrite { resume, .. } => resume.pc.get(),
            E::ExecutableWriteFault(fault) | E::Fault(fault) => fault.at.pc.get(),
            E::ImageChanged { at, .. } => at.pc.get(),
            E::ThreadReturn | E::WideTransfer { .. } => 0,
        }
    }

    /// Record one completed slice (one scheduler round trip).
    pub(super) fn record_slice(run: &fn64_cpu_runtime::DispatchRun) {
        CENSUS.with(|census| {
            let mut census = census.borrow_mut();
            census.slices += 1;
            census.total_instructions += u64::from(run.instructions);
            census.total_blocks += u64::from(run.blocks);
            *census.exits.entry(exit_name(&run.exit)).or_default() += 1;
            *census
                .slice_instructions
                .entry(run.instructions)
                .or_default() += 1;
            *census.slice_blocks.entry(run.blocks).or_default() += 1;
            *census
                .sites
                .entry((exit_name(&run.exit), exit_pc(&run.exit)))
                .or_default() += 1;
        });
    }

    fn head(map: &BTreeMap<u32, u64>, limit: usize) -> String {
        map.iter()
            .take(limit)
            .map(|(key, count)| format!("{key}:{count}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(super) fn report() {
        CENSUS.with(|census| {
            let census = census.borrow();
            if census.slices == 0 {
                return;
            }
            eprintln!(
                "[dispatch-census] slices={} instructions={} blocks={} \
                 instructions_per_slice={:.3} blocks_per_slice={:.3} instructions_per_block={:.3}",
                census.slices,
                census.total_instructions,
                census.total_blocks,
                census.total_instructions as f64 / census.slices as f64,
                census.total_blocks as f64 / census.slices as f64,
                census.total_instructions as f64 / census.total_blocks.max(1) as f64,
            );
            eprintln!("[dispatch-census] slice_exit={:?}", census.exits);
            eprintln!(
                "[dispatch-census] inert_idle_spin={:?} batched_iterations={}",
                census.idle_spin, census.idle_spin_batched_iterations
            );
            eprintln!(
                "[dispatch-census] slice_instruction_histogram {}",
                head(&census.slice_instructions, 24)
            );
            eprintln!(
                "[dispatch-census] slice_block_histogram {}",
                head(&census.slice_blocks, 24)
            );
            let mut sites: Vec<_> = census.sites.iter().collect();
            sites.sort_by(|left, right| right.1.cmp(left.1));
            for ((exit, pc), count) in sites.into_iter().take(12) {
                eprintln!("[dispatch-census] site {exit} pc={pc:#010x} count={count}");
            }
        });
    }
}

/// Print the `FN64_DISPATCH_CENSUS` report, if the census was enabled. This is
/// a diagnostic; it reads nothing the runtime writes and returns no value any
/// certified evidence depends on.
pub fn report_dispatch_census() {
    if !dispatch_census::enabled() {
        return;
    }
    dispatch_census::report();
}

/// The turns of both lanes in all finished slices, or `None` without
/// `FN64_DISPATCH_CENSUS`.
#[cfg(feature = "turn-check")]
pub fn dispatch_census_turns() -> Option<u64> {
    dispatch_census::enabled()
        .then(|| dispatch_census::CENSUS.with(|census| census.borrow().total_blocks))
}

/// Whether a slice of one instruction ran nothing, which only a branch does: it
/// does not start without its slot. A dynamic block reports an error and a
/// static one a checkpoint. Neither has changed or charged anything.
#[cfg(feature = "dynamic-mapped-runtime")]
fn refused_pair(slice: &Result<fn64_cpu_runtime::DispatchRun, RunnersDispatchError>) -> bool {
    matches!(
        slice,
        Err(RunnersDispatchError::IndivisibleUnitExceedsBudget(_))
            | Ok(fn64_cpu_runtime::DispatchRun {
                exit: BlockExit::Checkpoint(_),
                instructions: 0,
                ..
            })
    )
}

/// Clamp a block-clock slice's budget to the earliest host event horizon so
/// device completions and Compare matches commit on time instead of waiting for
/// the full 4,096-instruction work limit.
fn slice_budget_for_event_horizon(limit: InstructionBudget) -> InstructionBudget {
    let next_event = crate::host::event_horizon().unwrap_or_else(|| {
        with_executor(|executor| executor.cp0_compare_match_instant().get())
    });
    let horizon = u32::try_from(next_event.saturating_sub(crate::sim_time()))
        .unwrap_or(u32::MAX)
        .max(InstructionBudget::MIN);
    InstructionBudget::new(limit.get().min(horizon)).expect("both dispatch limits are positive")
}

/// One slice of blocks on the block clock from `target`, or from the vector of
/// an interrupt that is due there, charged and checkpointed.
#[cfg(feature = "dynamic-mapped-runtime")]
fn run_block_slice(
    live: &CanonicalLiveBlockProgramV1,
    target: &mut UnifiedCatalogTargetV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
    phase: &mut crate::task_dispatch::ResumePhaseClock,
) -> fn64_cpu_runtime::DispatchRun {
    let current = target.key();
    if let Some(vector) = sample_authorized_pending_interrupt(ctx, current.pc) {
        *target = resolve_unified_catalog_target(live, current.bank, vector, ctx, mem)
            .unwrap_or_else(|error| {
                recompiled_gap_panic(format!(
                    "unified catalog interrupt vector {vector} from {current} does not resolve: {error}"
                ))
            });
    }
    phase.lap(&crate::task_dispatch::RESUME_COP0_NS, None);

    clean_handoff::clear_proven_clean_for_next_reconcile();
    // After interrupt sampling, which can suspend this coroutine.
    let tlb_at_start = load_shared_tlb(ctx);
    // Interrupt delivery is sampled between slices. The executor
    // cannot name an event while its compatibility retrace ticker is armed, but
    // Compare still ends the slice then.
    let limit = live.next_dispatch_budget();
    let mut budget = slice_budget_for_event_horizon(limit);
    let mut dispatched = match *target {
        UnifiedCatalogTargetV1::Wide(entry) => run_wide_slice(live, entry.bank, ctx, mem),
        _ => {
            let mut slice = dispatch_unified_catalog_slice(live, *target, budget, ctx, mem);
            let pair = InstructionBudget::new(InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
                .expect("a pair is a valid budget");
            // One cycle before the event an ordinary word runs alone. A branch
            // takes its slot along, unless the canonical work limit forbids it.
            if budget.get() == InstructionBudget::MIN && limit >= pair && refused_pair(&slice) {
                budget = pair;
                slice = dispatch_unified_catalog_slice(live, *target, budget, ctx, mem);
            }
            slice.unwrap_or_else(|error| recompiled_gap_panic(error.to_string()))
        }
    };
    // Every slice, not only one whose final TLB differs: a slice can map
    // the global, install it, and restore the entry before it ends.
    publish_shared_tlb(ctx, &tlb_at_start);
    live.revalidate_running_thread_global(ctx, mem.as_slice().len());
    // `dispatch_unified_catalog_slice` records its own census slice.
    phase.lap(
        &crate::task_dispatch::RESUME_DISPATCH_NS,
        Some(&crate::task_dispatch::RESUME_DISPATCH_CALLS),
    );
    live.invalidate_pending_physical_writes(mem);
    phase.lap(&crate::task_dispatch::RESUME_INVALIDATE_NS, None);

    if !defer_timing_write(ctx, dispatched.instructions) {
        retire_inert_idle_spin(&mut dispatched, budget, ctx, mem);
        retire_admitted_counter_loop(live, *target, &mut dispatched, budget, ctx, mem);
    }
    if dispatched.instructions > 0 {
        live.charge_canonical_instructions(dispatched.instructions);
        live.publish_checkpoint(dispatched.instructions, dispatched.exit, None, ctx);
        phase.lap(&crate::task_dispatch::RESUME_EXIT_NS, None);
        if live.mutation_state.is_some() {
            clean_handoff::set_post_yield_executor_clean(true);
        }
        let checkpoint = fn64_runtime::Yield::InstructionCheckpoint {
            instructions: dispatched.instructions,
            stall_cycles: fn64_cpu_runtime::take_mmio_stall_cycles(),
            preemption: checkpoint_preemption(ctx),
        };
        crate::save_state::park(ctx, &mut dispatched.exit, || {
            crate::suspend_active_coroutine(checkpoint);
        });
        // Resolution below translates through the TLB other threads
        // may have changed while this one was parked.
        load_shared_tlb(ctx);
        phase.lap(&crate::task_dispatch::RESUME_SUSPEND_NS, None);
    } else {
        phase.lap(&crate::task_dispatch::RESUME_EXIT_NS, None);
        if live.mutation_state.is_some() {
            clean_handoff::arm_proven_clean_for_next_reconcile();
        }
    }
    assert!(
        dispatched.instructions > 0
            || !matches!(
                dispatched.exit,
                BlockExit::Checkpoint(_) | BlockExit::Yield(_)
            ),
        "unified catalog returned {:?} without guest progress",
        dispatched.exit
    );
    dispatched
}

#[cfg(feature = "dynamic-mapped-runtime")]
fn run_catalog_block_program_dynamic(
    live: &CanonicalLiveBlockProgramV1,
    mut target: UnifiedCatalogTargetV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) {
    loop {
        // Keep this phase walk aligned with `run_catalog_block_program` below.
        // Dynamic mapped execution is a production catalog route, so
        // instrumenting only the static route makes an armed split
        // indistinguishable from an unreachable one.
        let mut phase = crate::task_dispatch::ResumePhaseClock::start();
        live.reconcile_before_dispatch(mem);
        live.install_mapped_running_thread_global(ctx, mem.as_slice().len());
        live.publish_retargeted_running_thread(mem);
        phase.lap(
            &crate::task_dispatch::RESUME_RECONCILE_NS,
            Some(&crate::task_dispatch::RESUME_RECONCILE_CALLS),
        );
        let dispatched = if exact_turns::selected() {
            exact_turns::run(live, target, ctx, mem)
        } else {
            run_block_slice(live, &mut target, ctx, mem, &mut phase)
        };

        match dispatched.exit {
            BlockExit::WideTransfer { source_bank } => {
                target = UnifiedCatalogTargetV1::wide(live, source_bank, ctx, mem);
            }
            BlockExit::Checkpoint(next) | BlockExit::Yield(next) => {
                target = resolve_unified_catalog_target(live, next.bank, next.pc, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            }
            BlockExit::HostCall { vram, resume } => {
                // Interleaving closed: `dispatch_unified_catalog_slice` may have
                // resolved a dynamic host binding before suspending at the
                // `InstructionCheckpoint` above; while this coroutine was
                // parked, another thread or completing DMA could have
                // overwritten that binding's backing words. Re-validate and
                // refresh before invoking; only when the stale dynamic binding
                // at `vram` was genuinely evicted do we transfer to the newly
                // written guest routine instead.
                let evicted_at_target = live.refresh_dynamic_host_bindings_at(vram, ctx, mem);
                if let Some(host) = live.resolve_active_host(vram.get(), ctx) {
                    phase.lap(&crate::task_dispatch::RESUME_RESOLVE_NS, None);
                    invoke_catalog_block_host(live, vram, resume, host, ctx, mem);
                    load_shared_tlb(ctx);
                    phase.lap(
                        &crate::task_dispatch::RESUME_HOSTCALL_NS,
                        Some(&crate::task_dispatch::RESUME_HOSTCALL_CALLS),
                    );
                    target = resolve_unified_catalog_target(live, resume.bank, resume.pc, ctx, mem)
                        .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
                } else if evicted_at_target
                    || live.dynamic_host_bindings_installed()
                    || !super::dynamic_bindings::is_kseg0(vram.get())
                {
                    // A KSEG0 static binding never goes away. So the call
                    // resolved to a dynamic binding that another thread's scan
                    // evicted, or through a TLB alias another thread remapped,
                    // while this one was parked: it reaches whatever guest code
                    // is there now.
                    target = resolve_unified_catalog_target(live, resume.bank, vram, ctx, mem)
                        .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
                } else {
                    recompiled_gap_panic(format!(
                        "unified catalog produced host target {:#010x} absent from its owned inventory",
                        vram.get()
                    ));
                }
            }
            BlockExit::ThreadReturn => {
                live.publish_returned(ctx);
                return;
            }
            BlockExit::Fault(fault) => {
                if park_host_scheduled_exception(Some(live), fault, ctx, mem) {
                    unreachable!("parking a faulted host-scheduled thread does not return")
                }
                let vector = super::enter_guest_exception(fault, ctx, mem).unwrap_or_else(|| {
                    let destinations = live.install.copy_execution_destinations();
                    recompiled_gap_panic(format_non_architectural_fault_telemetry(
                        format!(
                            "unified catalog stopped on non-architectural guest fault after {} instructions: {fault:?}",
                            dispatched.instructions
                        ),
                        &destinations,
                        ctx,
                    ))
                });
                assert!(
                    dispatched.instructions > 0,
                    "unified catalog architectural fault made no guest progress: {fault:?}"
                );
                target = resolve_unified_catalog_target(live, fault.at.bank, vector, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            }
            BlockExit::ExecutableWriteFault(fault) => {
                let vector = super::enter_guest_exception(fault, ctx, mem).unwrap_or_else(|| {
                    let destinations = live.install.copy_execution_destinations();
                    recompiled_gap_panic(format_non_architectural_fault_telemetry(
                        format!(
                            "unified executable-write boundary retained a non-architectural fault: {fault:?}"
                        ),
                        &destinations,
                        ctx,
                    ))
                });
                target = resolve_unified_catalog_target(live, fault.at.bank, vector, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            }
            BlockExit::ExecutableWrite {
                source_bank,
                resume,
            } => {
                target = resolve_unified_catalog_target(live, source_bank, resume.pc, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            }
            BlockExit::ExecutableWriteResolveCall {
                source_bank,
                target_pc,
                resume,
            } => match resolve_unified_catalog_call(live, source_bank, target_pc, ctx, mem)
                .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()))
            {
                UnifiedCatalogCallV1::Host => {
                    let host = live
                        .resolve_active_host(target_pc.get(), ctx)
                        .unwrap_or_else(|| {
                            recompiled_gap_panic(format!(
                                "unified executable-write call lost host target {target_pc}"
                            ))
                        });
                    phase.lap(&crate::task_dispatch::RESUME_RESOLVE_NS, None);
                    invoke_catalog_block_host(live, target_pc, resume, host, ctx, mem);
                    load_shared_tlb(ctx);
                    phase.lap(
                        &crate::task_dispatch::RESUME_HOSTCALL_NS,
                        Some(&crate::task_dispatch::RESUME_HOSTCALL_CALLS),
                    );
                    target = resolve_unified_catalog_target(live, source_bank, resume.pc, ctx, mem)
                        .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
                }
                UnifiedCatalogCallV1::Guest(next) => target = next,
            },
            BlockExit::ImageChanged { at, .. } => {
                target = resolve_unified_catalog_target(live, at.bank, at.pc, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            }
            BlockExit::Transfer(_)
            | BlockExit::ResolveTransfer { .. }
            | BlockExit::ResolveCall { .. } => {
                unreachable!("unified catalog slice returned an internal transfer boundary")
            }
        }
        phase.lap(&crate::task_dispatch::RESUME_RESOLVE_NS, None);
    }
}

pub(super) fn run_catalog_block_program(
    live: &CanonicalLiveBlockProgramV1,
    mut entry: ExecutionKey,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) {
    if live.dynamic_execution_installed() {
        #[cfg(feature = "dynamic-mapped-runtime")]
        {
            run_catalog_block_program_dynamic(
                live,
                UnifiedCatalogTargetV1::Static(entry),
                ctx,
                mem,
            );
            return;
        }
        #[cfg(not(feature = "dynamic-mapped-runtime"))]
        unreachable!("dynamic execution cannot be installed without its feature");
    }
    assert!(
        !fn64_cpu_runtime::cpi::issue_timing(),
        "the exact clock steps through words that no native bank may run, so it needs dynamic execution"
    );
    live.reconcile_before_dispatch(mem);
    entry = resolve_catalog_transfer_with_activation(live, entry.bank, entry.pc, ctx, mem)
        .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
    loop {
        // Split `resume NET` -- 83.2% of a WM2000 render field with no
        // sub-counters. One walking clock per loop iteration; one iteration is
        // one scheduling step, because the body ends in
        // `suspend_active_coroutine` below. Disarmed to nothing without
        // `FN64_RESUME_SPLIT`. See `ResumePhaseClock`.
        let mut phase = crate::task_dispatch::ResumePhaseClock::start();
        live.reconcile_before_dispatch(mem);
        phase.lap(
            &crate::task_dispatch::RESUME_RECONCILE_NS,
            Some(&crate::task_dispatch::RESUME_RECONCILE_CALLS),
        );
        if let Some(vector) = sample_authorized_pending_interrupt(ctx, entry.pc) {
            entry = resolve_catalog_transfer_with_activation(live, entry.bank, vector, ctx, mem)
                .unwrap_or_else(|fault| {
                    recompiled_gap_panic(format!(
                        "canonical catalog interrupt vector {vector} from {entry} does not resolve: {fault:?}"
                    ))
                });
        }

        // Everything since the reconcile lap: the COP0 borrow,
        // `synchronize_cop0_timing`, both interrupt lines, and the pending
        // interrupt's vector resolve when one fires.
        phase.lap(&crate::task_dispatch::RESUME_COP0_NS, None);

        clean_handoff::clear_proven_clean_for_next_reconcile();
        // After interrupt sampling, which can suspend this coroutine.
        let tlb_at_start = load_shared_tlb(ctx);
        entry = resolve_catalog_transfer_with_activation(live, entry.bank, entry.pc, ctx, mem)
            .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
        let limit = live.next_dispatch_budget();
        let mut budget = slice_budget_for_event_horizon(limit);
        let mut dispatched = live
            .dispatch_exposing_exceptions_at_budget(entry, budget, ctx, mem)
            .unwrap_or_else(|error| {
                recompiled_gap_panic(format!(
                    "canonical catalog dispatch failed at {entry}: {error}"
                ))
            });
        let pair = InstructionBudget::new(InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
            .expect("a pair is a valid budget");
        // One cycle before the event an ordinary word runs alone. A branch
        // takes its slot along, unless the canonical work limit forbids it.
        if budget.get() == InstructionBudget::MIN
            && limit >= pair
            && dispatched.instructions == 0
            && matches!(dispatched.exit, BlockExit::Checkpoint(_))
        {
            budget = pair;
            dispatched = live
                .dispatch_exposing_exceptions_at_budget(entry, budget, ctx, mem)
                .unwrap_or_else(|error| {
                    recompiled_gap_panic(format!(
                        "canonical catalog dispatch failed at {entry}: {error}"
                    ))
                });
        }
        publish_shared_tlb(ctx, &tlb_at_start);
        // THE GUEST. Inclusive of every host shim the translated code called
        // synchronously -- graphics and audio reach `rsp_commit` from guest SP
        // register writes, so `gfx_ns` and `audio_lle_ns` are nested in this
        // figure and must be subtracted to isolate recompiled MIPS plus the
        // memory runtime. `vi_present_ns` is NOT nested here (harness arm).
        phase.lap(
            &crate::task_dispatch::RESUME_DISPATCH_NS,
            Some(&crate::task_dispatch::RESUME_DISPATCH_CALLS),
        );
        spin_telemetry::record_pc_turn(entry.pc.get(), dispatched.instructions, false);
        if dispatch_census::enabled() {
            dispatch_census::record_slice(&dispatched);
            // Re-open the clock so a census run does not charge its own
            // recording to the invalidate phase. Off in every benchmark run,
            // but a diagnostic that silently inflates a neighbouring bucket is
            // exactly the kind of instrument defect this split exists to avoid.
            phase = crate::task_dispatch::ResumePhaseClock::start();
        }
        live.invalidate_pending_physical_writes(mem);
        phase.lap(&crate::task_dispatch::RESUME_INVALIDATE_NS, None);

        let image_changed_entry = match dispatched.exit {
            BlockExit::ImageChanged { at, .. } => Some(
                live.activate_for_fetch(at.pc, ctx, mem)
                    .map_err(|error| {
                        format!("image-change activation at {} failed: {error}", at.pc)
                    })
                    .unwrap_or_else(|error| recompiled_gap_panic(error)),
            ),
            _ => None,
        };
        let inactive_fault_entry = match dispatched.exit {
            BlockExit::Fault(CpuFault {
                at,
                kind: CpuFaultKind::NoActiveGeneration,
            }) => Some(
                live.activate_for_fetch(at.pc, ctx, mem)
                    .map_err(|error| format!("fault activation at {} failed: {error}", at.pc))
                    .unwrap_or_else(|error| recompiled_gap_panic(error)),
            ),
            _ => None,
        };
        let prepared_continuation = match (image_changed_entry, inactive_fault_entry) {
            (Some(entry), None) => Some(CanonicalPreparedContinuationV1::ImageChanged { entry }),
            (None, Some(entry)) => {
                Some(CanonicalPreparedContinuationV1::InactiveGeneration { entry })
            }
            (None, None) => None,
            (Some(_), Some(_)) => {
                unreachable!("one catalog exit prepared two native continuations")
            }
        };

        if !defer_timing_write(ctx, dispatched.instructions) {
            retire_inert_idle_spin(&mut dispatched, budget, ctx, mem);
        }
        if dispatched.instructions > 0 {
            live.charge_canonical_instructions(dispatched.instructions);
            live.publish_checkpoint(
                dispatched.instructions,
                dispatched.exit,
                prepared_continuation,
                ctx,
            );
            // Exit classification, activation, COP0 write-back and checkpoint
            // publication -- everything between the guest returning and the
            // coroutine actually suspending.
            phase.lap(&crate::task_dispatch::RESUME_EXIT_NS, None);
            if live.mutation_state.is_some() {
                clean_handoff::set_post_yield_executor_clean(true);
            }
            let checkpoint = fn64_runtime::Yield::InstructionCheckpoint {
                instructions: dispatched.instructions,
                stall_cycles: fn64_cpu_runtime::take_mmio_stall_cycles(),
                preemption: checkpoint_preemption(ctx),
            };
            crate::save_state::park(ctx, &mut dispatched.exit, || {
                crate::suspend_active_coroutine(checkpoint);
            });
            // The ON-STACK cost of suspending: the journal flush and the switch
            // itself, with the time this stack spent PARKED subtracted by
            // `ResumePhaseClock::lap`. Without that subtraction this row read
            // 54.1 ms/field inside a 40.6 ms field, because it was charging
            // every other thread's work to this one.
            phase.lap(&crate::task_dispatch::RESUME_SUSPEND_NS, None);
        } else {
            // No guest progress: no suspend happens, so the exit work still
            // belongs to the exit phase and the clock runs on unbroken.
            phase.lap(&crate::task_dispatch::RESUME_EXIT_NS, None);
            if live.mutation_state.is_some() {
                clean_handoff::arm_proven_clean_for_next_reconcile();
            }
        }

        match dispatched.exit {
            BlockExit::Checkpoint(next) | BlockExit::Yield(next) => {
                assert!(
                    dispatched.instructions > 0,
                    "canonical catalog returned {:?} without guest progress",
                    dispatched.exit
                );
                entry = resolve_catalog_transfer_with_activation(live, next.bank, next.pc, ctx, mem)
                    .unwrap_or_else(|fault| {
                        recompiled_gap_panic(format!(
                            "canonical catalog continuation {next} does not resolve: {fault:?}"
                        ))
                    });
            }
            BlockExit::HostCall { vram, resume } => {
                let host = live.install.resolve_host(vram.get()).unwrap_or_else(|| {
                    recompiled_gap_panic(format!(
                        "canonical catalog dispatch produced host target {:#010x} absent from its owned inventory",
                        vram.get()
                    ))
                });
                // THE HOST-CALL BUCKET, and it is where graphics actually
                // lives. `osSpTaskStartGo_recomp` is a guest OS-call shim
                // reached as a `BlockExit::HostCall`, and it runs
                // `dispatch_lle_task` synchronously -- which is where `gfx_ns`
                // is armed. Folding this into the next-entry resolution below
                // produced a bucket that was ~95% graphics under a label that
                // said "resolve", and made `gfx_ns` (21.530) exceed the
                // `dispatch` bucket (7.713) that was supposed to contain it.
                //
                // Timed separately so "how much of the field is graphics" and
                // "how much is the dispatch machinery" are different rows. The
                // shim also suspends, but no bracketing is needed:
                // `ResumePhaseClock::lap` subtracts parked time centrally for
                // every suspend path (see its doc comment).
                // Close the resolve phase at the exact instant the host call
                // begins, so the `resolve_host` lookup above is charged to
                // resolution and not to the host call.
                phase.lap(&crate::task_dispatch::RESUME_RESOLVE_NS, None);
                invoke_catalog_block_host(live, vram, resume, host, ctx, mem);
                phase.lap(
                    &crate::task_dispatch::RESUME_HOSTCALL_NS,
                    Some(&crate::task_dispatch::RESUME_HOSTCALL_CALLS),
                );
                entry = resolve_catalog_transfer_with_activation(live, resume.bank, resume.pc, ctx, mem)
                    .unwrap_or_else(|fault| {
                        recompiled_gap_panic(format!(
                            "canonical catalog host resume {resume} does not resolve: {fault:?}"
                        ))
                    });
            }
            BlockExit::WideTransfer { .. } => wide_code_gap(ctx),
            BlockExit::ThreadReturn => {
                live.publish_returned(ctx);
                return;
            }
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::NoActiveGeneration,
                ..
            }) => {
                entry = inactive_fault_entry.expect("inactive fault activation was prepared");
            }
            BlockExit::Fault(fault) => {
                assert!(
                    dispatched.instructions > 0,
                    "canonical catalog returned {:?} without guest progress",
                    dispatched.exit
                );
                if park_host_scheduled_exception(Some(live), fault, ctx, mem) {
                    unreachable!("parking a faulted host-scheduled thread does not return")
                }
                let fault_bank = fault.at.bank;
                let vector = super::enter_guest_exception(fault, ctx, mem).unwrap_or_else(|| {
                    let destinations = live.install.copy_execution_destinations();
                    recompiled_gap_panic(format_non_architectural_fault_telemetry(
                        format!(
                            "canonical catalog stopped on non-architectural guest fault: {fault:?}"
                        ),
                        &destinations,
                        ctx,
                    ))
                });
                entry = resolve_catalog_transfer_with_activation(live, fault_bank, vector, ctx, mem)
                    .unwrap_or_else(|mapping_fault| {
                        recompiled_gap_panic(format!(
                            "canonical catalog exception vector {vector} does not resolve: {mapping_fault:?}"
                        ))
                    });
            }
            BlockExit::ExecutableWrite {
                source_bank,
                resume,
            } if live.generations.is_some() => {
                entry = resolve_catalog_transfer_with_activation(live, source_bank, resume.pc, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            }
            BlockExit::ExecutableWriteResolveCall {
                source_bank,
                target_pc,
                resume,
            } if live.generations.is_some() => {
                match resolve_catalog_call_with_activation(live, source_bank, target_pc, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()))
                {
                    CatalogCallResolutionV1::Guest(next) => entry = next,
                    CatalogCallResolutionV1::Host(host) => {
                        // Second host-call site; same bucket as the arm above.
                        phase.lap(&crate::task_dispatch::RESUME_RESOLVE_NS, None);
                        invoke_catalog_block_host(live, target_pc, resume, host, ctx, mem);
                        phase.lap(
                            &crate::task_dispatch::RESUME_HOSTCALL_NS,
                            Some(&crate::task_dispatch::RESUME_HOSTCALL_CALLS),
                        );
                        entry = resolve_catalog_transfer_with_activation(
                            live,
                            source_bank,
                            resume.pc,
                            ctx,
                            mem,
                        )
                        .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
                    }
                }
            }
            BlockExit::ExecutableWriteFault(fault) if live.generations.is_some() => {
                let vector = super::enter_guest_exception(fault, ctx, mem).unwrap_or_else(|| {
                    recompiled_gap_panic(format!(
                        "canonical generation executable-write boundary retained a non-architectural fault: {fault:?}"
                    ))
                });
                entry = resolve_catalog_transfer_with_activation(live, fault.at.bank, vector, ctx, mem)
                    .unwrap_or_else(|error| recompiled_gap_panic(error.to_string()));
            }
            BlockExit::ImageChanged { .. } if live.generations.is_some() => {
                entry = image_changed_entry.expect("image-change activation was prepared");
            }
            BlockExit::ExecutableWrite { .. }
            | BlockExit::ExecutableWriteResolveCall { .. }
            | BlockExit::ExecutableWriteFault(_)
            | BlockExit::ImageChanged { .. } => {
                recompiled_gap_panic(format!(
                    "canonical static catalog encountered an executable-image mutation boundary: {:?}",
                    dispatched.exit
                ));
            }
            BlockExit::Transfer(_)
            | BlockExit::ResolveTransfer { .. }
            | BlockExit::ResolveCall { .. } => {
                unreachable!("catalog dispatch returned an internal transfer boundary")
            }
        }
        // Next-entry resolution and any host call the exit dispatched. The
        // `ThreadReturn` arm returns above without lapping, so one final
        // partial interval per thread exit goes unattributed -- bounded by the
        // thread count, not the step count, and therefore far below the
        // residual this split reports.
        phase.lap(&crate::task_dispatch::RESUME_RESOLVE_NS, None);
    }
}

/// Whole functions have already entered CP0, but their dispatcher cannot
/// resume at an arbitrary exception vector.
pub(super) fn run_function_entry(entry: RecompFunc, ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    entry(ctx, mem);
    if let Some(vector) = ctx.take_function_exception() {
        recompiled_gap_panic(format!(
            "whole-function exception vector {vector}, EPC={:#018x}, Cause={:#010x}, BadVAddr={:#018x}, Status={:#010x}",
            ctx.cop0_epc, ctx.cop0_cause, ctx.cop0_badvaddr, ctx.cop0_status,
        ));
    }
}

/// Dispatch a newly-created OSThread through the installed typed module.
/// Returns `false` only for the legacy C configuration.
///
/// # Safety
/// `rdram` carries the same process-lifetime allocation contract as
/// `osCreateThread_recomp` and `recompiled::boot_thread0`.
pub(crate) unsafe fn run_registered_entry(
    rdram: *mut u8,
    entry_vram: u32,
    arg: u64,
    sp: u64,
    initial_status: Option<u32>,
    dispatch_gprs: crate::thread::OsThreadDispatchGprs,
) -> bool {
    if crate::guest_crash::in_guest_coroutine() {
        crate::guest_crash::guest_boundary("recompiled_guest", || unsafe {
            run_registered_entry_inner(rdram, entry_vram, arg, sp, initial_status, dispatch_gprs)
        })
    } else {
        unsafe {
            run_registered_entry_inner(rdram, entry_vram, arg, sp, initial_status, dispatch_gprs)
        }
    }
}

unsafe fn run_registered_entry_inner(
    rdram: *mut u8,
    entry_vram: u32,
    arg: u64,
    sp: u64,
    initial_status: Option<u32>,
    dispatch_gprs: crate::thread::OsThreadDispatchGprs,
) -> bool {
    let new_osthread_context = |status| {
        let mut ctx = new_osthread_context(status);
        ctx.set_gprs(dispatch_gprs.gprs());
        ctx
    };
    let (catalog, program, registered) = with_host(|host| {
        (
            host.canonical_recompiled_program.clone(),
            host.recompiled_program.clone(),
            host.recompiled_lookup
                .map(|lookup| (lookup, host.recompiled_rdram_len)),
        )
    });
    if let Some(catalog) = catalog {
        let rdram_len = with_host(|host| host.recompiled_rdram_len);
        assert!(
            rdram_len > 0,
            "canonical recompiled program has no RDRAM length"
        );
        // SAFETY: inherited from the caller's shared-allocation contract.
        let bytes = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
        let mut mem = Rdram::new(bytes);
        let entry_pc = GuestPc::new(entry_vram);
        #[cfg(feature = "dynamic-mapped-runtime")]
        if catalog.dynamic_execution_installed() {
            let mut ctx = new_osthread_context(initial_status);
            load_shared_tlb(&mut ctx);
            let target = resolve_unified_catalog_entry(&catalog, entry_pc, &ctx, &mem)
                .unwrap_or_else(|error| {
                    panic!(
                        "spawned canonical OSThread entry {entry_vram:#010x} is not executable: {error}"
                    )
                });
            ctx.set_r(4, arg);
            ctx.set_r(29, sp);
            ctx.set_r32(31, THREAD_RETURN_SENTINEL as i32);
            ctx.set_thread_return_pc(Some(THREAD_RETURN_SENTINEL));
            run_catalog_block_program_dynamic(&catalog, target, &mut ctx, &mut mem);
            return true;
        }
        let mut ctx = new_osthread_context(initial_status);
        load_shared_tlb(&mut ctx);
        let entry = resolve_catalog_entry_with_activation(&catalog, entry_pc, &ctx, &mem)
            .unwrap_or_else(|error| {
                panic!(
                    "spawned canonical OSThread entry {entry_vram:#010x} is not executable: {error}"
                )
            });
        ctx.set_r(4, arg);
        ctx.set_r(29, sp);
        ctx.set_r32(31, THREAD_RETURN_SENTINEL as i32);
        ctx.set_thread_return_pc(Some(THREAD_RETURN_SENTINEL));
        run_catalog_block_program(&catalog, entry, &mut ctx, &mut mem);
        return true;
    }
    if let Some(program) = program {
        let entry = program
            .resolve_entry(GuestPc::new(entry_vram))
            .unwrap_or_else(|fault| {
                panic!("spawned OSThread entry {entry_vram:#010x} is not executable: {fault:?}")
            });
        let rdram_len = with_host(|host| host.recompiled_rdram_len);
        assert!(
            rdram_len > 0,
            "recompiled block program has no RDRAM length"
        );
        // SAFETY: inherited from the caller's shared-allocation contract.
        let bytes = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
        let mut mem = Rdram::new(bytes);
        let mut ctx = new_osthread_context(initial_status);
        ctx.set_r(4, arg);
        ctx.set_r(29, sp);
        ctx.set_r32(31, THREAD_RETURN_SENTINEL as i32);
        ctx.set_thread_return_pc(Some(THREAD_RETURN_SENTINEL));
        run_block_program(&program, entry, &mut ctx, &mut mem);
        return true;
    }
    let Some((lookup, rdram_len)) = registered else {
        return false;
    };
    assert!(rdram_len > 0, "recompiled entry lookup has no RDRAM length");
    // SAFETY: inherited from the caller's shared-allocation contract.
    let bytes = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
    let mut mem = Rdram::new(bytes);
    let mut ctx = new_osthread_context(initial_status);
    ctx.set_r(4, arg);
    ctx.set_r(29, sp);
    run_function_entry(lookup(entry_vram), &mut ctx, &mut mem);
    true
}

pub(super) fn c_from_recompiled(ctx: &RsContext) -> CContext {
    let r = ctx.gprs();
    let mut c = CContext::zeroed();
    c.r0 = r[0];
    c.r1 = r[1];
    c.r2 = r[2];
    c.r3 = r[3];
    c.r4 = r[4];
    c.r5 = r[5];
    c.r6 = r[6];
    c.r7 = r[7];
    c.r8 = r[8];
    c.r9 = r[9];
    c.r10 = r[10];
    c.r11 = r[11];
    c.r12 = r[12];
    c.r13 = r[13];
    c.r14 = r[14];
    c.r15 = r[15];
    c.r16 = r[16];
    c.r17 = r[17];
    c.r18 = r[18];
    c.r19 = r[19];
    c.r20 = r[20];
    c.r21 = r[21];
    c.r22 = r[22];
    c.r23 = r[23];
    c.r24 = r[24];
    c.r25 = r[25];
    c.r26 = r[26];
    c.r27 = r[27];
    c.r28 = r[28];
    c.r29 = r[29];
    c.r30 = r[30];
    c.r31 = r[31];
    c.hi = ctx.hi;
    c.lo = ctx.lo;
    c.status_reg = ctx.cop0_status;
    c.mips3_float_mode = u8::from(ctx.cop0_status & STATUS_FR != 0);
    c.set_fpr_u64_bits(ctx.physical_fgr_state().into_words());
    c.assert_float_mode_matches_status();
    c
}

pub(super) fn copy_c_back(c: &CContext, ctx: &mut RsContext) {
    c.assert_float_mode_matches_status();
    ctx.set_gprs([
        c.r0, c.r1, c.r2, c.r3, c.r4, c.r5, c.r6, c.r7, c.r8, c.r9, c.r10, c.r11, c.r12, c.r13,
        c.r14, c.r15, c.r16, c.r17, c.r18, c.r19, c.r20, c.r21, c.r22, c.r23, c.r24, c.r25, c.r26,
        c.r27, c.r28, c.r29, c.r30, c.r31,
    ]);
    ctx.hi = c.hi;
    ctx.lo = c.lo;
    ctx.replace_physical_fgr_state(PhysicalFgrState::from_words(c.fpr_u64_bits()));
    ctx.cop0_status = c.status_reg;
}

#[cfg(test)]
fn is_test_c_shim(shim: CShim) -> bool {
    [
        tests::no_op_fpr_shim as CShim,
        tests::write_f5_word_shim as CShim,
        tests::change_fr_shim as CShim,
        tests::change_bev_shim as CShim,
    ]
    .into_iter()
    .any(|allowed| std::ptr::fn_addr_eq(allowed, shim))
}

fn is_admitted_fr_stable_c_shim(shim: CShim) -> bool {
    is_generated_adapter_c_shim(shim)
        || [
            crate::__osInitialize_common_recomp as CShim,
            crate::osInitialize_recomp as CShim,
            crate::__osInitialize_msp_recomp as CShim,
            crate::__osInitialize_kmc_recomp as CShim,
            crate::__osInitialize_isv_recomp as CShim,
        ]
        .into_iter()
        .any(|allowed| std::ptr::fn_addr_eq(allowed, shim))
        || cfg!(test) && {
            #[cfg(test)]
            {
                is_test_c_shim(shim)
            }
            #[cfg(not(test))]
            {
                false
            }
        }
}

fn shim_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| crate::diag_env::diag_env_present("FN64_RECOMP_RS_SHIM_TRACE"))
}

pub(super) fn call_c(ctx: &mut RsContext, mem: &mut Rdram<'_>, name: &'static str, shim: CShim) {
    // An exit snapshot cannot observe a shim which changes FR, accesses the
    // other FPR view, then restores FR. Admit only the closed host-shim set
    // whose implementations preserve FR for the entire call.
    assert!(
        is_admitted_fr_stable_c_shim(shim),
        "C shim {name} is not in the FR-stable adapter registry"
    );
    fn64_diag::hit(fn64_diag::Kind::OsCall, name);
    if shim_trace_enabled() {
        eprintln!("[fn64-cpu-runtime-shim] {name}");
    }
    let mut c = c_from_recompiled(ctx);
    spin_telemetry::record_shim_name(name);
    // `f_odd` aliases this stack-local context, so arm it only after the C
    // image has reached its stable address.
    c.arm_fpr_alias();
    let entry_fr = c.mips3_float_mode;
    let entry_bev = c.status_reg & STATUS_BEV;
    let rdram = mem.as_mut_slice().as_mut_ptr();
    // SAFETY: `rdram` comes from the live checked Rdram view and `c` is the
    // exact `#[repr(C)]` context the existing ABI shim requires. The shim may
    // suspend/resume this same coroutine, but neither pointer changes while
    // the adapter's stack frame remains live.
    unsafe { shim(rdram, &mut c) };
    c.assert_float_mode_matches_status();
    assert_eq!(
        c.mips3_float_mode, entry_fr,
        "C shim {name} changed Status.FR across the adapter; its packed FPR image and f_odd alias still describe the entry view"
    );
    assert_eq!(
        c.status_reg & STATUS_BEV,
        entry_bev,
        "C shim {name} changed Status.BEV across the adapter; bootstrap-vector reachability requires a typed Status-replacement boundary"
    );
    copy_c_back(&c, ctx);
}

/// Construct the architectural context installed by public `osCreateThread`.
/// The libultra `osCreateThread` manual's DESCRIPTION section specifies that
/// every new thread starts with denormal-result flushing and Invalid exceptions
/// enabled. Keeping this in the context makes coroutine suspension itself the
/// FCSR save/restore boundary.
#[derive(Copy, Clone)]
struct CreatedOsthreadSavedStatus(u32);

impl CreatedOsthreadSavedStatus {
    const GENERATED_LIBULTRA: Self = Self(0x0000_ff03);

    fn live_after_host_restore(self, admitted_caller_status: u32) -> u32 {
        const STATUS_EXL: u32 = 1 << 1;
        const STATUS_CU: u32 = 0xf << 28;
        (admitted_caller_status & STATUS_CU) | (self.0 & !STATUS_EXL)
    }

    fn combined_os_interrupt_mask(self) -> u32 {
        const CPU_INTERRUPT_FIELDS: u32 = 1 | (0xff << 8);
        const ALL_RCP_INTERRUPTS: u32 = 0x3f << 16;
        (self.0 & CPU_INTERRUPT_FIELDS) | ALL_RCP_INTERRUPTS
    }
}

pub(super) fn new_osthread_context(caller_status: Option<u32>) -> RsContext {
    let mut ctx = RsContext::new();
    ctx.initialize_invalid_tlb_entries();
    if let Some(status) = caller_status {
        // A libultra-created OSThread starts in the FR=0 paired-register view;
        // it does not inherit the reset thread's FR=1 or interrupt controls.
        // The generated NWXE osCreateThread body initializes saved SR to
        // 0x0000_ff03. Hardware context restore executes ERET, so the active
        // thread sees EXL clear: 0x0000_ff01. HostKernel directly enters the
        // coroutine and must perform that same generic saved-to-active
        // transformation. Only the caller's admitted coprocessor-usability
        // fields survive; mode, vector, endian, and interrupt controls come
        // from the generated saved context rather than the bootstrap thread.
        let saved = CreatedOsthreadSavedStatus::GENERATED_LIBULTRA;
        ctx.cop0_status = saved.live_after_host_restore(status);
        ctx.replace_os_interrupt_mask(saved.combined_os_interrupt_mask());
    }
    ctx.write_fcr(31, INITIAL_FPCSR);
    ctx
}

fn initialize_typed_fpcsr(
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
    name: &'static str,
    shim: CShim,
) {
    call_c(ctx, mem, name, shim);
    ctx.write_fcr(31, INITIAL_FPCSR);
}

pub fn os_initialize_common(ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    initialize_typed_fpcsr(
        ctx,
        mem,
        "__osInitialize_common_recomp",
        crate::__osInitialize_common_recomp,
    );
}

pub fn os_initialize(ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    initialize_typed_fpcsr(ctx, mem, "osInitialize_recomp", crate::osInitialize_recomp);
}

pub fn os_initialize_msp(ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    initialize_typed_fpcsr(
        ctx,
        mem,
        "__osInitialize_msp_recomp",
        crate::__osInitialize_msp_recomp,
    );
}

pub fn os_initialize_kmc(ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    initialize_typed_fpcsr(
        ctx,
        mem,
        "__osInitialize_kmc_recomp",
        crate::__osInitialize_kmc_recomp,
    );
}

pub fn os_initialize_isv(ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    initialize_typed_fpcsr(
        ctx,
        mem,
        "__osInitialize_isv_recomp",
        crate::__osInitialize_isv_recomp,
    );
}

/// Typed `__osSetFpcCsr`: use the same per-OSThread FCSR authority as emitted
/// CFC1/CTC1. A write which requests an exception stays loud because a host
/// call cannot return the arbitrary-PC lane's typed guest transfer.
pub fn os_set_fpc_csr(ctx: &mut RsContext, _mem: &mut Rdram<'_>) {
    let previous = ctx.read_fcr(31);
    ctx.write_fcr(31, ctx.r_u32(4));
    ctx.set_r32(2, previous as i32);
    if ctx.fcsr_exception_pending() {
        fn64_cpu_runtime::trap_unsupported(
            "__osSetFpcCsr wrote an enabled FCSR cause through a host-call boundary",
        );
    }
}

macro_rules! c_adapters {
    ($(($recompiled:ident, $shim:ident)),+ $(,)?) => {
        fn is_generated_adapter_c_shim(shim: CShim) -> bool {
            std::ptr::fn_addr_eq(shim, crate::osCreateThread_recomp as CShim)
                $(|| std::ptr::fn_addr_eq(shim, crate::$shim as CShim))+
        }

        $(
            pub fn $recompiled(ctx: &mut RsContext, mem: &mut Rdram<'_>) {
                call_c(ctx, mem, stringify!($shim), crate::$shim);
            }
        )+
    };
}

thread_local! {
    static PENDING_OSTHREAD_STATUS: std::cell::Cell<Option<u32>> = const {
        std::cell::Cell::new(None)
    };
}

pub(crate) fn take_pending_osthread_status() -> Option<u32> {
    PENDING_OSTHREAD_STATUS.with(std::cell::Cell::take)
}

thread_local! {
    static IDLE_INSTRUCTIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Canonical instructions charged for batched inert spins without executing guest code.
pub fn batched_idle_instructions() -> u64 {
    IDLE_INSTRUCTIONS.with(std::cell::Cell::get)
}

pub(super) fn reset_for_session() {
    IDLE_INSTRUCTIONS.with(|n| n.set(0));
    PENDING_OSTHREAD_STATUS.with(|pending| pending.set(None));
    SHARED_TLB.with(|shared| shared.set(None));
    #[cfg(feature = "dynamic-mapped-runtime")]
    super::dynamic_bindings::reset_running_thread_global_tracking();
    dispatch_census::reset_for_session();
}

pub(crate) type TlbEntries = [fn64_cpu_runtime::TlbEntryRaw; 32];

thread_local! {
    /// The VR4300 has one TLB that every thread sees. Each coroutine keeps its
    /// own `RsContext`, so a dispatch slice loads this copy first and
    /// publishes its own TLB writes afterwards. `None` until the first slice.
    static SHARED_TLB: Cell<Option<TlbEntries>> = const { Cell::new(None) };
}

pub(crate) fn shared_tlb() -> Option<TlbEntries> {
    SHARED_TLB.get()
}

pub(crate) fn set_shared_tlb(entries: Option<TlbEntries>) {
    SHARED_TLB.set(entries);
}

/// Load the CPU-wide TLB into `ctx`; returns what the slice started from.
fn load_shared_tlb(ctx: &mut RsContext) -> TlbEntries {
    if let Some(shared) = SHARED_TLB.with(Cell::get) {
        ctx.tlb_entries.replace(shared);
    }
    *ctx.tlb_entries
}

/// Publish the entries this slice wrote. Only entries that differ from the
/// slice's starting copy are merged, so an entry another thread published in
/// the meantime is kept. Guest code is the only TLB writer, and it runs only
/// inside a dispatch slice.
fn publish_shared_tlb(ctx: &RsContext, started: &TlbEntries) {
    SHARED_TLB.with(|shared| {
        let merged = shared.get().map_or(*ctx.tlb_entries, |mut merged| {
            for ((slot, &written), was) in merged.iter_mut().zip(&*ctx.tlb_entries).zip(started) {
                if written != *was {
                    *slot = written;
                }
            }
            merged
        });
        shared.set(Some(merged));
    });
}

pub fn os_create_thread(ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    PENDING_OSTHREAD_STATUS.with(|pending| {
        assert!(
            pending.replace(Some(ctx.cop0_status)).is_none(),
            "os_create_thread: nested typed OSThread status publication"
        );
    });
    call_c(
        ctx,
        mem,
        "osCreateThread_recomp",
        crate::osCreateThread_recomp,
    );
    assert!(
        take_pending_osthread_status().is_none(),
        "os_create_thread: C shim did not consume the typed OSThread status"
    );
}

c_adapters!(
    (is_prout_sync_printf, is_proutSyncPrintf_recomp),
    (check_hardware_msp, __checkHardware_msp_recomp),
    (check_hardware_kmc, __checkHardware_kmc_recomp),
    (check_hardware_isv, __checkHardware_isv_recomp),
    (os_rdb_send, __osRdbSend_recomp),
    (os_start_thread, osStartThread_recomp),
    (os_set_thread_pri, osSetThreadPri_recomp),
    (os_get_thread_pri, osGetThreadPri_recomp),
    (os_create_mesg_queue, osCreateMesgQueue_recomp),
    (os_send_mesg, osSendMesg_recomp),
    (os_recv_mesg, osRecvMesg_recomp),
    (os_set_event_mesg, osSetEventMesg_recomp),
    (os_set_timer, osSetTimer_recomp),
    (os_cart_rom_init, osCartRomInit_recomp),
    (os_pi_read_io, osPiReadIo_recomp),
    (os_pi_start_dma, osPiStartDma_recomp),
    (os_pi_get_status, osPiGetStatus_recomp),
    (os_epi_start_dma, osEPiStartDma_recomp),
    (os_epi_raw_start_dma, osEPiRawStartDma_recomp),
    (os_eeprom_probe, osEepromProbe_recomp),
    (os_eeprom_read, osEepromRead_recomp),
    (os_eeprom_write, osEepromWrite_recomp),
    (os_eeprom_long_read, osEepromLongRead_recomp),
    (os_eeprom_long_write, osEepromLongWrite_recomp),
    (os_pfs_is_plug, osPfsIsPlug_recomp),
    (os_pfs_init_pak, osPfsInitPak_recomp),
    (os_pfs_free_blocks, osPfsFreeBlocks_recomp),
    (os_pfs_allocate_file, osPfsAllocateFile_recomp),
    (os_pfs_delete_file, osPfsDeleteFile_recomp),
    (os_pfs_file_state, osPfsFileState_recomp),
    (os_pfs_find_file, osPfsFindFile_recomp),
    (os_pfs_read_write_file, osPfsReadWriteFile_recomp),
    (os_flash_init, osFlashInit_recomp),
    (os_flash_read_status, osFlashReadStatus_recomp),
    (os_flash_read_id, osFlashReadId_recomp),
    (os_flash_clear_status, osFlashClearStatus_recomp),
    (os_flash_all_erase, osFlashAllErase_recomp),
    (os_flash_all_erase_through, osFlashAllEraseThrough_recomp),
    (os_flash_sector_erase, osFlashSectorErase_recomp),
    (
        os_flash_sector_erase_through,
        osFlashSectorEraseThrough_recomp
    ),
    (os_flash_check_erase_end, osFlashCheckEraseEnd_recomp),
    (os_flash_write_buffer, osFlashWriteBuffer_recomp),
    (os_flash_write_array, osFlashWriteArray_recomp),
    (os_flash_read_array, osFlashReadArray_recomp),
    (os_flash_change, osFlashChange_recomp),
    (os_virtual_to_physical, osVirtualToPhysical_recomp),
    (os_create_pi_manager, osCreatePiManager_recomp),
    (os_si_device_busy, __osSiDeviceBusy_recomp),
    (os_si_raw_start_dma, __osSiRawStartDma_recomp),
    (os_ai_set_frequency, osAiSetFrequency_recomp),
    (os_ai_get_length, osAiGetLength_recomp),
    (os_ai_set_next_buffer, osAiSetNextBuffer_recomp),
    (os_get_mem_size, osGetMemSize_recomp),
    (os_inval_dcache, osInvalDCache_recomp),
    (os_inval_icache, osInvalICache_recomp),
    (os_writeback_dcache, osWritebackDCache_recomp),
    (os_disable_int, __osDisableInt_recomp),
    (os_restore_int, __osRestoreInt_recomp),
    (os_get_thread_id, osGetThreadId_recomp),
    (os_get_time, osGetTime_recomp),
    (os_set_count, osSetCount_recomp),
    (os_sp_task_yielded, osSpTaskYielded_recomp),
    (os_create_vi_manager, osCreateViManager_recomp),
    (os_vi_set_event, osViSetEvent_recomp),
    (os_vi_set_mode, osViSetMode_recomp),
    (os_vi_set_special_features, osViSetSpecialFeatures_recomp),
    (os_vi_set_x_scale, osViSetXScale_recomp),
    (os_vi_set_y_scale, osViSetYScale_recomp),
    (os_vi_swap_buffer, osViSwapBuffer_recomp),
    (os_vi_black, osViBlack_recomp),
    (os_vi_fade, osViFade_recomp),
    (os_vi_repeat_line, osViRepeatLine_recomp),
    (ll_div, __ll_div_recomp),
    (ll_mul, __ll_mul_recomp),
    (ull_div, __ull_div_recomp),
    (ull_rem, __ull_rem_recomp),
    (ull_to_d, __ull_to_d_recomp),
    (ull_to_f, __ull_to_f_recomp),
    (os_pi_get_access, __osPiGetAccess_recomp),
    (os_pi_rel_access, __osPiRelAccess_recomp),
    (os_sp_set_pc, __osSpSetPc_recomp),
    (os_sp_set_status, __osSpSetStatus_recomp),
    (os_cont_get_query, osContGetQuery_recomp),
    (os_cont_get_read_data, osContGetReadData_recomp),
    (os_cont_init, osContInit_recomp),
    (os_cont_set_ch, osContSetCh_recomp),
    (os_cont_start_query, osContStartQuery_recomp),
    (os_cont_start_read_data, osContStartReadData_recomp),
    (os_motor_init, osMotorInit_recomp),
    (os_motor_access, __osMotorAccess_recomp),
    (os_motor_start, osMotorStart_recomp),
    (os_motor_stop, osMotorStop_recomp),
    (os_voice_set_word, osVoiceSetWord_recomp),
    (os_voice_check_word, osVoiceCheckWord_recomp),
    (os_voice_stop_read_data, osVoiceStopReadData_recomp),
    (os_voice_init, osVoiceInit_recomp),
    (os_voice_mask_dictionary, osVoiceMaskDictionary_recomp),
    (os_voice_start_read_data, osVoiceStartReadData_recomp),
    (os_voice_control_gain, osVoiceControlGain_recomp),
    (os_voice_get_read_data, osVoiceGetReadData_recomp),
    (os_voice_clear_dictionary, osVoiceClearDictionary_recomp),
    (os_destroy_thread, osDestroyThread_recomp),
    (os_stop_thread, osStopThread_recomp),
    (os_dp_set_status, osDpSetStatus_recomp),
    (os_dp_set_next_buffer, osDpSetNextBuffer_recomp),
    (os_epi_read_io, osEPiReadIo_recomp),
    (os_epi_write_io, osEPiWriteIo_recomp),
    (os_get_count, osGetCount_recomp),
    (os_jam_mesg, osJamMesg_recomp),
    (os_sp_task_load, osSpTaskLoad_recomp),
    (os_sp_task_start_go, osSpTaskStartGo_recomp),
    (os_sp_task_yield, osSpTaskYield_recomp),
    (os_stop_timer, osStopTimer_recomp),
    (
        os_vi_get_current_framebuffer,
        osViGetCurrentFramebuffer_recomp
    ),
    (os_vi_get_next_framebuffer, osViGetNextFramebuffer_recomp),
    (os_writeback_dcache_all, osWritebackDCacheAll_recomp),
    (os_sp_get_status, __osSpGetStatus_recomp),
    (os_dp_get_status, osDpGetStatus_recomp),
);

/// Resolve a recognized shim for the function lane's host-first lookup.
pub fn abi_host_shim_callable(shim: AbiHostShimV1) -> RecompFunc {
    match shim {
        AbiHostShimV1::OsCreateMesgQueue => os_create_mesg_queue,
        AbiHostShimV1::OsCreateThread => os_create_thread,
        AbiHostShimV1::OsEPiStartDma => os_epi_start_dma,
        AbiHostShimV1::OsPiStartDma => os_pi_start_dma,
        AbiHostShimV1::OsGetThreadPri => os_get_thread_pri,
        AbiHostShimV1::OsRecvMesg => os_recv_mesg,
        AbiHostShimV1::OsSendMesg => os_send_mesg,
        AbiHostShimV1::OsSetEventMesg => os_set_event_mesg,
        AbiHostShimV1::OsSiDeviceBusy => os_si_device_busy,
        AbiHostShimV1::OsSetThreadPri => os_set_thread_pri,
        AbiHostShimV1::OsSetTimer => os_set_timer,
        AbiHostShimV1::OsSpTaskLoad => os_sp_task_load,
        AbiHostShimV1::OsSpTaskStartGo => os_sp_task_start_go,
        AbiHostShimV1::OsSpTaskYield => os_sp_task_yield,
        AbiHostShimV1::OsSpTaskYielded => os_sp_task_yielded,
        AbiHostShimV1::OsStartThread => os_start_thread,
        AbiHostShimV1::OsStopThread => os_stop_thread,
        AbiHostShimV1::OsEPiWriteIo => os_epi_write_io,
        AbiHostShimV1::OsEPiReadIo => os_epi_read_io,
        AbiHostShimV1::OsFlashInit => os_flash_init,
        AbiHostShimV1::OsFlashReadId => os_flash_read_id,
        AbiHostShimV1::OsFlashReadStatus => os_flash_read_status,
        AbiHostShimV1::OsFlashClearStatus => os_flash_clear_status,
        AbiHostShimV1::OsFlashAllErase => os_flash_all_erase,
        AbiHostShimV1::OsFlashSectorErase => os_flash_sector_erase,
        AbiHostShimV1::OsFlashWriteBuffer => os_flash_write_buffer,
        AbiHostShimV1::OsFlashWriteArray => os_flash_write_array,
        AbiHostShimV1::OsFlashReadArray => os_flash_read_array,
        AbiHostShimV1::OsStopTimer => os_stop_timer,
    }
}

pub(super) fn abi_host_shim_writer_effects(shim: AbiHostShimV1) -> Vec<WriterChannel> {
    // These are conservative synchronous/nested effects of invoking the shim,
    // not claims about all later guest execution. Every adapter may mutate
    // guest memory through its HostAbi parent transaction. Queue send/receive
    // and thread start/stop can suspend while another guest thread and every device
    // child advance; task start can execute RSP and RDP children synchronously.
    let all_live_channels = || {
        vec![
            WriterChannel::CpuInstructionStore,
            WriterChannel::PiDma,
            WriterChannel::SiDma,
            WriterChannel::SpDma,
            WriterChannel::RspExecutionOrHleWriteback,
            WriterChannel::RdpRenderer,
            WriterChannel::HostAbi,
        ]
    };
    match shim {
        // PI DMA (`osEPiStartDma`, legacy `osPiStartDma`) and programmed
        // single-word IO commit through the same PI device path.
        AbiHostShimV1::OsEPiStartDma
        | AbiHostShimV1::OsPiStartDma
        | AbiHostShimV1::OsEPiWriteIo
        | AbiHostShimV1::OsEPiReadIo
        // The FlashRAM API commits to the same PI-backed save store, and
        // `osFlashInit`/`osFlashReadId`/`osFlashReadArray` additionally write
        // caller-supplied or handle guest memory without advancing virtual time.
        | AbiHostShimV1::OsFlashInit
        | AbiHostShimV1::OsFlashReadId
        | AbiHostShimV1::OsFlashClearStatus
        | AbiHostShimV1::OsFlashWriteBuffer
        | AbiHostShimV1::OsFlashReadArray => {
            vec![WriterChannel::PiDma, WriterChannel::HostAbi]
        }
        // FlashRAM shims that advance virtual time (`run_flash_operation` /
        // `poll_flash_status`) can synchronously step HLE render tasks and
        // commit matured PI/SI/SP device-fabric completions while polling.
        AbiHostShimV1::OsFlashReadStatus
        | AbiHostShimV1::OsFlashAllErase
        | AbiHostShimV1::OsFlashSectorErase
        | AbiHostShimV1::OsFlashWriteArray => vec![
            WriterChannel::PiDma,
            WriterChannel::SiDma,
            WriterChannel::SpDma,
            WriterChannel::RspExecutionOrHleWriteback,
            WriterChannel::RdpRenderer,
            WriterChannel::HostAbi,
        ],
        AbiHostShimV1::OsRecvMesg
        | AbiHostShimV1::OsSendMesg
        | AbiHostShimV1::OsStartThread
        | AbiHostShimV1::OsStopThread => all_live_channels(),
        AbiHostShimV1::OsSpTaskStartGo => vec![
            WriterChannel::RspExecutionOrHleWriteback,
            WriterChannel::RdpRenderer,
            WriterChannel::HostAbi,
        ],
        AbiHostShimV1::OsSpTaskYield => vec![
            WriterChannel::RspExecutionOrHleWriteback,
            WriterChannel::HostAbi,
        ],
        AbiHostShimV1::OsCreateMesgQueue
        | AbiHostShimV1::OsCreateThread
        | AbiHostShimV1::OsGetThreadPri
        | AbiHostShimV1::OsSetEventMesg
        | AbiHostShimV1::OsSiDeviceBusy
        | AbiHostShimV1::OsSetThreadPri
        | AbiHostShimV1::OsSetTimer
        | AbiHostShimV1::OsStopTimer
        | AbiHostShimV1::OsSpTaskLoad
        | AbiHostShimV1::OsSpTaskYielded => vec![WriterChannel::HostAbi],
    }
}

/// `__osGetSR`: read this OSThread's typed COP0 Status register.
pub fn os_get_sr(ctx: &mut RsContext, _mem: &mut Rdram<'_>) {
    ctx.set_r(2, ctx.cop0_status as u64);
}

/// `__osSetSR`: replace this OSThread's typed COP0 Status register.
pub fn os_set_sr(ctx: &mut RsContext, _mem: &mut Rdram<'_>) {
    ctx.cop0_status = ctx.r_u32(4);
}

/// `__osGetCause`: the executor does not synthesize CPU exception frames, so
/// this reads the explicit typed Cause state (normally zero).
pub fn os_get_cause(ctx: &mut RsContext, _mem: &mut Rdram<'_>) {
    ctx.set_r(2, ctx.cop0_cause as u64);
}

/// `osSetIntMask`: update this typed OSThread's packed mask and the shared MI
/// gate. Unlike the legacy C adapter, the prior value is owned by `ctx`, so
/// coroutine switches cannot make one thread return another thread's mask.
pub fn os_set_int_mask(ctx: &mut RsContext, _mem: &mut Rdram<'_>) {
    const CPU_INTERRUPT_FIELDS: u32 = 1 | (0xFF << 8);
    let new_mask = ctx.r_u32(4);
    let previous = ctx.replace_os_interrupt_mask(new_mask);
    let previous_rcp = crate::replace_active_saved_rcp_interrupt_mask((new_mask >> 16) & 0x3f);
    assert_eq!(
        (previous >> 16) & 0x3f,
        u32::from(previous_rcp.bits()),
        "typed OSThread interrupt-mask mirror diverged from executor authority"
    );
    ctx.cop0_status = (ctx.cop0_status & !CPU_INTERRUPT_FIELDS) | (new_mask & CPU_INTERRUPT_FIELDS);
    ctx.set_r(2, previous as u64);
}

/// `osGetIntMask`: return this typed OSThread's combined CPU/RCP mask.
pub fn os_get_int_mask(ctx: &mut RsContext, _mem: &mut Rdram<'_>) {
    assert_eq!(
        (ctx.os_interrupt_mask() >> 16) & 0x3f,
        u32::from(crate::active_saved_rcp_interrupt_mask().bits()),
        "typed OSThread interrupt-mask mirror diverged from executor authority"
    );
    ctx.set_r(2, ctx.os_interrupt_mask() as u64);
}

fn format_non_architectural_fault_telemetry(
    headline: String,
    destinations: &[ExecutionDestinationObservation],
    ctx: &mut RsContext,
) -> String {
    let recent_start = destinations.len().saturating_sub(16);
    // Read the Copy CP0 fields before taking `ctx`'s mutable borrow for
    // `indirect_transfer_observations()` below (needed to make its ring tail
    // contiguous).
    let cop0_status = ctx.cop0_status;
    let cop0_cause = ctx.cop0_cause;
    let cop0_epc = ctx.cop0_epc as u32;
    let cop0_badvaddr = ctx.cop0_badvaddr;
    let indirect = ctx.indirect_transfer_observations();
    let indirect_start = indirect.len().saturating_sub(8);
    let mut out = format!(
        "{headline}; current CP0 status={cop0_status:#010x} cause={cop0_cause:#010x} epc={cop0_epc:#010x} badvaddr={cop0_badvaddr:#018x}; recent entered destinations={:?}; recent indirect transfers={:?}",
        &destinations[recent_start..],
        &indirect[indirect_start..],
    );
    if spin_telemetry::spin_telemetry_enabled() {
        let snap = spin_telemetry::copy_spin_telemetry_snapshot();
        out.push_str("; spin_telemetry=");
        out.push_str(&snap.format_compact());
    }
    out
}

#[cfg(test)]
mod fault_telemetry_tests {
    use super::*;

    #[test]
    #[should_panic(expected = "stagea:impossible-target 0x83F023F4")]
    fn unbacked_target_is_a_loud_gap_even_with_dynamic_execution() {
        let fault = CpuFault {
            at: ExecutionKey::new(BankId::new(7), GuestPc::new(0x83F0_23F4)),
            kind: CpuFaultKind::UnbackedTransferTarget {
                region: fn64_cpu_runtime::UnbackedFetchRegion::NoDevice,
            },
        };
        #[cfg(feature = "dynamic-mapped-runtime")]
        assert!(!dynamic_fallback_eligible(fault));
        super::super::enter_guest_exception(fault, &mut RsContext::new(), &Rdram::new(&mut []));
    }

    #[test]
    #[should_panic(expected = "stagea:guarded-unmapped-exit 0x80401200")]
    fn guarded_unmapped_target_is_a_loud_gap_even_with_dynamic_execution() {
        let fault = CpuFault {
            at: ExecutionKey::new(BankId::new(7), GuestPc::new(0x8040_1200)),
            kind: CpuFaultKind::GuardedUnmappedTransfer {
                transfer_pc: GuestPc::new(0x8000_2010),
                link_register: Some(31),
                delay_slot_executed: true,
            },
        };
        #[cfg(feature = "dynamic-mapped-runtime")]
        assert!(!dynamic_fallback_eligible(fault));
        super::super::enter_guest_exception(fault, &mut RsContext::new(), &Rdram::new(&mut []));
    }

    #[test]
    fn non_architectural_fault_telemetry_preserves_cop0_destinations_indirect_and_spin() {
        spin_telemetry::reset_for_session();
        let mut ctx = RsContext::default();
        ctx.cop0_status = 0x2400_FF01;
        ctx.cop0_cause = 0x0000_0010;
        ctx.cop0_epc = 0x8004_1234;
        ctx.cop0_badvaddr = 0xFFFF_FFFF_8404_0000;

        let msg_no_spin = format_non_architectural_fault_telemetry(
            "unified catalog stopped on non-architectural guest fault after 42 instructions: sample"
                .to_string(),
            &[],
            &mut ctx,
        );
        assert!(msg_no_spin.contains("current CP0 status=0x2400ff01"), "{msg_no_spin}");
        assert!(msg_no_spin.contains("cause=0x00000010"), "{msg_no_spin}");
        assert!(msg_no_spin.contains("epc=0x80041234"), "{msg_no_spin}");
        assert!(msg_no_spin.contains("badvaddr=0xffffffff84040000"), "{msg_no_spin}");
        assert!(msg_no_spin.contains("recent entered destinations=[]"), "{msg_no_spin}");
        assert!(msg_no_spin.contains("recent indirect transfers=[]"), "{msg_no_spin}");
        assert!(!msg_no_spin.contains("spin_telemetry="), "{msg_no_spin}");

        spin_telemetry::set_spin_telemetry_enabled(true);
        spin_telemetry::record_pc_turn(0x8004_1230, 16, true);
        spin_telemetry::record_mmio_read(0xA404_0010, Some(0x1));
        let msg_with_spin = format_non_architectural_fault_telemetry(
            "canonical catalog stopped on non-architectural guest fault: sample".to_string(),
            &[],
            &mut ctx,
        );
        assert!(msg_with_spin.contains("spin_telemetry="), "{msg_with_spin}");
        assert!(msg_with_spin.contains("0x80041230:dyn:1x(16i)"), "{msg_with_spin}");
        assert!(msg_with_spin.contains("SP_STATUS_REG(0xa4040010):1x=0x1"), "{msg_with_spin}");
        spin_telemetry::reset_for_session();
    }
}

#[cfg(test)]
mod shared_tlb_tests {
    use super::*;

    fn entry(entry_hi: u64) -> fn64_cpu_runtime::TlbEntryRaw {
        fn64_cpu_runtime::TlbEntryRaw {
            page_mask: 0,
            entry_hi,
            entry_lo0: 0x207,
            entry_lo1: 0x247,
        }
    }

    #[test]
    fn a_checkpoint_is_preemptible_only_while_an_rcp_or_timer_interrupt_is_admissible() {
        use fn64_runtime::CheckpointPreemption::{Interruptible, Masked};
        let at = |status: u32| {
            let mut ctx = RsContext::new();
            ctx.cop0_status = status;
            checkpoint_preemption(&ctx)
        };
        assert_eq!(at(0x0000_ff01), Interruptible, "an OSThread's live Status");
        assert_eq!(at(0x0000_ff00), Masked, "__osDisableInt cleared IE");
        assert_eq!(at(0x0000_ff03), Masked, "EXL holds off every interrupt");
        assert_eq!(at(0x0000_ff05), Masked, "ERL holds off every interrupt");
        assert_eq!(at(0x0000_7b01), Masked, "IP2 and IP7 both masked");
        assert_eq!(at(0x0000_0401), Interruptible, "IP2 alone admits RCP");
        assert_eq!(at(0x0000_8001), Interruptible, "IP7 alone admits the timer");
    }

    #[test]
    fn a_new_thread_context_sees_the_tlb_another_thread_wrote() {
        reset_for_session();
        let mut writer = new_osthread_context(None);
        let started = load_shared_tlb(&mut writer);
        writer.tlb_entries.write(0, entry(0x0010_8000));
        publish_shared_tlb(&writer, &started);

        let mut reader = new_osthread_context(None);
        load_shared_tlb(&mut reader);
        assert_eq!(reader.tlb_entries[0], entry(0x0010_8000));
        reset_for_session();
    }

    #[test]
    fn a_resumed_thread_fetches_through_the_tlb_another_thread_wrote() {
        reset_for_session();
        let mapped = entry(0x0010_8000);
        let moved = fn64_cpu_runtime::TlbEntryRaw {
            entry_lo0: 0x287,
            ..mapped
        };
        let fetch = |ctx: &RsContext| {
            let translated = ctx.translate_instruction_address(0x0010_8040);
            translated.expect("the page is mapped").get()
        };
        let mut suspended = new_osthread_context(None);
        let mut other = new_osthread_context(None);

        let started = load_shared_tlb(&mut suspended);
        suspended.tlb_entries.write(0, mapped);
        assert_eq!(fetch(&suspended), 0x8040);
        publish_shared_tlb(&suspended, &started);

        let started = load_shared_tlb(&mut other);
        assert_eq!(fetch(&other), 0x8040);
        other.tlb_entries.write(0, moved);
        publish_shared_tlb(&other, &started);

        load_shared_tlb(&mut suspended);
        assert_eq!(fetch(&suspended), 0xa040);
        reset_for_session();
    }

    #[test]
    fn a_slice_that_wrote_no_tlb_entry_keeps_a_newer_shared_tlb() {
        reset_for_session();
        let mut suspended = new_osthread_context(None);
        let mut other = new_osthread_context(None);
        let first = load_shared_tlb(&mut suspended);
        publish_shared_tlb(&suspended, &first);

        // `suspended` parks inside a host shim; `other` remaps meanwhile.
        let other_started = load_shared_tlb(&mut other);
        other.tlb_entries.write(3, entry(0x0020_0000));
        publish_shared_tlb(&other, &other_started);

        // `suspended` resumes and finishes its slice without a TLB write.
        publish_shared_tlb(&suspended, &first);
        let mut fresh = new_osthread_context(None);
        load_shared_tlb(&mut fresh);
        assert_eq!(fresh.tlb_entries[3], entry(0x0020_0000));
        reset_for_session();
    }

    #[test]
    fn two_slices_that_wrote_different_entries_both_land() {
        reset_for_session();
        let mut first = new_osthread_context(None);
        let mut second = new_osthread_context(None);
        let first_started = load_shared_tlb(&mut first);
        let second_started = load_shared_tlb(&mut second);
        first.tlb_entries.write(1, entry(0x0010_0000));
        second.tlb_entries.write(2, entry(0x0030_0000));
        publish_shared_tlb(&first, &first_started);
        publish_shared_tlb(&second, &second_started);

        let mut fresh = new_osthread_context(None);
        load_shared_tlb(&mut fresh);
        assert_eq!(fresh.tlb_entries[1], entry(0x0010_0000));
        assert_eq!(fresh.tlb_entries[2], entry(0x0030_0000));
        reset_for_session();
    }
}
