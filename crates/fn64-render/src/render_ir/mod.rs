//! Narrow adapters between fn64's existing raw-DPC capture and render IR.
//!
//! This module translates one already validated, owned capture. It neither
//! decides when a DPC transaction commits nor applies bytes to guest memory;
//! those remain ABI/runtime-owner responsibilities.

use fn64_render_ir::{
    AccessMode, CompletedWrite, ContentDigest, DecodedTicket, DeferredGuestReadCapture,
    DeferredGuestReadPlan, DmemRange, DramCommandChunk, DramCommandStream, EffectIdentity,
    FullSyncBoundary, GpuCompleteTicket, GuestCommittedTicket, GuestReadCommandMoment,
    QueueIdentity, RawCommandStream, ResourceAccess, ResourceJournal, ResourceRegion,
    SubmissionIdentity, TemporalBoundary, ValidationError, WorkloadAdmission,
    WorkloadPacketPreflight, WorkloadRecord, XbusCommandChunk, XbusCommandStream,
};

use crate::{OwnedRawDpcCapture, OwnedRawDpcSubmission, RawDpcChunkTimeline, RawDpcSource};

pub use production::{
    new_raw_dpc_roles, BackendPreparedRawDpc, BoundSubmittedRawDpc, CommittedRawDpcOutcome,
    ExactRawDpcPlanVisitor, ExactRawDpcPlanWriter, ExactValidatedRawDpcPlan, GuestCommittedRawDpc,
    NeutralColor4, NeutralColorImage, NeutralCombineParams, NeutralConvert, NeutralFillColor,
    NeutralImageFormat, NeutralKeyGb, NeutralKeyR, NeutralOtherMode, NeutralPixelSize, NeutralPrimColor, NeutralPrimDepth, NeutralScissor,
    NeutralTextureImage, NeutralTileAddressMode, NeutralTileDescriptor, NeutralTileSize,
    NeutralTmemTransferPhysicalWord, NeutralTmemTransferWord, NeutralTriangleVertex,
    PlannedRawDpcSubmission, RawDpcAbiSession, RawDpcBackendAuthority, RawDpcCommandLocation,
    RawDpcCoordinator, RawDpcExecutionBatch, RawDpcExecutionView, RawDpcIrCapability,
    RawDpcPlanRequest, RawDpcRetirementHandle, RawDpcRetirementStage, RawDpcSemanticCommandRef,
    RawDpcTerminalOutcome, RdpFillRectangleCommand, RdpFullSyncSite, RdpStateCommand,
    RdpStateIdentity, RdpTriangleCommand, ReadyPublication, ReadyRawDpcCommitCapsule,
    RectViewportPixels, ReservedImageFormat, TmemLoadEpoch, TmemLoadKind, TmemLoadSemantics, TmemLoadShape,
    TmemTransferLayout, TriangleAccessSpan, TriangleSource,
};

/// Convert one exact owned raw-DPC capture into the move-only IR decode state.
///
/// Capture validation has already proved the source range and payload length.
/// Packet construction adds the installed-memory proof, exact command decode,
/// temporal observation, resource journal, and content identity. The result is
/// ephemeral input: callers may derive a content-silent [`WorkloadRecord`] for
/// replay, but durable semantic publication uses
/// [`CommittedSemanticWorkloadRecord`] and architectural observations remain
/// forbidden until the surrounding DPC transaction commits.
pub fn decode_raw_dpc_capture(
    memory_layout: fn64_render_ir::PhysicalMemoryLayout,
    transaction_sequence: u64,
    capture: OwnedRawDpcSubmission,
    cmd_end: TemporalBoundary,
    full_sync_boundaries: Vec<FullSyncBoundary>,
    journal: ResourceJournal,
) -> Result<DecodedTicket, ValidationError> {
    preflight_raw_dpc_capture(
        memory_layout,
        transaction_sequence,
        capture,
        cmd_end,
        full_sync_boundaries,
        journal,
    )?
    .finalize(DeferredGuestReadCapture::empty())
}

