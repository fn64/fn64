use super::*;

/// One captured raw-DPC source ready for the T4 plan/execute/publish
/// production seam: the exact original command words and their exact
/// source range/kind. Preserves the real capture source and ranges --
/// unlike the legacy `dispatch_captured_raw_rdp` staging path, this never
/// manufactures a synthetic RDRAM suffix.
///
/// Every admitted TMEM load's *source* bytes are declared as
/// `RdramResource::Buffer` regardless of `submission.source()`
/// (`crate::raw_dpc::production_adapter`'s push loop, mirroring real RDP
/// hardware: XBUS changes only where the RDP *command words* come from --
/// DMEM vs. DRAM -- never where `LoadBlock`/`LoadTile`/`LoadTLUT` read their
/// texel data, which is always the RDP's 24-bit physical RDRAM address
/// space). So there is exactly one guest-read byte source, live RDRAM, for
/// both producers; no separate DMEM byte source is needed or correct here.
pub(super) struct SessionRawDpcSource {
    pub(super) submission: fn64_render::OwnedRawDpcSubmission,
    /// START and END as the registers have them. The submission's own ends are
    /// offsets in DMEM where an XBUS range wraps.
    pub(super) range: core::ops::Range<u32>,
}

pub(super) fn build_owned_raw_dpc_capture_with_segment_syncs(
    real: &[u8],
    submission: fn64_render::OwnedRawDpcSubmission,
    segment_full_syncs: &[usize],
    token: u64,
) -> (fn64_render::OwnedRawDpcCapture, usize) {
    let memory_layout = fn64_render::ir::PhysicalMemoryLayout::try_new(
        u32::try_from(real.len()).expect("registered RDRAM allocation fits a u32 byte length"),
    )
    .unwrap_or_else(|error| panic!("build_task_batch_capture: {error}"));
    let words = submission.command_words();
    maybe_dump_session_raw_dpc(&submission, &words, real);
    let total_full_sync_sites: usize = segment_full_syncs.iter().copied().sum();
    if total_full_sync_sites > 0 {
        with_host(|host| {
            host.device_fabric
                .preflight_dp_full_sync(fn64_runtime::Cycles::new(1))
        })
        .unwrap_or_else(|error| panic!("task-batch DP FullSync completion: {error}"));
    }
    let capture = if !submission.is_ring_wrapped() {
        let cmd_end =
            fn64_render::ir::TemporalBoundary::new(token, fn64_render::ir::DpInterruptState::Clear);
        if total_full_sync_sites == 0 {
            fn64_render::OwnedRawDpcCapture::new(submission, memory_layout, token, cmd_end)
        } else {
            let boundaries = (0..total_full_sync_sites)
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
                submission,
                memory_layout,
                token,
                cmd_end,
                boundaries,
            )
        }
    } else {
        let mut cursor = token;
        let mut chunk_timelines = Vec::with_capacity(segment_full_syncs.len());
        let mut full_sync_boundaries = Vec::with_capacity(total_full_sync_sites);
        for &sites in segment_full_syncs {
            let cmd_end = fn64_render::ir::TemporalBoundary::new(
                cursor,
                fn64_render::ir::DpInterruptState::Clear,
            );
            cursor = cursor
                .checked_add(1)
                .expect("ring-wrapped DPC sequence overflow");
            for _ in 0..sites {
                let sync_seq = cursor;
                let intr_seq = cursor
                    .checked_add(1)
                    .expect("ring-wrapped DPC FullSync sequence overflow");
                cursor = cursor
                    .checked_add(2)
                    .expect("ring-wrapped DPC FullSync sequence overflow");
                full_sync_boundaries.push(fn64_render::ir::FullSyncBoundary::new(
                    sync_seq,
                    intr_seq,
                    fn64_render::ir::DpInterruptState::Clear,
                    fn64_render::ir::DpInterruptState::Clear,
                ));
            }
            chunk_timelines.push(fn64_render::RawDpcChunkTimeline::new(cmd_end, sites));
        }
        fn64_render::OwnedRawDpcCapture::try_with_chunk_timelines(
            submission,
            memory_layout,
            token,
            chunk_timelines,
            full_sync_boundaries,
        )
        .unwrap_or_else(|error| panic!("ring-wrapped OwnedRawDpcCapture rejected: {error:?}"))
    };
    (capture, total_full_sync_sites)
}

