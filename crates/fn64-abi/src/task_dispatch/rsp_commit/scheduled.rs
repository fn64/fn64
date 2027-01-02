use super::*;
use crate::task_dispatch::rdp_cost_shadow::{self, Source};
use crate::task_dispatch::rdp_work::TaskWork;

/// Own the ABI side of an explicitly scheduled raw-DPC renderer transaction.
///
/// The renderer receives only a shadow image. Once it has been called, any
/// error or malformed success poisons the schedule: the backend may already
/// have consumed its private continuation, so retrying the same request would
/// duplicate work. A valid acknowledgment publishes schedule state, shadow
/// memory, continuation, and cumulative FullSync evidence as one transition.
#[cfg(test)]
pub(crate) struct ScheduledRawDpcTransaction {
    pub(crate) execution: fn64_runtime::DpcScheduledExecution,
    pub(crate) continuation: Option<fn64_render::RenderRawDpcContinuation>,
    pub(crate) full_sync: fn64_render::DpFullSyncStatus,
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) enum ScheduledRawDpcError {
    Schedule(fn64_runtime::DpcScheduleError),
    Backend(fn64_render::RenderError),
    UnidentifiedFullSync,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduledRawDpcAdvance {
    Reached {
        at: fn64_runtime::Cycles,
    },
    Committed {
        at: fn64_runtime::Cycles,
        phase: fn64_runtime::DpcScheduledPhase,
        full_sync: fn64_render::DpFullSyncStatus,
    },
}

#[cfg(test)]
impl ScheduledRawDpcTransaction {
    pub(crate) fn new(execution: fn64_runtime::DpcScheduledExecution) -> Self {
        Self {
            execution,
            continuation: None,
            full_sync: fn64_render::DpFullSyncStatus::NotReached,
        }
    }

    pub(crate) fn advance_one(
        &mut self,
        requested: fn64_runtime::Cycles,
        backend: &mut dyn RawDpcBackend,
        rdram: &mut [u8],
        output_addr: u32,
    ) -> Result<ScheduledRawDpcAdvance, ScheduledRawDpcError> {
        let (at, action) = match self
            .execution
            .advance_to(requested)
            .map_err(ScheduledRawDpcError::Schedule)?
        {
            fn64_runtime::DpcAdvance::Reached { at } => {
                return Ok(ScheduledRawDpcAdvance::Reached { at });
            }
            fn64_runtime::DpcAdvance::Blocked { at, action } => (at, action),
        };

        let step = self.continuation.take().map_or(
            fn64_render::RawDpcStep::Start,
            fn64_render::RawDpcStep::Resume,
        );
        let mut shadow = rdram.to_vec();
        let ack = match backend.process_rdp_command_chunk(
            &mut shadow,
            fn64_render::RawDpcQuantum {
                request: action,
                output_addr,
            },
            step,
        ) {
            Ok(ack) => ack,
            Err(error) => {
                self.execution.poison();
                return Err(ScheduledRawDpcError::Backend(error));
            }
        };
        if ack.full_sync == fn64_render::DpFullSyncStatus::Unidentified {
            self.execution.poison();
            return Err(ScheduledRawDpcError::UnidentifiedFullSync);
        }
        let (status, continuation) = match ack.status {
            fn64_render::RawDpcChunkStatus::Continue(token) => {
                (fn64_runtime::DpcBackendQuantumStatus::Continue, Some(token))
            }
            fn64_render::RawDpcChunkStatus::Complete => {
                (fn64_runtime::DpcBackendQuantumStatus::Complete, None)
            }
        };
        if let Err(error) = self
            .execution
            .acknowledge(fn64_runtime::DpcBackendQuantumAck {
                transaction: ack.transaction,
                quantum: ack.quantum,
                committed_through: ack.committed_through,
                status,
            })
        {
            self.execution.poison();
            return Err(ScheduledRawDpcError::Schedule(error));
        }

        // No fallible work follows this point. These fields form the ABI's
        // publication boundary for the already-validated backend result.
        rdram.copy_from_slice(&shadow);
        self.continuation = continuation;
        if ack.full_sync == fn64_render::DpFullSyncStatus::Reached {
            self.full_sync = fn64_render::DpFullSyncStatus::Reached;
        }
        Ok(ScheduledRawDpcAdvance::Committed {
            at,
            phase: self.execution.phase(),
            full_sync: self.full_sync,
        })
    }

    pub(crate) fn phase(&self) -> fn64_runtime::DpcScheduledPhase {
        self.execution.phase()
    }

    pub(crate) fn cursor(&self) -> fn64_runtime::DpcCursor {
        self.execution.cursor()
    }

    pub(crate) fn continuation(&self) -> Option<fn64_render::RenderRawDpcContinuation> {
        self.continuation
    }

    pub(crate) fn full_sync(&self) -> fn64_render::DpFullSyncStatus {
        self.full_sync
    }
}

pub(crate) fn complete_committed_dpc(
    transaction: LiveDpcTransaction,
    full_sync: fn64_render::DpFullSyncStatus,
    observation: RspRdpObservationKind,
    operation: &'static str,
) {
    transaction.commit();
    record_rsp_rdp_observations(vec![observation]);
    record_rdp_renderer_publication_v1();
    if full_sync == fn64_render::DpFullSyncStatus::Reached {
        crate::pi::start_live_dp_full_sync()
            .unwrap_or_else(|error| panic!("{operation}: DP FullSync completion: {error}"));
    }
}

/// A closed capture must not end inside a command.
///
/// The legacy/staged dispatch paths hold a stream that is already fully
/// assembled -- there is no later END write to expose more bytes -- so an
/// incomplete tail means an upstream assembler broke its contract. Only the
/// raw CPU MMIO ingress may park a tail, and it does so in the fabric before
/// ever reaching these paths.
fn require_complete_raw_dpc_scan(
    scanned: fn64_render::RawRdpScan<fn64_render::DpFullSyncStatus, u32>,
    operation: &'static str,
) -> fn64_render::DpFullSyncStatus {
    match scanned {
        fn64_render::RawRdpScan::Complete(status) => status,
        fn64_render::RawRdpScan::Incomplete {
            command_start,
            bytes_required,
            bytes_available,
            ..
        } => panic!(
            "{operation}: closed capture ends inside the command at {command_start:#010x} \
             ({bytes_available} of {bytes_required} bytes present); an extendable stream must \
             be parked by the fabric, never dispatched"
        ),
    }
}
/// Returns the scan outcome so the CALLER applies its ingress policy.
///
/// A truncated tail is not an error: hardware stalls CURRENT at that
/// command's start until a later END exposes the rest. Callers holding a
/// CLOSED capture (a coalesced RSP stream, a batch replay) must treat
/// `Incomplete` as a hard failure; only raw CPU MMIO ingress may park it.
/// A malformed opcode still panics here, as it always did.
pub(crate) fn preflight_raw_dpc_completion(
    image: &[u8],
    start: u32,
    end: u32,
    operation: &'static str,
) -> fn64_render::RawRdpScan<fn64_render::DpFullSyncStatus, u32> {
    let scanned = fn64_render::inspect_raw_rdp_full_sync(image, start, end)
        .unwrap_or_else(|error| panic!("{operation}: {error}"));
    let inspected = match scanned {
        fn64_render::RawRdpScan::Complete(status) => status,
        // The prefix's completion result still stands, but no FullSync slot
        // is reserved for a stream that has not finished arriving.
        fn64_render::RawRdpScan::Incomplete { .. } => return scanned,
    };
    if inspected == fn64_render::DpFullSyncStatus::Reached {
        // Interleaving closed here: a prior FullSync may remain pending while
        // the guest submits another DPC range. Device advancement and guest
        // callbacks cannot run during renderer dispatch, so observing an
        // empty slot here reserves it through the later synchronous commit;
        // observing an occupied slot rejects before backend or RDRAM mutation.
        with_host(|host| {
            host.device_fabric
                .preflight_dp_full_sync(fn64_runtime::Cycles::new(1))
        })
        .unwrap_or_else(|error| panic!("{operation}: DP FullSync completion: {error}"));
    }
    scanned
}

pub(crate) fn require_matching_raw_dpc_completion(
    inspected: fn64_render::DpFullSyncStatus,
    rendered: fn64_render::DpFullSyncStatus,
    operation: &'static str,
) -> fn64_render::DpFullSyncStatus {
    assert_eq!(
        rendered, inspected,
        "{operation}: renderer FullSync evidence disagrees with the submitted raw RDP command stream"
    );
    rendered
}

/// The command an admitted raw-DPC range ends inside.
struct CutRawDpcCommand {
    start: u32,
    bytes_required: u32,
    /// The exposed bytes, from `start` to the range's END.
    retained_words: Vec<u32>,
}

impl CutRawDpcCommand {
    /// Park this command as the whole of `submission`.
    fn park(self, submission: fn64_runtime::DpcSubmission) {
        with_host(|host| {
            host.device_fabric.park_dpc_submission(
                submission.token,
                self.start,
                submission.end,
                self.bytes_required,
                self.retained_words,
            )
        })
        .unwrap_or_else(|error| panic!("parking incomplete raw DPC transaction: {error}"));
    }
}

/// The command words of an admitted raw-DPC range: the retained tail, then the
/// bytes this END exposed. They are captured here once and are the only source
/// of commands from here on. Memory under the tail may have changed since.
unsafe fn capture_raw_dpc_words(
    rdram: *mut u8,
    submission: fn64_runtime::DpcSubmission,
    retained_tail: Vec<u32>,
) -> Vec<u32> {
    let start = submission.start;
    let end = submission.end;
    let retained_bytes = u32::try_from(retained_tail.len() * size_of::<u32>())
        .expect("retained raw-DPC tail exceeds u32");
    let newly_exposed_start = start
        .checked_add(retained_bytes)
        .expect("retained raw-DPC tail address overflow");
    assert!(
        newly_exposed_start <= end,
        "retained raw-DPC tail extends past admitted END"
    );

    let mut words = retained_tail;
    match submission.source {
        fn64_runtime::DpcSubmissionSource::Rdram => {
            let real = unsafe { renderer_rdram_slice(rdram) };
            let from = newly_exposed_start as usize;
            let to = end as usize;
            assert!(
                from <= to && from.is_multiple_of(8) && to.is_multiple_of(8),
                "DRAM DPC extension [{newly_exposed_start:#010x}, {end:#010x}) must be ordered \
                 and 8-byte aligned"
            );
            assert!(
                to <= real.len(),
                "DRAM DPC range end {end:#010x} exceeds registered RDRAM length {:#x}",
                real.len()
            );
            words.extend(
                real[from..to]
                    .chunks_exact(4)
                    .map(|word| u32::from_ne_bytes(word.try_into().expect("four RDRAM bytes"))),
            );
        }
        fn64_runtime::DpcSubmissionSource::Dmem => {
            let exposed = with_host(|host| {
                let start = fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    (newly_exposed_start % fn64_runtime::RSP_MEMORY_BANK_SIZE as u32) as u16,
                );
                host.device_fabric
                    .rsp_memory()
                    .read_wrapped(start, (end - newly_exposed_start) as usize)
                    .chunks_exact(4)
                    .map(|word| u32::from_be_bytes(word.try_into().expect("four DMEM bytes")))
                    .collect::<Vec<_>>()
            });
            words.extend(exposed);
        }
    }
    words
}