/// Packet state before the ABI/memory owner captures renderer-selected guest
/// reads. It owns commands and semantic metadata but is not an admitted
/// packet, ticket, or replay record.
#[derive(Debug)]
pub struct IrRawDpcPacketPreflight {
    packet: WorkloadPacketPreflight,
}

impl IrRawDpcPacketPreflight {
    pub const fn guest_read_plan(&self) -> &DeferredGuestReadPlan {
        self.packet.guest_read_plan()
    }

    /// Consume preflight plus one owned ABI capture. This is the only step
    /// that can produce the retained packet/ticket.
    pub fn finalize(
        self,
        capture: DeferredGuestReadCapture,
    ) -> Result<DecodedTicket, ValidationError> {
        Ok(DecodedTicket::new(self.packet.finalize(capture)?))
    }
}

/// Decode and own command bytes from one complete [`OwnedRawDpcCapture`]
/// (single-segment or ring-wrapped), deriving the exact renderer-neutral guest
/// read plan without retaining or reading guest memory.
pub fn preflight_owned_raw_dpc_capture(
    capture: &OwnedRawDpcCapture,
    journal: ResourceJournal,
) -> Result<IrRawDpcPacketPreflight, ValidationError> {
    preflight_raw_dpc_capture_with_timelines_impl(
        capture.memory_layout(),
        capture.transaction_sequence(),
        capture.submission(),
        capture.chunk_timelines(),
        capture.full_sync_boundaries(),
        journal,
        None,
    )
}

pub(crate) fn preflight_owned_raw_dpc_capture_with_guest_read_command_moments(
    capture: &OwnedRawDpcCapture,
    journal: ResourceJournal,
    moments: &[GuestReadCommandMoment],
) -> Result<IrRawDpcPacketPreflight, ValidationError> {
    preflight_raw_dpc_capture_with_timelines_impl(
        capture.memory_layout(),
        capture.transaction_sequence(),
        capture.submission(),
        capture.chunk_timelines(),
        capture.full_sync_boundaries(),
        journal,
        Some(moments),
    )
}

/// Decode and own command bytes, then derive the exact renderer-neutral guest
/// read plan without retaining or reading guest memory.
pub fn preflight_raw_dpc_capture(
    memory_layout: fn64_render_ir::PhysicalMemoryLayout,
    transaction_sequence: u64,
    capture: OwnedRawDpcSubmission,
    cmd_end: TemporalBoundary,
    full_sync_boundaries: Vec<FullSyncBoundary>,
    journal: ResourceJournal,
) -> Result<IrRawDpcPacketPreflight, ValidationError> {
    assert!(
        !capture.is_ring_wrapped(),
        "ring-wrapped submissions must be preflighted via preflight_owned_raw_dpc_capture"
    );
    let timelines = [RawDpcChunkTimeline::new(
        cmd_end,
        full_sync_boundaries.len(),
    )];
    preflight_raw_dpc_capture_with_timelines_impl(
        memory_layout,
        transaction_sequence,
        &capture,
        &timelines,
        &full_sync_boundaries,
        journal,
        None,
    )
}

