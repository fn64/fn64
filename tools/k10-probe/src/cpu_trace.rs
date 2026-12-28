//! The `--cpu-trace` columns: the CPU state where a trace row is written.
//!
//! No guest runs there, so each guest thread's CPU still holds what it published
//! at its last checkpoint. The runtime publishes that on every checkpoint,
//! whether or not anyone reads it, so the columns cannot change the run. The
//! registers are the ones a save state stores (`RecompContextEvidenceSnapshotV1`).
//!
//! The runner overwrites Count, Compare and the RCP and timer bits of Cause when
//! the thread resumes. Until then it holds the values of its last sample, which
//! depend on where its slices ended. The columns leave those copies out and take
//! the live values from their owners instead ([`Pending`]).
//!
//! Only GuestKernel sessions qualify. Under HostKernel a thread can stop inside a
//! host call, where its registers are not published.
//!
//! Left out, because they describe the program that ran rather than the
//! machine, and so differ between a dynamic and a generated build of one ROM:
//! - The bank of every execution key. Each build numbers its own banks. The PC
//!   of the key is kept.
//! - The kind of exit a slice stopped with, where the thread simply goes on at
//!   that PC. It says how the dispatcher finds the next block. An exception that
//!   is still to be taken, an access that stops the host, and the end of the
//!   thread are kept.
//! - What a fault about a bank or about generated code says, except for its PC
//!   and that it stops the host.
//! - The continuation a generated build prepared before it yielded. It is a
//!   bank-qualified copy of the PC.
//! - The length of the last slice. The running instruction total is kept.

use fn64_abi::recompiled::{CanonicalThreadCheckpointEvidenceV1, CanonicalThreadPublicationV1};
use fn64_boot_harness::field_replay::fnv1a_64;
use fn64_cpu_runtime::{
    BlockExit, CpuFault, CpuFaultKind, CpuInterruptLine, RecompContextEvidenceSnapshotV1,
    TlbEntryRaw,
};
use fn64_runtime::{
    state_codec::{encode_state, StateCodec},
    DeviceSnapshot, ExecutorControlEvidenceSnapshot, ThreadId,
};

/// The clock and interrupt lines the next guest instruction will see.
#[derive(Clone, Copy, Default)]
pub struct Pending {
    count: u32,
    /// CPU cycles into the current Count tick.
    count_phase: u8,
    compare: u32,
    timer: bool,
    mi_pending: u32,
    mi_mask: u32,
}

impl Pending {
    pub fn read() -> Self {
        Self::of(
            &fn64_abi::executor_control_evidence_snapshot(),
            &fn64_abi::device_snapshot(),
        )
    }

    fn of(executor: &ExecutorControlEvidenceSnapshot, device: &DeviceSnapshot) -> Self {
        Self {
            count: executor.cp0_count,
            count_phase: executor.cp0_count_phase,
            compare: executor.cp0_compare,
            timer: executor.cp0_timer_pending,
            mi_pending: device.mi_pending,
            mi_mask: device.mi_mask,
        }
    }

    fn encode(self) -> Vec<u8> {
        let Self {
            count,
            count_phase,
            compare,
            timer,
            mi_pending,
            mi_mask,
        } = self;
        encode_state(&(
            (count, count_phase),
            (compare, timer),
            (mi_pending, mi_mask),
        ))
    }
}

/// One FNV-1a digest per column, over canonical little-endian bytes.
#[derive(Default)]
struct Columns {
    /// Thread, publication kind, how and where it goes on, and instructions run
    /// so far.
    flow: Vec<u8>,
    /// GPRs, HI, LO and LLbit.
    gpr: Vec<u8>,
    /// Physical FPRs, FCSR and the FPU condition.
    fpu: Vec<u8>,
    /// Status, Cause, EPC, ErrorEPC, BadVAddr, Context and XContext, and an
    /// exception or a host stop that comes when it resumes.
    exc: Vec<u8>,
    /// Every other COP0 register, the TLB and the OS interrupt mask.
    sys: Vec<u8>,
    /// The phase CP0 Random is read from.
    random: Vec<u8>,
}