/// The renderer's view of an XBUS range that starts at the bus address `start`: a
/// segment for each part of it between two ends of DMEM.
fn xbus_submission(
    start: u32,
    payload: &[u8],
) -> Result<fn64_render::OwnedRawDpcSubmission, fn64_render::RawDpcSubmissionError> {
    const DMEM: u32 = fn64_runtime::RSP_MEMORY_BANK_SIZE as u32;
    let mut offset = start % DMEM;
    let mut rest = payload;
    let mut segments = Vec::new();
    while !rest.is_empty() {
        let (segment, later) = rest.split_at(rest.len().min((DMEM - offset) as usize));
        let end = offset + segment.len() as u32;
        segments.push(fn64_render::RawDpcXbusSegment::try_new(
            offset,
            end,
            segment.to_vec(),
        )?);
        offset = 0;
        rest = later;
    }
    fn64_render::OwnedRawDpcSubmission::from_ring_wrapped_xbus(segments)
}

/// Refuse an admitted range that no [`LiveDpcTransaction`] owns yet. The
/// rollback cannot wait for the caller: nothing on its stack would cancel the
/// token, and a parked guest keeps the DP busy for good.
fn refuse_unowned_dpc_submission(
    submission: fn64_runtime::DpcSubmission,
    export: &'static str,
    message: String,
) -> crate::GuestCrashReport {
    // host-invariant: the caller captured `submission` in this call and nothing has settled its token
    with_host(|host| host.device_fabric.cancel_dpc_submission(submission.token))
        .expect("refused raw DPC range must still own its transaction");
    crate::guest_crash::record_fault(export, message)
}

