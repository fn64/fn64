use core::num::NonZeroU32;
use std::borrow::Cow;

use sha2::{Digest, Sha256};

use crate::{
    guest_read::CapturedGuestReadRecordContent, AccessMode, AccessPurpose, CmdEndOccurrence,
    ContentDigest, DmemRange, DpInterruptState, FullSyncOccurrence, GuestReadPlanIdentity,
    GuestReadSetIdentity, HostResource, JournalIdentity, MicrocodeAdmissionIdentity, OperationId,
    PhysicalMemoryLayout, RawCommandStream, RawStreamContinuity, RawStreamIdentity, RawStreamKind,
    RawStreamSourceRange, RdramResource, RecordIdentity, ResourceAccess, ResourceJournal,
    ResourceJournalLimits, ResourceRegion, TmemRange, ValidationError, WorkloadAdmission,
    WorkloadIdentity, WorkloadPacket,
};

pub const WORKLOAD_RECORD_SCHEMA: &str = "fn64.render-ir.record.v3";
pub const MAX_WORKLOAD_RECORD_BYTES: usize = 8 * 1024 * 1024;

/// Operation id, mode and purpose tags, then the largest region encoding
/// (`encode_region`: two tags, a u64 id and a u32 length).
const MAX_ENCODED_ACCESS_BYTES: usize = 4 + 1 + 1 + 2 + 8 + 4;
// A full journal must leave at least a third of a record for its streams.
const _: () = assert!(
    crate::MAX_RESOURCE_ACCESSES * MAX_ENCODED_ACCESS_BYTES <= MAX_WORKLOAD_RECORD_BYTES / 3 * 2
);
const MAGIC: &[u8; 8] = b"F64RIR03";
const VERSION: u16 = 3;
const INTEGRITY_BYTES: usize = 32;
const CMD_END_RECORD_BYTES: usize = 4 + 8 + 4 + 1;
const RING_WRAPPED_CMD_END_RECORD_BYTES: usize = 4 + CMD_END_RECORD_BYTES;
const FULL_SYNC_RECORD_BYTES: usize = 5 * 4 + 2 * 8 + 2;
const MIN_RAW_STREAM_RECORD_BYTES: usize = 1 + 32 + 3 * 4 + 4 + CMD_END_RECORD_BYTES + 4;

fn encode_stream_kind_and_continuity(kind: RawStreamKind, continuity: RawStreamContinuity) -> u8 {
    match (kind, continuity) {
        (RawStreamKind::Dram, RawStreamContinuity::Contiguous) => 1,
        (RawStreamKind::Xbus, RawStreamContinuity::Contiguous) => 2,
        (RawStreamKind::Dram, RawStreamContinuity::RingWrapped) => 3,
        (RawStreamKind::Xbus, RawStreamContinuity::RingWrapped) => 4,
    }
}

fn decode_stream_kind_and_continuity(
    tag: u8,
) -> Result<(RawStreamKind, RawStreamContinuity), ValidationError> {
    match tag {
        1 => Ok((RawStreamKind::Dram, RawStreamContinuity::Contiguous)),
        2 => Ok((RawStreamKind::Xbus, RawStreamContinuity::Contiguous)),
        3 => Ok((RawStreamKind::Dram, RawStreamContinuity::RingWrapped)),
        4 => Ok((RawStreamKind::Xbus, RawStreamContinuity::RingWrapped)),
        _ => Err(ValidationError::RecordInvalidTag {
            field: "raw stream kind",
            tag,
        }),
    }
}

/// Content-silent metadata for one raw stream. Payload bytes are represented
/// solely by `identity` and must be supplied separately to replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawStreamRecord {
    kind: RawStreamKind,
    continuity: RawStreamContinuity,
    identity: RawStreamIdentity,
    start: u32,
    end: u32,
    byte_len: u32,
    chunk_starts: Box<[u32]>,
    cmd_ends: Box<[CmdEndOccurrence]>,
    full_syncs: Box<[FullSyncOccurrence]>,
}

impl RawStreamRecord {
    fn from_stream(stream: &RawCommandStream) -> Self {
        let (start, end) = stream.source_bounds();
        let chunk_starts: Box<[u32]> = stream
            .chunk_source_ranges()
            .into_iter()
            .map(RawStreamSourceRange::start)
            .collect();
        Self {
            kind: stream.kind(),
            continuity: stream.continuity(),
            identity: stream.identity(),
            start,
            end,
            byte_len: stream.byte_len(),
            chunk_starts,
            cmd_ends: stream.cmd_end_occurrences().into(),
            full_syncs: stream.full_sync_occurrences().into(),
        }
    }

    pub const fn kind(&self) -> RawStreamKind {
        self.kind
    }

    pub const fn continuity(&self) -> RawStreamContinuity {
        self.continuity
    }

    pub const fn identity(&self) -> RawStreamIdentity {
        self.identity
    }

    pub const fn start(&self) -> u32 {
        self.start
    }

    pub const fn end(&self) -> u32 {
        self.end
    }

    pub const fn byte_len(&self) -> u32 {
        self.byte_len
    }

    pub fn chunk_ranges(&self) -> Vec<RawStreamSourceRange> {
        self.chunk_starts
            .iter()
            .copied()
            .zip(self.cmd_ends.iter())
            .map(|(start, boundary)| RawStreamSourceRange::new(start, boundary.source_address))
            .collect()
    }

    pub fn cmd_end_occurrences(&self) -> &[CmdEndOccurrence] {
        &self.cmd_ends
    }

    pub fn full_sync_occurrences(&self) -> &[FullSyncOccurrence] {
        &self.full_syncs
    }

    fn matches(&self, stream: &RawCommandStream) -> bool {
        self.kind == stream.kind()
            && self.continuity == stream.continuity()
            && self.identity == stream.identity()
            && (self.start, self.end) == stream.source_bounds()
            && self.byte_len == stream.byte_len()
            && self.chunk_ranges() == stream.chunk_source_ranges()
            && self.cmd_ends.as_ref() == stream.cmd_end_occurrences()
            && self.full_syncs.as_ref() == stream.full_sync_occurrences()
    }

