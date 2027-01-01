use super::*;
use fn64_audio::rsp::runtime::RspDpCommandSource;

pub(super) struct XbusStreamDump {
    pub(super) directory: std::path::PathBuf,
    pub(super) skip: u64,
    pub(super) rdram_index: Option<u64>,
}

pub(super) struct XbusDiagnostics {
    pub(super) stream_dump: Option<XbusStreamDump>,
    pub(super) diff_trace: bool,
}

struct SessionStreamDump {
    directory: std::path::PathBuf,
    skip: u64,
    count: u64,
    rdram_index: Option<u64>,
}

fn session_stream_dump() -> Option<&'static SessionStreamDump> {
    static CONFIG: std::sync::OnceLock<Option<SessionStreamDump>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            crate::diag_env::diag_env("FN64_RAW_DPC_STREAM_DUMP_DIR").map(|directory| {
                let parse = |name: &'static str, default: Option<u64>| {
                    crate::diag_env::diag_env(name).map_or(default, |raw| {
                        Some(
                            raw.parse::<u64>()
                                .unwrap_or_else(|_| panic!("{name} must be a u64, got {raw:?}")),
                        )
                    })
                };
                SessionStreamDump {
                    directory: directory.into(),
                    skip: parse("FN64_RAW_DPC_STREAM_DUMP_SKIP", Some(0))
                        .expect("raw-DPC dump skip has a default"),
                    count: parse("FN64_RAW_DPC_STREAM_DUMP_COUNT", Some(16))
                        .expect("raw-DPC dump count has a default"),
                    rdram_index: parse("FN64_RAW_DPC_STREAM_DUMP_RDRAM", None),
                }
            })
        })
        .as_ref()
}

pub(crate) const fn session_stream_dump_selected(index: u64, skip: u64, count: u64) -> bool {
    index >= skip && index - skip < count
}

pub(crate) fn raw_dpc_stream_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

thread_local! {
    static SESSION_DUMP_INDEX: Cell<u64> = const { Cell::new(0) };
    static TASK_INDEX: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn reset_rsp_commit_diagnostics_for_session() {
    SESSION_DUMP_INDEX.with(|cell| cell.set(0));
    TASK_INDEX.with(|cell| cell.set(0));
}

pub(super) fn maybe_dump_session_raw_dpc(
    submission: &fn64_render::OwnedRawDpcSubmission,
    words: &[u32],
    rdram: &[u8],
) {
    let Some(dump) = session_stream_dump() else {
        return;
    };
    let index = SESSION_DUMP_INDEX.with(|cell| {
        let index = cell.get();
        cell.set(index + 1);
        index
    });
    if !session_stream_dump_selected(index, dump.skip, dump.count) {
        return;
    }

    std::fs::create_dir_all(&dump.directory).unwrap_or_else(|error| {
        panic!("FN64_RAW_DPC_STREAM_DUMP_DIR {:?}: {error}", dump.directory)
    });
    let source = match submission.source() {
        fn64_render::RawDpcSource::Rdram => "rdram",
        fn64_render::RawDpcSource::XbusDmem => "xbus",
    };
    let stem = format!("raw-dpc-{index:06}-{source}");
    let stream_path = dump.directory.join(format!("{stem}.bin"));
    std::fs::write(&stream_path, raw_dpc_stream_bytes(words))
        .unwrap_or_else(|error| panic!("writing raw-DPC stream dump {stream_path:?}: {error}"));
    let metadata_path = dump.directory.join(format!("{stem}.txt"));
    let mut metadata = format!(
        "index={index}\nsource={source}\nstart={:#010x}\nend={:#010x}\nbytes={}\n",
        submission.start(),
        submission.end(),
        words.len() * 4
    );
    if submission.is_ring_wrapped() {
        metadata.push_str("ring_wrapped=true\nsegments=");
        for (idx, segment) in submission.segments().iter().enumerate() {
            if idx > 0 {
                metadata.push(',');
            }
            use std::fmt::Write;
            let _ = write!(
                metadata,
                "[{:#010x},{:#010x})",
                segment.start(),
                segment.end()
            );
        }
        metadata.push('\n');
    }
    std::fs::write(&metadata_path, metadata)
        .unwrap_or_else(|error| panic!("writing raw-DPC metadata {metadata_path:?}: {error}"));
    if dump.rdram_index == Some(index) {
        let rdram_path = dump
            .directory
            .join(format!("raw-dpc-{index:06}-rdram-image.bin"));
        std::fs::write(&rdram_path, rdram)
            .unwrap_or_else(|error| panic!("writing RDRAM dump {rdram_path:?}: {error}"));
    }
}

pub(super) fn xbus_diagnostics() -> &'static XbusDiagnostics {
    static CONFIG: std::sync::OnceLock<XbusDiagnostics> = std::sync::OnceLock::new();
    CONFIG.get_or_init(|| {
        let stream_dump = crate::diag_env::diag_env("FN64_XBUS_STREAM_DUMP_DIR").map(|directory| {
            let parse_index = |name: &'static str, default: Option<u64>| {
                crate::diag_env::diag_env(name).map_or(default, |raw| {
                    Some(
                        raw.parse::<u64>()
                            .unwrap_or_else(|_| panic!("{name} must be a u64, got {raw:?}")),
                    )
                })
            };
            XbusStreamDump {
                directory: directory.into(),
                skip: parse_index("FN64_XBUS_STREAM_DUMP_SKIP", Some(0))
                    .expect("XBUS dump skip has a default"),
                rdram_index: parse_index("FN64_XBUS_STREAM_DUMP_RDRAM", None),
            }
        });
        XbusDiagnostics {
            stream_dump,
            diff_trace: crate::diag_env::diag_env_present("FN64_XBUS_DIFF_TRACE"),
        }
    })
}