fn preflight_raw_dpc_capture_with_timelines_impl(
    memory_layout: fn64_render_ir::PhysicalMemoryLayout,
    transaction_sequence: u64,
    submission: &OwnedRawDpcSubmission,
    chunk_timelines: &[RawDpcChunkTimeline],
    full_sync_boundaries: &[FullSyncBoundary],
    journal: ResourceJournal,
    moments: Option<&[GuestReadCommandMoment]>,
) -> Result<IrRawDpcPacketPreflight, ValidationError> {
    let segments = submission.segments();
    assert_eq!(
        segments.len(),
        chunk_timelines.len(),
        "chunk timeline count must match submission segment count"
    );
    let stream = match submission.source() {
        RawDpcSource::Rdram => {
            let all_words = submission.command_words();
            let mut word_cursor = 0usize;
            let mut sync_cursor = 0usize;
            let mut chunks = Vec::with_capacity(segments.len());
            for (segment, timeline) in segments.iter().zip(chunk_timelines) {
                let word_len = segment.byte_len() as usize / size_of::<u32>();
                let chunk_words = all_words[word_cursor..word_cursor + word_len].to_vec();
                word_cursor += word_len;
                let sync_end = sync_cursor + timeline.full_sync_count();
                let chunk_syncs = full_sync_boundaries[sync_cursor..sync_end].to_vec();
                sync_cursor = sync_end;
                chunks.push(DramCommandChunk::try_new(
                    memory_layout.range(segment.start(), segment.end())?,
                    chunk_words,
                    timeline.cmd_end(),
                    chunk_syncs,
                )?);
            }
            let built = if submission.is_ring_wrapped() {
                DramCommandStream::try_new_ring_wrapped(chunks)?
            } else {
                DramCommandStream::try_new(chunks)?
            };
            RawCommandStream::Dram(built)
        }
        RawDpcSource::XbusDmem => {
            let all_bytes = submission
                .xbus_payload()
                .expect("validated XBUS capture owns its sole byte image");
            let mut byte_cursor = 0usize;
            let mut sync_cursor = 0usize;
            let mut chunks = Vec::with_capacity(segments.len());
            for (segment, timeline) in segments.iter().zip(chunk_timelines) {
                let byte_len = segment.byte_len() as usize;
                let chunk_bytes = all_bytes[byte_cursor..byte_cursor + byte_len].to_vec();
                byte_cursor += byte_len;
                let sync_end = sync_cursor + timeline.full_sync_count();
                let chunk_syncs = full_sync_boundaries[sync_cursor..sync_end].to_vec();
                sync_cursor = sync_end;
                chunks.push(XbusCommandChunk::try_new(
                    DmemRange::try_new(segment.start(), segment.end())?,
                    chunk_bytes,
                    timeline.cmd_end(),
                    chunk_syncs,
                )?);
            }
            let built = if submission.is_ring_wrapped() {
                XbusCommandStream::try_new_ring_wrapped(chunks)?
            } else {
                XbusCommandStream::try_new(chunks)?
            };
            RawCommandStream::Xbus(built)
        }
    };
    let admission = WorkloadAdmission::RawDpc {
        transaction_sequence,
    };
    let packet = if let Some(moments) = moments {
        WorkloadPacketPreflight::try_new_with_guest_read_command_moments(
            memory_layout,
            admission,
            vec![stream],
            journal,
            moments,
        )?
    } else {
        WorkloadPacketPreflight::try_new(memory_layout, admission, vec![stream], journal)?
    };
    Ok(IrRawDpcPacketPreflight { packet })
}

/// Shared fast 128-bit content identity (XXH3-128) for bytes produced by a
/// renderer and rechecked by the guest-memory owner before copyback.
pub fn ir_effect_content_digest(bytes: &[u8]) -> fn64_render_ir::FastContentDigest {
    fn64_render_ir::effect_content_digest(bytes)
}

/// Exact ABI-owned live-memory transaction preimage bound to one submitted workload.
///
/// This value is an identity, not guest-memory authority. The ABI owner keeps
/// the exclusive live allocation borrow and compares this complete binding
/// again before it issues a guest receipt or copies a byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrGuestMemoryPreimage {
    queue: QueueIdentity,
    transaction_ordinal: u64,
    submission: SubmissionIdentity,
    submission_ordinal: u64,
    byte_len: u32,
    content: ContentDigest,
}

impl IrGuestMemoryPreimage {
    pub fn try_capture(
        queue: QueueIdentity,
        transaction_ordinal: u64,
        submission: SubmissionIdentity,
        submission_ordinal: u64,
        bytes: &[u8],
    ) -> Result<Self, ValidationError> {
        let byte_len =
            u32::try_from(bytes.len()).map_err(|_| ValidationError::NumericOverflow {
                field: "IR guest-memory preimage byte length",
            })?;
        Ok(Self {
            queue,
            transaction_ordinal,
            submission,
            submission_ordinal,
            byte_len,
            content: ContentDigest::hash(b"fn64.render.ir-guest-preimage.v1\0", &[bytes]),
        })
    }

