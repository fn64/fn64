//! The `--cpu-trace` columns: the CPU state where a trace row is written.
//!
//! No guest runs there, so each guest thread's CPU still holds what it published
//! at its last checkpoint. The runtime publishes that on every checkpoint,
//! whether or not anyone reads it, so the columns cannot change the run. The
//! registers are the ones a save state stores (`RecompContextEvidenceSnapshotV1`).
//!
//! Interrupts that arrived after the checkpoint reach Cause only when the thread
//! resumes. [`Pending`] reads them from their owners, with the live Count.
//!
//! Left out, because they describe the program that ran rather than the
//! machine, and so differ between a dynamic and a generated build of one ROM:
//! - The bank of every execution key. Each build numbers its own banks. The PC
//!   of the key is kept.
//! - The kind of exit a slice stopped with. It says how the dispatcher finds
//!   the next block. The kind of publication is kept.
//! - The continuation a generated build prepared before it yielded. It is a
//!   bank-qualified copy of the PC.
//! - The length of the last slice. The running instruction total is kept.
//! - The kind of a parked fault, which can name a bank. Its PC is kept.

use fn64_abi::recompiled::{CanonicalThreadCheckpointEvidenceV1, CanonicalThreadPublicationV1};
use fn64_boot_harness::field_replay::fnv1a_64;
use fn64_cpu_runtime::{BlockExit, RecompContextEvidenceSnapshotV1, TlbEntryRaw};
use fn64_runtime::{
    state_codec::{encode_state, StateCodec},
    ThreadId,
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
        let executor = fn64_abi::executor_control_evidence_snapshot();
        let device = fn64_abi::device_snapshot();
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
    /// Thread, publication kind, resume PC, and instructions run so far.
    flow: Vec<u8>,
    /// GPRs, HI, LO and the LL reservation.
    gpr: Vec<u8>,
    /// Physical FPRs, FCSR and the FPU condition.
    fpu: Vec<u8>,
    /// Status, Cause, EPC, ErrorEPC, BadVAddr, Context and XContext.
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
                self.flow(0, *thread, exit_pcs(pending_exit), Some(*total));
                self.cpu(cpu);
            }
            Publication::OpaqueHostInFlight {
                thread,
                target,
                resume,
            } => self.flow(1, *thread, [target.get(), resume.pc.get()], None),
            Publication::ParkedFaultOpaque {
                thread,
                post_exception_cpu,
                fault,
                canonical_charged_instructions_at_publication: total,
            } => {
                self.flow(2, *thread, [fault.at.pc.get(), 0], Some(*total));
                self.cpu(post_exception_cpu);
            }
            Publication::Returned { thread, cpu } => {
                self.flow(3, *thread, [0, 0], None);
                self.cpu(cpu);
            }
        }
    }

    fn flow(&mut self, kind: u8, thread: ThreadId, pcs: [u32; 2], instructions: Option<u64>) {
        (kind, thread).encode(&mut self.flow);
        (pcs, instructions).encode(&mut self.flow);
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
            ll_reservation,
            cop0_count,
            cop0_compare,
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
            os_interrupt_mask,
            thread_return_pc,
        } = *cpu;
        (gprs, hi, lo).encode(&mut self.gpr);
        ll_reservation.encode(&mut self.gpr);

        (physical_fgrs, fcsr, fpu_cond).encode(&mut self.fpu);

        (cop0_status, cop0_cause).encode(&mut self.exc);
        (cop0_epc, cop0_error_epc).encode(&mut self.exc);
        (cop0_badvaddr, cop0_context, cop0_xcontext).encode(&mut self.exc);

        (cop0_count, cop0_compare).encode(&mut self.sys);
        (cop0_count_write, cop0_compare_write).encode(&mut self.sys);
        (cop0_cond, cop0_index, cop0_wired).encode(&mut self.sys);
        (cop0_entry_lo0, cop0_entry_lo1).encode(&mut self.sys);
        (cop0_page_mask, cop0_entry_hi).encode(&mut self.sys);
        (cop0_watch_lo, cop0_watch_hi).encode(&mut self.sys);
        (cop0_config, cop0_tag_lo).encode(&mut self.sys);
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