pub(super) fn rsp_trace_dpc_words_limit() -> Option<usize> {
    static LIMIT: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        crate::diag_env::diag_env("RSP_TRACE_DPC_WORDS").map(|raw| {
            raw.parse::<usize>()
                .unwrap_or_else(|_| panic!("RSP_TRACE_DPC_WORDS must be decimal, got {raw:?}"))
        })
    })
}

pub(super) fn rsp_dpc_task_census_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            crate::diag_env::diag_env("FN64_RSP_DPC_TASK_CENSUS").as_deref(),
            Some("1")
        )
    })
}

/// Report the natural transaction boundaries of one completed RSP task.
///
/// This is deliberately outside the per-run dispatch loop: the question the
/// census answers is whether physical DMEM-ring runs can share one renderer
/// lifetime ending at FullSync, so observing each run after it has already
/// become an independent transaction would lose the task-level grouping.
pub(super) fn maybe_report_rsp_dpc_task_shape(
    task_addr: Option<RdramAddr>,
    raw_submissions: usize,
    runs: &[CoalescedDpRun],
) {
    if !rsp_dpc_task_census_enabled() {
        return;
    }
    let task_index = TASK_INDEX.with(|cell| {
        let index = cell.get();
        cell.set(index.saturating_add(1));
        index
    });
    let bytes = runs
        .iter()
        .map(|run| run.words.len().saturating_mul(4))
        .sum::<usize>();
    let xbus_runs = runs.iter().filter(|run| run.xbus).count();
    let scans = runs
        .iter()
        .map(|run| {
            fn64_render::count_raw_rdp_full_sync_sites(&run.words)
                .unwrap_or_else(|error| panic!("RSP DPC task census scan rejected: {error:?}"))
        })
        .collect::<Vec<_>>();
    let full_sync_sites = scans
        .iter()
        .map(|scan| match scan {
            fn64_render::RawRdpScan::Complete(sites)
            | fn64_render::RawRdpScan::Incomplete {
                complete_prefix: sites,
                ..
            } => *sites,
        })
        .collect::<Vec<_>>();
    let incomplete_runs = scans.iter().filter(|scan| scan.is_incomplete()).count();
    let full_sync_total = full_sync_sites.iter().copied().sum::<usize>();
    let full_sync_runs = full_sync_sites.iter().filter(|sites| **sites != 0).count();
    let final_run_full_sync = full_sync_sites.last().is_some_and(|sites| *sites != 0);
    eprintln!(
        "[rsp-dpc-task-census] task={task_index} addr={task_addr:?} raw_submissions={raw_submissions} \
         runs={} xbus_runs={xbus_runs} bytes={bytes} full_sync_total={full_sync_total} \
         full_sync_runs={full_sync_runs} final_run_full_sync={final_run_full_sync} \
         incomplete_runs={incomplete_runs} \
         run_words={:?} run_full_sync_sites={full_sync_sites:?}",
        runs.len(),
        runs.iter().map(|run| run.words.len()).collect::<Vec<_>>(),
    );
}

pub(crate) fn commit_rsp_memory_state(
    dmem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
    imem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
    overlays: u64,
    execution_state: fn64_runtime::RspExecutionState,
    dp_start_written: bool,
) {
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Dmem, 0),
                dmem,
            )
            .expect("RSP DMEM commit failed");
        for _ in 0..overlays {
            memory
                .write_bytes(
                    fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                    imem,
                )
                .expect("RSP IMEM generation commit failed");
        }
        host.device_fabric
            .commit_complete_rsp_execution_state_preserving_live_dpc(execution_state)
            .unwrap_or_else(|error| panic!("RSP interpreter-state commit rejected: {error}"));
        if dp_start_written {
            host.device_fabric.abandon_stalled_dpc();
        }
    });
}