    pub const fn queue(self) -> QueueIdentity {
        self.queue
    }

    pub const fn transaction_ordinal(self) -> u64 {
        self.transaction_ordinal
    }

    pub const fn submission(self) -> SubmissionIdentity {
        self.submission
    }

    pub const fn submission_ordinal(self) -> u64 {
        self.submission_ordinal
    }

    pub const fn byte_len(self) -> u32 {
        self.byte_len
    }

    pub const fn content(self) -> ContentDigest {
        self.content
    }
}

/// Owned immutable guest snapshot supplied by the ABI live-memory owner.
///
/// Capturing this image does not release or replace the owner's exclusive
/// borrow of the matching live allocation.
#[derive(Debug)]
pub struct IrGuestMemorySnapshot {
    preimage: IrGuestMemoryPreimage,
    bytes: Box<[u8]>,
}

impl IrGuestMemorySnapshot {
    pub fn try_capture(
        queue: QueueIdentity,
        transaction_ordinal: u64,
        submission: SubmissionIdentity,
        submission_ordinal: u64,
        bytes: &[u8],
    ) -> Result<Self, ValidationError> {
        Ok(Self {
            preimage: IrGuestMemoryPreimage::try_capture(
                queue,
                transaction_ordinal,
                submission,
                submission_ordinal,
                bytes,
            )?,
            bytes: bytes.to_vec().into_boxed_slice(),
        })
    }

    pub const fn preimage(&self) -> IrGuestMemoryPreimage {
        self.preimage
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Durable semantic publication proven to occur after guest copyback.
///
/// [`WorkloadRecord`] remains content-silent replay data and can be created
/// from any packet. This wrapper is the publication type: its private fields
/// can be populated only from a [`GuestCommittedTicket`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedSemanticWorkloadRecord {
    replay: WorkloadRecord,
    queue: QueueIdentity,
    ordinal: u64,
    submission: SubmissionIdentity,
    backend_effects: EffectIdentity,
    guest_effects: EffectIdentity,
}

impl CommittedSemanticWorkloadRecord {
    pub fn from_committed(ticket: &GuestCommittedTicket) -> Self {
        Self {
            replay: WorkloadRecord::from_packet(ticket.packet()),
            queue: ticket.queue(),
            ordinal: ticket.ordinal(),
            submission: ticket.submission(),
            backend_effects: ticket.backend_effect_identity(),
            guest_effects: ticket.guest_effect_identity(),
        }
    }

    pub const fn replay_record(&self) -> &WorkloadRecord {
        &self.replay
    }

    pub const fn queue(&self) -> QueueIdentity {
        self.queue
    }

    pub const fn ordinal(&self) -> u64 {
        self.ordinal
    }

    pub const fn submission(&self) -> SubmissionIdentity {
        self.submission
    }

    pub const fn backend_effect_identity(&self) -> EffectIdentity {
        self.backend_effects
    }

    pub const fn guest_effect_identity(&self) -> EffectIdentity {
        self.guest_effects
    }
}

/// Exact RDRAM bytes staged by a renderer after backend completion.
///
/// This is data, not commit authority. The guest-memory owner must recompute
/// [`Self::completed_write`] and match it to the backend receipt before using
/// [`Self::bytes`] for copyback.
#[derive(Debug, PartialEq, Eq)]
pub struct StagedIrRdramWrite {
    access: ResourceAccess,
    bytes: Box<[u8]>,
}

impl StagedIrRdramWrite {
    pub fn try_new(access: ResourceAccess, bytes: Vec<u8>) -> Result<Self, ValidationError> {
        if !matches!(access.region(), ResourceRegion::Rdram { .. }) {
            return Err(ValidationError::EffectAccessMismatch {
                field: "staged RDRAM write",
                index: 0,
            });
        }
        if !matches!(access.mode(), AccessMode::Write | AccessMode::ReadWrite) {
            return Err(ValidationError::EffectForReadOnlyAccess);
        }
        let actual = u32::try_from(bytes.len()).map_err(|_| ValidationError::NumericOverflow {
            field: "staged RDRAM write byte length",
        })?;
        let expected = access.region().declared_bytes();
        if actual != expected {
            return Err(ValidationError::EffectByteCountMismatch { expected, actual });
        }
        Ok(Self {
            access,
            bytes: bytes.into_boxed_slice(),
        })
    }