/// Take the command that `words` ends inside off its end, or return `None`
/// when the range is whole. A malformed opcode cancels `submission` and
/// returns a typed recoverable guest fault.
fn take_cut_raw_dpc_command(
    submission: fn64_runtime::DpcSubmission,
    words: &mut Vec<u32>,
) -> Result<Option<CutRawDpcCommand>, crate::GuestCrashReport> {
    let scan = match fn64_render::count_raw_rdp_full_sync_sites(words) {
        Ok(scan) => scan,
        Err(error) => {
            return Err(refuse_unowned_dpc_submission(
                submission,
                "dispatch_raw_rdp",
                format!("dispatch_raw_rdp: {error}"),
            ));
        }
    };
    match scan {
        fn64_render::RawRdpScan::Complete(_) => Ok(None),
        fn64_render::RawRdpScan::Incomplete {
            command_start,
            bytes_required,
            ..
        } => {
            let offset =
                u32::try_from(command_start).expect("stalled raw-DPC command offset exceeds u32");
            Ok(Some(CutRawDpcCommand {
                start: submission
                    .start
                    .checked_add(offset)
                    .expect("stalled raw-DPC command address overflow"),
                bytes_required,
                retained_words: words.split_off(offset as usize / size_of::<u32>()),
            }))
        }
    }
}