/// Restore DPC register writes that an RSP slice executed after its last
/// submitted DPC command range.
///
/// Settling the slice's submitted ranges through `DeviceFabric` updates
/// `dpc_start`/`dpc_end`/`dpc_current` and `XBUS` to match the final submitted
/// range. When the same RSP slice subsequently jumped `DP_START` (e.g., an
/// empty `DP_START = next; DP_END = next` buffer switch), lowered `DP_END`, or
/// changed `XBUS`/`FREEZE`/`FLUSH`, those trailing writes must replace the
/// settled range's pointers while preserving the fabric's live post-commit
/// status bits (`RUNNING`, transaction flags) and counters.
pub(super) fn reapply_trailing_rsp_dpc_state(
    trailing: fn64_runtime::RspExecutionState,
    dp_start_written: bool,
) {
    const TRAILING_MODE_BITS: u32 = fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA
        | fn64_runtime::DPC_STATUS_FREEZE
        | fn64_runtime::DPC_STATUS_FLUSH;
    with_host(|host| {
        let mut merged = host.device_fabric.rsp_execution_state();
        merged.dpc_start = trailing.dpc_start;
        merged.dpc_end = trailing.dpc_end;
        merged.dpc_current = trailing.dpc_current;
        merged.dpc_status =
            (merged.dpc_status & !TRAILING_MODE_BITS) | (trailing.dpc_status & TRAILING_MODE_BITS);
        host.device_fabric
            .commit_complete_rsp_execution_state_preserving_live_dpc(merged)
            // host-invariant: prior DPC batch is settled (`pending_dpc` is `None`) and `merged` preserves valid live SP/DPC fields.
            .unwrap_or_else(|error| panic!("RSP trailing DPC state commit rejected: {error}"));
        if dp_start_written {
            host.device_fabric.abandon_stalled_dpc();
        }
    });
}

/// Returns true when an RSP execution image modified any DPC register relative
/// to the fabric's live state (e.g. a raw `DP_END <= CURRENT` or `DP_STATUS`
/// write that produced zero DPC submissions).
pub(super) fn rsp_dpc_registers_differ(
    a: &fn64_runtime::RspExecutionState,
    b: &fn64_runtime::RspExecutionState,
) -> bool {
    (
        a.dpc_start,
        a.dpc_end,
        a.dpc_current,
        a.dpc_status,
        a.dpc_clock,
        a.dpc_busy,
        a.dpc_pipe_busy,
        a.dpc_tmem_busy,
    ) != (
        b.dpc_start,
        b.dpc_end,
        b.dpc_current,
        b.dpc_status,
        b.dpc_clock,
        b.dpc_busy,
        b.dpc_pipe_busy,
        b.dpc_tmem_busy,
    )
}

/// Refresh the RSP snapshot after a render join even with no new submissions.
pub(super) fn sync_post_join_dpc_transaction_status(
    registers: &mut fn64_runtime::RspExecutionState,
    live_dpc_status: u32,
) {
    fn64_runtime::device::sync_dpc_transaction_status(&mut registers.dpc_status, live_dpc_status);
}

/// One hardware command stream assembled from consecutive DPC submissions.
///
/// `start..end` is the source range the stream was fetched from, and its
/// length always equals the payload's, for both sources. Downstream capture
/// (`OwnedRawDpcSubmission::from_xbus_payload`,
/// `OwnedRawDpcSubmission::from_rdram_words`) rejects any run where it does
/// not.
pub(crate) struct CoalescedDpRun {
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) xbus: bool,
    pub(crate) words: Vec<u32>,
    pub(crate) read_epoch_boundaries: Vec<CommandReadEpochBoundary>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommandReadEpochBoundary {
    pub(crate) command_end_byte_offset: u32,
    pub(crate) read_epoch: fn64_audio::rsp::runtime::RspRdramReadEpoch,
    pub(crate) release_cycle: u64,
    pub(crate) dp_end_step: Option<fn64_audio::rsp::runtime::RspDpEndStep>,
}

pub(super) fn validate_temporal_guest_read_route(
    before_image_count: usize,
    run_count: usize,
    session_registered: bool,
    task_batch: bool,
) {
    if before_image_count == 0 {
        return;
    }
    assert!(
        session_registered,
        "RSP DPC commands with post-END RDRAM mutations require the temporal raw-DPC session; legacy final-task RDRAM capture is not authoritative"
    );
    assert!(
        run_count == 1 || task_batch,
        "a multi-run RSP task with temporal guest reads requires transactional raw-DPC task batching so every source is captured before renderer copyback"
    );
}