    fn validate(&self, memory_layout: PhysicalMemoryLayout) -> Result<(), ValidationError> {
        if self.cmd_ends.is_empty() {
            return Err(invalid("raw stream CMD_END list", "list is empty"));
        }
        if self.chunk_starts.len() != self.cmd_ends.len() {
            return Err(invalid(
                "raw stream chunk starts",
                "chunk start count does not match CMD_END count",
            ));
        }
        match self.continuity {
            RawStreamContinuity::Contiguous => {
                if self.start >= self.end || self.end - self.start != self.byte_len {
                    return Err(invalid(
                        "raw stream bounds",
                        format!(
                            "[{:#x}, {:#x}) does not describe {} bytes",
                            self.start, self.end, self.byte_len
                        ),
                    ));
                }
                match self.kind {
                    RawStreamKind::Dram => {
                        memory_layout
                            .range(self.start, self.end)?
                            .require_alignment(8)?;
                    }
                    RawStreamKind::Xbus => {
                        DmemRange::try_new(self.start, self.end)?.require_alignment(8)?;
                    }
                }
            }
            RawStreamContinuity::RingWrapped => {
                if self.byte_len == 0
                    || !self.byte_len.is_multiple_of(8)
                    || self.byte_len as usize > crate::MAX_RAW_STREAM_BYTES
                {
                    return Err(invalid(
                        "raw stream length",
                        format!(
                            "ring-wrapped stream byte length {} is invalid",
                            self.byte_len
                        ),
                    ));
                }
            }
        }
        let mut chunk_stream_starts = Vec::with_capacity(self.cmd_ends.len());
        let mut total_chunk_bytes = 0_u32;
        let mut has_wrap = false;
        for (index, (&chunk_start, boundary)) in self
            .chunk_starts
            .iter()
            .zip(self.cmd_ends.iter())
            .enumerate()
        {
            if boundary.chunk_index as usize != index {
                return Err(invalid(
                    "raw stream CMD_END index",
                    format!("entry {index} names chunk {}", boundary.chunk_index),
                ));
            }
            if chunk_start >= boundary.source_address {
                return Err(invalid(
                    "raw stream chunk bounds",
                    format!(
                        "chunk {index} [{:#x}, {:#x}) is empty or reversed",
                        chunk_start, boundary.source_address
                    ),
                ));
            }
            match self.kind {
                RawStreamKind::Dram => {
                    memory_layout
                        .range(chunk_start, boundary.source_address)?
                        .require_alignment(8)?;
                }
                RawStreamKind::Xbus => {
                    DmemRange::try_new(chunk_start, boundary.source_address)?
                        .require_alignment(8)?;
                }
            }
            let chunk_len = boundary.source_address - chunk_start;
            chunk_stream_starts.push(total_chunk_bytes);
            total_chunk_bytes = total_chunk_bytes
                .checked_add(chunk_len)
                .ok_or_else(|| invalid("raw stream length", "chunk lengths overflowed u32"))?;
            match self.continuity {
                RawStreamContinuity::Contiguous => {
                    if boundary.source_address <= self.start || boundary.source_address > self.end {
                        return Err(invalid(
                            "raw stream CMD_END address",
                            format!("{:#x} is outside recorded stream", boundary.source_address),
                        ));
                    }
                    let expected_start = if index == 0 {
                        self.start
                    } else {
                        self.cmd_ends[index - 1].source_address
                    };
                    if chunk_start != expected_start {
                        return Err(invalid(
                            "raw stream CMD_END order",
                            "contiguous chunk start does not equal prior chunk end",
                        ));
                    }
                    if let Some(prior) = index.checked_sub(1).map(|prior| self.cmd_ends[prior]) {
                        if boundary.sequence <= prior.sequence
                            || boundary.source_address <= prior.source_address
                        {
                            return Err(invalid(
                                "raw stream CMD_END order",
                                "sequence and source address must be strictly increasing",
                            ));
                        }
                    }
                }
                RawStreamContinuity::RingWrapped => {
                    if let Some(prior) = index.checked_sub(1).map(|prior| self.cmd_ends[prior]) {
                        if boundary.sequence <= prior.sequence {
                            return Err(invalid(
                                "raw stream CMD_END order",
                                "sequence must be strictly increasing",
                            ));
                        }
                        if chunk_start != prior.source_address {
                            has_wrap = true;
                        }
                    }
                }
            }
        }
        if self.chunk_starts[0] != self.start {
            return Err(invalid(
                "raw stream initial chunk",
                "first chunk start does not equal stream start",
            ));
        }
        if self.cmd_ends.last().expect("nonempty").source_address != self.end {
            return Err(invalid(
                "raw stream final CMD_END",
                "final boundary does not equal stream end",
            ));
        }
        if total_chunk_bytes != self.byte_len {
            return Err(invalid(
                "raw stream length",
                format!(
                    "chunk lengths sum to {total_chunk_bytes}, expected {}",
                    self.byte_len
                ),
            ));
        }
        if self.continuity == RawStreamContinuity::RingWrapped && !has_wrap {
            return Err(invalid(
                "raw stream continuity",
                "ring-wrapped stream has no discontiguous chunk boundary",
            ));
        }
        for (index, sync) in self.full_syncs.iter().enumerate() {
            if sync.chunk_index as usize >= self.cmd_ends.len() {
                return Err(invalid(
                    "FullSync occurrence",
                    format!("entry {index} names absent chunk {}", sync.chunk_index),
                ));
            }
            let chunk_idx = sync.chunk_index as usize;
            let chunk_start = self.chunk_starts[chunk_idx];
            let chunk_end = self.cmd_ends[chunk_idx].source_address;
            let chunk_stream_start = chunk_stream_starts[chunk_idx];
            if sync.ordinal as usize != index
                || sync.stream_byte_offset >= self.byte_len
                || sync.source_address < chunk_start
                || sync
                    .source_address
                    .checked_add(8)
                    .is_none_or(|sync_end| sync_end > chunk_end)
                || sync.chunk_byte_offset != sync.source_address - chunk_start
                || chunk_stream_start.checked_add(sync.chunk_byte_offset)
                    != Some(sync.stream_byte_offset)
                || !sync.stream_byte_offset.is_multiple_of(8)
            {
                return Err(invalid(
                    "FullSync occurrence",
                    format!("entry {index} has inconsistent ordinal, offset, or chunk"),
                ));
            }
            if index > 0
                && (sync.stream_byte_offset <= self.full_syncs[index - 1].stream_byte_offset
                    || sync.chunk_index < self.full_syncs[index - 1].chunk_index)
            {
                return Err(invalid(
                    "FullSync occurrence order",
                    format!("entry {index} is not in decoded command order"),
                ));
            }
            let cmd_end = self.cmd_ends[sync.chunk_index as usize];
            let prior = self.full_syncs[..index]
                .iter()
                .rev()
                .find(|prior| prior.chunk_index == sync.chunk_index);
            let prior_sequence = prior.map_or(cmd_end.sequence, |prior| prior.interrupt_sequence);
            let prior_interrupt = prior.map_or(cmd_end.interrupt, |prior| prior.interrupt_after);
            if sync.sequence <= prior_sequence || sync.interrupt_sequence <= sync.sequence {
                return Err(invalid(
                    "FullSync temporal order",
                    format!("entry {index} is not ordered after CMD_END/prior observation"),
                ));
            }
            if sync.interrupt_before != prior_interrupt
                || matches!(
                    (sync.interrupt_before, sync.interrupt_after),
                    (DpInterruptState::Asserted, DpInterruptState::Clear)
                )
            {
                return Err(invalid(
                    "FullSync interrupt observation",
                    format!("entry {index} has a discontinuous or clearing transition"),
                ));
            }
        }
        for chunk_index in 1..self.cmd_ends.len() {
            let prior_boundary = self.cmd_ends[chunk_index - 1];
            let prior_last = self
                .full_syncs
                .iter()
                .rev()
                .find(|sync| sync.chunk_index as usize == chunk_index - 1)
                .map_or(prior_boundary.sequence, |sync| sync.interrupt_sequence);
            if self.cmd_ends[chunk_index].sequence <= prior_last {
                return Err(invalid(
                    "raw stream packet-global temporal order",
                    format!("chunk {chunk_index} CMD_END is not after every prior chunk event"),
                ));
            }
        }
        Ok(())
    }
}

/// Deterministic, content-silent workload evidence and replay recipe.
#[derive(Clone, Debug)]
pub struct WorkloadRecord {
    workload: WorkloadIdentity,
    memory_layout: PhysicalMemoryLayout,
    admission: WorkloadAdmission,
    streams: Box<[RawStreamRecord]>,
    journal: ResourceJournal,
    guest_read_plan: GuestReadPlanIdentity,
    guest_read_set: GuestReadSetIdentity,
    guest_read_contents: GuestReadContents,
}