/// Submit one fabric-owned CPU DPC transaction to the registered renderer.
/// DRAM reads the registered physical device; XBUS snapshots persistent DMEM
/// at the accepted END boundary. Renderer acceptance commits CURRENT before
/// FullSync can schedule DP completion; rejection cancels the token and
/// records no observation.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) unsafe fn dispatch_dpc_submission(
    rdram: *mut u8,
    submission: fn64_runtime::DpcSubmission,
    retained_tail: Vec<u32>,
) {
    crate::guest_crash::panic_on_crash(unsafe {
        try_dispatch_dpc_submission(rdram, submission, retained_tail)
    });
}

/// Fallible counterpart to [`dispatch_dpc_submission`], returning a typed
/// [`crate::GuestCrashReport`] when the raw RDP stream or backend rejects the
/// submission.
pub(crate) unsafe fn try_dispatch_dpc_submission(
    rdram: *mut u8,
    submission: fn64_runtime::DpcSubmission,
    retained_tail: Vec<u32>,
) -> Result<(), crate::GuestCrashReport> {
    // A CPU-direct DPC_END write must wait for any earlier threaded RSP batch
    // before borrowing `RENDER_BACKEND`, and before its commands are captured:
    // that batch may still write the memory they are in.
    if crate::task_dispatch::async_lle_render_pending() {
        crate::task_dispatch::join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
    }

    if RDRAM_LEN.with(Cell::get) == 0
        && RAW_DPC_SESSION.with(|cell| cell.borrow().is_none())
        && RENDER_BACKEND.with(|cell| cell.borrow().is_none())
    {
        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.dpc_headless");
        with_host(|host| host.device_fabric.cancel_dpc_submission(submission.token))
            .expect("headless raw DPC range must still own its transaction");
        return Ok(());
    }

    // **Stall before routing.** The DPC accepts END extensions in 8-byte
    // increments, so a multiword command straddles several END writes.
    // Hardware parks CURRENT at that command's start rather than decoding a
    // truncated stream; this is the raw CPU MMIO counterpart of the
    // coalescing `coalesce_dp_submissions` performs for RSP streams.
    // The commands before it are whole and must run now: a later list may
    // replace this one, and CURRENT already reports them consumed (#1026).
    //
    // The retained tail arrives from the fabric rather than being reread:
    // XBUS DMEM can change between END writes, so the bytes admitted with the
    // first END are the bytes that must be decoded.
    let mut words = unsafe { capture_raw_dpc_words(rdram, submission, retained_tail) };
    let Some(cut) = take_cut_raw_dpc_command(submission, &mut words)? else {
        return unsafe { try_dispatch_whole_dpc_submission(rdram, submission, words) };
    };
    if cut.start == submission.start {
        cut.park(submission);
        return Ok(());
    }
    let whole = match with_host(|host| {
        host.device_fabric
            .shorten_dpc_submission(submission.token, cut.start)
    }) {
        Ok(whole) => whole,
        Err(error) => {
            return Err(refuse_unowned_dpc_submission(
                submission,
                "dispatch_raw_rdp",
                format!("splitting raw DPC transaction before a cut command: {error}"),
            ));
        }
    };
    unsafe { try_dispatch_whole_dpc_submission(rdram, whole, words)? };
    let rest = match with_host(|host| {
        host.device_fabric
            .readmit_cut_dpc_command(submission.source, submission.end)
    }) {
        Ok(rest) => rest,
        Err(error) => {
            return Err(crate::guest_crash::record_fault(
                "dispatch_raw_rdp",
                format!("readmitting a cut raw DPC command: {error}"),
            ));
        }
    };
    cut.park(rest);
    Ok(())
}