/// Group consecutive DPC submissions into hardware command streams.
///
/// Consecutive END extensions against a single unmoved START are one stream:
/// F3DEX xbus 2.08 extends a run 8 bytes per END write, so a 16-byte command
/// straddles two submissions and per-submission decode would trap on a
/// truncation hardware simply stalls through (`7ef65d54`).
///
/// **Adjacency governs both sources, and for the same reason.** A submission
/// continues the open run only when its `start` equals the run's current
/// `end`; anything else is a new START and therefore a new stream. XBUS was
/// briefly exempted from that test on the theory that a DMEM-sourced range
/// means something weaker than a physical one. It does not: the producer
/// (`fn64_audio::rsp::runtime`'s CP0 `DP_END` handler) derives XBUS bytes from
/// exactly `start..end` within DMEM, so an XBUS range names its bytes
/// as precisely as an RDRAM range names its words. Measured on WM2000's first
/// graphics task: 365 XBUS submissions form four address-contiguous runs over
/// a DMEM ring at `[0x0ba8, 0x0f20)`, wrapping to the ring base three times.
/// Coalescing across a wrap concatenated all 3400 bytes while `start..end`
/// still described only 752 of them, and the capture correctly refused it
/// (`XbusPayloadLength { expected: 752, actual: 3400 }`). Each of the four runs
/// decodes cleanly on its own against the RDP width table
/// (`fn64_render_ir`'s `raw_rdp_command_width`), so the ring wrap is a real
/// stream boundary and not a straddle the coalescer must bridge.
pub(crate) fn coalesce_dp_submissions(
    submissions: Vec<fn64_audio::rsp::runtime::RspDpSubmission>,
) -> Vec<CoalescedDpRun> {
    let mut runs = Vec::new();
    let mut pending = submissions.into_iter().peekable();
    while let Some(first) = pending.next() {
        let first_read_epoch = first.read_epoch();
        let first_dp_end_step = first.dp_end_step();
        let release_cycle = first.release_cycle();
        let (start, mut end, source) = first.into_parts();
        let mut read_epoch_boundaries = vec![CommandReadEpochBoundary {
            command_end_byte_offset: end
                .checked_sub(start)
                .expect("one DPC submission END precedes its START"),
            read_epoch: first_read_epoch,
            dp_end_step: first_dp_end_step,
            release_cycle,
        }];
        let (xbus, words) = match source {
            RspDpCommandSource::XbusBytes(mut stream) => {
                while pending
                    .peek()
                    .is_some_and(|submission| submission.is_xbus() && submission.start == end)
                {
                    let next = pending.next().expect("peeked XBUS submission disappeared");
                    let read_epoch = next.read_epoch();
                    let dp_end_step = next.dp_end_step();
                    let release_cycle = next.release_cycle();
                    let (_, next_end, next_source) = next.into_parts();
                    let RspDpCommandSource::XbusBytes(bytes) = next_source else {
                        unreachable!("XBUS predicate and owned command source diverged")
                    };
                    stream.extend_from_slice(&bytes);
                    end = next_end;
                    read_epoch_boundaries.push(CommandReadEpochBoundary {
                        command_end_byte_offset: end
                            .checked_sub(start)
                            .expect("coalesced XBUS END precedes its START"),
                        read_epoch,
                        dp_end_step,
                        release_cycle,
                    });
                }
                let words = stream
                    .chunks_exact(4)
                    .map(|word| u32::from_be_bytes(word.try_into().expect("four XBUS bytes")))
                    .collect::<Vec<_>>();
                (true, words)
            }
            RspDpCommandSource::RdramWords(mut words) => {
                while pending
                    .peek()
                    .is_some_and(|submission| !submission.is_xbus() && submission.start == end)
                {
                    let next = pending.next().expect("peeked RDRAM submission disappeared");
                    let read_epoch = next.read_epoch();
                    let dp_end_step = next.dp_end_step();
                    let release_cycle = next.release_cycle();
                    let (_, next_end, next_source) = next.into_parts();
                    let RspDpCommandSource::RdramWords(next_words) = next_source else {
                        unreachable!("RDRAM predicate and owned command source diverged")
                    };
                    words.extend(next_words);
                    end = next_end;
                    read_epoch_boundaries.push(CommandReadEpochBoundary {
                        command_end_byte_offset: end
                            .checked_sub(start)
                            .expect("coalesced RDRAM END precedes its START"),
                        read_epoch,
                        dp_end_step,
                        release_cycle,
                    });
                }
                (false, words)
            }
        };
        // The invariant every downstream capture depends on, checked at the
        // one site that can violate it rather than at the four that observe
        // it. A coalescing bug shows up here, naming the run, instead of as
        // a length mismatch several layers away.
        assert_eq!(
            u64::from(end).checked_sub(u64::from(start)),
            Some(words.len() as u64 * 4),
            "coalesced DPC run [{start:#010x}, {end:#010x}) (xbus={xbus}) does not describe its \
             own {} command bytes",
            words.len() * 4
        );
        runs.push(CoalescedDpRun {
            start,
            end,
            xbus,
            words,
            read_epoch_boundaries,
        });
    }
    runs
}