#[derive(Clone, Debug)]
enum GuestReadContents {
    Captured(Box<[CapturedGuestReadRecordContent]>),
    Serialized(Box<[ContentDigest]>),
}

impl GuestReadContents {
    fn len(&self) -> usize {
        match self {
            Self::Captured(contents) => contents.len(),
            Self::Serialized(contents) => contents.len(),
        }
    }

    fn serialized_digests(&self) -> Cow<'_, [ContentDigest]> {
        match self {
            Self::Captured(contents) => Cow::Owned(
                contents
                    .iter()
                    .map(CapturedGuestReadRecordContent::content_digest)
                    .collect(),
            ),
            Self::Serialized(contents) => Cow::Borrowed(contents),
        }
    }
}

impl PartialEq for GuestReadContents {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Captured(left), Self::Captured(right)) => left
                .iter()
                .map(CapturedGuestReadRecordContent::fast_content)
                .eq(right
                    .iter()
                    .map(CapturedGuestReadRecordContent::fast_content)),
            (Self::Serialized(left), Self::Serialized(right)) => left == right,
            _ => self.serialized_digests() == other.serialized_digests(),
        }
    }
}

impl Eq for GuestReadContents {}

impl PartialEq for WorkloadRecord {
    fn eq(&self, other: &Self) -> bool {
        self.workload == other.workload
            && self.memory_layout == other.memory_layout
            && self.admission == other.admission
            && self.streams == other.streams
            && self.journal == other.journal
            && self.guest_read_plan == other.guest_read_plan
            && self.guest_read_set == other.guest_read_set
            && self.guest_read_contents == other.guest_read_contents
    }
}

impl Eq for WorkloadRecord {}

impl WorkloadRecord {
    pub fn from_packet(packet: &WorkloadPacket) -> Self {
        Self {
            workload: packet.identity(),
            memory_layout: packet.memory_layout(),
            admission: packet.admission(),
            streams: packet
                .streams()
                .iter()
                .map(RawStreamRecord::from_stream)
                .collect(),
            journal: packet.journal().clone(),
            guest_read_plan: packet.guest_reads().plan_identity(),
            guest_read_set: packet.guest_reads().identity(),
            guest_read_contents: GuestReadContents::Captured(
                packet
                    .guest_reads()
                    .reads()
                    .iter()
                    .map(|read| read.record_content())
                    .collect(),
            ),
        }
    }

    pub const fn workload_identity(&self) -> WorkloadIdentity {
        self.workload
    }

    pub const fn memory_layout(&self) -> PhysicalMemoryLayout {
        self.memory_layout
    }

    pub const fn admission(&self) -> WorkloadAdmission {
        self.admission
    }

    pub fn streams(&self) -> &[RawStreamRecord] {
        &self.streams
    }

    pub const fn journal(&self) -> &ResourceJournal {
        &self.journal
    }

    pub const fn guest_read_plan_identity(&self) -> GuestReadPlanIdentity {
        self.guest_read_plan
    }

    pub const fn guest_read_set_identity(&self) -> GuestReadSetIdentity {
        self.guest_read_set
    }