impl Columns {
    fn thread(&mut self, publication: &CanonicalThreadPublicationV1) {
        use CanonicalThreadPublicationV1 as Publication;
        match publication {
            Publication::Exact(CanonicalThreadCheckpointEvidenceV1 {
                thread,
                cpu,
                charged_instructions: _,
                canonical_charged_instructions_at_publication: total,
                pending_exit,
                prepared_continuation: _,
            }) => {
                self.flow(0, *thread, Next::after(pending_exit), Some(*total));
                self.cpu(cpu);
                self.fault(match pending_exit {
                    BlockExit::Fault(fault) | BlockExit::ExecutableWriteFault(fault) => Some(fault),
                    _ => None,
                });
            }
            Publication::OpaqueHostInFlight { thread, .. } => panic!(
                "--cpu-trace: thread {thread} is inside a host call, so its registers are unknown"
            ),
            Publication::ParkedFaultOpaque {
                thread,
                post_exception_cpu,
                fault,
                canonical_charged_instructions_at_publication: total,
            } => {
                self.flow(1, *thread, Next::At([fault.at.pc.get(), 0]), Some(*total));
                self.cpu(post_exception_cpu);
                self.fault(Some(fault));
            }
            Publication::Returned { thread, cpu } => {
                self.flow(2, *thread, Next::End, None);
                self.cpu(cpu);
                self.fault(None);
            }
        }
    }

    fn flow(&mut self, kind: u8, thread: ThreadId, next: Next, instructions: Option<u64>) {
        let pcs = match next {
            Next::At(pcs) => Some(pcs),
            Next::End => None,
        };
        (kind, thread).encode(&mut self.flow);
        (pcs, instructions).encode(&mut self.flow);
    }

    /// The runner publishes a fault before it enters the exception, so Cause and
    /// EPC do not show it yet.
    fn fault(&mut self, fault: Option<&CpuFault>) {
        let out = &mut self.exc;
        match fault.map(|fault| fault.kind) {
            Some(CpuFaultKind::Exception {
                exception,
                epc,
                branch_delay,
                instruction_code,
                bad_vaddr,
                coprocessor,
            }) => {
                // The variant, not its Cause code: a refill and an invalid entry
                // share the code and not the vector.
                (1u8, exception as u8, branch_delay).encode(out);
                (epc.get(), instruction_code).encode(out);
                (bad_vaddr, coprocessor).encode(out);
            }
            Some(CpuFaultKind::MemoryFault { addr }) => (2u8, addr).encode(out),
            Some(CpuFaultKind::UnsupportedInstruction { word }) => (3u8, word).encode(out),
            Some(CpuFaultKind::UnbackedTransferTarget { region }) => {
                (4u8, region as u8).encode(out);
            }
            // The runner recovers from these before it publishes, or stops the
            // host. Which one it was depends on the build.
            Some(
                CpuFaultKind::UnalignedPc
                | CpuFaultKind::UnknownBank
                | CpuFaultKind::UnmappedPc { .. }
                | CpuFaultKind::AmbiguousPc { .. }
                | CpuFaultKind::UnmappedPhysicalInstruction { .. }
                | CpuFaultKind::StaleInstructionIdentity { .. }
                | CpuFaultKind::MissingAotEntry,
            ) => 5u8.encode(out),
            Some(CpuFaultKind::GuardedUnmappedTransfer {
                transfer_pc,
                link_register,
                delay_slot_executed,
            }) => {
                (6u8, transfer_pc.get()).encode(out);
                (link_register, delay_slot_executed).encode(out);
            }
            // The runner activates the generation and goes on at the PC.
            None | Some(CpuFaultKind::NoActiveGeneration) => 0u8.encode(out),
        }
    }