/// A coalesced run that ends inside a known-width RDP command.
///
/// Within one task `coalesce_dp_submissions` only splits where the RSP wrote a
/// fresh START (or switched XBUS mode), so an incomplete run is either the
/// task's last run or is followed by a run opened at a new START. Neither can
/// be dispatched with today's captures: `OwnedRawDpcSubmission` binds one
/// contiguous `start..end` to exactly its payload, so a command whose bytes
/// come from two ranges has no representation, and no RSP-to-RSP DPC carry
/// exists for a task-final tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IncompleteCoalescedRun {
    pub(crate) run_index: usize,
    pub(crate) run_count: usize,
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) xbus: bool,
    pub(crate) command_start: u32,
    pub(crate) opcode: u8,
    pub(crate) bytes_required: u32,
    pub(crate) bytes_available: u32,
    pub(crate) continuation: IncompleteRunContinuation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IncompleteRunContinuation {
    /// Only a later task's END could expose the rest.
    TaskFinal,
    /// The next run in this task opened at a fresh START or source.
    FreshStart {
        next_start: u32,
        next_xbus: bool,
        /// The next run decoded from its own START, as a new stream.
        next_alone: RunDecode,
        /// The stranded tail followed by the next run's bytes, as one stream.
        bridged: RunDecode,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunDecode {
    Whole,
    EndsInsideCommand,
    Malformed,
}

impl RunDecode {
    fn of(words: &[u32]) -> Self {
        match fn64_render::inspect_raw_rdp_structural_workload(words) {
            Ok(fn64_render::RawRdpScan::Complete(_)) => Self::Whole,
            Ok(fn64_render::RawRdpScan::Incomplete { .. }) => Self::EndsInsideCommand,
            Err(_) => Self::Malformed,
        }
    }
}

impl std::fmt::Display for IncompleteCoalescedRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "coalesced DPC run {}/{} [{:#010x}, {:#010x}) (xbus={}) ends inside RDP command \
             {:#04x} at {:#010x} ({} of {} bytes present); ",
            self.run_index + 1,
            self.run_count,
            self.start,
            self.end,
            self.xbus,
            self.opcode,
            self.command_start,
            self.bytes_available,
            self.bytes_required,
        )?;
        match self.continuation {
            IncompleteRunContinuation::TaskFinal => write!(
                f,
                "it is the task's final run and no RSP-to-RSP DPC carry exists for its tail"
            ),
            IncompleteRunContinuation::FreshStart {
                next_start,
                next_xbus,
                next_alone,
                bridged,
            } => {
                if next_xbus != self.xbus && next_start == self.end {
                    write!(
                        f,
                        "the next run switches DPC source (xbus={next_xbus}) at contiguous \
                         {next_start:#010x}; decoded alone it is {next_alone:?}, bridged after \
                         this tail it is {bridged:?}. A single-source raw-DPC capture cannot \
                         carry a command split across a source switch"
                    )
                } else if next_xbus != self.xbus {
                    write!(
                        f,
                        "the next run switches DPC source (xbus={next_xbus}) at a fresh START \
                         {next_start:#010x}; decoded alone it is {next_alone:?}, bridged after \
                         this tail it is {bridged:?}. A single-range raw-DPC capture cannot \
                         carry a command split across START and source switch"
                    )
                } else {
                    write!(
                        f,
                        "the next run opens at a fresh START {next_start:#010x} (xbus={next_xbus}); \
                         decoded alone it is {next_alone:?}, bridged after this tail it is {bridged:?}. \
                         A single-range raw-DPC capture cannot carry a command split across START"
                    )
                }
            }
        }
    }
}

/// Scan run `index` once: `None` if `index` is out of bounds, `Some(Ok(workload))`
/// when whole, `Some(Err(incomplete))` when ending inside a command. A malformed
/// opcode still panics, exactly as the structural scan always has.
pub(crate) fn scan_coalesced_run(
    runs: &[CoalescedDpRun],
    index: usize,
) -> Option<Result<fn64_render::RawRdpStructuralWorkload, IncompleteCoalescedRun>> {
    let run = runs.get(index)?;
    let (command_start, bytes_required, bytes_available) =
        match fn64_render::inspect_raw_rdp_structural_workload(&run.words)
            .unwrap_or_else(|error| panic!("task-batch structural scan: {error}"))
        {
            fn64_render::RawRdpScan::Complete(workload) => return Some(Ok(workload)),
            fn64_render::RawRdpScan::Incomplete {
                command_start,
                bytes_required,
                bytes_available,
                ..
            } => (command_start, bytes_required, bytes_available),
        };
    let tail = &run.words[command_start / size_of::<u32>()..];
    let continuation = runs
        .get(index + 1)
        .map_or(IncompleteRunContinuation::TaskFinal, |next| {
            IncompleteRunContinuation::FreshStart {
                next_start: next.start,
                next_xbus: next.xbus,
                next_alone: RunDecode::of(&next.words),
                bridged: RunDecode::of(&[tail, next.words.as_slice()].concat()),
            }
        });
    Some(Err(IncompleteCoalescedRun {
        run_index: index,
        run_count: runs.len(),
        start: run.start,
        end: run.end,
        xbus: run.xbus,
        command_start: run
            .start
            .checked_add(u32::try_from(command_start).expect("run offset fits u32"))
            .expect("incomplete command address overflow"),
        opcode: (tail[0] >> 24) as u8 & 0x3f,
        bytes_required,
        bytes_available,
        continuation,
    }))
}