    pub fn guest_read_content_digests(&self) -> Cow<'_, [ContentDigest]> {
        self.guest_read_contents.serialized_digests()
    }

    /// Encode no command bytes: only source geometry, temporal boundaries,
    /// semantic occurrences, resource declarations, and content identities.
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(MAGIC);
        put_u16(&mut body, VERSION);
        body.extend_from_slice(&self.workload.as_bytes());
        put_u32(&mut body, self.memory_layout.bytes());
        encode_admission(&mut body, self.admission);
        put_u32(&mut body, self.streams.len() as u32);
        for stream in &self.streams {
            body.push(encode_stream_kind_and_continuity(
                stream.kind,
                stream.continuity,
            ));
            body.extend_from_slice(&stream.identity.as_bytes());
            put_u32(&mut body, stream.start);
            put_u32(&mut body, stream.end);
            put_u32(&mut body, stream.byte_len);
            put_u32(&mut body, stream.cmd_ends.len() as u32);
            for (&chunk_start, boundary) in stream.chunk_starts.iter().zip(stream.cmd_ends.iter()) {
                if stream.continuity == RawStreamContinuity::RingWrapped {
                    put_u32(&mut body, chunk_start);
                }
                put_u32(&mut body, boundary.chunk_index);
                put_u64(&mut body, boundary.sequence);
                put_u32(&mut body, boundary.source_address);
                body.push(boundary.interrupt.tag());
            }
            put_u32(&mut body, stream.full_syncs.len() as u32);
            for sync in &stream.full_syncs {
                put_u32(&mut body, sync.ordinal);
                put_u32(&mut body, sync.stream_byte_offset);
                put_u32(&mut body, sync.source_address);
                put_u32(&mut body, sync.chunk_index);
                put_u32(&mut body, sync.chunk_byte_offset);
                put_u64(&mut body, sync.sequence);
                put_u64(&mut body, sync.interrupt_sequence);
                body.push(sync.interrupt_before.tag());
                body.push(sync.interrupt_after.tag());
            }
        }
        encode_journal(&mut body, &self.journal);
        body.extend_from_slice(&self.guest_read_plan.as_bytes());
        body.extend_from_slice(&self.guest_read_set.as_bytes());
        let guest_read_contents = match &self.guest_read_contents {
            GuestReadContents::Captured(contents) => Cow::Owned(
                contents
                    .iter()
                    .map(CapturedGuestReadRecordContent::content_digest)
                    .collect(),
            ),
            GuestReadContents::Serialized(contents) => Cow::Borrowed(contents.as_ref()),
        };
        put_u32(&mut body, guest_read_contents.len() as u32);
        for digest in guest_read_contents.iter() {
            body.extend_from_slice(digest.as_ref());
        }
        let integrity = record_digest(&body);
        body.extend_from_slice(&integrity.as_bytes());
        body
    }

    pub fn decode(encoded: &[u8]) -> Result<Self, ValidationError> {
        if encoded.len() > MAX_WORKLOAD_RECORD_BYTES {
            return Err(ValidationError::RecordTooLarge {
                actual: encoded.len(),
                maximum: MAX_WORKLOAD_RECORD_BYTES,
            });
        }
        if encoded.len() < MAGIC.len() + 2 + INTEGRITY_BYTES {
            return Err(ValidationError::RecordTruncated { field: "header" });
        }
        let (body, encoded_integrity) = encoded.split_at(encoded.len() - INTEGRITY_BYTES);
        let expected_integrity = record_digest(body).as_bytes();
        if encoded_integrity != expected_integrity {
            return Err(ValidationError::RecordIntegrityMismatch);
        }

        let mut reader = Reader::new(body);
        if reader.take(MAGIC.len(), "magic")? != MAGIC {
            return Err(ValidationError::RecordMagic);
        }
        let version = reader.u16("version")?;
        if version != VERSION {
            return Err(ValidationError::RecordVersion { actual: version });
        }
        let workload = WorkloadIdentity::new(ContentDigest::from_bytes(
            reader.array("workload identity")?,
        ));
        let memory_layout = PhysicalMemoryLayout::try_new(reader.u32("physical memory layout")?)?;
        let admission = decode_admission(&mut reader)?;
        let stream_count = reader.count_sized(
            "stream count",
            crate::MAX_PACKET_STREAMS,
            MIN_RAW_STREAM_RECORD_BYTES,
        )?;
        if stream_count == 0 {
            return Err(ValidationError::EmptyWorkload);
        }
        let mut streams = Vec::with_capacity(stream_count);
        let mut aggregate_bytes = 0_usize;
        let mut aggregate_chunks = 0_usize;
        let mut aggregate_events = 0_usize;
        let mut prior_stream_last_sequence = None;
        for _ in 0..stream_count {
            let (kind, continuity) =
                decode_stream_kind_and_continuity(reader.u8("raw stream kind")?)?;
            let identity = RawStreamIdentity::new(ContentDigest::from_bytes(
                reader.array("raw stream identity")?,
            ));
            let start = reader.u32("raw stream start")?;
            let end = reader.u32("raw stream end")?;
            let byte_len = reader.u32("raw stream length")?;
            match continuity {
                RawStreamContinuity::Contiguous => {
                    validate_stream_geometry(kind, start, end, byte_len, memory_layout)?;
                }
                RawStreamContinuity::RingWrapped => {
                    if byte_len == 0
                        || !byte_len.is_multiple_of(8)
                        || byte_len as usize > crate::MAX_RAW_STREAM_BYTES
                    {
                        return Err(invalid(
                            "raw stream length",
                            format!("ring-wrapped stream byte length {byte_len} is invalid"),
                        ));
                    }
                }
            }
            aggregate_bytes = checked_record_total(
                "aggregate command bytes",
                aggregate_bytes,
                byte_len as usize,
                crate::MAX_PACKET_COMMAND_BYTES,
            )?;
            let geometry_event_maximum = byte_len as usize / 8;
            let cmd_end_entry_bytes = match continuity {
                RawStreamContinuity::Contiguous => CMD_END_RECORD_BYTES,
                RawStreamContinuity::RingWrapped => RING_WRAPPED_CMD_END_RECORD_BYTES,
            };
            let boundary_count = reader.count_sized(
                "CMD_END count",
                crate::MAX_COMMAND_CHUNKS.min(geometry_event_maximum),
                cmd_end_entry_bytes,
            )?;
            aggregate_chunks = checked_record_total(
                "aggregate command chunks",
                aggregate_chunks,
                boundary_count,
                crate::MAX_PACKET_COMMAND_CHUNKS,
            )?;
            let mut chunk_starts = Vec::with_capacity(boundary_count);
            let mut cmd_ends = Vec::with_capacity(boundary_count);
            let mut prior_end = start;
            for _ in 0..boundary_count {
                let chunk_start = match continuity {
                    RawStreamContinuity::Contiguous => prior_end,
                    RawStreamContinuity::RingWrapped => reader.u32("CMD_END chunk start")?,
                };
                let boundary = CmdEndOccurrence {
                    chunk_index: reader.u32("CMD_END chunk index")?,
                    sequence: reader.u64("CMD_END sequence")?,
                    source_address: reader.u32("CMD_END source address")?,
                    interrupt: DpInterruptState::from_tag(reader.u8("DP interrupt state")?)?,
                };
                prior_end = boundary.source_address;
                chunk_starts.push(chunk_start);
                cmd_ends.push(boundary);
            }
            let sync_count = reader.count_sized(
                "FullSync count",
                geometry_event_maximum,
                FULL_SYNC_RECORD_BYTES,
            )?;
            aggregate_events = checked_record_total(
                "aggregate timeline events",
                aggregate_events,
                boundary_count.saturating_add(sync_count.saturating_mul(2)),
                crate::MAX_PACKET_TIMELINE_EVENTS,
            )?;
            let mut full_syncs = Vec::with_capacity(sync_count);
            for _ in 0..sync_count {
                full_syncs.push(FullSyncOccurrence {
                    ordinal: reader.u32("FullSync ordinal")?,
                    stream_byte_offset: reader.u32("FullSync stream offset")?,
                    source_address: reader.u32("FullSync source address")?,
                    chunk_index: reader.u32("FullSync chunk index")?,
                    chunk_byte_offset: reader.u32("FullSync chunk offset")?,
                    sequence: reader.u64("FullSync sequence")?,
                    interrupt_sequence: reader.u64("FullSync interrupt sequence")?,
                    interrupt_before: DpInterruptState::from_tag(
                        reader.u8("FullSync interrupt-before state")?,
                    )?,
                    interrupt_after: DpInterruptState::from_tag(
                        reader.u8("FullSync interrupt-after state")?,
                    )?,
                });
            }
            let stream = RawStreamRecord {
                kind,
                continuity,
                identity,
                start,
                end,
                byte_len,
                chunk_starts: chunk_starts.into_boxed_slice(),
                cmd_ends: cmd_ends.into_boxed_slice(),
                full_syncs: full_syncs.into_boxed_slice(),
            };
            stream.validate(memory_layout)?;
            let stream_first_sequence = stream.cmd_ends[0].sequence;
            let stream_last_sequence = stream.full_syncs.last().map_or_else(
                || stream.cmd_ends.last().expect("nonempty").sequence,
                |sync| {
                    sync.interrupt_sequence
                        .max(stream.cmd_ends.last().expect("nonempty").sequence)
                },
            );
            if let Some(prior) = prior_stream_last_sequence {
                if stream_first_sequence <= prior {
                    return Err(ValidationError::NonMonotonicPacketEventSequence {
                        prior,
                        next: stream_first_sequence,
                    });
                }
            }
            prior_stream_last_sequence = Some(stream_last_sequence);
            streams.push(stream);
        }
        let journal = decode_journal(&mut reader, memory_layout)?;
        let guest_read_plan = GuestReadPlanIdentity::new(ContentDigest::from_bytes(
            reader.array("deferred guest-read plan identity")?,
        ));
        let guest_read_set = GuestReadSetIdentity::new(ContentDigest::from_bytes(
            reader.array("owned guest-read set identity")?,
        ));
        let guest_read_count = reader.count_sized(
            "deferred guest-read content digest count",
            crate::MAX_RESOURCE_ACCESSES,
            32,
        )?;
        let mut guest_read_contents = Vec::with_capacity(guest_read_count);
        for _ in 0..guest_read_count {
            guest_read_contents.push(ContentDigest::from_bytes(
                reader.array("deferred guest-read content digest")?,
            ));
        }
        let plan = crate::DeferredGuestReadPlan::try_from_journal(memory_layout, &journal)?;
        if guest_read_plan != plan.identity() {
            return Err(ValidationError::GuestReadPlanMismatch);
        }
        if guest_read_contents.len() != plan.reads().len() {
            return Err(ValidationError::GuestReadCountMismatch {
                expected: plan.reads().len(),
                actual: guest_read_contents.len(),
            });
        }
        // The set identity binds runtime xxh3 content identities, while the
        // wire carries stable SHA-256 values. Only replay has the bytes needed
        // to validate both independently against the recorded set.
        if reader.remaining() != 0 {
            return Err(ValidationError::RecordTrailingBytes {
                bytes: reader.remaining(),
            });
        }
        Ok(Self {
            workload,
            memory_layout,
            admission,
            streams: streams.into_boxed_slice(),
            journal,
            guest_read_plan,
            guest_read_set,
            guest_read_contents: GuestReadContents::Serialized(
                guest_read_contents.into_boxed_slice(),
            ),
        })
    }

    /// Rebuild the immutable packet using caller-owned payload streams. This
    /// is the only replay path: a content-silent record cannot manufacture
    /// private command bytes.
    pub fn replay(
        &self,
        streams: Vec<RawCommandStream>,
    ) -> Result<WorkloadPacket, ValidationError> {
        if self.guest_read_contents.len() != 0 {
            return Err(ValidationError::ReplayGuestReadCaptureRequired {
                count: self.guest_read_contents.len(),
            });
        }
        self.replay_with_guest_reads(streams, crate::DeferredGuestReadCapture::empty())
    }

    pub fn replay_with_guest_reads(
        &self,
        streams: Vec<RawCommandStream>,
        guest_read_capture: crate::DeferredGuestReadCapture,
    ) -> Result<WorkloadPacket, ValidationError> {
        if streams.len() != self.streams.len() {
            return Err(ValidationError::ReplayStreamCount {
                expected: self.streams.len(),
                actual: streams.len(),
            });
        }
        for (index, (record, stream)) in self.streams.iter().zip(&streams).enumerate() {
            if !record.matches(stream) {
                return Err(ValidationError::ReplayStreamMismatch { index });
            }
        }
        let plan =
            crate::DeferredGuestReadPlan::try_from_journal(self.memory_layout, &self.journal)?;
        let packet = WorkloadPacket::try_new_with_guest_reads(
            self.memory_layout,
            self.admission,
            streams,
            self.journal.clone(),
            plan,
            guest_read_capture,
        )?;
        if packet.guest_reads().plan_identity() != self.guest_read_plan
            || packet.guest_reads().identity() != self.guest_read_set
        {
            return Err(ValidationError::ReplayGuestReadSetMismatch);
        }
        match &self.guest_read_contents {
            GuestReadContents::Captured(expected) => {
                if packet
                    .guest_reads()
                    .reads()
                    .iter()
                    .map(|read| read.fast_content())
                    .ne(expected
                        .iter()
                        .map(CapturedGuestReadRecordContent::fast_content))
                {
                    return Err(ValidationError::ReplayGuestReadSetMismatch);
                }
            }
            GuestReadContents::Serialized(expected) => {
                if packet
                    .guest_reads()
                    .reads()
                    .iter()
                    .map(|read| read.content_digest())
                    .ne(expected.iter().copied())
                {
                    return Err(ValidationError::ReplayGuestReadSetMismatch);
                }
            }
        }
        if packet.identity() != self.workload {
            return Err(ValidationError::RecordIdentityMismatch {
                expected: self.workload,
                actual: packet.identity(),
            });
        }
        Ok(packet)
    }

    pub fn record_identity(&self) -> RecordIdentity {
        let encoded = self.encode();
        RecordIdentity::new(record_digest(&encoded[..encoded.len() - INTEGRITY_BYTES]))
    }
}