    // No `..`: a new register does not compile until it has a column.
    fn cpu(&mut self, cpu: &RecompContextEvidenceSnapshotV1) {
        let RecompContextEvidenceSnapshotV1 {
            gprs,
            hi,
            lo,
            physical_fgrs,
            fpu_cond,
            fcsr,
            ll_bit,
            // Copies from the last interrupt sample. `Pending` has the live ones.
            cop0_count: _,
            cop0_compare: _,
            cop0_count_write,
            cop0_compare_write,
            cop0_cond,
            cop0_status,
            cop0_cause,
            cop0_epc,
            cop0_error_epc,
            cop0_badvaddr,
            cop0_context,
            cop0_xcontext,
            cop0_index,
            tlb_entries,
            cop0_entry_lo0,
            cop0_entry_lo1,
            cop0_page_mask,
            cop0_wired,
            cop0_entry_hi,
            cop0_random_phase,
            cop0_watch_lo,
            cop0_watch_hi,
            cop0_config,
            cop0_tag_lo,
            cop0_ll_addr,
            cop0_perr,
            cop0_write_latch,
            cop2_latch,
            wide_pc,
            os_interrupt_mask,
            thread_return_pc,
        } = *cpu;
        (gprs, hi, lo).encode(&mut self.gpr);
        ll_bit.encode(&mut self.gpr);

        (physical_fgrs, fcsr, fpu_cond).encode(&mut self.fpu);

        let sampled = CpuInterruptLine::RCP.cause_bit() | CpuInterruptLine::TIMER.cause_bit();
        (cop0_status, cop0_cause & !sampled).encode(&mut self.exc);
        (cop0_epc, cop0_error_epc).encode(&mut self.exc);
        (cop0_badvaddr, cop0_context, cop0_xcontext).encode(&mut self.exc);

        (cop0_count_write, cop0_compare_write).encode(&mut self.sys);
        (cop0_cond, cop0_index, cop0_wired).encode(&mut self.sys);
        (cop0_entry_lo0, cop0_entry_lo1).encode(&mut self.sys);
        (cop0_page_mask, cop0_entry_hi).encode(&mut self.sys);
        (cop0_watch_lo, cop0_watch_hi).encode(&mut self.sys);
        (cop0_config, cop0_tag_lo).encode(&mut self.sys);
        (cop0_ll_addr, cop0_perr, cop0_write_latch).encode(&mut self.sys);
        (cop2_latch, wide_pc).encode(&mut self.sys);
        (os_interrupt_mask, thread_return_pc).encode(&mut self.sys);
        for TlbEntryRaw {
            page_mask,
            entry_hi,
            entry_lo0,
            entry_lo1,
        } in tlb_entries
        {
            (page_mask, entry_hi).encode(&mut self.sys);
            (entry_lo0, entry_lo1).encode(&mut self.sys);
        }

        cop0_random_phase.encode(&mut self.random);
    }
}

/// How a parked thread goes on.
enum Next {
    /// At the first PC. A call returns to the second.
    At([u32; 2]),
    /// It does not: the thread entry returned.
    End,
}

impl Next {
    fn after(exit: &BlockExit) -> Self {
        Self::At(match *exit {
            BlockExit::Transfer(at)
            | BlockExit::ExecutableWrite { resume: at, .. }
            | BlockExit::ImageChanged { at, .. }
            | BlockExit::Checkpoint(at)
            | BlockExit::Yield(at) => [at.pc.get(), 0],
            BlockExit::ResolveTransfer { target_pc, .. } => [target_pc.get(), 0],
            // The CPU state has the address.
            BlockExit::WideTransfer { .. } => [0, 0],
            BlockExit::ResolveCall {
                target_pc, resume, ..
            }
            | BlockExit::ExecutableWriteResolveCall {
                target_pc, resume, ..
            } => [target_pc.get(), resume.pc.get()],
            BlockExit::HostCall { vram, resume } => [vram.get(), resume.pc.get()],
            BlockExit::ExecutableWriteFault(fault) | BlockExit::Fault(fault) => {
                [fault.at.pc.get(), 0]
            }
            BlockExit::ThreadReturn => return Self::End,
        })
    }
}