/// Own an admitted range's captured words in the session's submission type.
pub(crate) fn capture_admitted_dpc_words(
    submission: fn64_runtime::DpcSubmission,
    words: Vec<u32>,
) -> Result<fn64_render::OwnedRawDpcSubmission, crate::GuestCrashReport> {
    match submission.source {
        fn64_runtime::DpcSubmissionSource::Rdram => {
            fn64_render::OwnedRawDpcSubmission::from_rdram_words(
                submission.start,
                submission.end,
                words,
            )
            .map_err(|error| {
                refuse_unowned_dpc_submission(
                    submission,
                    "dispatch_raw_rdp",
                    format!(
                        "dispatch_raw_rdp: fabric-admitted DRAM range does not admit a T4 \
                         capture: {error:?}"
                    ),
                )
            })
        }
        fn64_runtime::DpcSubmissionSource::Dmem => {
            let payload: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
            xbus_submission(submission.start, &payload).map_err(|error| {
                refuse_unowned_dpc_submission(
                    submission,
                    "dispatch_raw_rdp_xbus",
                    format!(
                        "dispatch_raw_rdp_xbus: fabric-admitted XBUS range does not admit a \
                         T4 capture: {error:?}"
                    ),
                )
            })
        }
    }
}

/// Render and commit an admitted range that ends on a command boundary.
/// `words` are its captured commands.
unsafe fn try_dispatch_whole_dpc_submission(
    rdram: *mut u8,
    submission: fn64_runtime::DpcSubmission,
    words: Vec<u32>,
) -> Result<(), crate::GuestCrashReport> {
    let start = submission.start;
    let end = submission.end;
    if let Some(mut work) = TaskWork::begin() {
        work.count(&words);
        rdp_cost_shadow::finished(
            work.total(),
            Source::Cpu,
            with_host(|host| host.device_fabric.now().get()),
        );
    }
    // T4 routing decision, made BEFORE `LiveDpcTransaction::new` ever runs:
    // whether a production raw-DPC session is registered is read once, up
    // front, so there is exactly one fabric-owning `LiveDpcTransaction` for
    // this submission either way -- never one constructed, probed, dropped
    // (which would cancel the still-wanted fabric submission), and rebuilt.
    let session_registered = RAW_DPC_SESSION.with(|cell| cell.borrow().is_some());
    if session_registered {
        let owned_submission = capture_admitted_dpc_words(submission, words)?;
        let (transaction, ack) = LiveDpcTransaction::new(submission);
        // The session commits the fabric transaction and preflights FullSync.
        // This standalone submission has no RSP task to collect its evidence.
        let (full_sync, observation) = try_dispatch_raw_dpc_via_session(
            rdram,
            SessionRawDpcSource {
                submission: owned_submission,
                range: start..end,
            },
            transaction,
            ack,
            None,
        )?
        .expect("session_registered was already checked true under the same borrow");
        record_rsp_rdp_observations(vec![observation]);
        if full_sync == fn64_render::DpFullSyncStatus::Reached {
            if let Err(error) = crate::pi::start_live_dp_full_sync() {
                return Err(crate::guest_crash::record_fault(
                    "dispatch_raw_rdp",
                    format!("dispatch_raw_rdp: DP FullSync completion: {error}"),
                ));
            }
        }
        return Ok(());
    }

    let (mut transaction, ack) = LiveDpcTransaction::new(submission);
    let xbus = submission.source == fn64_runtime::DpcSubmissionSource::Dmem;
    let operation = if xbus {
        "dispatch_raw_rdp_xbus"
    } else {
        "dispatch_raw_rdp"
    };
    // This backend reads commands from the memory image it is given. RDRAM
    // that still holds them is that image. Otherwise they are staged past it.
    let in_rdram = !xbus
        && unsafe { renderer_rdram_slice(rdram) }[start as usize..end as usize]
            .chunks_exact(4)
            .map(|word| u32::from_ne_bytes(word.try_into().expect("four RDRAM bytes")))
            .eq(words.iter().copied());
    let (full_sync, observation) = if in_rdram {
        let real = unsafe { renderer_rdram_slice(rdram) };
        let mut image = real.to_vec();
        let inspected = preflight_raw_dpc_completion(&image, start, end, "dispatch_raw_rdp");
        let result = try_with_render_backend("dispatch_raw_rdp", |backend| {
            // `true`: this call site is single-shot per invocation,
            // not the coalesced-submission loop in
            // `dispatch_captured_raw_rdp` below, which is the one
            // this session measured and verified safe to defer.
            // Preserve existing (always-wait) behavior here.
            let status =
                backend.process_rdp_commands(&mut image, start, end, render_output_addr(), true)?;
            Ok(RenderDispatchResult {
                status,
                dp_full_sync: backend.last_dp_full_sync(),
            })
        })?;
        let rendered = require_committed_full_sync_evidence(result, "dispatch_raw_rdp");
        let full_sync = require_matching_raw_dpc_completion(
            require_complete_raw_dpc_scan(inspected, "dispatch_raw_rdp"),
            rendered,
            "dispatch_raw_rdp",
        );
        transaction.validate_atomic_completion(ack);
        track_rdp_renderer_mutation(real, |real| real.copy_from_slice(&image));
        (full_sync, dpc_observation(false, start, end, &words))
    } else {
        unsafe {
            dispatch_captured_raw_rdp(rdram, &words, start, end, xbus, true, &mut transaction, ack)
        }?
    };
    complete_committed_dpc(transaction, full_sync, observation, operation);
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) unsafe fn dispatch_raw_rdp(rdram: *mut u8, start: u32, end: u32) {
    let submission = with_host(|host| {
        host.device_fabric.request_dpc_submission(
            fn64_runtime::DpcSubmissionSource::Rdram,
            start,
            end,
        )
    })
    .unwrap_or_else(|error| panic!("dispatch_raw_rdp: DPC submission rejected: {error}"));
    if let Some(submission) = submission {
        unsafe { dispatch_dpc_submission(rdram, submission, Vec::new()) };
    }
}