fn encode_admission(output: &mut Vec<u8>, admission: WorkloadAdmission) {
    output.push(admission.tag());
    match admission {
        WorkloadAdmission::RawDpc {
            transaction_sequence,
        } => put_u64(output, transaction_sequence),
        WorkloadAdmission::GraphicsTask(identity) => {
            put_u64(output, identity.generation());
            output.extend_from_slice(identity.text_sha256().as_ref());
            put_u32(output, identity.data_bytes());
            output.extend_from_slice(identity.data_sha256().as_ref());
        }
    }
}

fn decode_admission(reader: &mut Reader<'_>) -> Result<WorkloadAdmission, ValidationError> {
    match reader.u8("admission kind")? {
        1 => Ok(WorkloadAdmission::RawDpc {
            transaction_sequence: reader.u64("raw transaction sequence")?,
        }),
        2 => Ok(WorkloadAdmission::GraphicsTask(
            MicrocodeAdmissionIdentity::new(
                reader.u64("microcode generation")?,
                ContentDigest::from_bytes(reader.array("microcode text digest")?),
                reader.u32("microcode data length")?,
                ContentDigest::from_bytes(reader.array("microcode data digest")?),
            ),
        )),
        tag => Err(ValidationError::RecordInvalidTag {
            field: "admission kind",
            tag,
        }),
    }
}

fn encode_journal(output: &mut Vec<u8>, journal: &ResourceJournal) {
    put_u32(output, journal.limits().max_accesses() as u32);
    put_u32(output, journal.limits().max_declared_bytes());
    output.extend_from_slice(&journal.identity().as_bytes());
    output.extend_from_slice(&journal.guest_write_identity().as_bytes());
    put_u64(output, journal.declared_bytes());
    put_u32(output, journal.accesses().len() as u32);
    for access in journal.accesses() {
        put_u32(output, access.operation().get());
        output.push(access.mode().tag());
        output.push(access.purpose().tag());
        encode_region(output, access.region());
    }
}

fn decode_journal(
    reader: &mut Reader<'_>,
    memory_layout: PhysicalMemoryLayout,
) -> Result<ResourceJournal, ValidationError> {
    let max_accesses = reader.u32("journal max accesses")? as usize;
    let max_declared_bytes = reader.u32("journal max declared bytes")?;
    let recorded_identity =
        JournalIdentity::new(ContentDigest::from_bytes(reader.array("journal identity")?));
    let recorded_guest_identity = JournalIdentity::new(ContentDigest::from_bytes(
        reader.array("guest write identity")?,
    ));
    let recorded_declared_bytes = reader.u64("journal declared bytes")?;
    let limits = ResourceJournalLimits::try_new(max_accesses, max_declared_bytes)?;
    // Every access has operation/mode/purpose plus at least a region tag and
    // two u32 range fields. Preflight that minimum before reserving capacity;
    // individual region decoding performs the exact larger check.
    let access_count = reader.count_sized(
        "resource access count",
        limits.max_accesses(),
        4 + 1 + 1 + 1 + 4 + 4,
    )?;
    let mut accesses = Vec::with_capacity(access_count);
    for _ in 0..access_count {
        accesses.push(ResourceAccess::try_new(
            OperationId::new(reader.u32("resource operation id")?),
            AccessMode::from_tag(reader.u8("resource access mode")?)?,
            AccessPurpose::from_tag(reader.u8("resource access purpose")?)?,
            decode_region(reader, memory_layout)?,
        )?);
    }
    let journal = ResourceJournal::try_new(limits, accesses)?;
    if journal.identity() != recorded_identity
        || journal.guest_write_identity() != recorded_guest_identity
        || journal.declared_bytes() != recorded_declared_bytes
    {
        return Err(invalid(
            "resource journal identities",
            "decoded declarations do not reproduce recorded identities and byte count",
        ));
    }
    Ok(journal)
}

fn encode_region(output: &mut Vec<u8>, region: ResourceRegion) {
    match region {
        ResourceRegion::Rdram { resource, range } => {
            output.extend_from_slice(&[1, resource.tag()]);
            put_u32(output, range.start().get());
            put_u32(output, range.end());
        }
        ResourceRegion::UnpopulatedRdram(range) => {
            output.push(5);
            put_u32(output, range.start().get());
            put_u32(output, range.end());
        }
        ResourceRegion::RspDmem(range) => {
            output.push(2);
            put_u32(output, range.start());
            put_u32(output, range.end());
        }
        ResourceRegion::Tmem(range) => {
            output.push(3);
            put_u32(output, range.start());
            put_u32(output, range.end());
        }
        ResourceRegion::Host(HostResource::Presentation { id, bytes }) => {
            output.extend_from_slice(&[4, 1]);
            put_u64(output, id);
            put_u32(output, bytes.get());
        }
        ResourceRegion::Host(HostResource::Capture { id, bytes }) => {
            output.extend_from_slice(&[4, 2]);
            put_u64(output, id);
            put_u32(output, bytes.get());
        }
    }
}