pub(super) fn build_task_batch_capture(
    real: &[u8],
    stream: ClosedDpStream,
    token: u64,
) -> (
    fn64_render::OwnedRawDpcCapture,
    Vec<RspRdpObservationKind>,
    usize,
) {
    let (submission, segment_full_syncs, observations) = stream.into_submission_and_metadata();
    let (capture, full_sync_sites) = build_owned_raw_dpc_capture_with_segment_syncs(
        real,
        submission,
        &segment_full_syncs,
        token,
    );
    (capture, observations, full_sync_sites)
}

pub(super) fn capture_task_batch_guest_reads(
    planned: &fn64_render::PlannedRawDpcSubmission,
    real: &[u8],
    history: &fn64_audio::rsp::runtime::RspDeferredDpcHistory,
    boundaries: &[CommandReadEpochBoundary],
) -> fn64_render::ir::DeferredGuestReadCapture {
    fn64_render::ir::DeferredGuestReadCapture::new(
        planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                let range = read.range();
                let epoch = resolve_guest_read_epoch(*read, boundaries, history.current_epoch());
                let bytes = if epoch == history.current_epoch() {
                    fn64_runtime::RdramView::from_storage(real).read_logical_bytes(
                        fn64_runtime::RdramAddr::from_offset(range.start().get()),
                        range.len(),
                    )
                } else {
                    read_historical_logical_bytes(history, epoch, real, range)
                };
                fn64_render::ir::CapturedGuestRead::try_new(*read, bytes)
                    .unwrap_or_else(|error| panic!("CapturedGuestRead::try_new: {error}"))
            })
            .collect(),
    )
}

fn resolve_guest_read_epoch(
    read: fn64_render::ir::DeferredGuestRead,
    boundaries: &[CommandReadEpochBoundary],
    current_epoch: fn64_audio::rsp::runtime::RspRdramReadEpoch,
) -> fn64_audio::rsp::runtime::RspRdramReadEpoch {
    match read.moment() {
        fn64_render::ir::GuestReadMoment::PacketSnapshot => current_epoch,
        fn64_render::ir::GuestReadMoment::CommandCompletion(moment) => {
            assert_eq!(
                moment.stream_index(),
                0,
                "one coalesced RSP DPC run must produce exactly one raw-DPC stream"
            );
            let index = boundaries.partition_point(|boundary| {
                boundary.command_end_byte_offset < moment.command_end_byte_offset()
            });
            boundaries
                .get(index)
                .unwrap_or_else(|| {
                    panic!(
                        "raw-DPC command ending at stream byte {} lies beyond the final RSP DPC END boundary {}",
                        moment.command_end_byte_offset(),
                        boundaries
                            .last()
                            .map_or(0, |boundary| boundary.command_end_byte_offset)
                    )
                })
                .read_epoch
        }
    }
}

fn read_historical_logical_bytes(
    history: &fn64_audio::rsp::runtime::RspDeferredDpcHistory,
    epoch: fn64_audio::rsp::runtime::RspRdramReadEpoch,
    final_storage: &[u8],
    range: fn64_render::ir::PhysicalRange,
) -> Vec<u8> {
    let logical_start = usize::try_from(range.start().get())
        .expect("guest-read physical start fits the host address space");
    let logical_end =
        usize::try_from(range.end()).expect("guest-read physical end fits the host address space");
    let storage_start = logical_start & !3;
    let storage_end = logical_end
        .checked_add(3)
        .expect("guest-read storage hull overflow")
        & !3;
    let mut storage = vec![0; storage_end - storage_start];
    history
        .copy_storage_at(epoch, final_storage, storage_start, &mut storage)
        .unwrap_or_else(|error| panic!("historical RSP guest read rejected: {error:?}"));
    if storage_start == logical_start && storage_end == logical_end {
        for word in storage.chunks_exact_mut(4) {
            word.reverse();
        }
        return storage;
    }
    (logical_start..logical_end)
        .map(|address| {
            let storage_address = address ^ 3;
            storage[storage_address - storage_start]
        })
        .collect()
}