/// Submit a synthetic XBUS range after the fabric validates both endpoints. A
/// range past the end of DMEM goes on at its start.
/// The renderer seam accepts an RDRAM image, so the command span is staged
/// after the real allocation in a synthetic image. Only the original RDRAM
/// prefix is copied back after rendering, but RDP commands can still address
/// the suffix while executing; this is not exact physical-memory isolation.
#[cfg(test)]
pub(crate) unsafe fn dispatch_raw_rdp_xbus(
    rdram: *mut u8,
    dmem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
    start: u32,
    end: u32,
) {
    let submission = with_host(|host| {
        host.device_fabric.request_dpc_submission(
            fn64_runtime::DpcSubmissionSource::Dmem,
            start,
            end,
        )
    })
    .unwrap_or_else(|error| panic!("dispatch_raw_rdp_xbus: DPC submission rejected: {error}"));
    let Some(submission) = submission else {
        return;
    };
    let (mut transaction, ack) = LiveDpcTransaction::new(submission);
    let words = (start as usize..end as usize)
        .step_by(4)
        .map(|at| {
            let at = at % dmem.len();
            u32::from_be_bytes(dmem[at..at + 4].try_into().expect("four DMEM bytes"))
        })
        .collect::<Vec<_>>();
    let (full_sync, observation) = unsafe {
        crate::guest_crash::panic_on_crash(dispatch_captured_raw_rdp(
            rdram,
            &words,
            start,
            end,
            true,
            true,
            &mut transaction,
            ack,
        ))
    };
    complete_committed_dpc(transaction, full_sync, observation, "dispatch_raw_rdp_xbus");
}