/// The closed-stream contract every single-run coalesced member must meet.
#[cfg(test)]
pub(crate) fn require_complete_coalesced_run(
    runs: &[CoalescedDpRun],
    index: usize,
) -> fn64_render::RawRdpStructuralWorkload {
    scan_coalesced_run(runs, index)
        .unwrap_or_else(|| {
            panic!(
                "coalesced DPC run index {index} out of bounds for batch of {} runs",
                runs.len()
            )
        })
        .unwrap_or_else(|incomplete| panic!("{incomplete}"))
}

/// One physical contiguous `[start, end)` segment inside a [`ClosedDpStream`].
pub(crate) struct DpStreamSegment {
    pub(crate) start: u32,
    pub(crate) end: u32,
    pub(crate) words: Vec<u32>,
    pub(crate) full_sync_sites: usize,
}

/// A structurally closed raw-DPC command stream ready for renderer submission.
///
/// Either one contiguous [`CoalescedDpRun`] or two or more same-source runs
/// bridged across a fresh `DP_START` ring-buffer wrap where an earlier run
/// ended mid-command (Case A: RDRAM FIFO or XBUS DMEM ring wrap).
pub(crate) struct ClosedDpStream {
    pub(crate) source: fn64_render::RawDpcSource,
    pub(crate) segments: Vec<DpStreamSegment>,
    pub(crate) workload: fn64_render::RawRdpStructuralWorkload,
    pub(crate) read_epoch_boundaries: Vec<CommandReadEpochBoundary>,
}

impl ClosedDpStream {
    pub(crate) fn dpc_source(&self) -> fn64_runtime::DpcSubmissionSource {
        match self.source {
            fn64_render::RawDpcSource::Rdram => fn64_runtime::DpcSubmissionSource::Rdram,
            fn64_render::RawDpcSource::XbusDmem => fn64_runtime::DpcSubmissionSource::Dmem,
        }
    }

    pub(crate) fn final_segment_range(&self) -> (u32, u32) {
        let last = self
            .segments
            .last()
            .expect("ClosedDpStream always owns at least one segment");
        (last.start, last.end)
    }

    /// Number of monotonic temporal sequence slots needed by this stream: one
    /// `CMD_END` boundary per physical segment plus two (`FullSync` +
    /// `DpInterrupt`) per decoded `SYNC_FULL` site.
    pub(crate) fn temporal_span(&self) -> u64 {
        let segment_count =
            u64::try_from(self.segments.len()).expect("ClosedDpStream segment count fits u64");
        let full_syncs =
            u64::try_from(self.workload.sync_sites().full()).expect("FullSync site count fits u64");
        segment_count
            .checked_add(
                full_syncs
                    .checked_mul(2)
                    .expect("FullSync temporal span overflow"),
            )
            .expect("ClosedDpStream temporal span overflow")
    }

