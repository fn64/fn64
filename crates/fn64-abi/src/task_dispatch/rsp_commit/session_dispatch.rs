use super::*;

/// Attempt the T4 production plan/execute/publish routing for one raw-DPC
/// submission. Returns `None` (never partially attempted) when no
/// `RawDpcAbiSession` is registered, so callers fall back to the legacy
/// atomic `process_rdp_commands` path unconditionally -- required for
/// `Rt64Backend` and any other backend that never implements
/// `plan_raw_dpc`/`execute_raw_dpc`/`publish_raw_dpc`.
///
/// The caller owns the committed observation. RSP dispatch appends it
/// after recognition and overlay events, while MMIO and sp_dp record it
/// immediately.
///
/// Which guest-commit method runs is decided by what the backend itself
/// says it staged, read back through `staged_guest_render_target_writes`:
///
/// - An empty list takes `commit_zero_guest_writes`, which independently
///   re-rejects any guest-visible write with `EffectCountMismatch`. This is
///   every TMEM-only and triangle-only submission.
/// - A nonempty list takes `commit_guest_render_target_writes`, which
///   re-validates every element's access mode/purpose and then, through
///   `GuestCommitEffectReport::try_new`, its count, order, identity, and
///   content digest against the packet's own guest-write journal. A backend
///   that reported a fabricated list is caught there, not trusted here.
///
/// Neither rejection is caught: both `.unwrap_or_else(|error| panic!(...))`
/// through, matching AGENTS.md's loud-trap rule.
///
/// Taking the nonempty branch DOES modify guest RDRAM, through
/// `copy_committed_guest_writes` and only after the commit above returned
/// `Ok`. This supersedes the earlier nonclaim on this function ("taking the
/// nonempty branch modifies no guest RDRAM byte"), which was true until the
/// copyback landed.
///
/// Nonclaim, unchanged: the zero-write branch modifies nothing, and
/// `CompletedWrite` still carries no bytes -- the payload travels through
/// `RenderBackend::committed_guest_render_target_bytes`, a separate method,
/// and is checked against the committed digest before it is written.
/// A submission this backend cannot admit is a hard stop, not a silent
/// fallback to the legacy path: falling back would let a T4-registered
/// session quietly downgrade capture fidelity for exactly the submissions
/// its own admission rules were built to catch.
pub(super) fn try_dispatch_raw_dpc_via_session(
    rdram: *mut u8,
    source: SessionRawDpcSource,
    transaction: LiveDpcTransaction,
    ack: DpcAckGuard,
    temporal_guest_reads: Option<(
        &fn64_audio::rsp::runtime::RspDeferredDpcHistory,
        &[CommandReadEpochBoundary],
    )>,
) -> Result<Option<(fn64_render::DpFullSyncStatus, RspRdpObservationKind)>, crate::GuestCrashReport> {
    let registered = RAW_DPC_SESSION.with(|cell| cell.borrow().is_some());
    if !registered {
        return Ok(None);
    }

    // The live RDRAM allocation is the sole guest-read byte source for both
    // producers -- see `SessionRawDpcSource`'s doc comment -- and also the
    // sole memory-layout proof: XBUS command words are bounded separately
    // (`DmemRange`, the 4 KiB DMEM bank) inside `preflight_raw_dpc_capture`,
    // never through this `memory_layout`.
    let real = unsafe { renderer_rdram_slice(rdram) };
    let memory_layout = match fn64_render::ir::PhysicalMemoryLayout::try_new(
        u32::try_from(real.len()).expect("registered RDRAM allocation fits a u32 byte length"),
    ) {
        Ok(layout) => layout,
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "try_dispatch_raw_dpc_via_session",
                format!("try_dispatch_raw_dpc_via_session: {error}"),
            ));
        }
    };
    // The `cmd_end` interrupt snapshot is a fixed `Clear`. That is exact, not
    // an assumption: the DP interrupt for a raw FullSync is raised inside
    // `DeviceFabric::advance_to`'s `DeviceEvent::Dp` arm, and device
    // advancement cannot run during renderer dispatch, so the line cannot
    // have been raised by this submission at the moment this boundary is
    // built. `transaction_sequence` reuses this exact transaction's own
    // fabric-issued token: real per-submission fabric identity, not a
    // fabricated counter, matching the requirement to preserve the existing
    // fabric token lifecycle through this new path.
    let token = transaction
        .token
        .expect("try_dispatch_raw_dpc_via_session: transaction committed twice");
    let xbus = source.submission.source() == fn64_render::RawDpcSource::XbusDmem;
    let observation_words = source.submission.command_words();
    let wrapped = source.submission.is_ring_wrapped();
    if !wrapped {
        maybe_dump_session_raw_dpc(&source.submission, &observation_words, real);
    }
    let cmd_end =
        fn64_render::ir::TemporalBoundary::new(token, fn64_render::ir::DpInterruptState::Clear);

    // Reserve half of the FullSync two-phase contract.
    //
    // `fn64-render-ir` requires exactly one `FullSyncBoundary` per decoded
    // `SYNC_FULL` opcode, so a submission carrying one cannot be planned at
    // all unless this producer supplies it. Count the sites structurally
    // (same stride walk, same six-bit masking as the RDRAM inspector) and,
    // when there are any, prove the sole DP completion slot is free through
    // the nonmutating `preflight_dp_full_sync` BEFORE the backend is entered
    // or any guest byte is read -- which is precisely what that function's
    // own doc says it exists for.
    // **This path receives CLOSED streams only.** A completed RSP task's
    // submissions are coalesced by `coalesce_dp_submissions` before they get
    // here, and a CPU raw-MMIO stream reaches this function only once the
    // fabric has assembled a whole command run -- an incomplete tail is
    // parked in the fabric and never dispatched. So `Incomplete` here means
    // an assembler upstream broke its contract, and it stays a loud panic
    // rather than silently stranding a completed transaction.
    let full_sync_sites = match fn64_render::count_raw_rdp_full_sync_sites(&observation_words) {
        Ok(fn64_render::RawRdpScan::Complete(sites)) => sites,
        Ok(fn64_render::RawRdpScan::Incomplete {
            command_start,
            bytes_required,
            bytes_available,
            ..
        }) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "try_dispatch_raw_dpc_via_session",
                format!(
                    "try_dispatch_raw_dpc_via_session: a dispatched stream ends inside the command at \
                     byte {command_start:#x} ({bytes_available} of {bytes_required} bytes present); \
                     incomplete tails must be parked by the fabric, never dispatched"
                ),
            ));
        }
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "try_dispatch_raw_dpc_via_session",
                format!("try_dispatch_raw_dpc_via_session: {error}"),
            ));
        }
    };
    let capture = if wrapped {
        let lengths: Vec<usize> = source
            .submission
            .segments()
            .iter()
            .map(|segment| segment.byte_len() as usize)
            .collect();
        let sites = count_full_sync_sites_per_segment(&observation_words, &lengths);
        build_owned_raw_dpc_capture_with_segment_syncs(real, source.submission, &sites, token).0
    } else if full_sync_sites == 0 {
        fn64_render::OwnedRawDpcCapture::new(source.submission, memory_layout, token, cmd_end)
    } else {
        // Interleaving closed exactly as `preflight_raw_dpc_completion`
        // closes it on the legacy path: a prior FullSync may still be
        // pending, and observing an occupied slot here rejects before the
        // backend or RDRAM is touched.
        if let Err(error) = with_host(|host| {
            host.device_fabric
                .preflight_dp_full_sync(fn64_runtime::Cycles::new(1))
        }) {
            return Err(crate::guest_crash::raise_or_return_fault(
                "try_dispatch_raw_dpc_via_session",
                format!("try_dispatch_raw_dpc_via_session: DP FullSync completion: {error}"),
            ));
        }

        // HONESTY BOUNDARY -- read this before changing either state below.
        //
        // `interrupt_before` is `Clear` because it is genuinely observed:
        // device advancement cannot run during dispatch, so nothing this
        // submission did could have raised the line yet.
        //
        // `interrupt_after` is ALSO `Clear`, and that is the honest value,
        // not a placeholder to be "fixed" later by writing `Asserted` here.
        // A successful `preflight_dp_full_sync` is a RESERVATION: it is
        // nonmutating, it schedules no `DeviceEvent::Dp`, and it raises no
        // interrupt. The interrupt for this submission is raised only when
        // `complete_committed_dpc` calls `start_live_dp_full_sync` and the
        // guest later advances devices past the deadline -- strictly after
        // this capture, this plan, this execution, and this publication have
        // all already happened. There is therefore no point in this flow at
        // which an `Asserted` value could be READ, and writing one would
        // fabricate a guest-visible interrupt edge that never occurred.
        //
        // Delivering a truthful `Asserted` needs the post-commit read-
        // observation and coherence work `docs/RENDER-WGPU-PORT-PLAN.md`'s
        // D7 defers to M9. Until then the decoded site is recorded and the
        // observation is not claimed.
        //
        // Sequences: `cmd_end` owns `token`, so each site's pair must be
        // strictly increasing after it and its own interrupt sequence must
        // exceed its site sequence -- `derive_stream`'s
        // `NonMonotonicFullSyncSequence` check.
        let boundaries = (0..full_sync_sites)
            .map(|ordinal| {
                let ordinal = ordinal as u64;
                fn64_render::ir::FullSyncBoundary::new(
                    token + 1 + ordinal * 2,
                    token + 2 + ordinal * 2,
                    fn64_render::ir::DpInterruptState::Clear,
                    fn64_render::ir::DpInterruptState::Clear,
                )
            })
            .collect();
        fn64_render::OwnedRawDpcCapture::with_full_sync_boundaries(
            source.submission,
            memory_layout,
            token,
            cmd_end,
            boundaries,
        )
    };

    let observation = dpc_observation(
        xbus,
        source.range.start,
        source.range.end,
        &observation_words,
    );
    let full_sync = dispatch_owned_raw_dpc_capture_via_session(
        real,
        capture,
        full_sync_sites,
        transaction,
        ack,
        temporal_guest_reads,
    )?;
    Ok(Some((full_sync, observation)))
}