/// Task-scoped immutable payload sharing for exact physical guest-read ranges.
///
/// The guest coroutine remains suspended from planning through finalization,
/// and renderer publication begins only after every capture is complete.
/// Therefore no guest or renderer write can interleave two bindings of the
/// same range in this arena; both descriptors observe the same transaction
/// preimage while retaining their independent operation/access identities.
pub(super) struct TaskGuestReadCaptureArena<'a> {
    view: fn64_runtime::RdramView<'a>,
    final_storage: &'a [u8],
    history: &'a fn64_audio::rsp::runtime::RspDeferredDpcHistory,
    payloads: std::collections::HashMap<
        (
            fn64_audio::rsp::runtime::RspRdramReadEpoch,
            fn64_render::ir::PhysicalRange,
        ),
        fn64_render::ir::CapturedGuestReadPayload,
    >,
}

impl<'a> TaskGuestReadCaptureArena<'a> {
    pub(super) fn new(
        real: &'a [u8],
        history: &'a fn64_audio::rsp::runtime::RspDeferredDpcHistory,
    ) -> Self {
        Self {
            view: fn64_runtime::RdramView::from_storage(real),
            final_storage: real,
            history,
            payloads: std::collections::HashMap::new(),
        }
    }

    pub(super) fn capture(
        &mut self,
        plan: &fn64_render::ir::DeferredGuestReadPlan,
        boundaries: &[CommandReadEpochBoundary],
    ) -> fn64_render::ir::DeferredGuestReadCapture {
        let view = self.view;
        fn64_render::ir::DeferredGuestReadCapture::new(
            plan.reads()
                .iter()
                .map(|read| {
                    let range = read.range();
                    let raw_epoch =
                        resolve_guest_read_epoch(*read, boundaries, self.history.current_epoch());
                    let current_epoch = self.history.current_epoch();
                    let epoch = if raw_epoch == current_epoch {
                        current_epoch
                    } else {
                        let logical_start = usize::try_from(range.start().get())
                            .expect("guest-read physical start fits the host address space");
                        let logical_end = usize::try_from(range.end())
                            .expect("guest-read physical end fits the host address space");
                        let storage_start = logical_start & !3;
                        let storage_end = logical_end
                            .checked_add(3)
                            .expect("guest-read storage hull overflow")
                            & !3;
                        if self
                            .history
                            .has_writes_after(raw_epoch, storage_start, storage_end)
                        {
                            raw_epoch
                        } else {
                            current_epoch
                        }
                    };
                    let payload = self.payloads.entry((epoch, range)).or_insert_with(|| {
                        let bytes = if epoch == current_epoch {
                            view.read_logical_bytes(
                                fn64_runtime::RdramAddr::from_offset(range.start().get()),
                                range.len(),
                            )
                        } else {
                            read_historical_logical_bytes(
                                self.history,
                                epoch,
                                self.final_storage,
                                range,
                            )
                        };
                        fn64_render::ir::CapturedGuestReadPayload::try_new(*read, bytes)
                            .unwrap_or_else(|error| {
                                panic!("CapturedGuestReadPayload::try_new: {error}")
                            })
                    });
                    fn64_render::ir::CapturedGuestRead::try_from_payload(*read, payload)
                        .unwrap_or_else(|error| {
                            panic!("CapturedGuestRead::try_from_payload: {error}")
                        })
                })
                .collect(),
        )
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