    /// Build the owned raw-DPC submission plus per-segment architectural
    /// observations and per-segment FullSync counts.
    pub(crate) fn into_submission_and_metadata(
        self,
    ) -> (
        fn64_render::OwnedRawDpcSubmission,
        Vec<usize>,
        Vec<RspRdpObservationKind>,
    ) {
        let xbus = self.source == fn64_render::RawDpcSource::XbusDmem;
        let segment_full_syncs: Vec<usize> = self
            .segments
            .iter()
            .map(|segment| segment.full_sync_sites)
            .collect();
        let observations: Vec<RspRdpObservationKind> = self
            .segments
            .iter()
            .map(|segment| dpc_observation(xbus, segment.start, segment.end, &segment.words))
            .collect();
        let submission = if self.segments.len() == 1 {
            let segment = self.segments.into_iter().next().expect("nonempty");
            match self.source {
                fn64_render::RawDpcSource::XbusDmem => {
                    fn64_render::OwnedRawDpcSubmission::from_xbus_payload(
                        segment.start,
                        segment.end,
                        segment
                            .words
                            .iter()
                            .flat_map(|word| word.to_be_bytes())
                            .collect(),
                    )
                }
                fn64_render::RawDpcSource::Rdram => {
                    fn64_render::OwnedRawDpcSubmission::from_rdram_words(
                        segment.start,
                        segment.end,
                        segment.words,
                    )
                }
            }
        } else {
            match self.source {
                fn64_render::RawDpcSource::XbusDmem => {
                    let segments = self
                        .segments
                        .into_iter()
                        .map(|segment| {
                            fn64_render::RawDpcXbusSegment::try_new(
                                segment.start,
                                segment.end,
                                segment
                                    .words
                                    .iter()
                                    .flat_map(|word| word.to_be_bytes())
                                    .collect(),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap_or_else(|error| {
                            panic!("ring-wrapped XBUS segment capture rejected: {error:?}")
                        });
                    fn64_render::OwnedRawDpcSubmission::from_ring_wrapped_xbus(segments)
                }
                fn64_render::RawDpcSource::Rdram => {
                    let segments = self
                        .segments
                        .into_iter()
                        .map(|segment| {
                            fn64_render::RawDpcRdramSegment::try_new(
                                segment.start,
                                segment.end,
                                segment.words,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap_or_else(|error| {
                            panic!("ring-wrapped RDRAM segment capture rejected: {error:?}")
                        });
                    fn64_render::OwnedRawDpcSubmission::from_ring_wrapped_rdram(segments)
                }
            }
        }
        .unwrap_or_else(|error| panic!("RSP DPC closed-stream capture rejected: {error:?}"));
        (submission, segment_full_syncs, observations)
    }
}

/// Count decoded `SYNC_FULL` (`0x29`) commands per physical segment using the
/// exact command-start attribution rule `fn64-render-ir::locate_offset` uses.
pub(super) fn count_full_sync_sites_per_segment(
    words: &[u32],
    segment_byte_lens: &[usize],
) -> Vec<usize> {
    const RDP_SYNC_FULL: u8 = 0x29;
    let total_bytes = words.len() * size_of::<u32>();
    assert!(
        segment_byte_lens.iter().all(|&len| len > 0),
        "every closed DPC segment must be non-empty"
    );
    assert_eq!(
        segment_byte_lens.iter().sum::<usize>(),
        total_bytes,
        "closed DPC segment lengths must sum exactly to stream byte length"
    );
    let mut counts = vec![0usize; segment_byte_lens.len()];
    let mut byte_offset = 0usize;
    let mut seg_index = 0usize;
    let mut seg_end = segment_byte_lens.first().copied().unwrap_or(0);
    while byte_offset < total_bytes {
        while byte_offset >= seg_end {
            seg_index += 1;
            seg_end += segment_byte_lens[seg_index];
        }
        let wire_opcode = (words[byte_offset / size_of::<u32>()] >> 24) as u8;
        let command = wire_opcode & 0x3f;
        let width = fn64_render::raw_rdp_command_width(wire_opcode)
            .expect("closed RDP stream already validated command widths")
            as usize;
        if command == RDP_SYNC_FULL {
            counts[seg_index] += 1;
        }
        byte_offset += width;
    }
    counts
}

/// Assemble coalesced per-run DPC streams into structurally closed streams,
/// bridging Case A intra-task FIFO/XBUS ring-buffer wraps where a run ends
/// mid-command and the following same-source run continues after a fresh
/// `DP_START`.
///
/// Non-Case-A incomplete tails — task-final truncations (Case B), cross-source
/// switches (`RDRAM <-> XBUS`), and malformed continuations — remain loud
/// `Err(IncompleteCoalescedRun)` failures.
pub(crate) fn assemble_closed_dp_streams(
    runs: Vec<CoalescedDpRun>,
) -> Result<Vec<ClosedDpStream>, IncompleteCoalescedRun> {
    let mut closed = Vec::with_capacity(runs.len());
    let mut index = 0usize;
    let run_count = runs.len();
    let mut slots: Vec<Option<CoalescedDpRun>> = runs.into_iter().map(Some).collect();

    while index < run_count {
        let first = slots[index].as_ref().expect("unconsumed coalesced run");
        match fn64_render::inspect_raw_rdp_structural_workload(&first.words)
            .unwrap_or_else(|error| panic!("task-batch structural scan: {error}"))
        {
            fn64_render::RawRdpScan::Complete(workload) => {
                let run = slots[index].take().expect("unconsumed coalesced run");
                let source = if run.xbus {
                    fn64_render::RawDpcSource::XbusDmem
                } else {
                    fn64_render::RawDpcSource::Rdram
                };
                closed.push(ClosedDpStream {
                    source,
                    segments: vec![DpStreamSegment {
                        start: run.start,
                        end: run.end,
                        words: run.words,
                        full_sync_sites: workload.sync_sites().full(),
                    }],
                    workload,
                    read_epoch_boundaries: run.read_epoch_boundaries,
                });
                index += 1;
            }
            fn64_render::RawRdpScan::Incomplete { .. } => {
                let start_index = index;
                let source_xbus = first.xbus;
                let mut combined_words = first.words.clone();
                let mut segment_byte_lens = vec![first.words.len() * size_of::<u32>()];
                let mut end_index = start_index;

                let workload = loop {
                    let next_index = end_index + 1;
                    let next_same_source = slots
                        .get(next_index)
                        .and_then(|slot| slot.as_ref())
                        .is_some_and(|next| next.xbus == source_xbus);
                    if !next_same_source {
                        let remaining: Vec<CoalescedDpRun> = slots
                            .into_iter()
                            .enumerate()
                            .filter_map(|(i, slot)| (i >= start_index).then(|| slot.unwrap()))
                            .collect();
                        let diag = build_incomplete_chain_diagnostic(
                            &remaining,
                            start_index,
                            end_index - start_index,
                            run_count,
                            &combined_words,
                            &segment_byte_lens,
                        );
                        return Err(diag);
                    }
                    let next_ref = slots[next_index]
                        .as_ref()
                        .expect("peeked next run disappeared");
                    let prior_word_len = combined_words.len();
                    let prior_seg_len = segment_byte_lens.len();
                    combined_words.extend_from_slice(&next_ref.words);
                    segment_byte_lens.push(next_ref.words.len() * size_of::<u32>());
                    end_index = next_index;

                    match fn64_render::inspect_raw_rdp_structural_workload(&combined_words) {
                        Ok(fn64_render::RawRdpScan::Complete(workload)) => break workload,
                        Ok(fn64_render::RawRdpScan::Incomplete { .. }) => continue,
                        Err(_) => {
                            combined_words.truncate(prior_word_len);
                            segment_byte_lens.truncate(prior_seg_len);
                            let remaining: Vec<CoalescedDpRun> = slots
                                .into_iter()
                                .enumerate()
                                .filter_map(|(i, slot)| (i >= start_index).then(|| slot.unwrap()))
                                .collect();
                            let diag = build_incomplete_chain_diagnostic(
                                &remaining,
                                start_index,
                                (end_index - 1) - start_index,
                                run_count,
                                &combined_words,
                                &segment_byte_lens,
                            );
                            return Err(diag);
                        }
                    }
                };

                let per_segment_syncs =
                    count_full_sync_sites_per_segment(&combined_words, &segment_byte_lens);
                let mut segments = Vec::with_capacity(end_index - start_index + 1);
                let mut merged_boundaries = Vec::new();
                let mut byte_offset = 0u32;
                for (seg_offset, run_idx) in (start_index..=end_index).enumerate() {
                    let run = slots[run_idx].take().expect("bridged run disappeared");
                    for boundary in run.read_epoch_boundaries {
                        merged_boundaries.push(CommandReadEpochBoundary {
                            command_end_byte_offset: byte_offset
                                .checked_add(boundary.command_end_byte_offset)
                                .expect("ring-wrapped read-epoch byte offset overflow"),
                            read_epoch: boundary.read_epoch,
                            dp_end_step: boundary.dp_end_step,
                            release_cycle: boundary.release_cycle,
                        });
                    }
                    let seg_bytes = u32::try_from(run.words.len() * size_of::<u32>())
                        .expect("segment byte length fits u32");
                    byte_offset = byte_offset
                        .checked_add(seg_bytes)
                        .expect("ring-wrapped stream byte length overflow");
                    segments.push(DpStreamSegment {
                        start: run.start,
                        end: run.end,
                        words: run.words,
                        full_sync_sites: per_segment_syncs[seg_offset],
                    });
                }
                let source = if source_xbus {
                    fn64_render::RawDpcSource::XbusDmem
                } else {
                    fn64_render::RawDpcSource::Rdram
                };
                closed.push(ClosedDpStream {
                    source,
                    segments,
                    workload,
                    read_epoch_boundaries: merged_boundaries,
                });
                index = end_index + 1;
            }
        }
    }
    Ok(closed)
}

fn build_incomplete_chain_diagnostic(
    remaining: &[CoalescedDpRun],
    start_index: usize,
    chain_last_rel: usize,
    run_count: usize,
    combined_words: &[u32],
    segment_byte_lens: &[usize],
) -> IncompleteCoalescedRun {
    if chain_last_rel == 0 {
        let mut diag = scan_coalesced_run(remaining, 0)
            .expect("start run exists")
            .expect_err("start run was incomplete");
        diag.run_index = start_index;
        diag.run_count = run_count;
        return diag;
    }
    let fn64_render::RawRdpScan::Incomplete {
        command_start,
        bytes_required,
        bytes_available,
        ..
    } = fn64_render::inspect_raw_rdp_structural_workload(combined_words)
        .expect("combined chain scanned incomplete before stopping")
    else {
        unreachable!("incomplete chain unexpectedly scanned complete");
    };
    let tail = &combined_words[command_start / size_of::<u32>()..];
    let last_run = &remaining[chain_last_rel];
    // Locate the physical start address of the incomplete command across segments.
    let mut consumed = 0usize;
    let mut physical_command_start = last_run.start;
    for (rel_idx, &seg_len) in segment_byte_lens.iter().enumerate() {
        if command_start < consumed + seg_len {
            let within = u32::try_from(command_start - consumed).expect("segment offset fits u32");
            physical_command_start = remaining[rel_idx]
                .start
                .checked_add(within)
                .expect("incomplete command address overflow");
            break;
        }
        consumed += seg_len;
    }
    let continuation =
        remaining
            .get(chain_last_rel + 1)
            .map_or(IncompleteRunContinuation::TaskFinal, |next| {
                IncompleteRunContinuation::FreshStart {
                    next_start: next.start,
                    next_xbus: next.xbus,
                    next_alone: RunDecode::of(&next.words),
                    bridged: RunDecode::of(&[tail, next.words.as_slice()].concat()),
                }
            });
    IncompleteCoalescedRun {
        run_index: start_index + chain_last_rel,
        run_count,
        start: last_run.start,
        end: last_run.end,
        xbus: last_run.xbus,
        command_start: physical_command_start,
        opcode: (tail[0] >> 24) as u8 & 0x3f,
        bytes_required,
        bytes_available,
        continuation,
    }
}