/// Where the slice that ended in `exit` goes on, and where a call returns to.
fn exit_pcs(exit: &BlockExit) -> [u32; 2] {
    match *exit {
        BlockExit::Transfer(at)
        | BlockExit::ExecutableWrite { resume: at, .. }
        | BlockExit::ImageChanged { at, .. }
        | BlockExit::Checkpoint(at)
        | BlockExit::Yield(at) => [at.pc.get(), 0],
        BlockExit::ResolveTransfer { target_pc, .. } => [target_pc.get(), 0],
        BlockExit::ResolveCall {
            target_pc, resume, ..
        }
        | BlockExit::ExecutableWriteResolveCall {
            target_pc, resume, ..
        } => [target_pc.get(), resume.pc.get()],
        BlockExit::HostCall { vram, resume } => [vram.get(), resume.pc.get()],
        BlockExit::ExecutableWriteFault(fault) | BlockExit::Fault(fault) => [fault.at.pc.get(), 0],
        BlockExit::ThreadReturn => [0, 0],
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

    type Plant = fn(&mut RecompContextEvidenceSnapshotV1);

    /// Flip one bit of every register in turn.
    #[test]
    fn every_register_moves_its_own_column_and_no_other() {
        let plants: &[(&str, &[Plant])] = &[
            (
                "cpu_gpr",
                &[
                    |cpu| cpu.gprs[1] ^= 1,
                    |cpu| cpu.gprs[31] ^= 1 << 63,
                    |cpu| cpu.hi ^= 1,
                    |cpu| cpu.lo ^= 1,
                    |cpu| cpu.ll_reservation = Some((0, 0)),
                ],
            ),
            (
                "cpu_fpu",
                &[
                    |cpu| cpu.physical_fgrs[0] ^= 1,
                    |cpu| cpu.physical_fgrs[31] ^= 1 << 63,
                    |cpu| cpu.fcsr ^= 1,
                    |cpu| cpu.fpu_cond ^= true,
                ],
            ),
            (
                "cpu_exc",
                &[
                    |cpu| cpu.cop0_status ^= 1,
                    |cpu| cpu.cop0_cause ^= 1,
                    |cpu| cpu.cop0_epc ^= 1,
                    |cpu| cpu.cop0_error_epc ^= 1,
                    |cpu| cpu.cop0_badvaddr ^= 1,
                    |cpu| cpu.cop0_context ^= 1,
                    |cpu| cpu.cop0_xcontext ^= 1,
                ],
            ),
            (
                "cpu_sys",
                &[
                    |cpu| cpu.cop0_count ^= 1,
                    |cpu| cpu.cop0_compare ^= 1,
                    |cpu| cpu.cop0_count_write = Some(0),
                    |cpu| cpu.cop0_compare_write = Some(0),
                    |cpu| cpu.cop0_cond ^= true,
                    |cpu| cpu.cop0_index ^= 1,
                    |cpu| cpu.tlb_entries[0].page_mask ^= 1,
                    |cpu| cpu.tlb_entries[31].entry_hi ^= 1,
                    |cpu| cpu.tlb_entries[31].entry_lo0 ^= 1,
                    |cpu| cpu.tlb_entries[31].entry_lo1 ^= 1,
                    |cpu| cpu.cop0_entry_lo0 ^= 1,
                    |cpu| cpu.cop0_entry_lo1 ^= 1,
                    |cpu| cpu.cop0_page_mask ^= 1,
                    |cpu| cpu.cop0_wired ^= 1,
                    |cpu| cpu.cop0_entry_hi ^= 1,
                    |cpu| cpu.cop0_watch_lo ^= 1,
                    |cpu| cpu.cop0_watch_hi ^= 1,
                    |cpu| cpu.cop0_config ^= 1,
                    |cpu| cpu.cop0_tag_lo ^= 1,
                    |cpu| cpu.os_interrupt_mask ^= 1,
                    |cpu| cpu.thread_return_pc = Some(0),
                ],
            ),
            ("cpu_random", &[|cpu| cpu.cop0_random_phase ^= 1]),
        ];
        for (column, plants) in plants {
            for (index, plant) in plants.iter().enumerate() {
                let mut planted = cpu();
                plant(&mut planted);
                assert_eq!(
                    changed(&columns(&[thread(planted)], &[0; 4], Pending::default())),
                    [*column],
                    "{column} plant {index}"
                );
            }
        }
        assert_eq!(
            changed(&columns(
                &[thread(cpu())],
                &[0, 0, 1, 0],
                Pending::default()
            )),
            ["cpu_icache"]
        );
        let quiet = Pending::default();
        for pending in [
            Pending { count: 1, ..quiet },
            Pending {
                count_phase: 1,
                ..quiet
            },
            Pending {
                compare: 1,
                ..quiet
            },
            Pending {
                timer: true,
                ..quiet
            },
            Pending {
                mi_pending: 1,
                ..quiet
            },
            Pending {
                mi_mask: 1,
                ..quiet
            },
        ] {
            assert_eq!(
                changed(&columns(&[thread(cpu())], &[0; 4], pending)),
                ["cpu_irq"]
            );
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
        let first = |plant: Plant| {
            let trace = |name: &str, plant: Plant| {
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
        assert_eq!(first(|cpu| cpu.cop0_cause ^= 1 << 15), "(4, 'cpu_exc')");
        assert_eq!(first(|cpu| cpu.cop0_status ^= 2), "(4, 'cpu_exc')");
        assert_eq!(first(|cpu| cpu.gprs[8] ^= 1), "(4, 'cpu_gpr')");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