/// The columns, each with a leading space, for the end of a trace row.
pub fn columns(
    threads: &[CanonicalThreadPublicationV1],
    icache_tags: &[u32],
    pending: Pending,
) -> String {
    assert!(
        !threads.is_empty(),
        "--cpu-trace: no guest thread has published a checkpoint"
    );
    let mut columns = Columns::default();
    threads.iter().for_each(|thread| columns.thread(thread));
    let icache = encode_state(&icache_tags.to_vec());
    let Columns {
        flow,
        gpr,
        fpu,
        exc,
        sys,
        random,
    } = columns;
    [
        ("flow", flow),
        ("gpr", gpr),
        ("fpu", fpu),
        ("exc", exc),
        ("sys", sys),
        ("random", random),
        ("irq", pending.encode()),
        ("icache", icache),
    ]
    .iter()
    .map(|(name, bytes)| format!(" cpu_{name}={:016x}", fnv1a_64(bytes)))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_cpu_runtime::{BankId, ExecutionKey, GuestPc, RecompContext};
    use std::collections::BTreeSet;
    use std::process::Command;

    fn thread(cpu: RecompContextEvidenceSnapshotV1) -> CanonicalThreadPublicationV1 {
        CanonicalThreadPublicationV1::Exact(CanonicalThreadCheckpointEvidenceV1 {
            thread: 1,
            cpu,
            charged_instructions: 64,
            canonical_charged_instructions_at_publication: 4096,
            pending_exit: BlockExit::Checkpoint(ExecutionKey::new(
                BankId::new(1),
                GuestPc::new(0x8000_1000),
            )),
            prepared_continuation: None,
        })
    }

    fn cpu() -> RecompContextEvidenceSnapshotV1 {
        RecompContext::new().evidence_snapshot_v1()
    }

    fn changed(row: &str) -> Vec<String> {
        let base = columns(&[thread(cpu())], &[0; 4], Pending::default());
        base.split_whitespace()
            .zip(row.split_whitespace())
            .filter(|(base, row)| base != row)
            .map(|(base, _)| base.split('=').next().unwrap().to_owned())
            .collect()
    }

    type Cpu = RecompContextEvidenceSnapshotV1;
    /// Flip the bits of a mask in one register.
    type Flip<T> = fn(&mut T, u64);

    /// Every bit of a register moves `column` alone, and each to another digest.
    fn sweep(column: &str, bits: u32, row: impl Fn(u64) -> String) {
        let mut rows = BTreeSet::new();
        for bit in 0..bits {
            let row = row(1 << bit);
            assert_eq!(changed(&row), [column], "bit {bit}");
            assert!(rows.insert(row), "{column}: bit {bit} hides behind another");
        }
    }

    #[test]
    fn every_register_bit_moves_its_own_column_and_no_other() {
        let of = |cpu: Cpu| columns(&[thread(cpu)], &[0; 4], Pending::default());
        let registers: &[(&str, u32, &[Flip<Cpu>])] = &[
            (
                "cpu_gpr",
                64,
                &[|cpu, bits| cpu.hi ^= bits, |cpu, bits| cpu.lo ^= bits],
            ),
            ("cpu_fpu", 32, &[|cpu, bits| cpu.fcsr ^= bits as u32]),
            ("cpu_exc", 32, &[|cpu, bits| cpu.cop0_status ^= bits as u32]),
            (
                "cpu_exc",
                64,
                &[
                    |cpu, bits| cpu.cop0_epc ^= bits,
                    |cpu, bits| cpu.cop0_error_epc ^= bits,
                    |cpu, bits| cpu.cop0_context ^= bits,
                    |cpu, bits| cpu.cop0_badvaddr ^= bits,
                    |cpu, bits| cpu.cop0_xcontext ^= bits,
                ],
            ),
            (
                "cpu_sys",
                32,
                &[
                    |cpu, bits| cpu.cop0_count_write = Some(bits as u32),
                    |cpu, bits| cpu.cop0_compare_write = Some(bits as u32),
                    |cpu, bits| cpu.cop0_index ^= bits as u32,
                    |cpu, bits| cpu.cop0_entry_lo0 ^= bits as u32,
                    |cpu, bits| cpu.cop0_entry_lo1 ^= bits as u32,
                    |cpu, bits| cpu.cop0_page_mask ^= bits as u32,
                    |cpu, bits| cpu.cop0_wired ^= bits as u32,
                    |cpu, bits| cpu.cop0_watch_lo ^= bits as u32,
                    |cpu, bits| cpu.cop0_watch_hi ^= bits as u32,
                    |cpu, bits| cpu.cop0_config ^= bits as u32,
                    |cpu, bits| cpu.cop0_tag_lo ^= bits as u32,
                    |cpu, bits| cpu.cop0_ll_addr ^= bits as u32,
                    |cpu, bits| cpu.cop0_perr ^= bits as u32,
                    |cpu, bits| cpu.os_interrupt_mask ^= bits as u32,
                    |cpu, bits| cpu.thread_return_pc = Some(bits as u32),
                ],
            ),
            (
                "cpu_sys",
                64,
                &[
                    |cpu, bits| cpu.cop0_entry_hi ^= bits,
                    |cpu, bits| cpu.cop0_write_latch ^= bits,
                    |cpu, bits| cpu.cop2_latch ^= bits,
                    |cpu, bits| cpu.wide_pc = Some(bits),
                ],
            ),
            (
                "cpu_random",
                32,
                &[|cpu, bits| cpu.cop0_random_phase ^= bits as u32],
            ),
        ];
        for (column, width, flips) in registers {
            for flip in *flips {
                sweep(column, *width, |bits| {
                    let mut planted = cpu();
                    flip(&mut planted, bits);
                    of(planted)
                });
            }
        }
        for index in 0..32 {
            let with = |plant: &dyn Fn(&mut Cpu)| {
                let mut planted = cpu();
                plant(&mut planted);
                of(planted)
            };
            sweep("cpu_gpr", 64, |bits| with(&|cpu| cpu.gprs[index] ^= bits));
            sweep("cpu_fpu", 64, |bits| {
                with(&|cpu| cpu.physical_fgrs[index] ^= bits)
            });
            let entry: [(u32, Flip<TlbEntryRaw>); 4] = [
                (32, |entry, bits| entry.page_mask ^= bits as u32),
                (64, |entry, bits| entry.entry_hi ^= bits),
                (32, |entry, bits| entry.entry_lo0 ^= bits as u32),
                (32, |entry, bits| entry.entry_lo1 ^= bits as u32),
            ];
            for (width, flip) in entry {
                sweep("cpu_sys", width, |bits| {
                    with(&|cpu| flip(&mut cpu.tlb_entries[index], bits))
                });
            }
            // IP2 and IP7 are copies of lines that `cpu_irq` holds live.
            let cause = changed(&with(&|cpu| cpu.cop0_cause ^= 1 << index));
            if matches!(index, 10 | 15) {
                assert!(cause.is_empty(), "Cause bit {index}");
            } else {
                assert_eq!(cause, ["cpu_exc"], "Cause bit {index}");
            }
        }
        // Flags, and options whose zero is not their absence.
        let flags: [(&str, fn(&mut Cpu)); 6] = [
            ("cpu_gpr", |cpu| cpu.ll_bit = true),
            ("cpu_fpu", |cpu| cpu.fpu_cond ^= true),
            ("cpu_sys", |cpu| cpu.cop0_cond ^= true),
            ("cpu_sys", |cpu| cpu.cop0_count_write = Some(0)),
            ("cpu_sys", |cpu| cpu.cop0_compare_write = Some(0)),
            ("cpu_sys", |cpu| cpu.thread_return_pc = Some(0)),
        ];
        for (column, plant) in flags {
            let mut planted = cpu();
            plant(&mut planted);
            assert_eq!(changed(&of(planted)), [column]);
        }
        for line in 0..4 {
            sweep("cpu_icache", 32, |bits| {
                let mut tags = [0; 4];
                tags[line] = bits as u32;
                columns(&[thread(cpu())], &tags, Pending::default())
            });
        }
        let live: [(u32, Flip<Pending>); 6] = [
            (32, |live, bits| live.count ^= bits as u32),
            (8, |live, bits| live.count_phase ^= bits as u8),
            (32, |live, bits| live.compare ^= bits as u32),
            (1, |live, _| live.timer ^= true),
            (32, |live, bits| live.mi_pending ^= bits as u32),
            (32, |live, bits| live.mi_mask ^= bits as u32),
        ];
        for (width, flip) in live {
            sweep("cpu_irq", width, |bits| {
                let mut pending = Pending::default();
                flip(&mut pending, bits);
                columns(&[thread(cpu())], &[0; 4], pending)
            });
        }
    }

    #[test]
    fn flow_follows_the_machine_and_not_the_build() {
        let with = |edit: fn(&mut CanonicalThreadCheckpointEvidenceV1)| {
            let CanonicalThreadPublicationV1::Exact(mut checkpoint) = thread(cpu()) else {
                unreachable!()
            };
            edit(&mut checkpoint);
            changed(&columns(
                &[CanonicalThreadPublicationV1::Exact(checkpoint)],
                &[0; 4],
                Pending::default(),
            ))
        };
        assert_eq!(
            with(|c| c.canonical_charged_instructions_at_publication += 1),
            ["cpu_flow"]
        );
        assert_eq!(with(|c| c.thread = 2), ["cpu_flow"]);
        assert_eq!(
            with(|c| {
                c.pending_exit = BlockExit::Checkpoint(ExecutionKey::new(
                    BankId::new(1),
                    GuestPc::new(0x8000_1004),
                ))
            }),
            ["cpu_flow"]
        );
        // Another bank, exit kind and slice length: the same machine state.
        assert!(with(|c| {
            c.pending_exit =
                BlockExit::Yield(ExecutionKey::new(BankId::new(2), GuestPc::new(0x8000_1000)));
            c.charged_instructions = 2;
        })
        .is_empty());
    }

    fn stopped_with(pending_exit: BlockExit) -> String {
        let CanonicalThreadPublicationV1::Exact(checkpoint) = thread(cpu()) else {
            unreachable!()
        };
        let checkpoint = CanonicalThreadCheckpointEvidenceV1 {
            pending_exit,
            ..checkpoint
        };
        columns(
            &[CanonicalThreadPublicationV1::Exact(checkpoint)],
            &[0; 4],
            Pending::default(),
        )
    }

    /// The checkpoint is published before the exception is entered.
    #[test]
    fn a_pending_exception_shows_before_it_is_taken() {
        use fn64_cpu_runtime::CpuException::*;
        let at = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
        let exception = |exception, epc, branch_delay, bad_vaddr, coprocessor| CpuFault {
            at,
            kind: CpuFaultKind::Exception {
                exception,
                epc: GuestPc::new(epc),
                branch_delay,
                instruction_code: 0,
                bad_vaddr,
                coprocessor,
            },
        };
        let faults = [
            exception(Syscall, 0x8000_1000, false, None, None),
            exception(Breakpoint, 0x8000_1000, false, None, None),
            exception(Syscall, 0x8000_0ffc, false, None, None),
            exception(Syscall, 0x8000_1000, true, None, None),
            exception(CoprocessorUnusable, 0x8000_1000, false, None, Some(1)),
            exception(CoprocessorUnusable, 0x8000_1000, false, None, Some(2)),
            // One Cause code, three vectors.
            exception(TlbRefillLoad, 0x8000_1000, false, Some(0), None),
            exception(XTlbRefillLoad, 0x8000_1000, false, Some(0), None),
            exception(TlbInvalidLoad, 0x8000_1000, false, Some(0), None),
            exception(TlbInvalidLoad, 0x8000_1000, false, Some(8), None),
            CpuFault {
                at,
                kind: CpuFaultKind::MemoryFault { addr: 0 },
            },
            CpuFault {
                at,
                kind: CpuFaultKind::UnsupportedInstruction { word: 0 },
            },
        ];
        let mut rows = vec![stopped_with(BlockExit::Checkpoint(at))];
        for fault in faults {
            let row = stopped_with(BlockExit::Fault(fault));
            assert_eq!(changed(&row), ["cpu_exc"], "{fault:?}");
            assert_eq!(row, stopped_with(BlockExit::ExecutableWriteFault(fault)));
            rows.push(row);
        }
        let distinct: BTreeSet<_> = rows.iter().collect();
        assert_eq!(distinct.len(), rows.len());
    }

    #[test]
    fn every_bit_of_a_pending_fault_shows() {
        let at = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
        let kinds: [(u32, fn(u64) -> CpuFaultKind); 6] = [
            (32, |bits| syscall(bits as u32, 0, None, None)),
            (32, |bits| syscall(0, bits as u32, None, None)),
            (64, |bits| syscall(0, 0, Some(bits), None)),
            (8, |bits| syscall(0, 0, None, Some(bits as u8))),
            (64, |addr| CpuFaultKind::MemoryFault { addr }),
            (32, |bits| CpuFaultKind::UnsupportedInstruction {
                word: bits as u32,
            }),
        ];
        for (width, kind) in kinds {
            sweep("cpu_exc", width, |bits| {
                let kind = kind(bits);
                stopped_with(BlockExit::Fault(CpuFault { at, kind }))
            });
        }
    }

    fn syscall(
        epc: u32,
        instruction_code: u32,
        bad_vaddr: Option<u64>,
        coprocessor: Option<u8>,
    ) -> CpuFaultKind {
        CpuFaultKind::Exception {
            exception: fn64_cpu_runtime::CpuException::Syscall,
            epc: GuestPc::new(epc),
            branch_delay: false,
            instruction_code,
            bad_vaddr,
            coprocessor,
        }
    }

    /// The runner publishes these too, and stops when the thread resumes.
    #[test]
    fn a_pending_host_stop_is_not_a_checkpoint_at_the_same_pc() {
        use fn64_cpu_runtime::UnbackedFetchRegion::*;
        let at = ExecutionKey::new(BankId::new(1), GuestPc::new(0x83f0_23f4));
        let checkpoint = stopped_with(BlockExit::Checkpoint(at));
        let fault = |kind| {
            let fault = CpuFault { at, kind };
            let row = stopped_with(BlockExit::Fault(fault));
            assert_eq!(row, stopped_with(BlockExit::ExecutableWriteFault(fault)));
            row
        };
        let nowhere = fault(CpuFaultKind::UnbackedTransferTarget { region: NoDevice });
        let absent = fault(CpuFaultKind::UnbackedTransferTarget {
            region: AbsentDevice,
        });
        let bank = fault(CpuFaultKind::MissingAotEntry);
        assert_eq!(
            BTreeSet::from([&checkpoint, &nowhere, &absent, &bank]).len(),
            4
        );
        // The reason names the build. The stop does not.
        let other_reasons = [
            CpuFaultKind::UnalignedPc,
            CpuFaultKind::UnknownBank,
            CpuFaultKind::UnmappedPc {
                bank_start: 0,
                bank_end: 4,
            },
            CpuFaultKind::AmbiguousPc {
                first_candidate: BankId::new(1),
                second_candidate: BankId::new(2),
                candidate_count: 2,
            },
            CpuFaultKind::UnmappedPhysicalInstruction {
                physical_address: 0,
            },
        ];
        for kind in other_reasons {
            assert_eq!(fault(kind), bank, "{kind:?}");
        }
        // The runner recovers from this one after it published it.
        assert_eq!(fault(CpuFaultKind::NoActiveGeneration), checkpoint);
    }

    #[test]
    fn guarded_unmapped_transfer_encodes_distinctly_under_tag_6() {
        use fn64_cpu_runtime::UnbackedFetchRegion::NoDevice;

        let at = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
        let guarded = |transfer_pc, link_register, delay_slot_executed| CpuFault {
            at,
            kind: CpuFaultKind::GuardedUnmappedTransfer {
                transfer_pc: GuestPc::new(transfer_pc),
                link_register,
                delay_slot_executed,
            },
        };

        let sample = guarded(0x8000_2010, Some(31), true);
        let mut raw = Columns::default();
        raw.fault(Some(&sample));
        assert_eq!(raw.exc.first().copied(), Some(6u8));
        assert_eq!(
            raw.exc,
            encode_state(&((6u8, 0x8000_2010u32), (Some(31u8), true)))
        );

        let row = |fault| {
            let row = stopped_with(BlockExit::Fault(fault));
            assert_eq!(changed(&row), ["cpu_exc"], "{fault:?}");
            assert_eq!(row, stopped_with(BlockExit::ExecutableWriteFault(fault)));
            row
        };

        let mut rows = vec![
            stopped_with(BlockExit::Checkpoint(at)),
            row(CpuFault {
                at,
                kind: syscall(0x8000_1000, 0, None, None),
            }),
            row(CpuFault {
                at,
                kind: CpuFaultKind::MemoryFault { addr: 0 },
            }),
            row(CpuFault {
                at,
                kind: CpuFaultKind::UnsupportedInstruction { word: 0 },
            }),
            row(CpuFault {
                at,
                kind: CpuFaultKind::UnbackedTransferTarget { region: NoDevice },
            }),
            row(CpuFault {
                at,
                kind: CpuFaultKind::MissingAotEntry,
            }),
            row(guarded(0x8000_2010, None, false)),
            row(guarded(0x8000_2010, None, true)),
            row(guarded(0x8000_2010, Some(0), false)),
            row(guarded(0x8000_2010, Some(31), false)),
            row(guarded(0x8000_2010, Some(31), true)),
            row(guarded(0x8000_2014, Some(31), true)),
        ];
        let distinct: BTreeSet<_> = rows.drain(..).collect();
        assert_eq!(distinct.len(), 12);

        sweep("cpu_exc", 32, |bits| {
            stopped_with(BlockExit::Fault(guarded(bits as u32, None, false)))
        });
        sweep("cpu_exc", 8, |bits| {
            stopped_with(BlockExit::Fault(guarded(
                0x8000_2010,
                Some(bits as u8),
                false,
            )))
        });
    }

    #[test]
    fn the_end_of_a_thread_is_not_a_jump_to_zero() {
        let zero = ExecutionKey::new(BankId::new(1), GuestPc::new(0));
        assert_ne!(
            stopped_with(BlockExit::ThreadReturn),
            stopped_with(BlockExit::Checkpoint(zero))
        );
    }

    /// Two ways to cut the same 64 instructions into slices. The runner samples
    /// Count, Compare and the interrupt lines at the start of each.
    #[test]
    fn where_the_last_slice_started_does_not_show() {
        let run = |slices: &[(u32, u32, u32)]| {
            let mut ctx = RecompContext::new();
            for &(length, count, sampled_lines) in slices {
                ctx.synchronize_cop0_timing(count, 0, count / 2);
                ctx.cop0_cause = ctx.cop0_cause & !0x8400 | sampled_lines;
                ctx.advance_cop0_random(length);
            }
            let live = Pending {
                count: 132,
                ..Pending::default()
            };
            columns(&[thread(ctx.evidence_snapshot_v1())], &[0; 4], live)
        };
        let whole = run(&[(64, 100, 0)]);
        assert_eq!(whole, run(&[(32, 100, 0), (32, 116, 0)]));
        assert_eq!(whole, run(&[(32, 100, 0), (32, 116, 0x0400)]), "IP2");
        assert_eq!(whole, run(&[(32, 100, 0), (32, 116, 0x8000)]), "IP7");
    }

    #[test]
    fn the_live_clock_and_interrupt_lines_are_read_from_their_owners() {
        let before = Pending::read();
        fn64_abi::advance_virtual_time(fn64_abi::sim_time() + 7);
        let after = Pending::read();
        assert_eq!(after.count.wrapping_sub(before.count), 3);
        assert_ne!(after.count_phase, before.count_phase);

        let mut executor = fn64_abi::executor_control_evidence_snapshot();
        let mut device = fn64_abi::device_snapshot();
        (executor.cp0_compare, executor.cp0_timer_pending) = (5, true);
        (device.mi_pending, device.mi_mask) = (6, 7);
        let Pending {
            count,
            count_phase,
            compare,
            timer,
            mi_pending,
            mi_mask,
        } = Pending::of(&executor, &device);
        assert_eq!((count, count_phase), (after.count, after.count_phase));
        assert_eq!((compare, timer, mi_pending, mi_mask), (5, true, 6, 7));
    }

    #[test]
    #[should_panic(expected = "thread 3 is inside a host call")]
    fn a_thread_without_registers_is_refused() {
        let opaque = CanonicalThreadPublicationV1::OpaqueHostInFlight {
            thread: 3,
            target: GuestPc::new(0x8000_1000),
            resume: ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1008)),
        };
        columns(&[thread(cpu()), opaque], &[0; 4], Pending::default());
    }

    /// The comparison script names the field and the column of a planted change.
    #[test]
    fn the_comparison_reports_the_planted_field() {
        const FIELDS: usize = 6;
        const PLANTED: usize = 4;
        let row = |field: usize, cpu| {
            format!(
                "pump={field} field={field} vi={field} sim=0 pi=0 si=0 ai=0 sp=0 gfx=0 aud=0 \
                 presents=0 present_hash={0:016x} rdram={0:016x}{1}\n",
                0,
                columns(&[thread(cpu)], &[0; 4], Pending::default())
            )
        };
        let folder = std::env::temp_dir().join(format!("fn64-cpu-trace-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/compare-aot-fields.py"
        );
        let first = |plant: fn(&mut Cpu)| {
            let trace = |name: &str, plant: fn(&mut Cpu)| {
                let rows: String = (1..=FIELDS)
                    .map(|field| {
                        let mut cpu = cpu();
                        if field == PLANTED {
                            plant(&mut cpu);
                        }
                        row(field, cpu)
                    })
                    .collect();
                let path = folder.join(name);
                std::fs::write(&path, rows).unwrap();
                path
            };
            let output = Command::new("python3")
                .arg("-c")
                .arg(
                    "import importlib.util as u, pathlib, sys\n\
                     s = u.spec_from_file_location('f', sys.argv[1]); f = u.module_from_spec(s); s.loader.exec_module(f)\n\
                     keys = f.TRACE_KEYS + f.CPU_KEYS\n\
                     a, b = (list(f.trace_rows(pathlib.Path(p), keys)) for p in sys.argv[2:])\n\
                     d = f.first_difference(a, b, keys)\n\
                     print(d and (d['pump'], *d['dynamic_vs_aot']))",
                )
                .arg(script)
                .args([trace("base", |_| {}), trace("planted", plant)])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        assert_eq!(first(|_| {}), "None");
        assert_eq!(first(|cpu| cpu.cop0_epc ^= 4), "(4, 'cpu_exc')");
        assert_eq!(first(|cpu| cpu.cop0_cause ^= 1 << 8), "(4, 'cpu_exc')");
        assert_eq!(first(|cpu| cpu.cop0_status ^= 2), "(4, 'cpu_exc')");
        assert_eq!(first(|cpu| cpu.gprs[8] ^= 1), "(4, 'cpu_gpr')");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