    pub const fn access(&self) -> ResourceAccess {
        self.access
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn completed_write(&self) -> CompletedWrite {
        CompletedWrite::try_from_bytes(self.access, &self.bytes)
            .expect("staged RDRAM write construction proved its access and exact byte count")
    }
}

/// Receipt-validated backend effects plus exact guest bytes still awaiting
/// the separately owned guest-commit authority.
///
/// Completions are move-only, so one completion cannot be committed twice.
///
/// ```compile_fail
/// use fn64_render::IrRawDpcBackendCompletion;
/// # fn completion() -> IrRawDpcBackendCompletion { unimplemented!() }
/// # fn commit(_: IrRawDpcBackendCompletion) {}
/// let completion = completion();
/// commit(completion);
/// commit(completion);
/// ```
#[derive(Debug)]
pub struct IrRawDpcBackendCompletion {
    ticket: GpuCompleteTicket,
    guest_preimage: IrGuestMemoryPreimage,
    staged_guest_writes: Box<[StagedIrRdramWrite]>,
}

impl IrRawDpcBackendCompletion {
    pub fn try_new(
        ticket: GpuCompleteTicket,
        guest_preimage: IrGuestMemoryPreimage,
        staged_guest_writes: Vec<StagedIrRdramWrite>,
    ) -> Result<Self, ValidationError> {
        let expected = ticket
            .backend_writes()
            .iter()
            .copied()
            .filter(|effect| effect.access().region().is_guest_visible())
            .collect::<Vec<_>>();
        if expected.len() != staged_guest_writes.len() {
            return Err(ValidationError::EffectCountMismatch {
                field: "staged guest write",
                expected: expected.len(),
                actual: staged_guest_writes.len(),
            });
        }
        for (index, (expected, staged)) in expected.iter().zip(&staged_guest_writes).enumerate() {
            if *expected != staged.completed_write() {
                return Err(ValidationError::EffectAccessMismatch {
                    field: "staged guest write",
                    index,
                });
            }
        }
        Ok(Self {
            ticket,
            guest_preimage,
            staged_guest_writes: staged_guest_writes.into_boxed_slice(),
        })
    }

    pub const fn ticket(&self) -> &GpuCompleteTicket {
        &self.ticket
    }

    pub fn staged_guest_writes(&self) -> &[StagedIrRdramWrite] {
        &self.staged_guest_writes
    }

    pub const fn guest_preimage(&self) -> IrGuestMemoryPreimage {
        self.guest_preimage
    }

    pub fn into_parts(
        self,
    ) -> (
        GpuCompleteTicket,
        IrGuestMemoryPreimage,
        Box<[StagedIrRdramWrite]>,
    ) {
        (self.ticket, self.guest_preimage, self.staged_guest_writes)
    }
}

/// T0 neutral production raw-DPC seam: opaque capture/plan/capability/outcome
/// types, the planned -> finalized -> bound typestates, and the exact-once
/// retirement vocabulary described in
/// `docs/RENDER-WGPU-PORT-PLAN.md`'s production-dispatch slice.
///
/// Every sealed type here is `pub` only because it must be nameable at the
/// `fn64-render` <-> `fn64-render-wgpu` trait boundary. Fields, constructors,
/// and destructuring stay private to this module: `production::` is the sole
/// authority that can build or take apart a sealed value. A backend crosses
/// that boundary only through the named consuming, authority-gated
/// transitions -- there is no `Any`, `TypeId`, downcast, or `FnOnce` escape
/// hatch anywhere in this module.
mod production;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