pub(super) fn dispatch_closed_dp_stream_via_session(
    rdram: *mut u8,
    mut stream: ClosedDpStream,
    transaction: LiveDpcTransaction,
    ack: DpcAckGuard,
    deferred_dpc_history: &fn64_audio::rsp::runtime::RspDeferredDpcHistory,
) -> Result<(fn64_render::DpFullSyncStatus, Vec<RspRdpObservationKind>), crate::GuestCrashReport> {
    let real = unsafe { renderer_rdram_slice(rdram) };
    let token = transaction
        .token
        .expect("dispatch_closed_dp_stream_via_session: transaction committed twice");
    let boundaries = core::mem::take(&mut stream.read_epoch_boundaries);
    let (capture, observations, full_sync_sites) = build_task_batch_capture(real, stream, token);
    let full_sync = dispatch_owned_raw_dpc_capture_via_session(
        real,
        capture,
        full_sync_sites,
        transaction,
        ack,
        Some((deferred_dpc_history, &boundaries)),
    )?;
    Ok((full_sync, observations))
}

fn dispatch_owned_raw_dpc_capture_via_session(
    real: &mut [u8],
    capture: fn64_render::OwnedRawDpcCapture,
    full_sync_sites: usize,
    mut transaction: LiveDpcTransaction,
    ack: DpcAckGuard,
    temporal_guest_reads: Option<(
        &fn64_audio::rsp::runtime::RspDeferredDpcHistory,
        &[CommandReadEpochBoundary],
    )>,
) -> Result<fn64_render::DpFullSyncStatus, crate::GuestCrashReport> {
    crate::session_phase_census::note_submission();
    let planned_result =
        crate::session_phase_census::timed(crate::session_phase_census::Phase::Plan, || {
            RENDER_BACKEND.with(|backend_cell| {
                RAW_DPC_SESSION.with(|session_cell| {
                    let mut backend = backend_cell.borrow_mut();
                    let backend = backend
                        .as_mut()
                        .expect("try_dispatch_raw_dpc_via_session: no render backend registered");
                    let session = session_cell.borrow();
                    let session = session.as_ref().expect(
                        "try_dispatch_raw_dpc_via_session: session vanished under this borrow",
                    );
                    let request = session.plan_request(capture);
                    backend.backend_mut("plan_raw_dpc").plan_raw_dpc(request)
                })
            })
        });
    let planned = match planned_result {
        Ok(planned) => planned,
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "plan_raw_dpc",
                format!("plan_raw_dpc: {error}"),
            ));
        }
    };

    if has_gpu_resident_ranges() {
        for read in planned.guest_read_plan().reads() {
            sync_gpu_resident_range_if_overlapping(real, read.range());
        }
    }
    let guest_capture = if let Some((history, boundaries)) = temporal_guest_reads {
        TaskGuestReadCaptureArena::new(real, history).capture(planned.guest_read_plan(), boundaries)
    } else {
        fn64_render::ir::DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let range = read.range();
                    let start = range.start().get() as usize;
                    let end = range.end() as usize;
                    assert!(
                        end <= real.len(),
                        "plan_raw_dpc declared guest read [{start:#x}, {end:#x}) outside \
                     the captured source"
                    );
                    // **Logical order, not raw storage** -- the same byte-lane
                    // authority the committed-write direction below already
                    // observes, applied to the read direction.
                    //
                    // `CapturedGuestRead`'s contract is N64-logical bytes, and the
                    // TMEM load executors index the capture linearly with no lane
                    // mapping of their own. `real` is a bare pointer slice over
                    // ABI storage, where bytes sit under the `^3` map, so a raw
                    // `to_vec()` handed the sampler every 32-bit word
                    // byte-reversed: "adjacent columns swapped AND each halfword
                    // byte-reversed", exactly the symptom this file's own
                    // write-back doc records for the outlier raw copy that was
                    // fixed there.
                    //
                    // Command words survived the raw read by accident -- `^3`
                    // composed with a little-endian host load cancels for an
                    // aligned 32-bit word -- which is why this was invisible in
                    // command decode and fatal only for byte-granular texture
                    // data.
                    //
                    // Measured: with the raw copy, an eight-texel RGBA16 parity
                    // fixture sampled the raw storage halfwords (`0xc107` where
                    // `0xf801` was staged, all eight explained by that one rule)
                    // while RT64 read the identical buffer and returned the key.
                    // With this, both backends are byte-identical to the key.
                    let mut bytes = vec![0; end - start];
                    fn64_runtime::RdramView::from_storage(real).copy_logical_bytes(
                        fn64_runtime::RdramAddr::from_offset(range.start().get()),
                        &mut bytes,
                    );
                    fn64_render::ir::CapturedGuestRead::try_new(*read, bytes)
                        .unwrap_or_else(|error| panic!("CapturedGuestRead::try_new: {error}"))
                })
                .collect(),
        )
    };

    let bound_result = RAW_DPC_SESSION.with(|cell| {
        let mut session = cell.borrow_mut();
        let session = session
            .as_mut()
            .expect("try_dispatch_raw_dpc_via_session: session vanished under this borrow");
        crate::session_phase_census::timed(crate::session_phase_census::Phase::Finalize, || {
            session.finalize_and_submit(planned, guest_capture)
        })
    });
    let bound = match bound_result {
        Ok(bound) => bound,
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "finalize_and_submit",
                format!("finalize_and_submit: {error}"),
            ));
        }
    };

    let prepared_result = RENDER_BACKEND.with(|cell| {
        let mut backend = cell.borrow_mut();
        let backend = backend
            .as_mut()
            .expect("try_dispatch_raw_dpc_via_session: no render backend registered");
        crate::session_phase_census::timed(crate::session_phase_census::Phase::Execute, || {
            backend.backend_mut("execute_raw_dpc").execute_raw_dpc(bound)
        })
    });
    let prepared = match prepared_result {
        Ok(prepared) => prepared,
        Err(error) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "execute_raw_dpc",
                format!("execute_raw_dpc: {error}"),
            ));
        }
    };

    // The guest-visible `RenderTarget` writes the backend staged for THIS
    // submission during the `execute_raw_dpc` call just above, read back in
    // its own borrow because `RENDER_BACKEND` and `RAW_DPC_SESSION` are
    // separate `RefCell`s that this function has always borrowed
    // separately. Empty for every TMEM-only and triangle-only submission,
    // which is every submission admitted before FillRectangle was.
    //
    // This list is transport, not authority: whichever commit branch it
    // selects below re-validates it against the packet's own journal and
    // against the backend's already-issued `BackendEffectReport`.
    let staged_writes = RENDER_BACKEND.with(|cell| {
        let mut backend = cell.borrow_mut();
        let backend = backend
            .as_mut()
            .expect("try_dispatch_raw_dpc_via_session: no render backend registered");
        backend
            .backend_mut("staged_guest_render_target_writes")
            .staged_guest_render_target_writes(prepared.submission())
    });

    let submission_identity = prepared.submission();
    let commit_writes = staged_writes.clone();
    let committed = RAW_DPC_SESSION.with(|cell| {
        let mut session = cell.borrow_mut();
        let session = session
            .as_mut()
            .expect("try_dispatch_raw_dpc_via_session: session vanished under this borrow");
        crate::session_phase_census::timed(crate::session_phase_census::Phase::Commit, || {
            if staged_writes.is_empty() {
                session
                    .commit_zero_guest_writes(prepared)
                    .unwrap_or_else(|error| panic!("commit_zero_guest_writes: {error}"))
            } else {
                session
                    .commit_guest_render_target_writes(prepared, staged_writes)
                    .unwrap_or_else(|error| panic!("commit_guest_render_target_writes: {error}"))
            }
        })
    });

    // The RDRAM copyback, and the ONLY place this path writes a guest byte.
    //
    // Strictly after the commit above, never speculatively: reaching this
    // line means `commit_guest_render_target_writes` already re-validated
    // every element's access mode/purpose and then, through
    // `GuestCommitEffectReport::try_new`, its count, order, identity, and
    // content digest against the packet's own guest-write journal. The
    // journal -- not the backend -- is therefore the authority for which
    // ranges may be written, and a backend that reported a fabricated list
    // panicked above rather than reaching here.
    //
    // Supersedes the T-17 nonclaim ("nothing in the FillRectangle admission
    // chain writes guest RDRAM"), deliberately and with its test replaced by
    // ones asserting the new behavior --
    // `tests::raw_dpc_session_integration`'s
    // `an_admitted_whole_target_fill_writes_its_image_into_guest_rdram`,
    // `an_admitted_partial_width_fill_writes_only_its_own_disjoint_rows`,
    // and `an_admitted_odd_origin_fill_writes_target_relative_columns_into_guest_rdram`.
    // `a_rejected_guest_commit_leaves_guest_rdram_untouched` pins the
    // after-the-commit ordering this `if` depends on, and
    // `a_tmem_only_submission_writes_no_guest_target_byte` pins the gate.
    if !commit_writes.is_empty() {
        copy_committed_guest_writes(real, submission_identity, &commit_writes);
    }

    // Mirrors the legacy path's own `transaction.validate_atomic_completion()`
    // call (see `dispatch_dpc_submission`'s `Rdram` arm and
    // `dispatch_captured_raw_rdp`): the compatibility acknowledgment this
    // transaction opened at `LiveDpcTransaction::new` must be driven to
    // `Complete` before `with_ready_commit` will accept it -- required by
    // `with_ready_commit`'s own precondition assertion, independent of
    // which path (legacy or T4 session) produced the completed backend
    // result.
    transaction.validate_atomic_completion(ack);

    // `with_ready_commit` hands the live `ReadyDpcFabricCommit` to this
    // closure INSIDE its one `with_host` borrow (see its own doc comment);
    // `seal_publication`/`publish_raw_dpc` run here, not after, so the fabric
    // token's prepare -> seal -> publish sequence stays exactly as ordered
    // as the legacy path's own prepare-then-commit, just carrying a capsule
    // through the middle instead of committing immediately.
    let outcome = transaction.with_ready_commit(|ready| {
        RAW_DPC_SESSION.with(|session_cell| {
            let mut session = session_cell.borrow_mut();
            let session = session
                .as_mut()
                .expect("try_dispatch_raw_dpc_via_session: session vanished under this borrow");
            let capsule = session
                .seal_publication(committed, ready)
                .unwrap_or_else(|error| panic!("seal_publication: {error}"));
            RENDER_BACKEND.with(|backend_cell| {
                let mut backend = backend_cell.borrow_mut();
                let backend = backend
                    .as_mut()
                    .expect("try_dispatch_raw_dpc_via_session: no render backend registered");
                backend
                    .backend_mut("publish_raw_dpc")
                    .publish_raw_dpc(capsule)
            })
        })
    });
    let _ = outcome;

    record_rdp_renderer_publication_v1();
    // Commit half of the FullSync two-phase contract.
    //
    // `DpFullSyncStatus` keeps its exact existing meaning here -- "the
    // backend reached the opcode" -- which is why no fourth variant was
    // added: this enum is consumed by sticky-OR in five places
    // (`rsp_commit.rs`'s two loops and `advance_one`, `raw_dpc_batch.rs`'s
    // `aggregate_full_sync`, and the reference backend's `imp.rs`), and any
    // new variant would read as "no interrupt" in every `!= Reached` test.
    //
    // Reporting `Reached` routes this submission into the caller's sticky-OR
    // and, eventually, `complete_committed_dpc`'s `start_live_dp_full_sync`
    // -- the mutating commit half that actually schedules the DP event. That
    // is the same commit the legacy path performs for the same command
    // stream; the T4 path no longer silently swallows it.
    //
    // Nonclaim: `Reached` means the opcode was walked and the slot was
    // reserved. It does NOT mean the guest observed a DP interrupt. That
    // claim lives only in a `FullSyncBoundary` whose `interrupt_after` is
    // `Asserted`, and this path supplies `Clear` -- see the honesty boundary
    // comment where the boundaries are built.
    if full_sync_sites == 0 {
        Ok(fn64_render::DpFullSyncStatus::NotReached)
    } else {
        Ok(fn64_render::DpFullSyncStatus::Reached)
    }
}