fn decode_region(
    reader: &mut Reader<'_>,
    memory_layout: PhysicalMemoryLayout,
) -> Result<ResourceRegion, ValidationError> {
    match reader.u8("resource region kind")? {
        1 => Ok(ResourceRegion::Rdram {
            resource: RdramResource::from_tag(reader.u8("RDRAM resource kind")?)?,
            range: memory_layout.range(
                reader.u32("RDRAM range start")?,
                reader.u32("RDRAM range end")?,
            )?,
        }),
        2 => Ok(ResourceRegion::RspDmem(DmemRange::try_new(
            reader.u32("DMEM range start")?,
            reader.u32("DMEM range end")?,
        )?)),
        3 => Ok(ResourceRegion::Tmem(TmemRange::try_new(
            reader.u32("TMEM range start")?,
            reader.u32("TMEM range end")?,
        )?)),
        4 => {
            let kind = reader.u8("host resource kind")?;
            let id = reader.u64("host resource id")?;
            let byte_count = reader.u32("host resource bytes")?;
            let bytes = NonZeroU32::new(byte_count)
                .ok_or_else(|| invalid("host resource bytes", "byte capacity is zero"))?;
            match kind {
                1 => Ok(ResourceRegion::Host(HostResource::presentation(id, bytes))),
                2 => Ok(ResourceRegion::Host(HostResource::capture(id, bytes))),
                tag => Err(ValidationError::RecordInvalidTag {
                    field: "host resource kind",
                    tag,
                }),
            }
        }
        5 => Ok(ResourceRegion::UnpopulatedRdram(crate::PhysicalRange::try_new(
            reader.u32("unpopulated RDRAM start")?,
            reader.u32("unpopulated RDRAM end")?,
        )?)),
        tag => Err(ValidationError::RecordInvalidTag {
            field: "resource region kind",
            tag,
        }),
    }
}

fn record_digest(body: &[u8]) -> ContentDigest {
    let mut hash = Sha256::new();
    hash.update(b"fn64.render-ir.record-integrity.v3\0");
    hash.update(body);
    ContentDigest::from_bytes(hash.finalize().into())
}

fn invalid(field: &'static str, reason: impl Into<String>) -> ValidationError {
    ValidationError::RecordInvalidField {
        field,
        reason: reason.into(),
    }
}

fn validate_stream_geometry(
    kind: RawStreamKind,
    start: u32,
    end: u32,
    byte_len: u32,
    memory_layout: PhysicalMemoryLayout,
) -> Result<(), ValidationError> {
    if start >= end || end - start != byte_len {
        return Err(invalid(
            "raw stream bounds",
            format!("[{start:#x}, {end:#x}) does not describe {byte_len} bytes"),
        ));
    }
    match kind {
        RawStreamKind::Dram => {
            memory_layout.range(start, end)?.require_alignment(8)?;
        }
        RawStreamKind::Xbus => {
            DmemRange::try_new(start, end)?.require_alignment(8)?;
        }
    }
    Ok(())
}

fn checked_record_total(
    field: &'static str,
    current: usize,
    added: usize,
    maximum: usize,
) -> Result<usize, ValidationError> {
    let total = current
        .checked_add(added)
        .ok_or_else(|| invalid(field, "count overflowed"))?;
    if total > maximum {
        return Err(invalid(
            field,
            format!("count {total} exceeds hard bound {maximum}"),
        ));
    }
    Ok(total)
}