thread_local! {
    static XBUS_DUMP_INDEX: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn reset_xbus_dump_index_for_session() {
    XBUS_DUMP_INDEX.with(|cell| cell.set(0));
}

/// Submit command words already captured at the DPC CMD_END boundary through
/// a synthetic staging suffix. Prefix-only copyback prevents the synthetic
/// bytes themselves from entering guest RDRAM, but does not stop commands from
/// reading or targeting the suffix through the RDP's 24-bit address space.
/// Exact native LLE capture therefore still requires a separate command buffer
/// and a physical-memory access bound at the renderer seam.
pub(crate) unsafe fn dispatch_captured_raw_rdp(
    rdram: *mut u8,
    words: &[u32],
    source_start: u32,
    source_end: u32,
    xbus: bool,
    wait_for_completion: bool,
    transaction: &mut LiveDpcTransaction,
    ack: DpcAckGuard,
) -> Result<(fn64_render::DpFullSyncStatus, RspRdpObservationKind), crate::GuestCrashReport> {
    assert!(
        !words.is_empty() && words.len().is_multiple_of(2),
        "captured RSP DPC submission must contain a nonempty whole number of 64-bit commands"
    );
    if !xbus {
        assert_eq!(
            source_end.checked_sub(source_start),
            Some(u32::try_from(words.len() * 4).expect("captured RSP DPC byte length exceeds u32")),
            "captured DRAM DPC source range does not match the captured command image"
        );
    }
    let real = unsafe { renderer_rdram_slice(rdram) };
    let physical_len = real.len();
    let xbus_diagnostics = xbus_diagnostics();
    if xbus {
        if let Some(dump) = xbus_diagnostics.stream_dump.as_ref() {
            let index = XBUS_DUMP_INDEX.with(|cell| {
                let index = cell.get();
                cell.set(index + 1);
                index
            });
            if index >= dump.skip && index < dump.skip.saturating_add(16) {
                std::fs::create_dir_all(&dump.directory).unwrap_or_else(|error| {
                    panic!("FN64_XBUS_STREAM_DUMP_DIR {:?}: {error}", dump.directory)
                });
                let stream = words
                    .iter()
                    .flat_map(|word| word.to_be_bytes())
                    .collect::<Vec<_>>();
                let path = dump.directory.join(format!("xbus-{index:04}.bin"));
                std::fs::write(&path, stream)
                    .unwrap_or_else(|error| panic!("writing XBUS stream dump {path:?}: {error}"));
                eprintln!(
                    "[fn64-abi] dumped XBUS stream #{index} ({} bytes) to {}",
                    words.len() * 4,
                    path.display()
                );
                if dump.rdram_index == Some(index) {
                    let rdram_path = dump.directory.join(format!("rdram-{index:04}.bin"));
                    std::fs::write(&rdram_path, &*real).unwrap_or_else(|error| {
                        panic!("writing RDRAM dump {rdram_path:?}: {error}")
                    });
                    eprintln!(
                        "[fn64-abi] dumped RDRAM image ({physical_len:#x} bytes) to {}",
                        rdram_path.display()
                    );
                }
            }
        }
    }
    let staging_start = physical_len;
    let staged_end = staging_start + words.len() * 4;
    assert!(
        staged_end <= 0x0100_0000,
        "captured RSP DPC staging range [{staging_start:#010x}, {staged_end:#010x}) exceeds the 24-bit RDP address space"
    );
    crate::dpc_copy_census::note_call();
    let mut image = RAW_DPC_STAGING_SCRATCH.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    crate::dpc_copy_census::timed(
        crate::dpc_copy_census::Phase::Alloc,
        staged_end as u64,
        || image.resize(staged_end, 0),
    );
    crate::dpc_copy_census::timed(
        crate::dpc_copy_census::Phase::CopyIn,
        physical_len as u64,
        || image[..physical_len].copy_from_slice(real),
    );
    for (word_index, value) in words.iter().copied().enumerate() {
        let offset = staging_start + word_index * 4;
        image[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
    }
    let inspected = preflight_raw_dpc_completion(
        &image,
        staging_start as u32,
        staged_end as u32,
        "dispatch_captured_raw_rdp",
    );
    let result = try_with_render_backend("dispatch_captured_raw_rdp", |backend| {
        let status = backend.process_rdp_commands(
            &mut image,
            staging_start as u32,
            staged_end as u32,
            render_output_addr(),
            wait_for_completion,
        )?;
        Ok(RenderDispatchResult {
            status,
            dp_full_sync: backend.last_dp_full_sync(),
        })
    })?;
    let rendered = require_committed_full_sync_evidence(result, "dispatch_captured_raw_rdp");
    let full_sync = require_matching_raw_dpc_completion(
        require_complete_raw_dpc_scan(inspected, "dispatch_captured_raw_rdp"),
        rendered,
        "dispatch_captured_raw_rdp",
    );
    transaction.validate_atomic_completion(ack);
    if xbus && xbus_diagnostics.diff_trace {
        let mut offset = 0usize;
        while offset < physical_len {
            if image[offset] != real[offset] {
                let start = offset;
                while offset < physical_len && image[offset] != real[offset] {
                    offset += 1;
                }
                eprintln!(
                    "[fn64-abi] XBUS diff: renderer changed rdram [{start:#010x}, {offset:#010x}) ({} bytes)",
                    offset - start
                );
            } else {
                offset += 1;
            }
        }
    }
    // How much of the copyback below is real work. MUST run before it: the
    // copy destroys the very difference being measured. Inert without
    // `FN64_DPC_COPY_CENSUS`, and it copies nothing either way -- it exists
    // to answer, by counting rather than by argument (perf-method rule 3),
    // whether narrowing the copyback can pay at all. See the counters'
    // doc comment for why the 3.4x copy_in/copy_back asymmetry raised the
    // question and why rule 12 requires it be settled before acting.
    crate::dpc_copy_census::note_copy_back_diff(&image[..physical_len], real);
    // Times the copyback only, NOT `track_rdp_renderer_mutation`'s own
    // bookkeeping around it: the closure is the memcpy and the wrapper is
    // mutation-journal work, and conflating them would reproduce exactly the
    // inclusive-as-self-time error this census exists to avoid.
    track_rdp_renderer_mutation(real, |real| {
        crate::dpc_copy_census::timed(
            crate::dpc_copy_census::Phase::CopyBack,
            physical_len as u64,
            || real.copy_from_slice(&image[..physical_len]),
        )
    });
    let observation = dpc_observation(xbus, source_start, source_end, words);
    RAW_DPC_STAGING_SCRATCH.with(|cell| *cell.borrow_mut() = image);
    Ok((full_sync, observation))
}

pub(crate) fn require_committed_full_sync_evidence(
    result: RenderDispatchResult,
    operation: &'static str,
) -> fn64_render::DpFullSyncStatus {
    match result.status {
        fn64_render::FrameStatus::Complete => match result.dp_full_sync {
            fn64_render::DpFullSyncStatus::Unidentified => {
                panic!("{operation}: renderer completed without identifying DP FullSync state")
            }
            status => status,
        },
        fn64_render::FrameStatus::Yielded => {
            panic!("{operation}: raw RDP submission cannot yield as an RSP task")
        }
        fn64_render::FrameStatus::NeedsLle { .. } => {
            panic!("{operation}: raw RDP submission cannot request RSP LLE fallback")
        }
    }
}