thread_local! {
    /// Active physical RDRAM ranges whose authoritative bytes currently live on
    /// the GPU under `DpcReadbackMode::DeferredGpuResident`.
    static GPU_RESIDENT_RANGES: std::cell::RefCell<Vec<fn64_render::ir::PhysicalRange>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// GPU invalidations deferred while an async raw-DPC batch is in flight or
    /// parked awaiting publication; drained only after `publish_raw_dpc`
    /// finishes so predecessor target validation is never broken.
    static PENDING_GPU_INVALIDATIONS: std::cell::RefCell<Vec<fn64_render::ir::PhysicalRange>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn clear_gpu_resident_ranges() {
    GPU_RESIDENT_RANGES.with(|cell| cell.borrow_mut().clear());
    PENDING_GPU_INVALIDATIONS.with(|cell| cell.borrow_mut().clear());
}

fn drain_pending_gpu_invalidations() -> Vec<fn64_render::ir::PhysicalRange> {
    PENDING_GPU_INVALIDATIONS.with(|cell| std::mem::take(&mut *cell.borrow_mut()))
}

fn enqueue_pending_gpu_invalidation(range: fn64_render::ir::PhysicalRange) {
    PENDING_GPU_INVALIDATIONS.with(|cell| {
        let mut pending = cell.borrow_mut();
        if !pending.contains(&range) {
            pending.push(range);
        }
    });
}

/// Drain deferred GPU range invalidations after an async raw-DPC batch has
/// completed `publish_raw_dpc`.
///
/// Any range that overlaps a newly published deferred GPU-resident target is
/// first synchronized into live RDRAM so the batch's published pixels are
/// preserved before the GPU cache entry is evicted.
pub(crate) fn flush_pending_gpu_invalidations_after_publish() {
    let pending = drain_pending_gpu_invalidations();
    if pending.is_empty() {
        return;
    }
    if has_gpu_resident_ranges() {
        let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
        if !rdram.is_null() && len != 0 {
            // SAFETY: called on the emulation thread after batch publication
            // against the single live process RDRAM allocation.
            let real = unsafe { std::slice::from_raw_parts_mut(rdram, len) };
            for &range in &pending {
                let _ = sync_gpu_resident_range_if_overlapping(real, range);
            }
        }
    }
    let invalidated_now = RENDER_BACKEND.with(|cell| {
        let mut backend = cell.borrow_mut();
        let Some(slot) = backend.as_mut() else {
            return true;
        };
        if let Some(active) = slot.try_backend_mut() {
            for &range in &pending {
                let _ = active.invalidate_gpu_resident_rdram_range(range);
            }
            true
        } else {
            false
        }
    });
    if !invalidated_now {
        for range in pending {
            enqueue_pending_gpu_invalidation(range);
        }
    } else if has_gpu_resident_ranges() {
        for range in pending {
            remove_gpu_resident_overlapping(range.start().get(), range.end());
        }
    }
}

#[cfg(test)]
pub(crate) fn record_test_gpu_resident_range(range: fn64_render::ir::PhysicalRange) {
    record_gpu_resident_range(range);
}

pub(crate) fn has_gpu_resident_ranges() -> bool {
    GPU_RESIDENT_RANGES.with(|cell| !cell.borrow().is_empty())
}

fn ranges_overlap_physical(
    a: fn64_render::ir::PhysicalRange,
    b_start: u32,
    b_end: u32,
) -> bool {
    a.start().get() < b_end && b_start < a.end()
}

fn record_gpu_resident_range(range: fn64_render::ir::PhysicalRange) {
    GPU_RESIDENT_RANGES.with(|cell| {
        let mut ranges = cell.borrow_mut();
        if !ranges.contains(&range) {
            ranges.push(range);
        }
    });
}

fn remove_gpu_resident_overlapping(start: u32, end: u32) {
    GPU_RESIDENT_RANGES.with(|cell| {
        cell.borrow_mut()
            .retain(|existing| !ranges_overlap_physical(*existing, start, end));
    });
}

fn remove_gpu_resident_fully_covered(start: u32, end: u32) {
    GPU_RESIDENT_RANGES.with(|cell| {
        cell.borrow_mut().retain(|existing| {
            !(start <= existing.start().get() && existing.end() <= end)
        });
    });
}

/// Lazily synchronizes any GPU-resident framebuffer/depth surface overlapping
/// `range` into `real` via fence-guarded backend readback.
///
/// Issues **0** backend calls and **0** GPU sync waits when no active
/// GPU-resident range overlaps `range`.
pub(super) fn sync_gpu_resident_range_if_overlapping(
    real: &mut [u8],
    range: fn64_render::ir::PhysicalRange,
) -> fn64_render::GpuRangeSyncOutcome {
    let overlaps = GPU_RESIDENT_RANGES.with(|cell| {
        cell.borrow()
            .iter()
            .any(|existing| ranges_overlap_physical(*existing, range.start().get(), range.end()))
    });
    if !overlaps {
        return fn64_render::GpuRangeSyncOutcome::AlreadyCoherent;
    }
    super::super::reclaim_async_raw_dpc_backend_if_running();
    let mut synced = false;
    let outcome = RENDER_BACKEND.with(|cell| {
        let mut backend = cell.borrow_mut();
        let Some(backend) = backend.as_mut() else {
            return fn64_render::GpuRangeSyncOutcome::AlreadyCoherent;
        };
        let Some(active) = backend.try_backend_mut() else {
            return fn64_render::GpuRangeSyncOutcome::AlreadyCoherent;
        };
        synced = true;
        attribute_renderer_write(real, |real| {
            active.sync_gpu_resident_rdram_range(range, real)
        })
        .unwrap_or_else(|error| panic!("sync_gpu_resident_rdram_range: {error}"))
    });
    if synced {
        // `sync_gpu_resident_rdram_range` materializes the full stale color
        // and/or depth surface(s) overlapping `range`, not only `range` itself,
        // so invalidate via `note_external_rdram_writer()` rather than only
        // marking `range`'s pages.
        #[cfg(feature = "recomp-rs")]
        fn64_cpu_runtime::note_external_rdram_writer();
        remove_gpu_resident_overlapping(range.start().get(), range.end());
    }
    outcome
}

/// Lazily synchronizes any active GPU-resident framebuffer/depth surface
/// overlapping `range` into live process RDRAM when guest CPU code reads back
/// an active framebuffer range.
pub fn sync_gpu_resident_rdram_range(
    range: fn64_render::ir::PhysicalRange,
) -> fn64_render::GpuRangeSyncOutcome {
    if !has_gpu_resident_ranges() {
        return fn64_render::GpuRangeSyncOutcome::AlreadyCoherent;
    }
    let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() || len == 0 {
        return fn64_render::GpuRangeSyncOutcome::AlreadyCoherent;
    }
    // SAFETY: called on the emulation thread outside guest coroutine execution
    // against the single live process RDRAM allocation.
    let real = unsafe { std::slice::from_raw_parts_mut(rdram, len) };
    sync_gpu_resident_range_if_overlapping(real, range)
}

/// Synchronizes any overlapping GPU-resident surfaces into `real` and then
/// invalidates GPU residency for `range` before an external DMA write
/// overwrites those RDRAM bytes, preserving surrounding GPU pixels while
/// ensuring subsequent DPC draws and VI scanouts observe the DMA write.
pub(super) fn sync_and_invalidate_gpu_resident_range_on_slice(
    real: &mut [u8],
    range: fn64_render::ir::PhysicalRange,
) {
    if !has_gpu_resident_ranges() {
        return;
    }
    let overlaps = GPU_RESIDENT_RANGES.with(|cell| {
        cell.borrow()
            .iter()
            .any(|existing| ranges_overlap_physical(*existing, range.start().get(), range.end()))
    });
    if !overlaps {
        return;
    }
    let _ = sync_gpu_resident_range_if_overlapping(real, range);
    if super::super::async_lle_render_pending() {
        enqueue_pending_gpu_invalidation(range);
        remove_gpu_resident_overlapping(range.start().get(), range.end());
        return;
    }
    let invalidated_now = RENDER_BACKEND.with(|cell| {
        let mut backend = cell.borrow_mut();
        let Some(slot) = backend.as_mut() else {
            return true;
        };
        if let Some(active) = slot.try_backend_mut() {
            for pending in drain_pending_gpu_invalidations() {
                let _ = active.invalidate_gpu_resident_rdram_range(pending);
            }
            let _ = active.invalidate_gpu_resident_rdram_range(range);
            true
        } else {
            false
        }
    });
    if !invalidated_now {
        enqueue_pending_gpu_invalidation(range);
    }
    remove_gpu_resident_overlapping(range.start().get(), range.end());
}

/// Synchronizes any overlapping GPU-resident surfaces into live process RDRAM
/// and then invalidates GPU residency for `range` before an external DMA write
/// overwrites those RDRAM bytes, preserving surrounding GPU pixels while
/// ensuring subsequent DPC draws and VI scanouts observe the DMA write.
pub(crate) fn sync_and_invalidate_gpu_resident_rdram_range(
    range: fn64_render::ir::PhysicalRange,
) {
    if !has_gpu_resident_ranges() {
        return;
    }
    let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert!(
        !rdram.is_null() && len != 0,
        "sync_and_invalidate_gpu_resident_rdram_range: live runtime RDRAM must be registered \
         while GPU-resident deferred ranges are active"
    );
    // SAFETY: called on the emulation thread outside guest coroutine execution
    // against the single live process RDRAM allocation.
    let real = unsafe { std::slice::from_raw_parts_mut(rdram, len) };
    sync_and_invalidate_gpu_resident_range_on_slice(real, range);
}

/// Synchronizes any overlapping GPU-resident surfaces into live process RDRAM
/// and unconditionally notifies the render backend to invalidate cached GPU
/// state for `range` before a host write overwrites those RDRAM bytes.
///
/// Even when a preceding read (such as a memory-rule predicate) already synced
/// and cleared the residency entry in `GPU_RESIDENT_RANGES`, the render backend
/// can still hold cached GPU resources for that range, so invalidation must not
/// short-circuit on `has_gpu_resident_ranges()`.
pub(crate) fn sync_and_always_invalidate_gpu_rdram_range(
    range: fn64_render::ir::PhysicalRange,
) {
    if has_gpu_resident_ranges() {
        let (rdram, len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
        if !rdram.is_null() && len != 0 {
            // SAFETY: called on the emulation thread outside guest coroutine
            // execution against the single live process RDRAM allocation.
            let real = unsafe { std::slice::from_raw_parts_mut(rdram, len) };
            let _ = sync_gpu_resident_range_if_overlapping(real, range);
        }
    }
    invalidate_cached_rdram_range(range);
}

/// SP DMA also overwrites materialized targets, which have no deferred GPU
/// range. Its pre-DMA hook already handled readback. Syncing again here
/// would risk copying old pixels over the completed DMA.
pub(super) fn invalidate_rsp_writes(writes: &[(usize, usize)]) {
    for &(start, end) in writes {
        // host-invariant: take_rdram_writes returns only nonempty spans clipped to installed RDRAM.
        let range = fn64_render::ir::PhysicalRange::try_new(start as u32, end as u32)
            .expect("SP DMA reports populated physical RDRAM ranges");
        invalidate_cached_rdram_range(range);
    }
}

fn invalidate_cached_rdram_range(range: fn64_render::ir::PhysicalRange) {
    if super::super::async_lle_render_pending() {
        // Defer GPU target invalidation until after `join_async_lle_render_task`
        // publishes the parked batch; evicting predecessor targets beforehand
        // breaks candidate generation validation in `publish_raw_dpc`.
        enqueue_pending_gpu_invalidation(range);
        if has_gpu_resident_ranges() {
            remove_gpu_resident_overlapping(range.start().get(), range.end());
        }
        return;
    }
    let invalidated_now = RENDER_BACKEND.with(|cell| {
        let mut backend = cell.borrow_mut();
        let Some(slot) = backend.as_mut() else {
            return true;
        };
        if let Some(active) = slot.try_backend_mut() {
            for pending in drain_pending_gpu_invalidations() {
                let _ = active.invalidate_gpu_resident_rdram_range(pending);
            }
            let _ = active.invalidate_gpu_resident_rdram_range(range);
            true
        } else {
            false
        }
    });
    if !invalidated_now {
        enqueue_pending_gpu_invalidation(range);
    }
    if has_gpu_resident_ranges() {
        remove_gpu_resident_overlapping(range.start().get(), range.end());
    }
}

#[derive(Clone)]
pub(super) struct OwnedValidatedGuestWrite {
    pub(super) range: fn64_render::ir::PhysicalRange,
    pub(super) bytes: std::sync::Arc<[u8]>,
}

pub(super) enum StagedMemberGuestWrite {
    Materialized(OwnedValidatedGuestWrite),
    Deferred(fn64_render::ir::PhysicalRange),
}

pub(super) fn extract_and_validate_member_guest_writes(
    real_len: usize,
    submission: fn64_render::ir::SubmissionIdentity,
    writes: &[fn64_render::ir::CompletedWrite],
    materialize_deferred: bool,
) -> Vec<StagedMemberGuestWrite> {
    let payloads = RENDER_BACKEND.with(|cell| {
        let mut backend = cell.borrow_mut();
        let backend = backend
            .as_mut()
            .expect("copy_committed_guest_writes: no render backend registered");
        backend
            .backend_mut("committed_guest_render_target_bytes")
            .committed_guest_render_target_bytes(submission)
    });

    let mut materialized_count = 0usize;
    let mut deferred_count = 0usize;
    for write in writes {
        if write.content().is_deferred_gpu_resident() {
            deferred_count += 1;
        } else {
            materialized_count += 1;
        }
    }

    assert_eq!(
        payloads.len(),
        materialized_count,
        "the backend committed {} materialized guest render-target write(s) (plus {} deferred) \
         but produced bytes for {} -- a committed write with mismatched payload transport is a \
         backend defect, never a reason to copy a partial rectangle",
        materialized_count,
        deferred_count,
        payloads.len()
    );

    let deferred_payloads = if materialize_deferred && deferred_count > 0 {
        RENDER_BACKEND.with(|cell| {
            let mut backend = cell.borrow_mut();
            let backend = backend
                .as_mut()
                .expect("materialize_pending_deferred_guest_writes: no render backend registered");
            backend
                .backend_mut("materialize_pending_deferred_guest_writes")
                .materialize_pending_deferred_guest_writes(submission)
        })
    } else {
        None
    };
    if let Some(ref deferred) = deferred_payloads {
        assert_eq!(
            deferred.len(),
            deferred_count,
            "the backend materialized {} deferred guest write(s) for {} declared deferred write(s)",
            deferred.len(),
            deferred_count,
        );
    }

    // Convert the host allocation length once at the boundary where the
    // renderer's typed physical layout is matched to this concrete storage.
    // Past this point each prepared value keeps a validated PhysicalRange
    // rather than a raw host index.
    let registered_layout = fn64_render::ir::PhysicalMemoryLayout::try_new(
        u32::try_from(real_len).expect("registered RDRAM exceeds the RDP address width"),
    )
    .expect("registered RDRAM must be a valid physical memory layout");

    let mut mat_iter = payloads.into_iter();
    let mut def_iter = deferred_payloads.map(IntoIterator::into_iter);
    let mut staged = Vec::with_capacity(writes.len());
    for (index, write) in writes.iter().enumerate() {
        let fn64_render::ir::ResourceRegion::Rdram { range, .. } = write.access().region() else {
            panic!(
                "a committed guest render-target write must name an RDRAM region; \
                 commit_guest_render_target_writes admitted a write that does not"
            );
        };
        if write.content().is_deferred_gpu_resident() {
            if let Some(bytes) = def_iter.as_mut().and_then(Iterator::next) {
                let payload_byte_count = u32::try_from(bytes.len())
                    .expect("deferred guest-write payload exceeds the RDP address width");
                assert_eq!(
                    range.layout(),
                    registered_layout,
                    "deferred guest write range [{:#x}, {:#x}) was validated against a different \
                     physical memory layout",
                    range.start().get(),
                    range.end(),
                );
                assert_eq!(
                    range.len(),
                    payload_byte_count,
                    "deferred guest write range [{:#x}, {:#x}) spans {} byte(s) but its \
                     payload is {}",
                    range.start().get(),
                    range.end(),
                    range.len(),
                    bytes.len()
                );
                staged.push(StagedMemberGuestWrite::Materialized(
                    OwnedValidatedGuestWrite { range, bytes },
                ));
            } else {
                staged.push(StagedMemberGuestWrite::Deferred(range));
            }
            continue;
        }
        let bytes = mat_iter
            .next()
            .expect("materialized payload count was checked above");
        let payload_byte_count = u32::try_from(bytes.len())
            .expect("committed guest-write payload exceeds the RDP address width");
        assert_eq!(
            payload_byte_count,
            write.byte_count(),
            "committed guest write #{index} declares {} byte(s) but its payload is {}",
            write.byte_count(),
            bytes.len()
        );
        assert_eq!(
            fn64_render::ir_effect_content_digest(&bytes),
            write.content(),
            "committed guest write #{index}'s payload does not hash to the ContentDigest the \
             backend already committed for it"
        );
        assert_eq!(
            range.layout(),
            registered_layout,
            "committed guest write range [{:#x}, {:#x}) was validated against a different \
             physical memory layout",
            range.start().get(),
            range.end(),
        );
        assert_eq!(
            range.len(),
            payload_byte_count,
            "committed guest write range [{:#x}, {:#x}) spans {} byte(s) but its \
             payload is {}",
            range.start().get(),
            range.end(),
            range.len(),
            bytes.len()
        );
        staged.push(StagedMemberGuestWrite::Materialized(
            OwnedValidatedGuestWrite { range, bytes },
        ));
    }
    staged
}

pub(super) fn apply_owned_validated_guest_writes(
    real: &mut [u8],
    materialized: &[OwnedValidatedGuestWrite],
    deferred_ranges: &[fn64_render::ir::PhysicalRange],
) {
    let census_started = renderer_copyback_census::started();
    if materialized.is_empty() {
        for &range in deferred_ranges {
            record_gpu_resident_range(range);
        }
        return;
    }

    if renderer_copyback_batch_enabled() {
        // A committed write group is one writer transaction. Observing its
        // rows separately repeats catalog snapshot/diff work and exposes
        // intermediate row states that no guest instruction can observe.
        track_rdp_renderer_mutation_ranges(
            real,
            materialized
                .iter()
                .map(|write| (write.range.start().get(), write.range.len())),
            |real| {
                let mut view = fn64_runtime::RdramViewMut::from_storage(real);
                for write in materialized {
                    view.write_logical_bytes(
                        fn64_runtime::RdramAddr::from_offset(write.range.start().get()),
                        &write.bytes,
                    );
                }
            },
        );
    } else {
        for write in materialized {
            track_rdp_renderer_mutation_ranges(
                real,
                [(write.range.start().get(), write.range.len())],
                |real| {
                    fn64_runtime::RdramViewMut::from_storage(real).write_logical_bytes(
                        fn64_runtime::RdramAddr::from_offset(write.range.start().get()),
                        &write.bytes,
                    );
                },
            );
        }
    }
    for write in materialized {
        remove_gpu_resident_fully_covered(write.range.start().get(), write.range.end());
    }
    for &range in deferred_ranges {
        record_gpu_resident_range(range);
    }
    renderer_copyback_census::record(
        census_started,
        materialized.len(),
        materialized.iter().map(|write| write.bytes.len()).sum(),
    );
}

pub(super) fn remove_gpu_resident_overlapping_pub(start: u32, end: u32) {
    remove_gpu_resident_overlapping(start, end);
}

pub(super) fn copy_committed_guest_writes(
    real: &mut [u8],
    submission: fn64_render::ir::SubmissionIdentity,
    writes: &[fn64_render::ir::CompletedWrite],
) {
    let staged = extract_and_validate_member_guest_writes(real.len(), submission, writes, false);
    let mut materialized = Vec::new();
    let mut deferred_ranges = Vec::new();
    for entry in staged {
        match entry {
            StagedMemberGuestWrite::Materialized(write) => materialized.push(write),
            StagedMemberGuestWrite::Deferred(range) => deferred_ranges.push(range),
        }
    }
    apply_owned_validated_guest_writes(real, &materialized, &deferred_ranges);
}