fn put_u16(output: &mut Vec<u8>, value: u16) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn put_u32(output: &mut Vec<u8>, value: u32) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn put_u64(output: &mut Vec<u8>, value: u64) {
    output.extend_from_slice(&value.to_be_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.cursor
    }

    fn take(&mut self, bytes: usize, field: &'static str) -> Result<&'a [u8], ValidationError> {
        let end = self
            .cursor
            .checked_add(bytes)
            .ok_or(ValidationError::RecordTruncated { field })?;
        let value = self
            .bytes
            .get(self.cursor..end)
            .ok_or(ValidationError::RecordTruncated { field })?;
        self.cursor = end;
        Ok(value)
    }

    fn array<const N: usize>(&mut self, field: &'static str) -> Result<[u8; N], ValidationError> {
        self.take(N, field)?
            .try_into()
            .map_err(|_| ValidationError::RecordTruncated { field })
    }

    fn u8(&mut self, field: &'static str) -> Result<u8, ValidationError> {
        Ok(self.take(1, field)?[0])
    }

    fn u16(&mut self, field: &'static str) -> Result<u16, ValidationError> {
        Ok(u16::from_be_bytes(self.array(field)?))
    }

    fn u32(&mut self, field: &'static str) -> Result<u32, ValidationError> {
        Ok(u32::from_be_bytes(self.array(field)?))
    }

    fn u64(&mut self, field: &'static str) -> Result<u64, ValidationError> {
        Ok(u64::from_be_bytes(self.array(field)?))
    }

    fn count(&mut self, field: &'static str, maximum: usize) -> Result<usize, ValidationError> {
        let count = self.u32(field)? as usize;
        if count > maximum {
            return Err(invalid(
                field,
                format!("count {count} exceeds hard bound {maximum}"),
            ));
        }
        Ok(count)
    }

    fn count_sized(
        &mut self,
        field: &'static str,
        maximum: usize,
        encoded_item_bytes: usize,
    ) -> Result<usize, ValidationError> {
        let count = self.count(field, maximum)?;
        let required = count
            .checked_mul(encoded_item_bytes)
            .ok_or_else(|| invalid(field, "encoded byte requirement overflowed"))?;
        if required > self.remaining() {
            return Err(ValidationError::RecordTruncated { field });
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::tests_support::packet;

    #[test]
    fn record_round_trip_is_deterministic_content_silent_and_replayable() {
        let packet = packet(0xe9, 77);
        let record = WorkloadRecord::from_packet(&packet);
        let encoded = record.encode();
        assert_eq!(encoded, record.encode());
        assert!(!encoded
            .windows(8)
            .any(|window| window == [0xe9, 0, 0, 0, 0, 0, 0, 0]));

        let decoded = WorkloadRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(decoded.record_identity(), record.record_identity());
        assert_eq!(
            record.record_identity().to_string(),
            "97d61c482d51989810b9420669f6195f44d9f783155606299a2e56f6fc5229c8"
        );
        let replayed = decoded.replay(packet.streams().to_vec()).unwrap();
        assert_eq!(replayed.identity(), packet.identity());
    }

    #[test]
    fn replay_rejects_payload_with_a_different_content_identity() {
        let original = packet(0xe9, 77);
        let other = packet(0xe6, 77);
        let record = WorkloadRecord::from_packet(&original);
        assert_eq!(
            record.replay(other.streams().to_vec()).unwrap_err(),
            ValidationError::ReplayStreamMismatch { index: 0 }
        );
    }

    #[test]
    fn unpopulated_source_in_a_smaller_record_is_rejected_before_replay() {
        let mut record = WorkloadRecord::from_packet(&packet(0xe9, 77));
        let source = ResourceAccess::try_new(
            OperationId::new(1),
            AccessMode::Read,
            AccessPurpose::TmemUnpopulatedSource,
            ResourceRegion::UnpopulatedRdram(
                crate::PhysicalRange::try_new(0x800000, 0x800008).unwrap(),
            ),
        ).unwrap();
        record.journal = ResourceJournal::try_new(
            ResourceJournalLimits::try_new(1, 8).unwrap(),
            vec![source],
        ).unwrap();
        assert!(matches!(
            WorkloadRecord::decode(&record.encode()),
            Err(ValidationError::MemoryLayoutMismatch { expected: 0x1000 })
        ));
    }

    #[test]
    fn record_corruption_is_loud_before_metadata_is_used() {
        let mut encoded = WorkloadRecord::from_packet(&packet(0xe9, 77)).encode();
        encoded[20] ^= 0x80;
        assert_eq!(
            WorkloadRecord::decode(&encoded).unwrap_err(),
            ValidationError::RecordIntegrityMismatch
        );
    }

    #[test]
    fn v2_integrity_domain_cannot_authenticate_a_v3_record() {
        let mut encoded = WorkloadRecord::from_packet(&packet(0xe9, 77)).encode();
        let body_len = encoded.len() - INTEGRITY_BYTES;
        let mut hash = Sha256::new();
        hash.update(b"fn64.render-ir.record-integrity.v2\0");
        hash.update(&encoded[..body_len]);
        encoded[body_len..].copy_from_slice(&hash.finalize());
        assert_eq!(
            WorkloadRecord::decode(&encoded).unwrap_err(),
            ValidationError::RecordIntegrityMismatch
        );
    }

    #[test]
    fn record_metadata_rejects_source_bounds_before_replay() {
        let packet = packet(0xe9, 77);
        let mut stream = RawStreamRecord::from_stream(&packet.streams()[0]);
        stream.kind = RawStreamKind::Xbus;
        stream.end = crate::RSP_DMEM_BYTES + 8;
        stream.byte_len = stream.end - stream.start;
        assert!(matches!(
            stream.validate(PhysicalMemoryLayout::try_new(0x1000).unwrap()),
            Err(ValidationError::RangeOutOfBounds { .. })
        ));
    }

    #[test]
    fn replay_retains_the_recorded_installed_memory_bound() {
        let packet = packet(0xe9, 77);
        let record = WorkloadRecord::from_packet(&packet);
        assert_eq!(record.memory_layout().bytes(), 0x1000);
        let wider = PhysicalMemoryLayout::try_new(0x2000).unwrap();
        let stream = RawCommandStream::Dram(
            crate::DramCommandStream::try_new(vec![crate::DramCommandChunk::try_new(
                wider.range(0x100, 0x108).unwrap(),
                vec![0xe900_0000, 0],
                crate::TemporalBoundary::new(1, DpInterruptState::Clear),
                vec![crate::FullSyncBoundary::new(
                    2,
                    3,
                    DpInterruptState::Clear,
                    DpInterruptState::Asserted,
                )],
            )
            .unwrap()])
            .unwrap(),
        );
        assert_eq!(
            record.replay(vec![stream]).unwrap_err(),
            ValidationError::MemoryLayoutMismatch { expected: 0x1000 }
        );
    }

    #[test]
    fn hostile_counts_and_truncation_are_rejected_before_capacity_allocation() {
        let encoded = WorkloadRecord::from_packet(&packet(0xe9, 77)).encode();
        let sync_count_offset =
            MAGIC.len() + 2 + 32 + 4 + 1 + 8 + 4 + 1 + 32 + 3 * 4 + 4 + CMD_END_RECORD_BYTES;

        let mut hostile = encoded.clone();
        hostile[sync_count_offset..sync_count_offset + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        resign(&mut hostile);
        assert!(matches!(
            WorkloadRecord::decode(&hostile),
            Err(ValidationError::RecordInvalidField {
                field: "FullSync count",
                ..
            })
        ));

        let mut truncated_body = encoded[..sync_count_offset + 4].to_vec();
        truncated_body[sync_count_offset..sync_count_offset + 4]
            .copy_from_slice(&1_u32.to_be_bytes());
        let integrity = record_digest(&truncated_body).as_bytes();
        truncated_body.extend_from_slice(&integrity);
        assert_eq!(
            WorkloadRecord::decode(&truncated_body).unwrap_err(),
            ValidationError::RecordTruncated {
                field: "FullSync count"
            }
        );
    }

    #[test]
    fn oversized_record_is_rejected_before_integrity_hashing() {
        let oversized = vec![0_u8; MAX_WORKLOAD_RECORD_BYTES + 1];
        assert_eq!(
            WorkloadRecord::decode(&oversized).unwrap_err(),
            ValidationError::RecordTooLarge {
                actual: MAX_WORKLOAD_RECORD_BYTES + 1,
                maximum: MAX_WORKLOAD_RECORD_BYTES,
            }
        );
    }

    fn resign(encoded: &mut [u8]) {
        let body_len = encoded.len() - INTEGRITY_BYTES;
        let integrity = record_digest(&encoded[..body_len]).as_bytes();
        encoded[body_len..].copy_from_slice(&integrity);
    }

    #[test]
    fn ring_wrapped_dram_and_xbus_streams_decode_split_commands_and_roundtrip_records() {
        let layout = PhysicalMemoryLayout::try_new(0x8000).unwrap();
        let texrect_hi = vec![0xe400_0000, 0x0000_0000];
        let texrect_lo_and_sync = vec![0x0000_0000, 0x0400_0400, 0xe900_0000, 0x0000_0000];

        // Standard contiguous try_new MUST still reject discontiguous chunks.
        let dram_c0 = crate::DramCommandChunk::try_new(
            layout.range(0x1ff8, 0x2000).unwrap(),
            texrect_hi.clone(),
            crate::TemporalBoundary::new(10, DpInterruptState::Clear),
            vec![],
        )
        .unwrap();
        let dram_c1 = crate::DramCommandChunk::try_new(
            layout.range(0x1000, 0x1010).unwrap(),
            texrect_lo_and_sync.clone(),
            crate::TemporalBoundary::new(11, DpInterruptState::Clear),
            vec![crate::FullSyncBoundary::new(
                12,
                13,
                DpInterruptState::Clear,
                DpInterruptState::Clear,
            )],
        )
        .unwrap();
        assert!(matches!(
            crate::DramCommandStream::try_new(vec![dram_c0.clone(), dram_c1.clone()]),
            Err(ValidationError::DiscontiguousCommandChunks {
                prior_end: 0x2000,
                next_start: 0x1000
            })
        ));

        let dram_stream = RawCommandStream::Dram(
            crate::DramCommandStream::try_new_ring_wrapped(vec![dram_c0, dram_c1]).unwrap(),
        );
        assert_eq!(dram_stream.continuity(), RawStreamContinuity::RingWrapped);
        assert_eq!(dram_stream.byte_len(), 24);
        assert_eq!(dram_stream.contiguous_source_ranges().len(), 2);
        assert_eq!(dram_stream.full_sync_occurrences().len(), 1);
        assert_eq!(dram_stream.full_sync_occurrences()[0].chunk_index, 1);
        assert_eq!(
            dram_stream.full_sync_occurrences()[0].source_address,
            0x1008
        );
        assert_eq!(
            dram_stream.full_sync_occurrences()[0].stream_byte_offset,
            16
        );

        let accesses = vec![
            ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                ResourceRegion::Rdram {
                    resource: RdramResource::RawCommands,
                    range: layout.range(0x1ff8, 0x2000).unwrap(),
                },
            )
            .unwrap(),
            ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                ResourceRegion::Rdram {
                    resource: RdramResource::RawCommands,
                    range: layout.range(0x1000, 0x1010).unwrap(),
                },
            )
            .unwrap(),
        ];
        let journal =
            ResourceJournal::try_new(ResourceJournalLimits::try_new(8, 24).unwrap(), accesses)
                .unwrap();
        let packet = crate::WorkloadPacketPreflight::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence: 10,
            },
            vec![dram_stream],
            journal,
        )
        .unwrap()
        .finalize(crate::DeferredGuestReadCapture::empty())
        .unwrap();
        let record = WorkloadRecord::from_packet(&packet);
        let encoded = record.encode();
        let decoded = WorkloadRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(
            decoded.streams()[0].continuity(),
            RawStreamContinuity::RingWrapped
        );
        let replayed = decoded.replay(packet.streams().to_vec()).unwrap();
        assert_eq!(replayed.identity(), packet.identity());

        // XBUS DMEM ring wrap (e.g. [0x0dd8, 0x0de0) -> [0x09e0, 0x09f0)).
        let xbus_c0 = crate::XbusCommandChunk::try_new(
            DmemRange::try_new(0x0dd8, 0x0de0).unwrap(),
            texrect_hi.iter().flat_map(|w| w.to_be_bytes()).collect(),
            crate::TemporalBoundary::new(20, DpInterruptState::Clear),
            vec![],
        )
        .unwrap();
        let xbus_c1 = crate::XbusCommandChunk::try_new(
            DmemRange::try_new(0x09e0, 0x09f0).unwrap(),
            texrect_lo_and_sync
                .iter()
                .flat_map(|w| w.to_be_bytes())
                .collect(),
            crate::TemporalBoundary::new(21, DpInterruptState::Clear),
            vec![crate::FullSyncBoundary::new(
                22,
                23,
                DpInterruptState::Clear,
                DpInterruptState::Clear,
            )],
        )
        .unwrap();
        let xbus_stream = RawCommandStream::Xbus(
            crate::XbusCommandStream::try_new_ring_wrapped(vec![xbus_c0, xbus_c1]).unwrap(),
        );
        assert_eq!(xbus_stream.continuity(), RawStreamContinuity::RingWrapped);
        let xbus_accesses = vec![
            ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                ResourceRegion::RspDmem(DmemRange::try_new(0x0dd8, 0x0de0).unwrap()),
            )
            .unwrap(),
            ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                ResourceRegion::RspDmem(DmemRange::try_new(0x09e0, 0x09f0).unwrap()),
            )
            .unwrap(),
        ];
        let xbus_journal = ResourceJournal::try_new(
            ResourceJournalLimits::try_new(8, 24).unwrap(),
            xbus_accesses,
        )
        .unwrap();
        let xbus_packet = crate::WorkloadPacketPreflight::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence: 20,
            },
            vec![xbus_stream],
            xbus_journal,
        )
        .unwrap()
        .finalize(crate::DeferredGuestReadCapture::empty())
        .unwrap();
        let xbus_record = WorkloadRecord::from_packet(&xbus_packet);
        let xbus_decoded = WorkloadRecord::decode(&xbus_record.encode()).unwrap();
        assert_eq!(xbus_decoded, xbus_record);
        assert_eq!(
            xbus_decoded
                .replay(xbus_packet.streams().to_vec())
                .unwrap()
                .identity(),
            xbus_packet.identity()
        );
    }

    #[test]
    fn hostile_ring_wrapped_records_reject_overflow_truncation_and_inconsistent_chunks() {
        let layout = PhysicalMemoryLayout::try_new(0x8000).unwrap();
        let c0 = crate::DramCommandChunk::try_new(
            layout.range(0x1ff8, 0x2000).unwrap(),
            vec![0xe400_0000, 0x0000_0000],
            crate::TemporalBoundary::new(10, DpInterruptState::Clear),
            vec![],
        )
        .unwrap();
        let c1 = crate::DramCommandChunk::try_new(
            layout.range(0x1000, 0x1010).unwrap(),
            vec![0x0000_0000, 0x0400_0400, 0xe900_0000, 0x0000_0000],
            crate::TemporalBoundary::new(11, DpInterruptState::Clear),
            vec![crate::FullSyncBoundary::new(
                12,
                13,
                DpInterruptState::Clear,
                DpInterruptState::Clear,
            )],
        )
        .unwrap();
        let stream = RawCommandStream::Dram(
            crate::DramCommandStream::try_new_ring_wrapped(vec![c0, c1]).unwrap(),
        );
        let accesses = vec![
            ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                ResourceRegion::Rdram {
                    resource: RdramResource::RawCommands,
                    range: layout.range(0x1ff8, 0x2000).unwrap(),
                },
            )
            .unwrap(),
            ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                ResourceRegion::Rdram {
                    resource: RdramResource::RawCommands,
                    range: layout.range(0x1000, 0x1010).unwrap(),
                },
            )
            .unwrap(),
        ];
        let journal =
            ResourceJournal::try_new(ResourceJournalLimits::try_new(8, 24).unwrap(), accesses)
                .unwrap();
        let packet = crate::WorkloadPacketPreflight::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence: 10,
            },
            vec![stream],
            journal,
        )
        .unwrap()
        .finalize(crate::DeferredGuestReadCapture::empty())
        .unwrap();
        let base_stream = RawStreamRecord::from_stream(&packet.streams()[0]);

        // 1. Overflowing FullSync source_address (0xFFFF_FFFC + 8 wraps u32).
        let mut overflow_addr = base_stream.clone();
        overflow_addr.full_syncs[0].source_address = 0xFFFF_FFFC;
        assert!(matches!(
            overflow_addr.validate(layout),
            Err(ValidationError::RecordInvalidField {
                field: "FullSync occurrence",
                ..
            })
        ));

        // 2. Overflowing chunk_byte_offset (chunk_stream_start + offset wraps u32).
        let mut overflow_off = base_stream.clone();
        overflow_off.full_syncs[0].chunk_byte_offset = u32::MAX - 7;
        overflow_off.full_syncs[0].stream_byte_offset = 0;
        assert!(matches!(
            overflow_off.validate(layout),
            Err(ValidationError::RecordInvalidField {
                field: "FullSync occurrence",
                ..
            })
        ));

        // 3. Reversed/inconsistent chunk_start (>= source_address).
        let mut bad_chunk_start = base_stream.clone();
        bad_chunk_start.chunk_starts[1] = 0x1010;
        assert!(matches!(
            bad_chunk_start.validate(layout),
            Err(ValidationError::RecordInvalidField {
                field: "raw stream chunk bounds",
                ..
            })
        ));

        // 4. Tag 3/4 claiming RingWrapped with contiguous chunks (missing wrap).
        let mut no_wrap = base_stream.clone();
        no_wrap.chunk_starts = Box::new([0x1000, 0x1008]);
        no_wrap.cmd_ends[0].source_address = 0x1008;
        no_wrap.cmd_ends[1].source_address = 0x1018;
        no_wrap.start = 0x1000;
        no_wrap.end = 0x1018;
        assert!(matches!(
            no_wrap.validate(layout),
            Err(ValidationError::RecordInvalidField {
                field: "raw stream continuity",
                ..
            })
        ));

        // 5. Total chunk length != byte_len.
        let mut bad_len = base_stream.clone();
        bad_len.byte_len = 32;
        assert!(matches!(
            bad_len.validate(layout),
            Err(ValidationError::RecordInvalidField {
                field: "raw stream length",
                ..
            })
        ));

        // 6. Truncated ring-wrapped wire entry fails decode loudly.
        let encoded = WorkloadRecord::from_packet(&packet).encode();
        let stream_header_len = MAGIC.len() + 2 + 32 + 4 + 1 + 8 + 4 + 1 + 32 + 3 * 4 + 4;
        let mut truncated = encoded[..stream_header_len + 6].to_vec();
        let integrity = record_digest(&truncated).as_bytes();
        truncated.extend_from_slice(&integrity);
        assert!(matches!(
            WorkloadRecord::decode(&truncated),
            Err(ValidationError::RecordTruncated { .. })
        ));
    }
}
