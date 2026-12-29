use fn64_render_ir::{
    AccessMode, AccessPurpose, CapturedGuestRead, DecodedTicket, DeferredGuestReadCapture,
    DmemRange, DpInterruptState, DramCommandChunk, DramCommandStream, FullSyncBoundary,
    PhysicalMemoryLayout, RawCommandStream, RdramResource, ResourceAccess, ResourceJournal,
    ResourceJournalLimits, ResourceRegion, TemporalBoundary, WorkloadAdmission, WorkloadPacket,
    WorkloadPacketPreflight, XbusCommandChunk, XbusCommandStream,
};

use super::*;
use crate::TmemLoadKind;
use fn64_render::ReservedImageFormat;

mod load_span;

const LAYOUT_BYTES: u32 = 0x4000;
const COMMAND_START: u32 = 0x1000;
const RESERVED_COLOR: u32 = 7 << 21;

/// `note_textured` must route each arm to its OWN counter.
///
/// Written against DELTAS rather than absolute values on purpose: the two
/// counters are process-global `AtomicU64`s that every other test in this
/// binary can also advance, so an absolute assertion would pass or fail
/// depending on test order. Deltas are order-independent.
///
/// The fixture presses on the mutants that matter. Both arms are driven,
/// with a DIFFERENT number of calls each (2 textured, 3 untextured), so:
///
/// - swapping the two arms is caught (2 and 3 would trade places, which
///   equal counts would have hidden -- the exact fixture mistake
///   `RT64-WM2000-HARNESS-TRAPS.md` names, where correct and incorrect
///   answers coincide at the sampled point),
/// - routing both arms to one counter is caught (one delta goes to 0),
/// - dropping the `fetch_add` entirely is caught (both go to 0).
///
/// Mutation-verified: each of those three mutants was applied and each
/// fails this test.
#[test]
fn admitted_texture_bit_counts_route_to_their_own_buckets() {
    let (textured_before, untextured_before) = raw_triangle_drop_stats::textured_snapshot();

    raw_triangle_drop_stats::note_textured(true);
    raw_triangle_drop_stats::note_textured(true);
    raw_triangle_drop_stats::note_textured(false);
    raw_triangle_drop_stats::note_textured(false);
    raw_triangle_drop_stats::note_textured(false);

    let (textured_after, untextured_after) = raw_triangle_drop_stats::textured_snapshot();
    assert_eq!(
        textured_after - textured_before,
        2,
        "two textured notes must land in the textured bucket"
    );
    assert_eq!(
        untextured_after - untextured_before,
        3,
        "three untextured notes must land in the untextured bucket"
    );
}

/// The texture-bit counters must NOT be folded into the drop-reason
/// `total`, which partitions the decision stream. Adding them would make
/// `total` double-count every admitted triangle and corrupt the
/// percentage the whole report exists to state.
#[test]
fn texture_bit_counts_are_not_part_of_the_drop_reason_total() {
    let before: u64 = raw_triangle_drop_stats::snapshot().iter().sum();
    raw_triangle_drop_stats::note_textured(true);
    raw_triangle_drop_stats::note_textured(false);
    let after: u64 = raw_triangle_drop_stats::snapshot().iter().sum();
    assert_eq!(
        before, after,
        "note_textured must not advance any REASONS counter"
    );
}

use crate::wire_words::word_with_prefix as word;

fn state_words(prefix: u8) -> Vec<u32> {
    vec![
        word(prefix, SET_OTHER_MODE, 3 << 20),
        0,
        word(prefix, SET_COLOR_IMAGE, 3 << 19 | 1),
        0,
        word(prefix, SET_FILL_COLOR, 0),
        0x213c_4d59,
    ]
}

/// `state_words` with a color image wide and tall enough to contain
/// `texrect_words`' own destination rectangle (pixels x 16..=64,
/// y 0..=48).
fn fixture_words(prefix: u8) -> Vec<u32> {
    let mut words = state_words(prefix);
    words.extend([
        word(prefix, FILL_RECTANGLE, 4 << 12 | 4),
        0,
        word(prefix, FULL_SYNC, 0),
        0,
    ]);
    words
}

fn command_access(layout: PhysicalMemoryLayout, bytes: u32, operation: u32) -> ResourceAccess {
    ResourceAccess::try_new(
        OperationId::new(operation),
        AccessMode::Read,
        AccessPurpose::CommandDecode,
        ResourceRegion::Rdram {
            resource: RdramResource::RawCommands,
            range: layout.range(COMMAND_START, COMMAND_START + bytes).unwrap(),
        },
    )
    .unwrap()
}

fn effect_access(
    layout: PhysicalMemoryLayout,
    operation: u32,
    start: u32,
    end: u32,
) -> ResourceAccess {
    ResourceAccess::try_new(
        OperationId::new(operation),
        AccessMode::Write,
        AccessPurpose::RenderTarget,
        ResourceRegion::Rdram {
            resource: RdramResource::ColorFramebuffer,
            range: layout.range(start, end).unwrap(),
        },
    )
    .unwrap()
}

fn tmem_source_access(
    layout: PhysicalMemoryLayout,
    operation: u32,
    start: u32,
    end: u32,
) -> ResourceAccess {
    ResourceAccess::try_new(
        OperationId::new(operation),
        AccessMode::Read,
        AccessPurpose::TmemLoadSource,
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout.range(start, end).unwrap(),
        },
    )
    .unwrap()
}

fn packet(
    transaction_sequence: u64,
    words: Vec<u32>,
    effect_ranges: &[(u32, u32)],
) -> WorkloadPacket {
    packet_with_seed(transaction_sequence, words, effect_ranges, None)
}

/// `packet`, plus the colour-image SEED read a partial `FillRectangle`
/// declares (`raw_dpc::plan_fill`).
///
/// Ordered before the write accesses because `plan_fill` pushes the
/// seed before `plan_render_target_rows` pushes the span, and the
/// journal comparison is access-for-access.
fn packet_with_seed(
    transaction_sequence: u64,
    words: Vec<u32>,
    effect_ranges: &[(u32, u32)],
    seed_range: Option<(u32, u32)>,
) -> WorkloadPacket {
    let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
    let bytes = u32::try_from(words.len() * 4).unwrap();
    let command_range = layout.range(COMMAND_START, COMMAND_START + bytes).unwrap();
    let sync_count = words
        .chunks_exact(2)
        .filter(|command| ((command[0] >> 24) as u8 & 0x3f) == FULL_SYNC)
        .count();
    let full_syncs = (0..sync_count)
        .map(|ordinal| {
            FullSyncBoundary::new(
                2 + ordinal as u64 * 2,
                3 + ordinal as u64 * 2,
                DpInterruptState::Clear,
                DpInterruptState::Asserted,
            )
        })
        .collect();
    let stream = RawCommandStream::Dram(
        DramCommandStream::try_new(vec![DramCommandChunk::try_new(
            command_range,
            words,
            TemporalBoundary::new(1, DpInterruptState::Clear),
            full_syncs,
        )
        .unwrap()])
        .unwrap(),
    );
    let mut accesses = vec![command_access(layout, bytes, 0)];
    if let Some((start, end)) = seed_range {
        accesses.push(
            ResourceAccess::try_new(
                OperationId::new(1),
                AccessMode::Read,
                AccessPurpose::TmemLoadSource,
                ResourceRegion::Rdram {
                    resource: RdramResource::ColorFramebuffer,
                    range: layout.range(start, end).unwrap(),
                },
            )
            .unwrap(),
        );
    }
    let first_effect = accesses.len() as u32;
    accesses.extend(
        effect_ranges
            .iter()
            .enumerate()
            .map(|(index, &(start, end))| {
                effect_access(layout, index as u32 + first_effect, start, end)
            }),
    );
    let journal = ResourceJournal::try_new(
        ResourceJournalLimits::try_new(64, LAYOUT_BYTES).unwrap(),
        accesses,
    )
    .unwrap();
    // Through the preflight + capture pair rather than
    // `WorkloadPacket::try_new`, because a journal that declares any
    // guest read must be finalized against captured bytes for it --
    // the same two-step `packet_with_tmem_sources` uses, and for the
    // identical reason. With no seed the plan declares no reads and the
    // capture is empty, so the packets this builds are unchanged.
    let preflight = WorkloadPacketPreflight::try_new(
        layout,
        WorkloadAdmission::RawDpc {
            transaction_sequence,
        },
        vec![stream],
        journal,
    )
    .unwrap();
    let capture = DeferredGuestReadCapture::new(
        preflight
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                CapturedGuestRead::try_new(
                    *read,
                    vec![read.operation().get() as u8; read.range().len() as usize],
                )
                .unwrap()
            })
            .collect(),
    );
    preflight.finalize(capture).unwrap()
}

fn submit(packet: WorkloadPacket) -> SubmittedTicket {
    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    queue.submit(DecodedTicket::new(packet)).unwrap()
}

fn packet_with_tmem_sources(
    transaction_sequence: u64,
    words: Vec<u32>,
    source_ranges: &[(u32, u32)],
) -> WorkloadPacket {
    packet_with_tmem_sources_in_layout(LAYOUT_BYTES, transaction_sequence, words, source_ranges)
}

fn packet_with_tmem_sources_in_layout(
    layout_bytes: u32,
    transaction_sequence: u64,
    words: Vec<u32>,
    source_ranges: &[(u32, u32)],
) -> WorkloadPacket {
    packet_in_layout_planned_from(
        &RdpState::default(),
        layout_bytes,
        transaction_sequence,
        words,
        source_ranges,
    )
}

/// `packet_with_tmem_sources_in_layout`, with the journal planned against
/// inherited `state` rather than power-on state.
fn packet_in_layout_planned_from(
    state: &RdpState,
    layout_bytes: u32,
    transaction_sequence: u64,
    words: Vec<u32>,
    source_ranges: &[(u32, u32)],
) -> WorkloadPacket {
    let layout = PhysicalMemoryLayout::try_new(layout_bytes).unwrap();
    let bytes = u32::try_from(words.len() * 4).unwrap();
    let command_range = layout.range(COMMAND_START, COMMAND_START + bytes).unwrap();
    let stream = RawCommandStream::Dram(
        DramCommandStream::try_new(vec![DramCommandChunk::try_new(
            command_range,
            words,
            TemporalBoundary::new(1, DpInterruptState::Clear),
            Vec::new(),
        )
        .unwrap()])
        .unwrap(),
    );
    let mut accesses = vec![command_access(layout, bytes, 0)];
    accesses.extend(
        source_ranges
            .iter()
            .enumerate()
            .map(|(index, &(start, end))| tmem_source_access(layout, index as u32 + 1, start, end)),
    );
    let finalize = |accesses: Vec<ResourceAccess>| {
        let declared = accesses
            .iter()
            .map(|access| access.region().declared_bytes())
            .sum::<u32>();
        let journal = ResourceJournal::try_new(
            ResourceJournalLimits::try_new(MAX_RESOURCE_ACCESSES, declared.max(1)).unwrap(),
            accesses,
        )
        .unwrap();
        let preflight = WorkloadPacketPreflight::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence,
            },
            vec![stream.clone()],
            journal,
        )
        .unwrap();
        let capture = DeferredGuestReadCapture::new(
            preflight
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    CapturedGuestRead::try_new(
                        *read,
                        vec![read.operation().get() as u8; read.range().len() as usize],
                    )
                    .unwrap()
                })
                .collect(),
        );
        preflight.finalize(capture).unwrap()
    };
    let probe = finalize(accesses.clone());
    let final_accesses = match decode_raw_dpc(submit(probe), state) {
        Err(RawDpcDecodeError::JournalMismatch { expected, .. }) => expected.into_vec(),
        Ok(_) => accesses,
        Err(error) => {
            panic!("TMEM packet planning probe failed before journal comparison: {error}")
        }
    };
    finalize(final_accesses)
}

fn packet_with_unplanned_tmem_accesses_in_layout(
    layout_bytes: u32,
    transaction_sequence: u64,
    words: Vec<u32>,
    source_ranges: &[(u32, u32)],
    destination_ranges: &[(u32, u32)],
) -> WorkloadPacket {
    let layout = PhysicalMemoryLayout::try_new(layout_bytes).unwrap();
    let bytes = u32::try_from(words.len() * 4).unwrap();
    let command_range = layout.range(COMMAND_START, COMMAND_START + bytes).unwrap();
    let stream = RawCommandStream::Dram(
        DramCommandStream::try_new(vec![DramCommandChunk::try_new(
            command_range,
            words,
            TemporalBoundary::new(1, DpInterruptState::Clear),
            Vec::new(),
        )
        .unwrap()])
        .unwrap(),
    );
    let mut accesses = vec![command_access(layout, bytes, 0)];
    accesses.extend(
        source_ranges
            .iter()
            .enumerate()
            .map(|(index, &(start, end))| tmem_source_access(layout, index as u32 + 1, start, end)),
    );
    let destination_operation = u32::try_from(accesses.len()).unwrap();
    accesses.extend(
        destination_ranges
            .iter()
            .enumerate()
            .map(|(index, &(start, end))| {
                ResourceAccess::try_new(
                    OperationId::new(destination_operation + index as u32),
                    AccessMode::Write,
                    AccessPurpose::TmemLoadDestination,
                    ResourceRegion::Tmem(fn64_render_ir::TmemRange::try_new(start, end).unwrap()),
                )
                .unwrap()
            }),
    );
    let declared = accesses
        .iter()
        .map(|access| access.region().declared_bytes())
        .sum::<u32>();
    let journal = ResourceJournal::try_new(
        ResourceJournalLimits::try_new(MAX_RESOURCE_ACCESSES, declared).unwrap(),
        accesses,
    )
    .unwrap();
    let preflight = WorkloadPacketPreflight::try_new(
        layout,
        WorkloadAdmission::RawDpc {
            transaction_sequence,
        },
        vec![stream],
        journal,
    )
    .unwrap();
    let capture = DeferredGuestReadCapture::new(
        preflight
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                CapturedGuestRead::try_new(
                    *read,
                    vec![read.operation().get() as u8; read.range().len() as usize],
                )
                .unwrap()
            })
            .collect(),
    );
    preflight.finalize(capture).unwrap()
}

fn assert_transfer_geometry_matches_destination_union(decoded: &DecodedRawDpc, load: TmemLoad) {
    let transfer = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
    let mut projected = transfer
        .words()
        .iter()
        .flat_map(|word| match word.physical() {
            crate::TmemTransferPhysicalWord::Linear(range) => vec![range],
            crate::TmemTransferPhysicalWord::SplitBanks { low, high } => vec![low, high],
        })
        .collect::<Vec<_>>();
    projected.sort_unstable_by_key(|range| (range.start(), range.end()));
    let mut canonical: Vec<fn64_render_ir::TmemRange> = Vec::new();
    for range in projected {
        if let Some(last) = canonical.last_mut() {
            if range.start() <= last.end() {
                *last =
                    fn64_render_ir::TmemRange::try_new(last.start(), last.end().max(range.end()))
                        .unwrap();
                continue;
            }
        }
        canonical.push(range);
    }
    assert_eq!(
        canonical,
        transfer
            .destination_accesses()
            .iter()
            .map(|access| match access.region() {
                ResourceRegion::Tmem(range) => range,
                _ => panic!("TMEM destination access has a non-TMEM region"),
            })
            .collect::<Vec<_>>()
    );
}

fn set_texture_image(prefix: u8, format: u32, size: u32, width: u32, address: u32) -> [u32; 2] {
    [
        word(
            prefix,
            SET_TEXTURE_IMAGE,
            format << 21 | size << 19 | (width - 1),
        ),
        address,
    ]
}

fn set_tile(prefix: u8, tile: u32, line: u32, tmem: u32) -> [u32; 2] {
    [
        word(prefix, SET_TILE, 2 << 19 | line << 9 | tmem),
        tile << 24,
    ]
}

fn load_sync(prefix: u8) -> [u32; 2] {
    [word(prefix, LOAD_SYNC, 0), 0]
}

fn decode(words: Vec<u32>) -> Result<DecodedRawDpc, RawDpcDecodeError> {
    let submitted = submit(packet(7, words, &[]));
    decode_raw_dpc(submitted, &RdpState::default())
}

/// `SetZImage` (`0xfe`) and its `SetMaskImage` (`0x3e`) alias both mask
/// to `0x3e` and both bind the depth buffer at `w1 & 0x00ff_ffff` -- the
/// direct probe `gen-zbuffer-setmaskimage-binds-z-image` asserts on the
/// wire. This is the decoder-side twin: both wire opcodes decode to one
/// `SetZImage` kind carrying the same address.
#[test]
fn set_mask_image_and_set_z_image_both_decode_to_a_z_image_binding() {
    // 0x40 is a legal, aligned, in-bounds address for the
    // 16 KiB fixture layout the `decode` helper uses.
    let address = 0x40u32;
    for wire in [0xfeu8, 0x3e] {
        let words = vec![(u32::from(wire) << 24), address];
        let decoded = decode(words).expect("z-image binding must decode, not reject");
        let kind = decoded.commands()[0].kind();
        let RawDpcCommandKind::SetZImage(z_image) = kind else {
            panic!("wire {wire:#04x} must decode to SetZImage, got {kind:?}");
        };
        assert_eq!(
            z_image.address().get(),
            address,
            "wire {wire:#04x} must bind the z-image at w1 & 0x00ffffff"
        );
    }
}

/// #373: retail games bind framebuffers on 8- and 16-byte boundaries (a
/// Z buffer right after a 0x30-byte entry stub at 0x430; allocator blocks
/// behind an 8-byte header). paraLLEl-RDP and RT64 accept any 24-bit
/// address, so these must decode and plan a fill instead of refusing; an
/// address that is 4 mod 8 stays the loud lane gap `fn64-render-reference`
/// shares.
#[test]
fn set_color_image_accepts_eight_byte_aligned_retail_framebuffers() {
    let fill = |address: u32| {
        vec![
            word(0, SET_OTHER_MODE, 3 << 20),
            0,
            word(0, SET_COLOR_IMAGE, 2 << 19 | 3),
            address,
            word(0, SET_FILL_COLOR, 0),
            0,
            word(0, FILL_RECTANGLE, 4 << 12),
            0,
        ]
    };
    let plan = |words| {
        decode_raw_dpc_for_planning(submit(packet(7, words, &[])), &RdpState::default())
    };
    for address in [0x430u32, 0x1008, 0x2030, LAYOUT_BYTES - 8] {
        let decoded = plan(fill(address))
            .unwrap_or_else(|error| panic!("{address:#x} must decode: {error}"));
        let RawDpcCommandKind::SetColorImage(image) = decoded.commands()[1].kind() else {
            panic!("{address:#x}: second command must be SetColorImage");
        };
        assert_eq!(image.address().get(), address);
    }
    let error = plan(fill(0x434)).err().expect("0x434 must refuse");
    assert!(
        error.to_string().contains("not 8-byte aligned"),
        "0x434: {error}"
    );
}

/// The eight triangle opcodes are no longer part of the "still
/// unsupported" table above -- they decode. This proves each one's full
/// public width is consumed successfully rather than rejected.
#[test]
fn every_triangle_width_decodes_successfully_before_subset_rejection_table() {
    for (opcode, width) in [
        (0x08, 32),
        (0x09, 48),
        (0x0a, 96),
        (0x0b, 112),
        (0x0c, 96),
        (0x0d, 112),
        (0x0e, 160),
        (0x0f, 176),
    ] {
        let mut words = vec![0; width / 4];
        words[0] = word(0x80, opcode, 0);
        let decoded = decode(words).unwrap_or_else(|error| {
            panic!("opcode {opcode:#04x} width {width} must decode: {error}")
        });
        assert_eq!(decoded.commands().len(), 1);
        assert!(matches!(
            decoded.commands()[0].kind(),
            RawDpcCommandKind::RawTriangle(_)
        ));
    }
}

/// `0x24`/`0x25` are no longer part of the "still unsupported" table
/// above -- they decode. This proves each one's full 16-byte public
/// width is consumed successfully rather than rejected, mirroring the
/// triangle-width precedent immediately above.
#[test]
fn every_texture_rectangle_opcode_decodes_successfully_before_subset_rejection_table() {
    for opcode in [0x24u8, 0x25] {
        let mut words = vec![0u32; 4];
        words[0] = word(0x80, opcode, 0);
        let decoded = decode(words)
            .unwrap_or_else(|error| panic!("opcode {opcode:#04x} must decode: {error}"));
        assert_eq!(decoded.commands().len(), 1);
        assert!(matches!(
            decoded.commands()[0].kind(),
            RawDpcCommandKind::TextureRectangle(_)
        ));
    }
}

#[test]
fn truncation_table_reports_exact_context_for_every_width_class() {
    let submitted = submit(packet(7, vec![0, 0], &[]));
    let source_identity = TmemLoadSourceIdentity::new(
        submitted.packet().identity(),
        submitted.packet().journal().identity(),
        submitted.identity(),
        submitted.packet().memory_layout(),
    );
    let packet = submitted.packet();
    let mut stream = FlattenedStream::new(packet.identity(), 0, &packet.streams()[0]);
    for (opcode, width) in [(0x00, 8), (0x24, 16), (0x08, 32), (0x0f, 176)] {
        stream.bytes = vec![0; width - 1];
        stream.bytes[0] = 0xc0 | opcode;
        let mut state = RdpState::default();
        let mut delta = RdpStateDelta::default();
        let mut planned = Vec::new();
        let mut commands = Vec::new();
        let error = decode_stream(
            &stream,
            packet.memory_layout(),
            &mut state,
            source_identity,
            &mut delta,
            &mut planned,
            &mut commands,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut PacketTargetLedger::default(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            RawDpcDecodeError::TruncatedCommand {
                location,
                width: actual_width,
                available,
            } if location.workload() == packet.identity()
                && location.stream() == packet.streams()[0].identity()
                && location.chunk_index() == 0
                && location.source_byte_offset() == COMMAND_START
                && location.wire_opcode() == 0xc0 | opcode
                && actual_width == width as u32
                && available == (width - 1) as u32
        ));
    }
}

#[test]
fn unknown_width_is_loud_with_complete_location() {
    let submitted = submit(packet(7, vec![0, 0], &[]));
    let source_identity = TmemLoadSourceIdentity::new(
        submitted.packet().identity(),
        submitted.packet().journal().identity(),
        submitted.identity(),
        submitted.packet().memory_layout(),
    );
    let packet = submitted.packet();
    let mut stream = FlattenedStream::new(packet.identity(), 0, &packet.streams()[0]);
    stream.bytes[0] = 0x50;
    let error = decode_stream(
        &stream,
        packet.memory_layout(),
        &mut RdpState::default(),
        source_identity,
        &mut RdpStateDelta::default(),
        &mut Vec::new(),
        &mut Vec::new(),
        &mut Vec::new(),
        &mut Vec::new(),
        &mut PacketTargetLedger::default(),
    )
    .unwrap_err();
    let RawDpcDecodeError::UnknownCommandWidth { location } = error else {
        panic!("expected unknown command width");
    };
    assert_eq!(location.workload(), packet.identity());
    assert_eq!(location.stream(), packet.streams()[0].identity());
    assert_eq!(location.chunk_index(), 0);
    assert_eq!(location.source_byte_offset(), COMMAND_START);
    assert_eq!(location.wire_opcode(), 0x50);
}

#[test]
fn invalid_command_offset_table_is_byte_exact() {
    for noops in [0usize, 1, 3, 7] {
        let mut words = vec![0; noops * 2];
        words.extend([word(0x40, SET_COLOR_IMAGE, RESERVED_COLOR), 0]);
        let submitted = submit(packet(7, words, &[]));
        let error = decode_raw_dpc(submitted, &RdpState::default()).unwrap_err();
        let rendered = error.to_string();
        let RawDpcDecodeError::InvalidCommand { location, .. } = error else {
            panic!("expected invalid command");
        };
        let offset = u32::try_from(noops * 8).unwrap();
        assert_eq!(location.stream_byte_offset(), offset);
        assert_eq!(location.source_byte_offset(), COMMAND_START + offset);
        assert_eq!(location.wire_opcode(), 0x40 | SET_COLOR_IMAGE);
        assert!(rendered.contains("chunk 0 source byte offset"));
    }
}

#[test]
fn source_offset_selects_the_exact_chunk() {
    let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
    let first_range = layout.range(COMMAND_START, COMMAND_START + 8).unwrap();
    let second_range = layout.range(COMMAND_START + 8, COMMAND_START + 40).unwrap();
    let stream = RawCommandStream::Dram(
        DramCommandStream::try_new(vec![
            DramCommandChunk::try_new(
                first_range,
                vec![0, 0],
                TemporalBoundary::new(1, DpInterruptState::Clear),
                Vec::new(),
            )
            .unwrap(),
            DramCommandChunk::try_new(
                second_range,
                {
                    let mut words = vec![0; 8];
                    words[0] = word(0x80, SET_COLOR_IMAGE, RESERVED_COLOR);
                    words
                },
                TemporalBoundary::new(2, DpInterruptState::Clear),
                Vec::new(),
            )
            .unwrap(),
        ])
        .unwrap(),
    );
    let journal = ResourceJournal::try_new(
        ResourceJournalLimits::try_new(4, 64).unwrap(),
        vec![ResourceAccess::try_new(
            OperationId::new(0),
            AccessMode::Read,
            AccessPurpose::CommandDecode,
            ResourceRegion::Rdram {
                resource: RdramResource::RawCommands,
                range: layout.range(COMMAND_START, COMMAND_START + 40).unwrap(),
            },
        )
        .unwrap()],
    )
    .unwrap();
    let submitted = submit(
        WorkloadPacket::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence: 7,
            },
            vec![stream],
            journal,
        )
        .unwrap(),
    );
    let RawDpcDecodeError::InvalidCommand { location, .. } =
        decode_raw_dpc(submitted, &RdpState::default()).unwrap_err()
    else {
        panic!("expected invalid command");
    };
    assert_eq!(location.chunk_index(), 1);
    assert_eq!(location.stream_byte_offset(), 8);
    assert_eq!(location.source_byte_offset(), COMMAND_START + 8);
    assert_eq!(location.wire_opcode(), 0x80 | SET_COLOR_IMAGE);
}

#[test]
fn xbus_noop_has_an_exact_rsp_dmem_command_plan() {
    let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
    let range = DmemRange::try_new(0x100, 0x108).unwrap();
    let stream = RawCommandStream::Xbus(
        XbusCommandStream::try_new(vec![XbusCommandChunk::try_new(
            range,
            vec![0xc0, 0, 0, 0, 0, 0, 0, 0],
            TemporalBoundary::new(1, DpInterruptState::Clear),
            Vec::new(),
        )
        .unwrap()])
        .unwrap(),
    );
    let access = ResourceAccess::try_new(
        OperationId::new(0),
        AccessMode::Read,
        AccessPurpose::CommandDecode,
        ResourceRegion::RspDmem(range),
    )
    .unwrap();
    let journal =
        ResourceJournal::try_new(ResourceJournalLimits::try_new(1, 8).unwrap(), vec![access])
            .unwrap();
    let submitted = submit(
        WorkloadPacket::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence: 7,
            },
            vec![stream],
            journal,
        )
        .unwrap(),
    );
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
    assert_eq!(decoded.resource_plan().accesses(), [access]);
    assert_eq!(decoded.commands()[0].location().source_byte_offset(), 0x100);
}

#[test]
fn all_low_noop_variants_and_four_prefixes_are_admitted() {
    let mut words = Vec::new();
    for prefix in [0x00, 0x40, 0x80, 0xc0] {
        for variant in 0..=7 {
            words.extend([word(prefix, variant, 0x005a_5a5a), 0xa5a5_a5a5]);
        }
    }
    let submitted = submit(packet(7, words, &[]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
    assert_eq!(decoded.commands().len(), 32);
    for (index, command) in decoded.commands().iter().enumerate() {
        assert_eq!(
            command.kind(),
            RawDpcCommandKind::NoOp {
                variant: (index % 8) as u8
            }
        );
    }
    assert_eq!(decoded.state_delta(), &RdpStateDelta::default());
}

// ------------------------------------------------------------------
// WM2000's three blocking opcodes: SyncPipe (0x27), SyncTile (0x28), and
// the 0x1f stream terminator.
//
// Measured motivation, not speculative coverage: the census
// (`docs/rt64/RT64-WM2000-CENSUS.md` §3) counted 20,800 + 1,808 + 219
// occurrences across 218/218 frames of a real WM2000 run. Each was a
// whole-stream abort, so these three ids alone held every frame at zero
// decoded commands.
// ------------------------------------------------------------------

/// All three newly-admitted ids decode as `NoOp` under all four wire
/// prefixes, and none of them stages any RDP state.
///
/// The `state_delta` assertion is the load-bearing half. "It decodes" is
/// necessary but not sufficient: admitting an opcode that quietly staged
/// state would move pixels, and the whole argument for admitting these
/// three without designing a semantic is that `NoOp` cannot.
#[test]
fn the_three_wm2000_blocking_ids_decode_as_state_free_noops() {
    for prefix in [0x00u8, 0x40, 0x80, 0xc0] {
        for id in [SYNC_PIPE, SYNC_TILE, STREAM_TERMINATOR] {
            // Nonzero payloads: the RDP assigns no field to any of these
            // three, so a decoder that read one would be inventing it.
            let words = vec![word(prefix, id, 0x005a_5a5a), 0xa5a5_a5a5];
            let submitted = submit(packet(7, words, &[]));
            let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap_or_else(|error| {
                panic!("id {id:#04x} under prefix {prefix:#04x} must decode: {error}")
            });
            assert_eq!(decoded.commands().len(), 1);
            assert_eq!(
                decoded.commands()[0].kind(),
                RawDpcCommandKind::NoOp { variant: id },
                "id {id:#04x} must decode as a NoOp carrying its own variant"
            );
            assert_eq!(
                decoded.state_delta(),
                &RdpStateDelta::default(),
                "id {id:#04x} must stage no RDP state; admitting it must not be able to \
                 move a pixel"
            );
        }
    }
}

/// **The measurement this slice exists for.** A WM2000-shaped command
/// sequence -- fill state, a fill, the sync ops it really interleaves,
/// and its `0x1f` terminator -- decodes end to end instead of aborting.
///
/// Shaped from the census's own per-frame profile (§3): every frame
/// issues `SyncPipe` many times, `SyncTile` occasionally, a
/// `FillRectangle`, and exactly one terminator last. Deliberately NOT a
/// mixed fill+TMEM packet -- this test is about DECODE, and keeping the
/// two concerns apart is what makes a failure here point at the decoder.
/// The fill+TMEM composition the census recorded as a hard refusal at
/// 218/218 frames is now admitted at execution
/// (`production::StagedOutcome::MixedFillAndTmemLoads`), and is proven
/// by that module's own tests plus `fn64-abi`'s
/// `raw_dpc_session_integration` end-to-end pair.
///
/// The command count is asserted exactly, and the terminator's position
/// with it: a decoder that treated `0x1f` as a `break` would return 9
/// commands rather than 10 and would silently drop everything after the
/// first terminator in a coalesced stream.
#[test]
fn a_wm2000_shaped_stream_decodes_end_to_end_rather_than_aborting() {
    let mut words = Vec::new();
    // Frame setup, then the syncs WM2000 actually interleaves.
    words.extend([word(0, SYNC_PIPE, 0), 0]);
    words.extend(state_words(0));
    words.extend([word(0, SYNC_TILE, 0), 0]);
    words.extend([word(0, SYNC_PIPE, 0), 0]);
    words.extend([word(0, FILL_RECTANGLE, 4 << 12 | 4), 0]);
    words.extend([word(0, SYNC_PIPE, 0), 0]);
    words.extend([word(0, FULL_SYNC, 0), 0]);
    // The terminator the game writes to end every submission.
    words.extend([word(0, STREAM_TERMINATOR, 0), 0]);

    let submitted = submit(packet(7, words, &[(0, 16)]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default())
        .expect("a WM2000-shaped stream must decode end to end");

    // 4 syncs + 3 state + 1 fill + 1 FullSync + 1 terminator.
    assert_eq!(
        decoded.commands().len(),
        10,
        "every command must be decoded, including the ones after the terminator's \
         predecessors -- a `break` on 0x1f would come up short"
    );
    assert_eq!(
        decoded.commands().last().unwrap().kind(),
        RawDpcCommandKind::NoOp {
            variant: STREAM_TERMINATOR
        },
        "the terminator must be the last decoded command, not the end of decoding"
    );
    assert!(
        decoded
            .commands()
            .iter()
            .any(|command| matches!(command.kind(), RawDpcCommandKind::FillRectangle(_))),
        "the fill must survive the syncs around it"
    );
    // The fill's own state really was staged, so "it decoded" is not
    // passing on an empty stream.
    assert_eq!(
        decoded.staged_state().fill_color().unwrap().rgba32(),
        [0x21, 0x3c, 0x4d, 0x59],
        "the fill color from state_words must be staged"
    );
}

/// A terminator mid-stream does not truncate the commands after it.
///
/// This is the specific defect a `break`-based reading of `0x1f` would
/// introduce, and it is invisible to a fixture whose terminator is last.
/// Coalesced submissions really do carry more than one.
#[test]
fn a_mid_stream_terminator_does_not_truncate_what_follows() {
    let mut words = Vec::new();
    words.extend([word(0, STREAM_TERMINATOR, 0), 0]);
    words.extend(state_words(0));
    words.extend([word(0, STREAM_TERMINATOR, 0), 0]);
    words.extend([word(0, FILL_RECTANGLE, 4 << 12 | 4), 0]);
    words.extend([word(0, STREAM_TERMINATOR, 0), 0]);

    let submitted = submit(packet(7, words, &[(0, 16)]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default())
        .expect("terminators must not abort the stream");
    assert_eq!(
        decoded.commands().len(),
        7,
        "three terminators plus three state commands plus the fill -- a decoder that \
         stopped at the first terminator would report 1"
    );
    assert!(
        decoded
            .commands()
            .iter()
            .any(|command| matches!(command.kind(), RawDpcCommandKind::FillRectangle(_))),
        "the fill sits after two terminators and must still be decoded"
    );
}

/// Admitting three ids must not have widened the door for a fourth.
///
/// The two neighbour classes are refused at *different layers*, and the
/// test asserts each where it actually happens rather than forcing both
/// through one path:
///
/// - `0x1e`/`0x20` bracket the terminator inside the still-rejected
///   `0x10..=0x23` block. They never reach this decoder at all --
///   `WorkloadPacket` construction validates command widths through
///   `fn64-render-ir`'s own copy of the table and refuses first, with
///   `ValidationError::UnknownRdpOpcode`. Discovered by writing this
///   test against `decode_raw_dpc` and watching the packet builder panic
///   instead; asserting at the decoder would have been asserting against
///   a layer that never sees the input.
#[test]
fn the_neighbouring_ids_are_still_refused() {
    let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
    let one_command_stream = |id: u8| {
        DramCommandStream::try_new(vec![DramCommandChunk::try_new(
            layout.range(COMMAND_START, COMMAND_START + 8).unwrap(),
            vec![word(0, id, 0), 0],
            TemporalBoundary::new(1, DpInterruptState::Clear),
            Vec::new(),
        )
        .expect("chunk construction validates length, not opcodes")])
    };
    for id in [0x1eu8, 0x20] {
        let error = one_command_stream(id)
            .expect_err("an id with no admitted width must be refused before decode");
        assert!(
            matches!(error, ValidationError::UnknownRdpOpcode { .. }),
            "id {id:#04x} must still have no admitted width; the carve-out was one id \
             wide. Got {error:?}"
        );
    }
    // The same construction with the carved-out id succeeds, so the two
    // assertions above are discriminating rather than rejecting
    // everything put in front of them.
    one_command_stream(STREAM_TERMINATOR)
        .expect("the measured terminator must be accepted where its neighbours are not");
}

#[test]
fn raw_dpc_setup_commands_are_admitted() {
    for prefix in [0x00, 0x40, 0x80, 0xc0] {
        let submitted = submit(packet(
            7,
            vec![
                word(prefix, SET_KEY_GB, 0),
                0,
                word(prefix, SET_KEY_R, 0),
                0,
                word(prefix, SET_CONVERT, 0),
                0,
            ],
            &[],
        ));
        let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
        let [key_gb, key_r, convert] = decoded.commands() else {
            panic!("expected three 8-byte setup commands");
        };
        assert!(matches!(key_gb.kind(), RawDpcCommandKind::SetKeyGb(_)));
        assert!(matches!(key_r.kind(), RawDpcCommandKind::SetKeyR(_)));
        assert!(matches!(convert.kind(), RawDpcCommandKind::SetConvert(_)));
        for (command, offset) in decoded.commands().iter().zip([0, 8, 16]) {
            assert_eq!(command.location().stream_byte_offset(), offset);
            assert_eq!(command.location().wire_opcode() & 0xc0, prefix);
        }
    }
}

#[test]
fn raw_dpc_setup_command_fields_match_rt64() {
    use crate::rt64_gbi_rdp_decode::{decode_set_convert, decode_set_key_gb, decode_set_key_r};

    // Walking bits exercise every field boundary and reserved bit,
    // including both halves of k2. The all-ones case checks each mask.
    let patterns = [0, u64::MAX, 0x00bd_53c6_197a_82f1]
        .into_iter()
        .chain((0..56).map(|bit| 1u64 << bit));
    for bits in patterns {
        let w0 = (bits >> 32) as u32 & 0xff_ffff;
        let w1 = bits as u32;
        let convert_word = word(0xc0, SET_CONVERT, w0);
        let key_r_word = word(0xc0, SET_KEY_R, w0);
        let key_gb_word = word(0xc0, SET_KEY_GB, w0);
        let submitted = submit(packet(
            7,
            vec![convert_word, w1, key_r_word, w1, key_gb_word, w1],
            &[],
        ));
        let durable = RdpState::default();
        let decoded = decode_raw_dpc(submitted, &durable).unwrap();
        let [convert, key_r, key_gb] = decoded.commands() else {
            panic!("expected three setup commands for {bits:#016x}");
        };
        let RawDpcCommandKind::SetConvert(convert) = convert.kind() else {
            panic!("expected SetConvert");
        };
        let RawDpcCommandKind::SetKeyR(key_r) = key_r.kind() else {
            panic!("expected SetKeyR");
        };
        let RawDpcCommandKind::SetKeyGb(key_gb) = key_gb.kind() else {
            panic!("expected SetKeyGb");
        };

        let rt64 = decode_set_convert(convert_word, w1);
        assert_eq!(
            [convert.k0, convert.k1, convert.k2, convert.k3, convert.k4, convert.k5].map(i32::from),
            [rt64.k0, rt64.k1, rt64.k2, rt64.k3, rt64.k4, rt64.k5],
            "SetConvert payload {bits:#016x}",
        );
        let rt64 = decode_set_key_r(key_r_word, w1);
        assert_eq!(
            [
                u32::from(key_r.width_r),
                u32::from(key_r.center_r),
                u32::from(key_r.scale_r)
            ],
            [rt64.w_r, rt64.c_r, rt64.s_r],
            "SetKeyR payload {bits:#016x}",
        );
        let rt64 = decode_set_key_gb(key_gb_word, w1);
        assert_eq!(
            [
                u32::from(key_gb.width_g),
                u32::from(key_gb.width_b),
                u32::from(key_gb.center_g),
                u32::from(key_gb.scale_g),
                u32::from(key_gb.center_b),
                u32::from(key_gb.scale_b),
            ],
            [rt64.w_g, rt64.w_b, rt64.c_g, rt64.s_g, rt64.c_b, rt64.s_b],
            "SetKeyGB payload {bits:#016x}",
        );

        let (staged, ..) = decoded.into_staged_state().into_parts();
        assert_eq!(staged.convert(), Some(convert));
        assert_eq!(staged.key_r(), Some(key_r));
        assert_eq!(staged.key_gb(), Some(key_gb));
        assert_eq!(durable, RdpState::default());
    }
}

#[test]
fn every_admitted_state_command_accepts_all_four_wire_prefixes() {
    for prefix in [0x00, 0x40, 0x80, 0xc0] {
        let submitted = submit(packet(7, fixture_words(prefix), &[(0, 16)]));
        let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
        assert_eq!(decoded.commands().len(), 5);
        assert_eq!(
            decoded.staged_state().fill_color().unwrap().rgba32(),
            [0x21, 0x3c, 0x4d, 0x59]
        );
        for command in decoded.commands() {
            assert_eq!(command.location().wire_opcode() & 0xc0, prefix);
        }
    }
}

/// M4.3.4 end-to-end: decode a real raw-DPC command stream containing a
/// `FillRectangle` and execute the decoded command against a real color
/// target, proving `execute_fill_rectangle` is a genuine production
/// consumer of `decode_raw_dpc`'s output -- not just of an independently
/// hand-built `FillRectangle` value.
#[test]
fn decoded_fill_rectangle_executes_against_a_real_color_target() {
    use crate::targets::{
        execute_fill_rectangle, ColorTargetExtent, ColorTargetFormat, ColorTargetKey,
        ColorTargetRegistry,
    };

    let submitted = submit(packet(7, fixture_words(0), &[(0, 16)]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
    let fill_rectangle_command = decoded
        .commands()
        .iter()
        .find_map(|command| match command.kind() {
            RawDpcCommandKind::FillRectangle(rectangle) => Some(rectangle),
            _ => None,
        })
        .expect("fixture_words contains exactly one FillRectangle");

    let color_image = decoded.staged_state().color_image().unwrap();
    let other_mode = decoded.staged_state().other_mode();
    let fill_color = decoded.staged_state().fill_color().unwrap();
    assert_eq!(color_image.width(), 2);

    let registry = ColorTargetRegistry::try_new(color_image.address().layout(), 1).unwrap();
    let key = ColorTargetKey::try_new(
        color_image.address(),
        ColorTargetExtent::try_new(color_image.width(), 2).unwrap(),
        ColorTargetFormat::try_from_rdp(color_image.format(), color_image.size()).unwrap(),
    )
    .unwrap();
    let candidate = registry.begin_candidate(key).unwrap();

    let completed = execute_fill_rectangle(
        &candidate,
        other_mode,
        fill_color,
        fill_rectangle_command,
        crate::targets::RdpScissorRect::from_wire_quarter_pixels(0, 0, 0, 0xffff, 0xffff),
        None,
    )
    .unwrap()
    .expect_visible("full-target fill must be visible");
    // RGBA32, period 1: every pixel is the fill color's RGB + expanded
    // low-5-bit alpha-coverage byte. 0x59 & 0x1f = 0x19; expand_five(0x19)
    // = (0x19<<3)|(0x19>>2) = 0xc8|0x06 = 0xce.
    assert_eq!(
        completed.device_bytes().device_bytes(),
        [0x21, 0x3c, 0x4d, 0xce].repeat(4)
    );
    assert_eq!(completed.rectangle().width(), 2);
    assert_eq!(completed.rectangle().height(), 2);
}

/// A `FillRectangle` before any `SetOtherMode` is not an "OtherMode"
/// refusal: the register holds its power-on one-cycle value, so the first
/// missing precondition is the colour image.
#[test]
fn state_order_table_rejects_each_missing_precondition() {
    let cases = [
        ("SetColorImage", vec![word(0, FILL_RECTANGLE, 0), 0]),
        (
            "SetColorImage",
            vec![
                word(0, SET_OTHER_MODE, 3 << 20),
                256,
                word(0, FILL_RECTANGLE, 0),
                0,
            ],
        ),
        (
            "SetFillColor",
            vec![
                word(0, SET_OTHER_MODE, 3 << 20),
                0,
                word(0, SET_COLOR_IMAGE, 3 << 19 | 1),
                0,
                word(0, FILL_RECTANGLE, 0),
                0,
            ],
        ),
    ];
    for (expected, words) in cases {
        let error = decode(words).unwrap_err();
        let RawDpcDecodeError::InvalidCommand { location, reason } = error else {
            panic!("expected state-invalid command");
        };
        assert!(reason.contains(expected));
        assert_eq!(location.wire_opcode() & 0x3f, FILL_RECTANGLE);
    }
}

#[test]
fn hostile_state_mutation_table_is_loud_and_located() {
    let mut cases = vec![
        (
            "reserved image format",
            vec![word(0, SET_COLOR_IMAGE, 7 << 21 | 3 << 19 | 1), 0],
        ),
        (
            "unaligned image",
            vec![word(0, SET_COLOR_IMAGE, 3 << 19 | 1), 4],
        ),
        ("draw outside RDRAM", {
            let mut words = state_words(0);
            words[3] = LAYOUT_BYTES;
            words.extend([word(0, FILL_RECTANGLE, 4 << 12), 0]);
            words
        }),
    ];
    let mut unsupported_image = vec![
        word(0, SET_OTHER_MODE, 3 << 20),
        0,
        word(0, SET_COLOR_IMAGE, 1),
        0,
        word(0, SET_FILL_COLOR, 0),
        0,
    ];
    unsupported_image.extend([word(0, FILL_RECTANGLE, 0), 0]);
    cases.push(("unsupported image size", unsupported_image));
    let copy_cycle_fill = vec![
        word(0, SET_OTHER_MODE, 2 << 20),
        0,
        word(0, SET_COLOR_IMAGE, 3 << 19 | 1),
        0,
        word(0, FILL_RECTANGLE, 4 << 12),
        0,
    ];
    cases.push(("copy-cycle fill rectangle", copy_cycle_fill));
    for (name, words) in cases {
        let submitted = submit(packet(7, words, &[]));
        let workload = submitted.packet().identity();
        let stream = submitted.packet().streams()[0].identity();
        let error = decode_raw_dpc(submitted, &RdpState::default()).unwrap_err();
        let RawDpcDecodeError::InvalidCommand { location, .. } = &error else {
            panic!("{name}: expected state-invalid command, got {error:?}");
        };
        assert_eq!(location.workload(), workload, "{name}");
        assert_eq!(location.stream(), stream, "{name}");
        let rendered = error.to_string();
        assert!(
            rendered.contains("source byte offset"),
            "{name}: {rendered}"
        );
        assert!(rendered.contains("wire opcode"), "{name}: {rendered}");
    }
}

/// This card removes `SET_OTHER_MODE`'s decode-time cycle-type gate
/// (`raw_dpc::mod.rs`'s old `if value.cycle_type() != CycleType::Fill`
/// check): every cycle type RT64's own `RDP::setOtherMode` accepts
/// (`OneCycle`/`TwoCycle`/`Copy`/`Fill` -- RT64 never gates this setter
/// on cycle type) must now decode successfully here too, not just
/// `Fill`.
#[test]
fn set_other_mode_decodes_successfully_for_every_cycle_type() {
    for (name, cycle_bits) in [
        ("OneCycle", 0u32),
        ("TwoCycle", 1u32),
        ("Copy", 2u32),
        ("Fill", 3u32),
    ] {
        let words = vec![word(0, SET_OTHER_MODE, cycle_bits << 20), 0];
        let decoded = decode(words).unwrap_or_else(|error| {
            panic!("{name}: SetOtherMode must decode for every cycle type, got {error:?}")
        });
        assert!(
            matches!(
                decoded.commands()[0].kind(),
                RawDpcCommandKind::SetOtherMode(_)
            ),
            "{name}"
        );
    }
}

/// **Replaces the card that asserted a non-Fill cycle type is
/// *rejected*.** That assertion pinned scaffolding, not hardware: the
/// RDP defines `G_FILLRECT` in every cycle type, and cycle type selects
/// how the rectangle's content is produced, not whether the command is
/// legal. See `plan_fill`'s own doc for the three authorities
/// (fn64's reference lane `raster/draw.rs:113-128`, RT64
/// `rt64_rdp.cpp:1033-1050`, and the measured WM2000 packet in
/// `docs/WM2000-FILLRECT-EVIDENCE.txt`).
///
/// FAILS BEFORE this change (`decode` returned `Err(InvalidCommand {
/// reason: "FillRectangle requires staged fill-cycle OtherMode" })`),
/// PASSES AFTER (the whole stream decodes and the fill is admitted).
///
/// Both halves are asserted, and the second is the one that matters:
/// it is not enough that the decode stops failing, the `FillRectangle`
/// must actually be present as a decoded command. A change that
/// silently dropped the command would satisfy the first assertion
/// alone.
#[test]
fn a_combined_cycle_fill_rectangle_decodes_and_is_admitted() {
    for (name, cycle_bits) in [("OneCycle", 0u32), ("TwoCycle", 1)] {
        let words = vec![
            word(0, SET_OTHER_MODE, cycle_bits << 20),
            0,
            word(0, SET_COLOR_IMAGE, 3 << 19 | 1),
            0,
            word(0, SET_FILL_COLOR, 0),
            0x213c_4d59,
            word(0, FILL_RECTANGLE, 4 << 12 | 4),
            0,
        ];
        // The packet carries no journal, so a command that DECLARES
        // accesses now reports `JournalMismatch` rather than `Ok` --
        // which is itself the fact this test exists to pin, since the
        // dropped-command bug declared nothing at all. Re-decode against
        // the planner's own expected list (the same technique
        // `combined_cycle_fill_rectangles_declare_their_write_and_copy_cycle_declares_none`
        // uses) so the assertion below is about the decoded COMMAND, not
        // about journal bookkeeping.
        let expected = match decode(words.clone()) {
            Err(RawDpcDecodeError::JournalMismatch { expected, .. }) => expected.into_vec(),
            Ok(_) => panic!(
                "{name}: a combined-cycle FillRectangle must DECLARE accesses; \
                 an empty-journal packet decoding cleanly means it declared none, \
                 which is exactly the bug that dropped WM2000's sixty clear bands"
            ),
            Err(error) => panic!("{name}: unexpected decode failure: {error:?}"),
        };
        // The declared set: the command read, the SEED read the combined
        // path composes over, and the render-target write.
        assert_eq!(
            expected
                .iter()
                .filter(|access| access.mode() == AccessMode::Write
                    && access.purpose() == AccessPurpose::RenderTarget)
                .count(),
            1,
            "{name}: exactly one render-target write must be declared"
        );
        assert_eq!(
            expected
                .iter()
                .filter(|access| access.mode() == AccessMode::Read
                    && access.purpose() == AccessPurpose::TmemLoadSource)
                .count(),
            1,
            "{name}: the combined path composes over prior content, so it must \
             declare a seed read -- the Fill-cycle path never needed one"
        );
        // The write targets the colour framebuffer, which is what makes
        // this a real clear rather than a declaration against nothing.
        assert!(
            expected.iter().any(|access| {
                access.mode() == AccessMode::Write
                    && access.purpose() == AccessPurpose::RenderTarget
            }),
            "{name}: the declared write must be a RenderTarget colour-framebuffer \
             write -- the command is admitted and executed, not silently dropped"
        );
    }
}

#[test]
fn a_combined_cycle_fill_rectangle_does_not_require_set_fill_color() {
    let words = vec![
        word(0, SET_OTHER_MODE, 0),
        0,
        word(0, SET_COLOR_IMAGE, 3 << 19 | 1),
        0,
        word(0, FILL_RECTANGLE, 8 << 12 | 8),
        0,
    ];
    match decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default()) {
        Err(RawDpcDecodeError::JournalMismatch { expected, .. }) => assert!(
            expected.iter().any(|access| {
                access.mode() == AccessMode::Write
                    && access.purpose() == AccessPurpose::RenderTarget
            }),
            "combined-cycle G_FILLRECT must declare its write without a SetFillColor"
        ),
        Ok(_) => panic!("the empty submitted journal cannot match the declared write"),
        Err(error) => {
            panic!("combined-cycle G_FILLRECT must not require SetFillColor, got {error:?}")
        }
    }
}

/// Fill cycle includes its lower/right edge; one-/two-cycle excludes it.
/// These fixtures therefore use encoded edge 1 for Fill and edge 2 for
/// combined mode so both cover the same 2x2 rectangle on a two-pixel-wide
/// target. Each must declare its one whole-width write. Copy cycle stays
/// a loud refusal because it has no guaranteed public result.
#[test]
fn combined_cycle_fill_rectangles_declare_their_write_and_copy_cycle_declares_none() {
    let stream = |cycle_bits: u32| {
        let lower_right = if cycle_bits == 3 { 4 } else { 8 };
        vec![
            word(0, SET_OTHER_MODE, cycle_bits << 20),
            0,
            word(0, SET_COLOR_IMAGE, 3 << 19 | 1),
            0,
            word(0, SET_FILL_COLOR, 0),
            0x213c_4d59,
            word(0, FILL_RECTANGLE, lower_right << 12 | lower_right),
            0,
        ]
    };
    // The plan's OWN access list, read the way `plan_raw_dpc_inner`
    // reads it in production: decode against a journal the packet does
    // not carry, and take the planner's list off the resulting
    // `JournalMismatch::expected`. Going through `decode`'s success
    // path instead would require guessing the journal in advance --
    // which is the very number under test.
    let render_target_writes = |cycle_bits: u32| {
        let submitted = submit(packet(7, stream(cycle_bits), &[]));
        let accesses = match decode_raw_dpc(submitted, &RdpState::default()) {
            Err(RawDpcDecodeError::JournalMismatch { expected, .. }) => expected.into_vec(),
            Ok(decoded) => decoded.resource_plan().accesses().to_vec(),
            Err(error) => panic!("every cycle type must decode or mismatch, got {error:?}"),
        };
        accesses
            .iter()
            .filter(|access| {
                access.mode() == AccessMode::Write
                    && access.purpose() == AccessPurpose::RenderTarget
            })
            .count()
    };

    // The control arm. Fill cycle (bits 3) still declares its write --
    // this is what makes the fixture non-degenerate: without it, a
    // planner that declared nothing for EVERY cycle type would pass the
    // zero-write assertions below.
    assert_eq!(
        render_target_writes(3),
        1,
        "a Fill-cycle FillRectangle must still declare its one whole-width write"
    );
    // One- and two-cycle now DECLARE their write, because
    // `execute_combined_fill_rectangle` executes them. Declaration and
    // execution must agree on the geometry, which is the whole reason
    // this assertion flipped rather than being deleted: while these
    // declared nothing, WM2000's sixty one-cycle clear bands were
    // dropped and the stale framebuffer reached VI
    // (`docs/WM2000-FILLRECT-EVIDENCE.txt` captures the measured packet;
    // the `one-cycle-fill-band` parity case pins the fix against RT64).
    for (name, cycle_bits) in [("OneCycle", 0u32), ("TwoCycle", 1)] {
        assert_eq!(
            render_target_writes(cycle_bits),
            1,
            "{name}: a combined-cycle FillRectangle must declare the write its \
             executor performs -- declaring none is what dropped WM2000's clears"
        );
    }

    // Copy cycle is REFUSED outright, which is stronger than declaring
    // no write: `G_FILLRECT` in copy cycle has no guaranteed public
    // result, so the decoder rejects the command by name rather than
    // admitting it and quietly painting nothing. The reference backend
    // asserts the same sentence
    // (`fn64-render-reference/src/raster/draw.rs`), so this is the two
    // backends agreeing on a refusal, not an fn64 limitation.
    let copy_cycle = decode_raw_dpc(submit(packet(7, stream(2), &[])), &RdpState::default());
    match copy_cycle {
        Err(RawDpcDecodeError::InvalidCommand { reason, .. }) => assert_eq!(
            reason, "G_FILLRECT in copy cycle has no guaranteed public result; use G_TEXRECT",
            "copy-cycle G_FILLRECT must be refused by that exact name"
        ),
        other => panic!("copy-cycle G_FILLRECT must be refused, got {other:?}"),
    }
}

/// The real WM2000 packet, replayed from the measured wire bytes.
///
/// Not a synthesized approximation: these are the first commands of the
/// 600-byte stream captured at VI swap 2522 on the real ROM and
/// recorded verbatim in `docs/WM2000-FILLRECT-EVIDENCE.txt`. The
/// `SetOtherMode` words are the guest's own
/// (`0xef08acff 0x00504240`, cycle bits 0 = one cycle), and the
/// `FillRectangle` is the guest's own first band
/// (`0xf677c010 0x00000000`).
///
/// Hand-decoded from the wire, independently of any fn64 code: word 0
/// is `0xf677c010`, so `lrx = (0x77c010 >> 12) & 0xfff = 0x77c = 1916`
/// and `lry = 0x010 = 16`; word 1 is zero, so `ulx = uly = 0`. Divided
/// by 4 that is x 0..=478 (inclusive edges) and y 0..=4 -- a full-width
/// four-scanline band, one of the 60 that tile a 480x240 screen.
///
/// FAILS BEFORE with the exact production error string, PASSES AFTER.
#[test]
fn the_measured_wm2000_swap_2522_packet_decodes() {
    // The guest's own SetOtherMode: 0xef08acff / 0x00504240.
    // Cycle bits are (0x08acff >> 20) & 3 == 0 -- one cycle.
    let other_mode_high = 0x0008_acffu32;
    assert_eq!(
        (other_mode_high >> 20) & 3,
        0,
        "hand-check of the measured wire word: WM2000 stages ONE-cycle here"
    );
    let words = vec![
        0xef00_0000 | other_mode_high,
        0x0050_4240,
        word(0, SET_COLOR_IMAGE, 3 << 19 | 479),
        0,
        // The guest's own first band, verbatim.
        0xf677_c010,
        0x0000_0000,
    ];
    let decoded = decode_raw_dpc(
        submit(packet_with_seed(
            7,
            words,
            &[(0, 1916), (1920, 3836), (3840, 5756), (5760, 7676)],
            Some((0, 7680)),
        )),
        &RdpState::default(),
    )
    .expect(
        "the measured WM2000 packet must decode; before this change it failed with              \"FillRectangle requires staged fill-cycle OtherMode\"",
    );
    let fill = decoded
        .commands()
        .iter()
        .find_map(|command| match command.kind() {
            RawDpcCommandKind::FillRectangle(rectangle) => Some(rectangle),
            _ => None,
        })
        .expect("the guest's FillRectangle must be admitted");
    // Hand-derived above from 0xf677c010, never read back from the
    // decoder's own extraction.
    assert_eq!(fill.lower_right_x(), 1916);
    assert_eq!(fill.lower_right_y(), 16);
    assert_eq!(fill.upper_left_x(), 0);
    assert_eq!(fill.upper_left_y(), 0);
}

#[test]
fn full_sync_preserves_unassigned_nonzero_payload_bits() {
    let words = vec![word(0x80, FULL_SYNC, 0x005a_a55a), 0xa5a5_5a5a];
    let decoded = decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default()).unwrap();
    assert!(matches!(
        decoded.commands()[0].kind(),
        RawDpcCommandKind::FullSync(_)
    ));
}

#[test]
fn resource_plan_growth_is_bounded_at_the_command_location() {
    let mut words = vec![
        word(0, SET_OTHER_MODE, 3 << 20),
        0,
        word(0, SET_COLOR_IMAGE, 3 << 19 | 2),
        0,
        word(0, SET_FILL_COLOR, 0),
        0,
    ];
    // Each fill declares one access per row of 1024.
    for _ in 0..=MAX_RESOURCE_ACCESSES / 1024 {
        words.extend([word(0, FILL_RECTANGLE, 4 << 12 | (1023 * 4)), 0]);
    }
    let submitted = submit(packet(7, words, &[]));
    let error = decode_raw_dpc(submitted, &RdpState::default()).unwrap_err();
    assert!(matches!(
        error,
        RawDpcDecodeError::InvalidCommand { location, reason }
            if location.wire_opcode() & 0x3f == FILL_RECTANGLE
                && reason.contains("bounded resource-plan")
    ));
}

#[test]
fn exact_journal_equality_includes_order_identity_and_cardinality() {
    let valid = packet(7, fixture_words(0), &[(0, 16)]);
    let expected = valid.journal().accesses().to_vec();
    for accesses in [
        vec![expected[0]],
        vec![
            ResourceAccess::try_new(
                OperationId::new(0),
                expected[1].mode(),
                expected[1].purpose(),
                expected[1].region(),
            )
            .unwrap(),
            ResourceAccess::try_new(
                OperationId::new(1),
                expected[0].mode(),
                expected[0].purpose(),
                expected[0].region(),
            )
            .unwrap(),
        ],
        vec![
            expected[0],
            ResourceAccess::try_new(
                OperationId::new(9),
                expected[1].mode(),
                expected[1].purpose(),
                expected[1].region(),
            )
            .unwrap(),
        ],
        vec![
            expected[0],
            expected[1],
            ResourceAccess::try_new(
                OperationId::new(2),
                AccessMode::Read,
                AccessPurpose::UploadSource,
                ResourceRegion::Rdram {
                    resource: RdramResource::Buffer,
                    range: valid.memory_layout().range(0x200, 0x208).unwrap(),
                },
            )
            .unwrap(),
        ],
    ] {
        let journal = ResourceJournal::try_new(
            ResourceJournalLimits::try_new(64, LAYOUT_BYTES).unwrap(),
            accesses.clone(),
        )
        .unwrap();
        let altered = WorkloadPacket::try_new(
            valid.memory_layout(),
            valid.admission(),
            valid.streams().to_vec(),
            journal,
        )
        .unwrap();
        let submitted = submit(altered);
        let RawDpcDecodeError::JournalMismatch {
            expected: planned,
            actual,
            ..
        } = decode_raw_dpc(submitted, &RdpState::default()).unwrap_err()
        else {
            panic!("expected exact journal mismatch");
        };
        assert_eq!(&*planned, expected);
        assert_eq!(&*actual, accesses);

        let seed_journal = ResourceJournal::try_new(
            ResourceJournalLimits::try_new(64, LAYOUT_BYTES).unwrap(),
            accesses,
        )
        .unwrap();
        let seed_packet = WorkloadPacket::try_new(
            valid.memory_layout(),
            valid.admission(),
            valid.streams().to_vec(),
            seed_journal,
        )
        .unwrap();
        let planning =
            decode_raw_dpc_for_planning(submit(seed_packet), &RdpState::default()).unwrap();
        assert_eq!(
            planning.resource_plan().accesses(),
            expected,
            "planning authority must be decoder-derived for every seed mutation",
        );
    }
}

#[test]
fn planning_decode_type_exposes_no_submitted_or_staged_execution_authority() {
    let source = include_str!("mod.rs");
    let start = source
        .find("pub(crate) struct PlanningDecodedRawDpc")
        .expect("typed planning output exists");
    let end = source[start..]
        .find("impl DecodedRawDpc {")
        .map(|offset| start + offset)
        .expect("ordinary decoded execution surface follows planning output");
    let planning_surface = &source[start..end];
    assert!(!planning_surface.contains("SubmittedTicket"));
    assert!(!planning_surface.contains("StagedRdpState"));
    assert!(!planning_surface.contains("fn submitted("));
    assert!(!planning_surface.contains("fn staged_state("));
    assert!(!planning_surface.contains("fn into_staged_state("));
}

#[test]
fn non_contiguous_rectangle_rows_have_one_exact_access_each() {
    let mut words = vec![
        word(0, SET_OTHER_MODE, 3 << 20),
        0,
        word(0, SET_COLOR_IMAGE, 3 << 19 | 3),
        0,
        word(0, SET_FILL_COLOR, 0),
        0x0102_0304,
    ];
    words.extend([word(0, FILL_RECTANGLE, 8 << 12 | 4), 4 << 12]);
    // The fill covers x 1..=2 of rows 0..=1 in a 4-wide image, so it is
    // partial and declares a colour-image seed over the whole target.
    // Hand-derived: `SET_COLOR_IMAGE 3 << 19 | 3` gives width 4, RGBA16
    // (2 bytes/pixel), address 0; no height is configured, so the seed
    // spans the fill's own last row -- 4 x 2 pixels x 2 bytes = 32.
    let submitted = submit(packet_with_seed(
        7,
        words,
        &[(4, 12), (20, 28)],
        Some((0, 32)),
    ));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
    assert_eq!(
        decoded.resource_plan().accesses(),
        decoded.submitted().packet().journal().accesses()
    );
}

#[test]
fn two_packet_chaining_is_explicit_move_only_and_does_not_mutate_baseline() {
    let durable = RdpState::default();
    let first_packet = packet(7, state_words(0), &[]);
    let second_packet = packet(
        8,
        vec![
            word(0, FILL_RECTANGLE, 4 << 12 | 4),
            0,
            word(0, FULL_SYNC, 0),
            0,
        ],
        &[(0, 16)],
    );
    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let first = queue.submit(DecodedTicket::new(first_packet)).unwrap();
    let second = queue.submit(DecodedTicket::new(second_packet)).unwrap();
    let first = decode_raw_dpc(first, &durable).unwrap();
    assert_eq!(durable, RdpState::default());
    assert_eq!(first.staged_state().transaction_sequence(), 7);
    let second = decode_raw_dpc_after(second, first.into_staged_state()).unwrap();
    assert_eq!(second.state_delta(), &RdpStateDelta::default());
    assert_eq!(
        second.staged_state().fill_color().unwrap().value(),
        0x213c_4d59
    );
    assert_eq!(durable, RdpState::default());
}

#[test]
fn stale_or_cross_queue_staged_state_is_rejected_before_decode() {
    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let first = queue
        .submit(DecodedTicket::new(packet(7, state_words(0), &[])))
        .unwrap();
    let stale = queue
        .submit(DecodedTicket::new(packet(7, vec![0, 0], &[])))
        .unwrap();
    let staged = decode_raw_dpc(first, &RdpState::default())
        .unwrap()
        .into_staged_state();
    assert!(matches!(
        decode_raw_dpc_after(stale, staged),
        Err(RawDpcDecodeError::StagedStateMismatch { reason, .. })
            if reason.contains("transaction sequence")
    ));

    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let first = queue
        .submit(DecodedTicket::new(packet(7, state_words(0), &[])))
        .unwrap();
    let gap = queue
        .submit(DecodedTicket::new(packet(9, vec![0, 0], &[])))
        .unwrap();
    let staged = decode_raw_dpc(first, &RdpState::default())
        .unwrap()
        .into_staged_state();
    assert!(matches!(
        decode_raw_dpc_after(gap, staged),
        Err(RawDpcDecodeError::StagedStateMismatch { reason, .. })
            if reason.contains("transaction sequence")
    ));

    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let maximum = queue
        .submit(DecodedTicket::new(packet(u64::MAX, state_words(0), &[])))
        .unwrap();
    let wrapped = queue
        .submit(DecodedTicket::new(packet(0, vec![0, 0], &[])))
        .unwrap();
    let staged = decode_raw_dpc(maximum, &RdpState::default())
        .unwrap()
        .into_staged_state();
    assert!(matches!(
        decode_raw_dpc_after(wrapped, staged),
        Err(RawDpcDecodeError::StagedStateMismatch { reason, .. })
            if reason.contains("transaction sequence")
    ));

    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let first = queue
        .submit(DecodedTicket::new(packet(7, state_words(0), &[])))
        .unwrap();
    let _intervening = queue
        .submit(DecodedTicket::new(packet(8, vec![0, 0], &[])))
        .unwrap();
    let skipped = queue
        .submit(DecodedTicket::new(packet(9, vec![0, 0], &[])))
        .unwrap();
    let staged = decode_raw_dpc(first, &RdpState::default())
        .unwrap()
        .into_staged_state();
    assert!(matches!(
        decode_raw_dpc_after(skipped, staged),
        Err(RawDpcDecodeError::StagedStateMismatch { reason, .. })
            if reason.contains("semantic submission")
    ));

    let (mut first_queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let source = first_queue
        .submit(DecodedTicket::new(packet(7, state_words(0), &[])))
        .unwrap();
    let staged = decode_raw_dpc(source, &RdpState::default())
        .unwrap()
        .into_staged_state();
    let (mut other_queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let other = other_queue
        .submit(DecodedTicket::new(packet(8, vec![0, 0], &[])))
        .unwrap();
    assert!(matches!(
        decode_raw_dpc_after(other, staged),
        Err(RawDpcDecodeError::StagedStateMismatch { reason, .. })
            if reason.contains("queue")
    ));
}

#[test]
fn tmem_state_commands_decode_every_public_field_width_for_all_prefixes() {
    for prefix in [0x00, 0x40, 0x80, 0xc0] {
        let words = vec![
            word(prefix, SET_TEXTURE_IMAGE, 3 << 21 | 3 << 19 | 0x0abc),
            0xfc00_0200,
            word(prefix, SET_TILE, 4 << 21 | 3 << 19 | 0x01ab << 9 | 0x01fe),
            7 << 24 | 0x0f << 20 | 3 << 18 | 0x0a << 14 | 0x0b << 10 | 1 << 8 | 0x0c << 4 | 0x0d,
            word(prefix, SET_TILE_SIZE, 0x0fed << 12 | 0x0cba),
            7 << 24 | 0x0abc << 12 | 0x0789,
        ];
        let decoded = decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default()).unwrap();
        assert_eq!(decoded.commands().len(), 3);
        let image = decoded.staged_state().tmem().texture_image().unwrap();
        assert_eq!(image.format(), ImageFormat::IntensityAlpha);
        assert_eq!(image.size(), PixelSize::Bits32);
        assert_eq!(image.width(), 0x0abd);
        assert_eq!(image.address().get(), 0x200);
        let tile = decoded
            .staged_state()
            .tmem()
            .tile(crate::TileIndex::try_new(7).unwrap());
        let descriptor = tile.descriptor().unwrap();
        assert_eq!(descriptor.format(), ImageFormat::Intensity);
        assert_eq!(descriptor.size(), PixelSize::Bits32);
        assert_eq!(descriptor.line_words(), 0x01ab);
        assert_eq!(descriptor.tmem().get(), 0x01fe);
        assert_eq!(descriptor.palette(), 0x0f);
        assert!(descriptor.t_mode().mirror());
        assert!(descriptor.t_mode().clamp());
        assert_eq!(descriptor.mask_t(), 0x0a);
        assert_eq!(descriptor.shift_t(), 0x0b);
        assert!(descriptor.s_mode().mirror());
        assert!(!descriptor.s_mode().clamp());
        assert_eq!(descriptor.mask_s(), 0x0c);
        assert_eq!(descriptor.shift_s(), 0x0d);
        let size = tile.size().unwrap();
        assert_eq!(size.low_s().raw(), 0x0fed);
        assert_eq!(size.low_t().raw(), 0x0cba);
        assert_eq!(size.high_s().raw(), 0x0abc);
        assert_eq!(size.high_t().raw(), 0x0789);
        assert!(decoded
            .commands()
            .iter()
            .all(|command| command.location().wire_opcode() & 0xc0 == prefix));
    }
}

#[test]
fn set_texture_image_latches_the_24_bit_rdp_address_without_reading_memory() {
    for upper in [0, 1 << 24, 1 << 25, 0xfc00_0000, 0xff00_0000] {
        let words = set_texture_image(0, 0, 2, 8, upper | 0x200);
        let decoded = decode_raw_dpc(submit(packet(7, words.to_vec(), &[])), &RdpState::default())
            .unwrap();
        let image = decoded.staged_state().tmem().texture_image().unwrap();
        assert_eq!(image.address().get(), 0x200);
        let captured = decoded.submitted().packet();
        let stream = FlattenedStream::new(captured.identity(), 0, &captured.streams()[0]);
        assert_eq!(stream.command_words().next().unwrap().2, words[1]);

        for unbacked in [LAYOUT_BYTES, 1 << 23] {
            let words = set_texture_image(0, 0, 2, 8, upper | unbacked);
            let decoded = decode_raw_dpc(
                submit(packet(7, words.to_vec(), &[])),
                &RdpState::default(),
            )
            .unwrap();
            let image = decoded.staged_state().tmem().texture_image().unwrap();
            assert_eq!(image.address().get(), unbacked);
            assert_eq!(decoded.submitted().packet().owned_guest_read_bytes(), 0);
        }
    }
}

#[test]
fn unpopulated_palette_preserves_transfer_without_capturing_guest_bytes() {
    for (start, entries) in [(0x0080_0000, 16), (0x00ff_fe00, 256)] {
        let mut words = set_texture_image(0, 0, 2, 1, start).to_vec();
        words.extend(set_tile(0, 7, 0, 256));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, 0), 7 << 24 | (entries - 1) << 14]);
        let packet = packet_with_tmem_sources_in_layout(0x0080_0000, 7, words, &[]);
        assert_eq!(packet.owned_guest_read_bytes(), 0);
        let record = fn64_render_ir::WorkloadRecord::from_packet(&packet);
        let replay = fn64_render_ir::WorkloadRecord::decode(&record.encode()).unwrap();
        assert_eq!(replay.journal(), packet.journal());
        let decoded = decode_raw_dpc(submit(packet), &RdpState::default()).unwrap();
        let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
            panic!("expected LoadTLUT");
        };
        let bound = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
        assert_eq!(bound.words().len(), entries as usize);
        assert_eq!(bound.source_accesses().len(), 1);
        let source = bound.source_accesses()[0];
        assert_eq!(source.purpose(), AccessPurpose::TmemUnpopulatedSource);
        assert_eq!(source.region(), ResourceRegion::UnpopulatedRdram(
            fn64_render_ir::PhysicalRange::try_new(start, start + entries * 2).unwrap()
        ));
        assert!(!bound.destination_accesses().is_empty());
    }
}

#[test]
fn load_tile_on_expanded_rdram_wraps_24bit_bus_and_splits_unpopulated_boundary() {
    // 8 MiB expanded RDRAM layout: LoadTile starting at 0x00ff_ffff (24-bit bus top)
    // wraps across 0x0100_0000 -> 0x0000_0000, splitting row 0 into 1 unpopulated byte +
    // 127 backed bytes, while row 1 starts at 0x0000_007f..0x0000_00ff.
    let layout = PhysicalMemoryLayout::try_new(0x0080_0000).unwrap();
    let mut words = set_texture_image(0, 0, 3, 32, 0x00ff_ffff).to_vec();
    words.extend([word(0, SET_TILE, (3 << 19) | (8 << 9)), 7 << 24]);
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_TILE, 0), (7 << 24) | ((31 * 4) << 12) | (1 * 4)]);
    let packet = packet_with_tmem_sources_in_layout(0x0080_0000, 7, words, &[]);
    let decoded = decode_raw_dpc(submit(packet), &RdpState::default())
        .expect("LoadTile at 0x00ff_ffff on 8 MiB layout must wrap modulo 24 bits");
    let RawDpcCommandKind::LoadTile(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadTile");
    };
    let bound = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
    let sources = bound.source_accesses();
    assert_eq!(sources.len(), 3);
    assert_eq!(
        sources[0].region(),
        ResourceRegion::UnpopulatedRdram(
            fn64_render_ir::PhysicalRange::try_new(0x00ff_ffff, 0x0100_0000).unwrap()
        )
    );
    assert_eq!(
        sources[1].region(),
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout.range(0x0000_0000, 0x0000_007f).unwrap(),
        }
    );
    assert_eq!(
        sources[2].region(),
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout.range(0x0000_007f, 0x0000_00ff).unwrap(),
        }
    );
    assert_eq!(bound.words().len(), 32);

    // Also test crossing the 8 MiB installed->unpopulated boundary (0x007f_fffc..0x0080_000c).
    let mut cross_words = set_texture_image(0, 0, 3, 4, 0x007f_fffc).to_vec();
    cross_words.extend([word(0, SET_TILE, (3 << 19) | (2 << 9)), 7 << 24]);
    cross_words.extend(load_sync(0));
    cross_words.extend([word(0, LOAD_TILE, 0), (7 << 24) | ((3 * 4) << 12)]);
    let cross_packet = packet_with_tmem_sources_in_layout(0x0080_0000, 7, cross_words, &[]);
    let cross_decoded = decode_raw_dpc(submit(cross_packet), &RdpState::default())
        .expect("LoadTile crossing 8 MiB boundary must split into backed + unpopulated segments");
    let RawDpcCommandKind::LoadTile(cross_load) = cross_decoded.commands()[3].kind() else {
        panic!("expected LoadTile");
    };
    let cross_bound = cross_decoded.resource_plan().bind_tmem_transfer(cross_load).unwrap();
    assert_eq!(cross_bound.source_accesses().len(), 2);
    assert_eq!(
        cross_bound.source_accesses()[0].region(),
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout.range(0x007f_fffc, 0x0080_0000).unwrap(),
        }
    );
    assert_eq!(
        cross_bound.source_accesses()[1].region(),
        ResourceRegion::UnpopulatedRdram(
            fn64_render_ir::PhysicalRange::try_new(0x0080_0000, 0x0080_000c).unwrap()
        )
    );
}

#[test]
fn unbacked_texture_image_is_checked_on_load_and_can_be_replaced() {
    let mut words = set_texture_image(0, 0, 2, 8, 0xff80_0200).to_vec();
    words.extend(set_tile(0, 7, 2, 0));
    words.extend(load_sync(0));
    let load = [word(0, LOAD_BLOCK, 0), 7 << 24 | 3 << 12];
    for (opcode, empty) in [(LOAD_BLOCK, 1 << 12), (LOAD_TILE, 4)] {
        words.extend([word(0, opcode, empty), 7 << 24]);
    }
    let empty = decode_raw_dpc(submit(packet(7, words.clone(), &[])), &RdpState::default()).unwrap();
    assert!(empty.staged_state().tmem().last_load().is_none());
    assert_eq!(empty.submitted().packet().owned_guest_read_bytes(), 0);
    for (opcode, reason) in [
        (LOAD_BLOCK, "LoadBlock source range"),
        (LOAD_TILE, "LoadTile source row"),
        (LOAD_TLUT, "LoadTLUT source range"),
    ] {
        let mut invalid = words.clone();
        invalid.extend(set_tile(0, 7, 2, 256));
        invalid.extend([word(0, opcode, 0), 7 << 24]);
        assert!(matches!(
            decode_raw_dpc(submit(packet(7, invalid, &[])), &RdpState::default()),
            Err(RawDpcDecodeError::InvalidCommand { reason: actual, .. })
                if actual.contains(reason)
        ), "{reason}");
    }

    words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    words.extend(load);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, words, &[(0x200, 0x208)])),
        &RdpState::default(),
    )
    .unwrap();
    assert_eq!(decoded.submitted().packet().owned_guest_read_bytes(), 8);
}

#[test]
fn set_texture_image_upper_bits_do_not_change_the_load_block_journal() {
    let decode = |address| {
        let mut words = Vec::new();
        words.extend(set_texture_image(0xc0, 0, 2, 8, address));
        words.extend(set_tile(0, 7, 2, 0));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12 | 0x0800]);
        decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(0x214, 0x224)])),
            &RdpState::default(),
        )
        .unwrap()
    };
    let baseline = decode(0x200);
    let decoded = decode(0x8600_0200);
    assert_eq!(
        decoded.resource_plan().accesses(),
        baseline.resource_plan().accesses()
    );
    let load = decoded.staged_state().tmem().last_load().unwrap();
    assert_eq!(
        decoded
            .resource_plan()
            .tmem_load_source_accesses(load.source_plan())
            .unwrap(),
        [tmem_source_access(
            PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap(),
            1,
            0x214,
            0x224,
        )]
    );
}

/// The load reads the image's address, width and size, never its format, so a
/// reserved format journals and moves the same bytes as format 0. Shape taken
/// from the corpus stream in `docs/HARDWARE-AMBIGUITY.md` ("Reserved image
/// formats"): both the image and the load tile carry the reserved value.
#[test]
fn reserved_image_formats_load_the_same_bytes_as_rgba() {
    let decode = |format: u32| {
        let mut words = vec![word(0, SET_TEXTURE_IMAGE, format << 21 | 2 << 19 | 7), 0x200];
        words.extend([word(0, SET_TILE, format << 21 | 2 << 19), 7 << 24]);
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_BLOCK, 0), 7 << 24 | 7 << 12 | 0x200]);
        decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(0x200, 0x210)])),
            &RdpState::default(),
        )
        .unwrap()
    };
    let hle_load = |format: u32| {
        let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
        let mut state = crate::tmem::TmemState::default();
        let mut words = vec![word(0, SET_TEXTURE_IMAGE, format << 21 | 2 << 19 | 7), 0x200];
        words.extend([word(0, SET_TILE, format << 21 | 2 << 19), 7 << 24]);
        words.extend([word(0, LOAD_BLOCK, 0), 7 << 24 | 7 << 12 | 0x200]);
        words
            .chunks_exact(2)
            .filter_map(|pair| {
                let opcode = (pair[0] >> 24 & 0x3f) as u8;
                crate::tmem::decode_tmem_command_for_hle(opcode, pair[0], pair[1], layout, &mut state)
                    .unwrap()
            })
            .map(|load| (load.source_ranges, load.layout, load.words_per_row))
            .collect::<Vec<_>>()
    };
    let baseline = decode(0);
    for (raw, format) in [
        (5, ReservedImageFormat::Format5),
        (6, ReservedImageFormat::Format6),
        (7, ReservedImageFormat::Format7),
    ] {
        let decoded = decode(raw);
        assert_eq!(u32::from(format.wire_code()), raw);
        assert_eq!(
            decoded.resource_plan().accesses(),
            baseline.resource_plan().accesses()
        );
        let words = |decoded: &crate::DecodedRawDpc| {
            let RawDpcCommandKind::LoadBlock(load) = decoded.commands()[3].kind() else {
                panic!("expected LoadBlock");
            };
            decoded
                .resource_plan()
                .bind_tmem_transfer(load)
                .unwrap()
                .words()
                .iter()
                .map(|word| format!("{word:?}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(words(&decoded), words(&baseline));
        assert_eq!(hle_load(raw), hle_load(0));
        let tile = decoded
            .staged_state()
            .tmem()
            .tile(crate::TileIndex::try_new(7).unwrap());
        assert_eq!(
            tile.descriptor().unwrap().format(),
            ImageFormat::Reserved(format)
        );
    }
}

#[test]
fn set_tile_preserves_an_earlier_tile_size() {
    let words = vec![
        word(0, SET_TILE_SIZE, 4 << 12 | 8),
        3 << 24 | 20 << 12 | 24,
        word(0, SET_TILE, 2 << 19 | 7 << 9 | 9),
        3 << 24,
    ];
    let decoded = decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default()).unwrap();
    let tile = decoded
        .staged_state()
        .tmem()
        .tile(crate::TileIndex::try_new(3).unwrap());

    assert!(tile.descriptor().is_some());
    assert_eq!(
        tile.size().unwrap(),
        crate::TileSize::from_wire(
            crate::TileCoordinate::try_new(4).unwrap(),
            crate::TileCoordinate::try_new(8).unwrap(),
            crate::TileCoordinate::try_new(20).unwrap(),
            crate::TileCoordinate::try_new(24).unwrap(),
        )
    );
}

#[test]
fn staged_tmem_state_chains_across_immediate_packets() {
    let mut first_words = Vec::new();
    first_words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    first_words.extend(set_tile(0, 7, 2, 0));
    first_words.extend(load_sync(0));
    let second_words = vec![word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12 | 0x0800];
    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let first = queue
        .submit(DecodedTicket::new(packet(7, first_words, &[])))
        .unwrap();
    let second = queue
        .submit(DecodedTicket::new(
            packet_with_unplanned_tmem_accesses_in_layout(
                LAYOUT_BYTES,
                8,
                second_words,
                &[(0x214, 0x224)],
                &[(0, 8), (24, 32)],
            ),
        ))
        .unwrap();

    let staged = decode_raw_dpc(first, &RdpState::default())
        .unwrap()
        .into_staged_state();
    let decoded = decode_raw_dpc_after(second, staged).unwrap();
    let RawDpcCommandKind::LoadBlock(load) = decoded.commands()[0].kind() else {
        panic!("expected LoadBlock");
    };
    assert_eq!(load.epoch().get(), 1);
    assert_eq!(load.source_image().address().get(), 0x200);
    assert_eq!(load.tile().get(), 7);
    assert_eq!(decoded.staged_state().tmem().last_load(), Some(load));
}

#[test]
fn latched_texture_image_rejects_staged_and_durable_cross_layout_loads() {
    let mut state_words = Vec::new();
    state_words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    state_words.extend(set_tile(0, 7, 2, 0));
    state_words.extend(load_sync(0));
    let load_words = vec![word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12 | 0x0800];

    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let first = queue
        .submit(DecodedTicket::new(packet_with_tmem_sources_in_layout(
            0x4000,
            7,
            state_words.clone(),
            &[],
        )))
        .unwrap();
    let second = queue
        .submit(DecodedTicket::new(
            packet_with_unplanned_tmem_accesses_in_layout(
                0x5000,
                8,
                load_words.clone(),
                &[(0x214, 0x224)],
                &[(0, 16)],
            ),
        ))
        .unwrap();
    let staged = decode_raw_dpc(first, &RdpState::default())
        .unwrap()
        .into_staged_state();
    assert!(matches!(
        decode_raw_dpc_after(second, staged),
        Err(RawDpcDecodeError::InvalidCommand { reason, .. })
            if reason.contains("layout differs")
    ));

    let first = decode_raw_dpc(
        submit(packet_with_tmem_sources_in_layout(
            0x4000,
            7,
            state_words,
            &[],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let mut durable = RdpState::default();
    durable.apply(first.state_delta());
    assert!(matches!(
        decode_raw_dpc(
            submit(packet_with_unplanned_tmem_accesses_in_layout(
                0x5000,
                8,
                load_words,
                &[(0x214, 0x224)],
                &[(0, 16)],
            )),
            &durable,
        ),
        Err(RawDpcDecodeError::InvalidCommand { reason, .. })
            if reason.contains("layout differs")
    ));
}

#[test]
fn load_block_binds_exact_source_access_owned_bytes_and_one_sync_epoch() {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    words.extend(set_tile(0, 7, 2, 0));
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12 | 0x0800]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, words, &[(0x214, 0x224)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    assert_eq!(load.epoch().get(), 1);
    assert_eq!(load.source_plan().first_operation(), OperationId::new(1));
    assert_eq!(load.source_plan().access_count(), 1);
    assert_eq!(load.source_plan().total_bytes(), 16);
    assert_eq!(
        decoded
            .resource_plan()
            .tmem_load_source_accesses(load.source_plan())
            .unwrap(),
        [tmem_source_access(
            PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap(),
            1,
            0x214,
            0x224,
        )]
    );
    assert_eq!(decoded.submitted().packet().owned_guest_read_bytes(), 16);
    assert_eq!(
        decoded.submitted().packet().guest_reads().reads()[0].bytes(),
        [1; 16]
    );
    assert_eq!(decoded.staged_state().tmem().last_load(), Some(load));
    assert_eq!(decoded.staged_state().tmem().armed_load_sync(), None);

    let mut missing_second_sync = Vec::new();
    missing_second_sync.extend(set_texture_image(0, 0, 2, 8, 0x200));
    missing_second_sync.extend(set_tile(0, 7, 2, 0));
    missing_second_sync.extend(load_sync(0));
    missing_second_sync.extend([
        word(0, LOAD_BLOCK, 2 << 12 | 1),
        7 << 24 | 9 << 12 | 0x0800,
        word(0, LOAD_BLOCK, 2 << 12 | 1),
        7 << 24 | 9 << 12 | 0x0800,
    ]);
    let consecutive = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            8,
            missing_second_sync,
            &[(0x214, 0x224), (0x214, 0x224)],
        )),
        &RdpState::default(),
    )
    .expect("consecutive LoadBlock commands without intervening LoadSync mint strictly increasing epochs");
    let RawDpcCommandKind::LoadBlock(first_load) = consecutive.commands()[3].kind() else {
        panic!("expected first LoadBlock");
    };
    let RawDpcCommandKind::LoadBlock(second_load) = consecutive.commands()[4].kind() else {
        panic!("expected second LoadBlock");
    };
    assert_eq!(first_load.epoch().get(), 1);
    assert_eq!(second_load.epoch().get(), 2);
    assert_eq!(consecutive.staged_state().tmem().armed_load_sync(), None);
}

#[test]
fn unarmed_and_consecutive_load_block_then_load_tlut_advance_epochs_strictly() {
    // 1. A failed un-armed load decode must leave TmemState completely unchanged
    // (load_inputs is non-mutating).
    let mut base_words = Vec::new();
    base_words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    base_words.extend(set_tile(0, 7, 2, 0));
    let base_decoded = decode_raw_dpc(
        submit(packet(7, base_words.clone(), &[])),
        &RdpState::default(),
    )
    .unwrap();
    let mut durable = RdpState::default();
    durable.apply(base_decoded.state_delta());
    let before_failed = durable.tmem().clone();

    // LoadTLUT into low TMEM (tile 7 tmem = 0 < 256) fails decode after load_inputs.
    let bad_tlut = vec![word(0, LOAD_TLUT, 0), 7 << 24 | 15 << 14];
    assert!(decode_raw_dpc(submit(packet(8, bad_tlut, &[])), &durable).is_err());
    assert_eq!(durable.tmem(), &before_failed);

    // 2. Initial un-armed LoadBlock -> consecutive un-armed LoadTlut -> explicit
    // LoadSync + LoadBlock advance epochs strictly (1, 2, 3).
    let mut words = base_words;
    words.extend([word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12 | 0x0800]);
    words.extend(set_texture_image(0, 0, 2, 1, 0x300));
    words.extend(set_tile(0, 6, 0, 256));
    words.extend([word(0, LOAD_TLUT, 0), 6 << 24 | 15 << 14]);
    words.extend(load_sync(0));
    words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    words.extend([word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12 | 0x0800]);

    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            9,
            words,
            &[(0x214, 0x224), (0x300, 0x320), (0x214, 0x224)],
        )),
        &RdpState::default(),
    )
    .expect(
        "un-armed initial load + consecutive LoadBlock -> LoadTlut + explicit LoadSync must decode",
    );

    let RawDpcCommandKind::LoadBlock(first_block) = decoded.commands()[2].kind() else {
        panic!("expected initial un-armed LoadBlock");
    };
    let RawDpcCommandKind::LoadTlut(consecutive_tlut) = decoded.commands()[5].kind() else {
        panic!("expected consecutive un-armed LoadTlut");
    };
    let RawDpcCommandKind::LoadSync(explicit_sync) = decoded.commands()[6].kind() else {
        panic!("expected explicit LoadSync");
    };
    let RawDpcCommandKind::LoadBlock(synced_block) = decoded.commands()[8].kind() else {
        panic!("expected post-LoadSync LoadBlock");
    };
    assert_eq!(first_block.epoch().get(), 1);
    assert_eq!(consecutive_tlut.epoch().get(), 2);
    assert_eq!(explicit_sync.get(), 3);
    assert_eq!(synced_block.epoch().get(), 3);
    assert_eq!(decoded.staged_state().tmem().armed_load_sync(), None);
}

#[test]
fn load_block_reads_twelve_bit_tl_and_inclusive_count_boundaries() {
    let block_words = |width: u32, low_t: u32, high_s: u32| {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 1, width, 0x200));
        words.extend(set_tile(0, 7, 1, 0));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_BLOCK, low_t), 7 << 24 | high_s << 12 | 0x0800]);
        words
    };

    decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            block_words(1, 1023, 0),
            &[(0x5ff, 0x600)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    // TL is a 12-bit integer row (paraLLEl-RDP `rdp_device.cpp` 644), so
    // 1024 and 4095 are real loads, one padded word each.
    for (low_t, start) in [(1024, 0x600), (4095, 0x11ff)] {
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(
                7,
                block_words(1, low_t, 0),
                &[(start, start + 8)],
            )),
            &RdpState::default(),
        )
        .unwrap_or_else(|error| panic!("TL {low_t} must decode: {error:?}"));
        assert!(matches!(
            decoded.commands()[3].kind(),
            RawDpcCommandKind::LoadBlock(_)
        ));
    }

    decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            block_words(4096, 0, 2047),
            &[(0x200, 0xa00)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    // 2049 texels is a hardware no-op, not an error; see `load_span`.
    let over = decode_raw_dpc(
        submit(packet(7, block_words(4096, 0, 2048), &[])),
        &RdpState::default(),
    )
    .unwrap();
    assert!(matches!(
        over.commands()[3].kind(),
        RawDpcCommandKind::TmemLoadNoOp(_)
    ));
}

#[test]
fn load_block_plans_exact_32_bit_source_bytes() {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 3, 4, 0x200));
    words.extend(set_tile(0, 7, 1, 0));
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_BLOCK, 1 << 12 | 1), 7 << 24 | 2 << 12]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, words, &[(0x214, 0x21c)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    assert_eq!(load.source_plan().total_bytes(), 8);
}

/// The final logical tail still records six padding bytes, while RT64
/// `rt64_rdp.cpp:369-397` (`Copy the entire word`) makes every copied lane
/// defined and keeps destination wrap order independent of the union.
#[test]
fn transfer_words_preserve_wrap_order_and_padded_tail_separately_from_union() {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    words.extend(set_tile(0, 7, 0, 511));
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_BLOCK, 1), 7 << 24 | 4 << 12]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, words, &[(0x210, 0x220)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    let transfer = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
    assert_eq!(load.transfer_plan().logical_source_bytes(), 10);
    assert_eq!(load.transfer_plan().written_bytes(), 16);
    assert_eq!(load.transfer_plan().undefined_padding_bytes(), 6);
    assert_eq!(transfer.words().len(), 2);
    assert_eq!(transfer.words()[0].destination_word(), 511);
    assert_eq!(transfer.words()[1].destination_word(), 0);
    assert_eq!(transfer.words()[0].defined_source_byte_mask(), 0xff);
    assert_eq!(transfer.words()[1].defined_source_byte_mask(), 0xff);
    // **Neither word exchanges: both are tile-relative row 0.** This
    // LoadBlock carries `DXT = 0`, so no word advances a row, and the
    // block's own TL does not enter the exchange. This used to assert
    // that ALL words exchanged, which was the writer's removed
    // `source_t` term; see `tmem/read.rs::odd_row_exchange`.
    assert!(transfer.words().iter().all(|word| !word.odd_row_exchange()));
    assert_eq!(
        transfer
            .destination_accesses()
            .iter()
            .map(|access| access.region())
            .collect::<Vec<_>>(),
        vec![
            ResourceRegion::Tmem(fn64_render_ir::TmemRange::try_new(0, 8).unwrap()),
            ResourceRegion::Tmem(fn64_render_ir::TmemRange::try_new(4088, 4096).unwrap()),
        ]
    );
    assert_transfer_geometry_matches_destination_union(&decoded, load);
}

/// DXT still selects each destination row while every source word is fully
/// defined by RT64 `rt64_rdp.cpp:369-397` (`Copy the entire word`).
#[test]
fn load_block_starting_tl_and_dxt_carry_select_each_word_row() {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 2, 16, 0x200));
    words.extend(set_tile(0, 7, 2, 10));
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_BLOCK, 1), 7 << 24 | 8 << 12 | 0x0400]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, words, &[(0x220, 0x238)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    let transfer = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
    assert_eq!(
        transfer
            .words()
            .iter()
            .map(|word| (
                word.row_advance(),
                word.destination_word(),
                word.odd_row_exchange()
            ))
            .collect::<Vec<_>>(),
        // The exchange column is the TILE-RELATIVE row's parity alone --
        // words 0-1 are row 0, word 2 is row 1. This used to read
        // `true, true, false`, folding in the writer's removed
        // `source_t` term (TL is 1 here). See
        // pinned RT64's `TextureDecoder.hlsli:17-25,149-150`, where the
        // tile-relative row parity selects a four-byte address exchange
        // with no T-origin term (commit `f0728a2`).
        vec![(0, 10, false), (0, 11, false), (1, 14, true)]
    );
    assert_eq!(transfer.words()[2].defined_source_byte_mask(), 0xff);
    assert_transfer_geometry_matches_destination_union(&decoded, load);
}

#[test]
fn canonical_union_cannot_alias_distinct_transfer_order_or_detached_decode() {
    let decode = |source_t: u32, line: u32, base: u32, dxt: u32| {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 2, 8, 0x200));
        words.extend(set_tile(0, 7, line, base));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_BLOCK, source_t), 7 << 24 | 4 << 12 | dxt]);
        let start = 0x200 + source_t * 16;
        decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(start, start + 10)])),
            &RdpState::default(),
        )
        .unwrap()
    };
    let forward = decode(0, 0, 0, 0);
    let reverse = decode(1, 510, 1, 0x0800);
    let RawDpcCommandKind::LoadBlock(forward_load) = forward.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    let RawDpcCommandKind::LoadBlock(reverse_load) = reverse.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    let forward_bound = forward
        .resource_plan()
        .bind_tmem_transfer(forward_load)
        .unwrap();
    let reverse_bound = reverse
        .resource_plan()
        .bind_tmem_transfer(reverse_load)
        .unwrap();
    assert_eq!(
        forward_bound.destination_accesses(),
        reverse_bound.destination_accesses()
    );
    assert_eq!(
        forward_bound
            .words()
            .iter()
            .map(|word| word.destination_word())
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert_eq!(
        reverse_bound
            .words()
            .iter()
            .map(|word| word.destination_word())
            .collect::<Vec<_>>(),
        vec![1, 0]
    );
    assert_ne!(forward_load.transfer_plan(), reverse_load.transfer_plan());

    // Repeated destinations without a wrap: a 32-bit image through a 16-bit
    // tile lands source words 0 and 1 both on TMEM word 0 (mirrored layout).
    // A block whose words wrap past TMEM's end onto earlier words drops them
    // instead (`landed_block_words`).
    let repeated = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            rgba32_block_words(8, 2, 0, 0, 3, 0),
            &[(0x200, 0x210)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(repeated_load) = repeated.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    let repeated_bound = repeated
        .resource_plan()
        .bind_tmem_transfer(repeated_load)
        .unwrap();
    assert_eq!(
        repeated_bound
            .words()
            .iter()
            .map(|word| word.destination_word())
            .collect::<Vec<_>>(),
        vec![0, 0]
    );
    assert_eq!(repeated_load.transfer_plan().written_bytes(), 16);
    assert_eq!(
        repeated_load
            .transfer_plan()
            .destination()
            .total_bytes(),
        8
    );
    assert_eq!(repeated_bound.destination_accesses().len(), 1);
    for (decoded, load) in [
        (&forward, forward_load),
        (&reverse, reverse_load),
        (&repeated, repeated_load),
    ] {
        assert_transfer_geometry_matches_destination_union(decoded, load);
    }
    assert_eq!(
        reverse
            .resource_plan()
            .bind_tmem_transfer(forward_load)
            .unwrap_err(),
        TmemLoadSourcePlanError::TransferNotDeclared
    );
}

/// A 32-bit image through `SetTile` size `tile_size` at `tmem`, block-loaded
/// from row `source_t` over `high_s + 1` texels with `dxt`.
fn rgba32_block_words(
    image_width: u32,
    tile_size: u32,
    tmem: u32,
    source_t: u32,
    high_s: u32,
    dxt: u32,
) -> Vec<u32> {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 3, image_width, 0x200));
    words.extend([word(0, SET_TILE, tile_size << 19 | tmem), 7 << 24]);
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_BLOCK, source_t), 7 << 24 | high_s << 12 | dxt]);
    words
}

fn refused_reason(words: Vec<u32>, source: (u32, u32)) -> &'static str {
    match decode_raw_dpc(
        submit(packet_with_unplanned_tmem_accesses_in_layout(
            LAYOUT_BYTES,
            7,
            words,
            &[source],
            &[],
        )),
        &RdpState::default(),
    ) {
        Err(RawDpcDecodeError::InvalidCommand { reason, .. }) => reason,
        Err(other) => panic!("expected a named refusal, got {other:?}"),
        Ok(_) => panic!("expected a named refusal, the load decoded"),
    }
}

/// The load TILE's size, not the image's, selects the split-bank engine:
/// paraLLEl-RDP `tmem_update.comp` `main` runs `update_tmem_32` for
/// `info.tmem_size == 3`, and RT64 `loadTileOperation` keys `RGBA32` on
/// `loadTile.siz`. The same two-word RGBA32 block at TMEM word 255 splits
/// banks through a 32-bit tile and mirrors linearly through a 16-bit one.
#[test]
fn rgba32_split_banks_follow_the_load_tile_size() {
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            rgba32_block_words(4, 3, 255, 1, 3, 0),
            &[(0x210, 0x220)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(split_load) = decoded.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    assert_eq!(split_load.source_image().size(), PixelSize::Bits32);
    assert_eq!(split_load.tile_descriptor().size(), PixelSize::Bits32);
    assert_eq!(
        split_load.transfer_plan().layout(),
        crate::TmemTransferLayout::SplitBanks64
    );
    let split_transfer = decoded
        .resource_plan()
        .bind_tmem_transfer(split_load)
        .unwrap();
    assert_eq!(
        split_transfer
            .words()
            .iter()
            .map(|word| (word.destination_word(), word.physical()))
            .collect::<Vec<_>>(),
        // **Both words are tile-relative row 0, so neither exchanges.**
        // This LoadBlock carries `DXT = 0`, and a word lands on row
        // `(word * dxt) >> 11`, so no word here advances a row -- the
        // block's own TL does not enter the exchange at all; see
        // `tmem/read.rs::odd_row_exchange`.
        //
        // **Both words share TMEM word 255.** A 32-bit source word fills one
        // four-byte slot of each half (`SplitBankSlot` in `tmem/types.rs`;
        // paraLLEl-RDP `update_tmem_32`, RT64 `tmemAdvance = 0x4`), so word 1
        // is slot 511 = bytes 2044..2048. This used to pin word 1 at word 0
        // (`0..4`): an eight-byte advance per four-byte fragment, which left
        // the second half of every low/high TMEM word unwritten.
        vec![
            (
                255,
                crate::TmemTransferPhysicalWord::SplitBanks {
                    low: fn64_render_ir::TmemRange::try_new(2040, 2044).unwrap(),
                    high: fn64_render_ir::TmemRange::try_new(4088, 4092).unwrap(),
                },
            ),
            (
                255,
                crate::TmemTransferPhysicalWord::SplitBanks {
                    low: fn64_render_ir::TmemRange::try_new(2044, 2048).unwrap(),
                    high: fn64_render_ir::TmemRange::try_new(4092, 4096).unwrap(),
                },
            ),
        ]
    );
    assert_eq!(
        split_transfer
            .destination_accesses()
            .iter()
            .map(|access| access.region())
            .collect::<Vec<_>>(),
        // The union of the two unexchanged split-bank slots above: one
        // complete TMEM word in each half.
        vec![
            ResourceRegion::Tmem(fn64_render_ir::TmemRange::try_new(2040, 2048).unwrap()),
            ResourceRegion::Tmem(fn64_render_ir::TmemRange::try_new(4088, 4096).unwrap()),
        ]
    );
    assert_transfer_geometry_matches_destination_union(&decoded, split_load);

    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            rgba32_block_words(4, 2, 255, 1, 3, 0),
            &[(0x210, 0x220)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(mirrored_load) = decoded.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    assert_eq!(mirrored_load.tile_descriptor().size(), PixelSize::Bits16);
    assert_eq!(
        mirrored_load.transfer_plan().layout(),
        crate::TmemTransferLayout::MirroredLinear64
    );
    let mirrored_transfer = decoded
        .resource_plan()
        .bind_tmem_transfer(mirrored_load)
        .unwrap();
    // paraLLEl `update_tmem_16`: the 16-bit engine steps one TMEM word per
    // two source words, so both whole words land on TMEM word 255 and the
    // odd one, written last, is what TMEM keeps.
    let whole_word_255 = crate::TmemTransferPhysicalWord::Linear(
        fn64_render_ir::TmemRange::try_new(2040, 2048).unwrap(),
    );
    assert_eq!(
        mirrored_transfer
            .words()
            .iter()
            .map(|word| (word.destination_word(), word.physical()))
            .collect::<Vec<_>>(),
        vec![(255, whole_word_255), (255, whole_word_255)]
    );
    assert_eq!(
        mirrored_transfer
            .destination_accesses()
            .iter()
            .map(|access| access.region())
            .collect::<Vec<_>>(),
        vec![ResourceRegion::Tmem(
            fn64_render_ir::TmemRange::try_new(2040, 2048).unwrap()
        )]
    );
    assert_transfer_geometry_matches_destination_union(&decoded, mirrored_load);

    // High-half split-bank base (tmem=256) aliases modulo 256 words to word 0
    // in each 2 KiB half, matching paraLLEl-RDP `update_tmem_32` and RT64.
    let aliased = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            rgba32_block_words(2, 3, 256, 0, 1, 0),
            &[(0x200, 0x208)],
        )),
        &RdpState::default(),
    )
    .expect("RGBA32 LoadBlock at tmem=256 must alias to word 0");
    let RawDpcCommandKind::LoadBlock(aliased_load) = aliased.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    assert_eq!(
        aliased_load.transfer_plan().layout(),
        crate::TmemTransferLayout::SplitBanks64
    );
    let aliased_transfer = aliased
        .resource_plan()
        .bind_tmem_transfer(aliased_load)
        .unwrap();
    assert_eq!(
        aliased_transfer
            .words()
            .iter()
            .map(|word| (word.destination_word(), word.physical()))
            .collect::<Vec<_>>(),
        vec![(
            0,
            crate::TmemTransferPhysicalWord::SplitBanks {
                low: fn64_render_ir::TmemRange::try_new(0, 4).unwrap(),
                high: fn64_render_ir::TmemRange::try_new(2048, 2052).unwrap(),
            },
        )]
    );
}

/// paraLLEl-RDP `rdp_renderer.cpp` `load_tile_iteration` refuses a LoadBlock
/// from a 32-bit image into a 16-bit tile once its last word's T is nonzero
/// ("VRAM bpp size is larger than tile bpp"); this lane mirrors that by name.
/// Two words at DXT `0x400` stay on T 0; at `0x800` the second reaches T 1.
#[test]
fn rgba32_block_through_a_sixteen_bit_tile_refuses_once_dxt_advances_t() {
    let accepted = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            rgba32_block_words(4, 2, 0, 0, 3, 0x400),
            &[(0x200, 0x210)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(load) = accepted.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    assert_eq!(
        load.transfer_plan().layout(),
        crate::TmemTransferLayout::MirroredLinear64
    );
    assert!(
        refused_reason(rgba32_block_words(4, 2, 0, 0, 3, 0x800), (0x200, 0x210))
            .contains("DXT advances T")
    );
}

/// The T-advance refusal reads the words the DMA moves, not the words that
/// land: at line 511, DXT `0x400` puts word 2 on T 1 at relative destination
/// 512, so `landed_block_words` drops it and the landed prefix stays on T 0.
/// paraLLEl-RDP `rdp_renderer.cpp` `load_tile_iteration` (3301-3308,
/// 3372-3379) refuses on the command's span, before any TMEM gather.
#[test]
fn rgba32_block_through_a_sixteen_bit_tile_refuses_when_only_a_dropped_word_advances_t() {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 3, 6, 0x200));
    words.extend([word(0, SET_TILE, 2 << 19 | 511 << 9), 7 << 24]);
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_BLOCK, 0), 7 << 24 | 5 << 12 | 0x400]);
    assert!(refused_reason(words, (0x200, 0x218)).contains("DXT advances T"));
}

/// Image/tile pairs this lane does not model refuse at decode, by name,
/// instead of loading a layout the reader will not find. Each is a temporary
/// lane gap (`tmem/wire.rs::transfer_layout`); `fn64-render-reference`
/// accepts all of them.
#[test]
fn unmodeled_split_bank_image_and_tile_pairs_refuse_by_name() {
    // (image format, image size, tile format, tile size, expected reason)
    let cases = [
        (0, 2, 0, 3, "32-bit load tile from a narrower texture image"),
        (0, 1, 0, 3, "32-bit load tile from a narrower texture image"),
        (0, 2, 1, 2, "YUV load tile from a non-YUV texture image"),
        (
            0,
            3,
            0,
            1,
            "32-bit texture image through a 4- or 8-bit load tile",
        ),
        (0, 3, 3, 3, "non-RGBA 32-bit load tile"),
    ];
    for (image_format, image_size, tile_format, tile_size, expected) in cases {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, image_format, image_size, 16, 0x200));
        words.extend([
            word(0, SET_TILE, tile_format << 21 | tile_size << 19),
            7 << 24,
        ]);
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_BLOCK, 0), 7 << 24 | 7 << 12]);
        let source_bytes = 8 << image_size >> 1;
        assert!(
            matches!(
                decode_raw_dpc(
                    submit(packet_with_unplanned_tmem_accesses_in_layout(
                        LAYOUT_BYTES,
                        7,
                        words,
                        &[(0x200, 0x200 + source_bytes)],
                        &[],
                    )),
                    &RdpState::default(),
                ),
                Err(RawDpcDecodeError::InvalidCommand { reason, .. })
                    if reason.contains(expected)
            ),
            "image {image_format}/{image_size} into tile {tile_format}/{tile_size} must refuse \
             with {expected:?}"
        );
    }
}

/// Tile rows bind independently and every transfer word is fully defined, as
/// RT64 `rt64_rdp.cpp:369-397` (`Copy the entire word`) requires; row parity
/// and logical offsets remain independently asserted.
#[test]
fn load_tile_retains_row_local_padded_words_and_source_row_parity() {
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 2, 5, 0x200));
    words.extend(set_tile(0, 7, 3, 0));
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_TILE, 4), 7 << 24 | 16 << 12 | 8]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            words,
            &[(0x20a, 0x21a), (0x214, 0x224)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadTile(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadTile");
    };
    let transfer = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
    assert_eq!(
        transfer
            .words()
            .iter()
            .map(|word| {
                (
                    word.logical_source_offset(),
                    word.defined_source_byte_mask(),
                    word.destination_word(),
                    word.odd_row_exchange(),
                )
            })
            .collect::<Vec<_>>(),
        // Words 0-1 are tile-relative row 0 and words 2-3 are row 1;
        // the parity column used to be inverted by the writer's removed
        // `low_t.integer()` term (1 for this fixture's S10.2 `low_t = 4`).
        vec![
            (0, 0xff, 0, false),
            (8, 0xff, 1, false),
            (10, 0xff, 3, true),
            (18, 0xff, 4, true)
        ]
    );
    assert_transfer_geometry_matches_destination_union(&decoded, load);
}

#[test]
fn four_bit_yuv_and_tlut_destination_claims_stay_loudly_out_of_scope() {
    let mut four_bit = Vec::new();
    four_bit.extend(set_texture_image(0, 0, 0, 8, 0x200));
    four_bit.extend(set_tile(0, 7, 1, 0));
    four_bit.extend(load_sync(0));
    four_bit.extend([word(0, LOAD_BLOCK, 0), 7 << 24 | 7 << 12]);
    assert!(matches!(
        decode_raw_dpc(
            submit(packet_with_unplanned_tmem_accesses_in_layout(
                LAYOUT_BYTES,
                7,
                four_bit,
                &[(0x200, 0x204)],
                &[],
            )),
            &RdpState::default(),
        ),
        Err(RawDpcDecodeError::InvalidCommand { reason, .. })
            if reason.contains("direct four-bit")
    ));

    let mut four_bit_tile = Vec::new();
    four_bit_tile.extend(set_texture_image(0, 0, 0, 8, 0x200));
    four_bit_tile.extend(set_tile(0, 7, 1, 0));
    four_bit_tile.extend(load_sync(0));
    four_bit_tile.extend([word(0, LOAD_TILE, 0), 7 << 24 | 28 << 12]);
    assert!(matches!(
        decode_raw_dpc(
            submit(packet_with_unplanned_tmem_accesses_in_layout(
                LAYOUT_BYTES,
                7,
                four_bit_tile,
                &[(0x200, 0x204)],
                &[],
            )),
            &RdpState::default(),
        ),
        Err(RawDpcDecodeError::InvalidCommand { reason, .. })
            if reason.contains("direct four-bit")
    ));

    let mut unpaired_yuv = Vec::new();
    unpaired_yuv.extend(set_texture_image(0, 1, 2, 4, 0x200));
    unpaired_yuv.extend(set_tile(0, 7, 1, 0));
    unpaired_yuv.extend(load_sync(0));
    unpaired_yuv.extend([word(0, LOAD_BLOCK, 1 << 12), 7 << 24 | 2 << 12]);
    let yuv = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, unpaired_yuv, &[(0x202, 0x20a)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadBlock(yuv_load) = yuv.commands()[3].kind() else {
        panic!("expected YUV LoadBlock");
    };
    assert_eq!(
        yuv_load.transfer_plan().layout(),
        crate::TmemTransferLayout::Linear64,
        "a YUV image through a 16-bit RGBA load tile is a plain byte transfer"
    );
    yuv.resource_plan().bind_tmem_transfer(yuv_load).unwrap();
    assert!(yuv
        .resource_plan()
        .accesses()
        .iter()
        .any(|access| access.purpose() == AccessPurpose::TmemLoadDestination));

    let mut yuv_tile = Vec::new();
    yuv_tile.extend(set_texture_image(0, 1, 2, 4, 0x200));
    yuv_tile.extend(set_tile(0, 7, 1, 0));
    yuv_tile.extend(load_sync(0));
    yuv_tile.extend([word(0, LOAD_TILE, 4 << 12), 7 << 24 | 8 << 12 | 4]);
    let yuv_tile = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            yuv_tile,
            &[(0x202, 0x20a), (0x20a, 0x212)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadTile(yuv_tile_load) = yuv_tile.commands()[3].kind() else {
        panic!("expected YUV LoadTile");
    };
    let yuv_tile_sources = yuv_tile
        .resource_plan()
        .tmem_load_source_accesses(yuv_tile_load.source_plan())
        .unwrap();
    assert_eq!(yuv_tile_load.source_plan().access_count(), 2);
    assert_eq!(yuv_tile_load.source_plan().total_bytes(), 16);
    assert_eq!(
        yuv_tile_sources
            .iter()
            .map(|access| access.region())
            .collect::<Vec<_>>(),
        vec![
            ResourceRegion::Rdram {
                resource: RdramResource::Buffer,
                range: PhysicalMemoryLayout::try_new(LAYOUT_BYTES)
                    .unwrap()
                    .range(0x202, 0x20a)
                    .unwrap(),
            },
            ResourceRegion::Rdram {
                resource: RdramResource::Buffer,
                range: PhysicalMemoryLayout::try_new(LAYOUT_BYTES)
                    .unwrap()
                    .range(0x20a, 0x212)
                    .unwrap(),
            },
        ]
    );
    assert_eq!(
        yuv_tile_load.transfer_plan().layout(),
        crate::TmemTransferLayout::Linear64,
        "a YUV image through a 16-bit RGBA load tile is a plain byte transfer"
    );
    yuv_tile
        .resource_plan()
        .bind_tmem_transfer(yuv_tile_load)
        .unwrap();
    assert!(yuv_tile
        .resource_plan()
        .accesses()
        .iter()
        .any(|access| access.purpose() == AccessPurpose::TmemLoadDestination));

    let mut tlut = Vec::new();
    tlut.extend(set_texture_image(0, 0, 2, 1, 0x300));
    tlut.extend([word(0, SET_TILE, 256), 7 << 24]); // canonical 4-bit SetTile for LoadTLUT
    tlut.extend(load_sync(0));
    tlut.extend([word(0, LOAD_TLUT, 0), 7 << 24 | 15 << 14]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(7, tlut, &[(0x300, 0x320)])),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadTLUT");
    };
    // M4.3.1 closes LoadTLUT's transfer plan: decode always produces a
    // real `Transfer`, so binding now succeeds and journals the exact
    // source accesses plus the high-half `TmemLoadDestination` word
    // slices -- no physical TMEM byte is claimed as written here, only
    // the wire-layer transfer geometry (M4.3.2 executes it).
    let plan = load
        .transfer_plan();
    assert_eq!(plan.transfer_words(), crate::tmem::TmemTransferWordCount::new(16));
    assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(0)).unwrap(), 256);
    assert_eq!(plan.destination_word(crate::tmem::TmemTransferWordIndex::new(15)).unwrap(), 271);
    let transfer = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
    assert_eq!(
        transfer
            .source_accesses()
            .iter()
            .map(|access| access.region())
            .collect::<Vec<_>>(),
        vec![ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: PhysicalMemoryLayout::try_new(LAYOUT_BYTES)
                .unwrap()
                .range(0x300, 0x320)
                .unwrap(),
        }]
    );
    assert!(transfer
        .destination_accesses()
        .iter()
        .all(|access| access.purpose() == AccessPurpose::TmemLoadDestination));
    assert_transfer_geometry_matches_destination_union(&decoded, load);
}

#[test]
fn tmem_source_plans_reject_cross_decode_range_and_layout_aliases() {
    let decode_block = |layout_bytes: u32, address: u32, range: (u32, u32)| {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 2, 8, address));
        words.extend(set_tile(0, 7, 2, 0));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12 | 0x0800]);
        decode_raw_dpc(
            submit(packet_with_tmem_sources_in_layout(
                layout_bytes,
                7,
                words,
                &[range],
            )),
            &RdpState::default(),
        )
        .unwrap()
    };

    let first = decode_block(0x4000, 0x200, (0x214, 0x224));
    let different_range = decode_block(0x4000, 0x300, (0x314, 0x324));
    let RawDpcCommandKind::LoadBlock(first_load) = first.commands()[3].kind() else {
        panic!("expected LoadBlock");
    };
    let RawDpcCommandKind::LoadBlock(different_range_load) = different_range.commands()[3].kind()
    else {
        panic!("expected LoadBlock");
    };
    assert_ne!(
        first_load.source_plan().source_access_identity(),
        different_range_load.source_plan().source_access_identity()
    );
    assert_eq!(
        first
            .resource_plan()
            .tmem_load_source_accesses(different_range_load.source_plan()),
        Err(TmemLoadSourcePlanError::DecodeIdentityMismatch)
    );

    let different_layout = decode_block(0x5000, 0x200, (0x214, 0x224));
    let RawDpcCommandKind::LoadBlock(different_layout_load) = different_layout.commands()[3].kind()
    else {
        panic!("expected LoadBlock");
    };
    assert_ne!(
        first_load.source_plan().source_access_identity(),
        different_layout_load.source_plan().source_access_identity()
    );
    assert_eq!(
        first
            .resource_plan()
            .tmem_load_source_accesses(different_layout_load.source_plan()),
        Err(TmemLoadSourcePlanError::DecodeIdentityMismatch)
    );
}

/// Every tile row has one padded whole-word access, including full-width rows,
/// matching RT64 `rt64_rdp.cpp:369-397` (`Copy the entire word`).
#[test]
fn load_tile_plans_one_padded_access_per_row_for_fractional_and_full_rows() {
    let mut subrows = Vec::new();
    subrows.extend(set_texture_image(0, 2, 1, 9, 0x200));
    subrows.extend(set_tile(0, 3, 1, 0));
    subrows.extend(load_sync(0));
    subrows.extend([word(0, LOAD_TILE, 5 << 12 | 8), 3 << 24 | 15 << 12 | 15]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            subrows,
            &[(0x213, 0x21b), (0x21c, 0x224)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadTile(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadTile");
    };
    assert_eq!(load.source_plan().access_count(), 2);
    assert_eq!(load.source_plan().total_bytes(), 16);
    let TmemLoadKind::Tile { bounds } = load.kind() else {
        panic!("expected tile bounds");
    };
    assert_eq!(bounds.low_s().raw(), 5);
    assert_eq!(bounds.low_t().raw(), 8);
    assert_eq!(bounds.high_s().raw(), 15);
    assert_eq!(bounds.high_t().raw(), 15);

    let mut full_rows = Vec::new();
    full_rows.extend(set_texture_image(0, 3, 1, 4, 0x300));
    full_rows.extend(set_tile(0, 2, 1, 0));
    full_rows.extend(load_sync(0));
    full_rows.extend([word(0, LOAD_TILE, 0), 2 << 24 | 12 << 12 | 4]);
    let decoded = decode_raw_dpc(
        submit(packet_with_tmem_sources(
            7,
            full_rows,
            &[(0x300, 0x308), (0x304, 0x30c)],
        )),
        &RdpState::default(),
    )
    .unwrap();
    let RawDpcCommandKind::LoadTile(load) = decoded.commands()[3].kind() else {
        panic!("expected LoadTile");
    };
    assert_eq!(load.source_plan().access_count(), 2);
    assert_eq!(load.source_plan().total_bytes(), 16);
}

#[test]
fn load_tlut_nonzero_sl_selects_only_the_inclusive_source_span() {
    for (sl, sh) in [(568, 583), (1023, 1023), (768, 1023)] {
        let mut words = set_texture_image(0, 2, 2, 1, 0x300).to_vec();
        words.extend(set_tile(0, 6, 0, 256));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, sl << 14), 6 << 24 | sh << 14]);
        let start = 0x300 + 2 * sl;
        let end = 0x300 + 2 * (sh + 1);
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(start, end)])),
            &RdpState::default(),
        ).unwrap();
        let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
            panic!("expected LoadTLUT");
        };
        let bound = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
        assert_eq!(bound.source_accesses(), [tmem_source_access(
            PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap(), 1, start, end,
        )]);
        assert_eq!(bound.words().len(), (sh - sl + 1) as usize);
        assert_eq!(bound.words()[0].source_access_byte_offset(), 0);
        assert_eq!(bound.words()[0].physical(), crate::TmemTransferPhysicalWord::Linear(
            fn64_render_ir::TmemRange::try_new(2048, 2056).unwrap(),
        ));
    }
}

#[test]
fn load_tlut_single_nonzero_row_uses_texture_stride_and_offsets_s_once() {
    for (width, row, sl, offset) in [(1, 1008, 16, 2048), (13, 5, 3, 136)] {
        let mut words = set_texture_image(0, 2, 2, width, 0x300).to_vec();
        words.extend(set_tile(0, 6, 0, 256));
        words.extend(load_sync(0));
        words.extend([
            word(0, LOAD_TLUT, sl << 14 | row << 2),
            6 << 24 | (sl + 15) << 14 | row << 2,
        ]);
        let start = 0x300 + offset;
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(start, start + 32)])),
            &RdpState::default(),
        ).unwrap();
        let load = decoded.staged_state().tmem().last_load().unwrap();
        let bound = decoded.resource_plan().bind_tmem_transfer(load).unwrap();
        assert_eq!(bound.source_accesses(), [tmem_source_access(
            PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap(), 1, start, start + 32,
        )]);
        assert_eq!(bound.words().len(), 16);
    }
}

#[test]
fn load_tlut_nonzero_sl_classifies_the_shifted_range_against_memory_limits() {
    const LIMIT: u32 = 0x0080_0000;
    let words = |base, sl: u32| {
        let mut words = set_texture_image(0, 0, 2, 1, base).to_vec();
        words.extend(set_tile(0, 7, 0, 256));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, sl << 14), 7 << 24 | (sl + 3) << 14]);
        words
    };
    let packet = packet_with_tmem_sources_in_layout(LIMIT, 7, words(LIMIT - 8, 4), &[]);
    assert_eq!(packet.owned_guest_read_bytes(), 0);
    assert_eq!(packet.journal().accesses()[1].region(), ResourceRegion::UnpopulatedRdram(
        fn64_render_ir::PhysicalRange::try_new(LIMIT, LIMIT + 8).unwrap()
    ));
    // On 8 MiB expanded RDRAM, crossing 0x0080_0000 splits backed + unpopulated,
    // and starting at 0x0100_0000 wraps modulo 24 bits to 0x0000_0000..0x0000_0008.
    let cross_pkt = packet_with_tmem_sources_in_layout(LIMIT, 7, words(LIMIT - 8, 3), &[]);
    let layout_8m = PhysicalMemoryLayout::try_new(LIMIT).unwrap();
    assert_eq!(
        cross_pkt.journal().accesses()[1].region(),
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout_8m.range(LIMIT - 2, LIMIT).unwrap(),
        }
    );
    assert_eq!(
        cross_pkt.journal().accesses()[2].region(),
        ResourceRegion::UnpopulatedRdram(
            fn64_render_ir::PhysicalRange::try_new(LIMIT, LIMIT + 6).unwrap()
        )
    );
    let wrap_pkt = packet_with_tmem_sources_in_layout(LIMIT, 7, words(0x00ff_fff8, 4), &[]);
    assert_eq!(
        wrap_pkt.journal().accesses()[1].region(),
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout_8m.range(0, 8).unwrap(),
        }
    );
    // Smaller bounded captures still reject any read crossing installed bounds.
    let invalid = packet_with_unplanned_tmem_accesses_in_layout(
        LAYOUT_BYTES,
        7,
        words(LAYOUT_BYTES - 8, 3),
        &[],
        &[],
    );
    assert!(matches!(
        decode_raw_dpc(submit(invalid), &RdpState::default()),
        Err(RawDpcDecodeError::InvalidCommand { reason, .. }) if reason.contains("LoadTLUT source range")
    ));
}

#[test]
fn load_tlut_uses_the_full_ten_bit_source_span() {
    for count in [256u32, 257, 512, 513, 1024] {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 2, 1, 0x300));
        words.extend(set_tile(0, 7, 0, 256));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, 0), 7 << 24 | (count - 1) << 14]);
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(0x300, 0x300 + 2 * count)])),
            &RdpState::default(),
        )
        .unwrap();
        let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
            panic!("expected LoadTLUT");
        };
        let TmemLoadKind::Tlut { entries, .. } = load.kind() else {
            panic!("expected TLUT load kind");
        };
        assert_eq!(u32::from(entries.get()), count);
        assert_eq!(load.source_plan().total_bytes(), 2 * count);
        assert_eq!(load.transfer_plan().transfer_words().get(), count);
    }
}

/// The canonical libultra `gDPLoadTLUT_pal16` destination tile is
/// `siz == G_IM_SIZ_4b`, and must decode.
///
/// Public libultra `gbi.h` (identical in four independent SDK copies on
/// this machine: `sm64-decomp/include/PR/gbi.h:4229`,
/// `mm-decomp/include/PR/gbi.h:4655`,
/// `kirby64-decomp/include/PR/gbi.h:4239`,
/// `oot-decomp/include/ultra64/gbi.h:4657`) expands
/// `gDPLoadTLUT_pal16(pkt, pal, dram)` to
/// `gDPSetTextureImage(pkt, G_IM_FMT_RGBA, G_IM_SIZ_16b, 1, dram)`
/// followed by
/// `gDPSetTile(pkt, 0, 0, 0, (256+((pal&0xf)*16)), G_TX_LOADTILE, ...)`.
/// `gDPSetTile`'s parameter order is `(pkt, fmt, siz, line, tmem, tile,
/// ...)` (`sm64-decomp/include/PR/gbi.h:3401`), so that second `0` is
/// `siz`, and `G_IM_SIZ_4b == 0` (`:410`). `gDPLoadTLUT_pal256` (`:4283`)
/// and the generic `gDPLoadTLUT` (`:4331`) program the same `siz == 0`.
///
/// Fail-against-bug: an earlier revision required the DESTINATION
/// descriptor to be `Bits16` and refused every canonical macro emission --
/// including all seven `LoadTLUT`s in WWF WrestleMania 2000's captured
/// frame-0 packet. The sibling SOURCE-image check is the correct one and
/// is asserted here too, so deleting either check fails this test.
///
/// The `set_tile` helper hardcodes `siz == 2`, which is why no existing
/// fixture could reach this shape; these cases build the word directly.
#[test]
fn load_tlut_accepts_the_canonical_macro_four_bit_destination_descriptor() {
    // `gDPSetTile(pkt, fmt=0, siz, line=0, tmem=256, tile=7, ...)`.
    let set_tile_siz = |siz: u32| [word(0, SET_TILE, siz << 19 | 256), 7 << 24];

    // Every destination `siz` decodes: the field describes a TMEM region
    // for a quadricated palette write, not the palette's pixel format,
    // and nothing downstream consumes it for this load kind.
    for siz in 0..=3 {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 2, 1, 0x300));
        words.extend(set_tile_siz(siz));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, 0), 7 << 24 | 15 << 14]);
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(0x300, 0x320)])),
            &RdpState::default(),
        )
        .unwrap_or_else(|error| panic!("siz={siz} must decode: {error}"));
        let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
            panic!("siz={siz}: expected LoadTLUT");
        };
        let TmemLoadKind::Tlut { entries, .. } = load.kind() else {
            panic!("siz={siz}: expected TLUT load kind");
        };
        // The transfer is sized from the SOURCE image and the entry
        // count, never from the destination descriptor -- so the shape
        // is identical across all four destination sizes.
        assert_eq!(entries.get(), 16, "siz={siz}");
        assert_eq!(load.source_plan().total_bytes(), 32, "siz={siz}");
    }

    // Direct 4-bit SetTextureImage remains refused, while 8/16/32-bit
    // SetTextureImage sources all decode cleanly with real-silicon strides.
    {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 0, 1, 0x300));
        words.extend(set_tile_siz(0));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, 0), 7 << 24 | 15 << 14]);
        let error =
            decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default()).unwrap_err();
        assert!(
            matches!(
                error,
                RawDpcDecodeError::InvalidCommand { reason: ref actual, .. }
                    if actual.contains("four-bit")
            ),
            "source siz=0: {error}"
        );
    }
    for (source_siz, expected_words, expected_bytes) in [(1u32, 2u32, 16u32), (2, 16, 32), (3, 8, 64)] {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, source_siz, 1, 0x300));
        words.extend(set_tile_siz(0));
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, 0), 7 << 24 | 15 << 14]);
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(
                7,
                words,
                &[(0x300, 0x300 + expected_bytes)],
            )),
            &RdpState::default(),
        )
        .unwrap_or_else(|error| panic!("source siz={source_siz} must decode: {error}"));
        let RawDpcCommandKind::LoadTlut(load) = decoded.commands()[3].kind() else {
            panic!("source siz={source_siz}: expected LoadTLUT");
        };
        assert_eq!(load.transfer_plan().transfer_words().get(), expected_words);
        assert_eq!(load.source_plan().total_bytes(), expected_bytes);
    }
}

#[test]
fn load_tlut_rejects_reversed_s_fractional_fields_and_different_rows() {
    for (name, w0_payload, w1_payload, reason) in [
        ("reversed S", 4 << 12, 0, "reversed S"),
        ("multiple rows", 0, 4, "single source row"),
    ] {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 2, 1, 0x300));
        words.extend([word(0, SET_TILE, 256), 7 << 24]);
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, w0_payload), 7 << 24 | w1_payload]);
        let error =
            decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default()).unwrap_err();
        assert!(
            matches!(error, RawDpcDecodeError::InvalidCommand { reason: actual, .. } if actual.contains(reason)),
            "{name}: {error}"
        );
    }
    // Reversed T (`high_t < low_t`) is a valid hardware no-op, matching LoadTile.
    {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 2, 1, 0x300));
        words.extend([word(0, SET_TILE, 256), 7 << 24]);
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, 4), 7 << 24]);
        let decoded = decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default())
            .expect("reversed T LoadTLUT must decode as a no-op");
        assert!(matches!(
            decoded.commands()[3].kind(),
            RawDpcCommandKind::TmemLoadNoOp(_)
        ));
    }
    // Real silicon shift-truncates the low two fractional bits of SL/SH/TL/TH.
    for (name, w0_payload, w1_payload) in [
        ("SL fraction", 1 << 12, 0),
        ("TL fraction", 1, 0),
        ("SH fraction", 0, 1 << 12),
        ("TH fraction", 0, 1),
    ] {
        let mut words = Vec::new();
        words.extend(set_texture_image(0, 0, 2, 1, 0x300));
        words.extend([word(0, SET_TILE, 256), 7 << 24]);
        words.extend(load_sync(0));
        words.extend([word(0, LOAD_TLUT, w0_payload), 7 << 24 | w1_payload]);
        let decoded = decode_raw_dpc(
            submit(packet_with_tmem_sources(7, words, &[(0x300, 0x302)])),
            &RdpState::default(),
        )
        .unwrap_or_else(|error| panic!("{name} must shift-truncate cleanly: {error}"));
        assert!(matches!(
            decoded.commands()[3].kind(),
            RawDpcCommandKind::LoadTlut(_)
        ));
    }
}

#[test]
fn every_missing_tmem_load_precondition_is_loud_without_durable_publication() {
    let durable = RdpState::default();
    let cases = [
        vec![word(0, LOAD_BLOCK, 0), 0],
        {
            let mut words = Vec::new();
            words.extend(load_sync(0));
            words.extend([word(0, LOAD_BLOCK, 0), 0]);
            words
        },
        {
            let mut words = Vec::new();
            words.extend(set_texture_image(0, 0, 2, 1, 0x200));
            words.extend(load_sync(0));
            words.extend([word(0, LOAD_BLOCK, 0), 0]);
            words
        },
    ];
    for words in cases {
        assert!(matches!(
            decode_raw_dpc(submit(packet(7, words, &[])), &durable),
            Err(RawDpcDecodeError::InvalidCommand { .. })
        ));
        assert_eq!(durable, RdpState::default());
    }
}

#[test]
fn wrong_tmem_source_range_is_an_exact_journal_rejection() {
    let durable = RdpState::default();
    let mut words = Vec::new();
    words.extend(set_texture_image(0, 0, 2, 8, 0x200));
    words.extend(set_tile(0, 7, 2, 0));
    words.extend(load_sync(0));
    words.extend([word(0, LOAD_BLOCK, 2 << 12 | 1), 7 << 24 | 9 << 12]);
    let error = decode_raw_dpc(
        submit(packet_with_unplanned_tmem_accesses_in_layout(
            LAYOUT_BYTES,
            7,
            words,
            &[(0x214, 0x222)],
            &[],
        )),
        &durable,
    )
    .unwrap_err();
    let RawDpcDecodeError::JournalMismatch {
        expected, actual, ..
    } = error
    else {
        panic!("expected exact journal mismatch");
    };
    assert_eq!(
        expected[1].region(),
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: PhysicalMemoryLayout::try_new(LAYOUT_BYTES)
                .unwrap()
                .range(0x214, 0x224)
                .unwrap(),
        }
    );
    assert_eq!(
        actual[1].region(),
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: PhysicalMemoryLayout::try_new(LAYOUT_BYTES)
                .unwrap()
                .range(0x214, 0x222)
                .unwrap(),
        }
    );
    assert_eq!(durable, RdpState::default());
}

// --- triangle decode wired into the real command stream ---

fn triangle_base_word0(prefix: u8, opcode: u8, tile: u32, level: u32, yl: u16) -> u32 {
    crate::wire_words::EdgeWords {
        tile,
        level,
        yl: yl as i16,
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .word0(prefix, opcode)
}

/// A base-edge (0x08) triangle decoded from a real command stream, with
/// a `FullSync` immediately following, proves the decoder proves the
/// exact 32-byte boundary rather than guessing a stride: if triangle
/// decode consumed the wrong width, the following command would either
/// re-read triangle payload as an opcode (desync) or fail to reach
/// `FullSync` at all.
#[test]
fn base_edge_triangle_frames_exactly_against_a_following_full_sync() {
    let prefix = 0;
    let mut words = state_words(prefix);
    words.extend([
        triangle_base_word0(prefix, 0x08, 3, 2, 0x1234),
        (0x5678u32) << 16 | 0x9abc,
        0x0011_2233,
        0xffbb_ccdd,
        0x0044_5566,
        0xff99_8877,
        0x0077_8899,
        0xff11_2233,
    ]);
    words.extend([word(prefix, FULL_SYNC, 0), 0]);

    let submitted = submit(packet(9, words, &[]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();

    assert_eq!(decoded.commands().len(), 5);
    let RawDpcCommandKind::RawTriangle(triangle) = decoded.commands()[3].kind() else {
        panic!("fourth command must decode as RawTriangle");
    };
    assert_eq!(triangle.tile().get(), 3);
    assert_eq!(triangle.level(), 2);
    assert_eq!(triangle.yl(), 0x1234);
    assert_eq!(triangle.ym(), 0x5678u16 as i16);
    assert_eq!(triangle.yh(), 0x9abcu16 as i16);
    assert!(triangle.shade().is_none());
    assert!(triangle.texture().is_none());
    assert!(triangle.depth().is_none());
    assert!(matches!(
        decoded.commands()[4].kind(),
        RawDpcCommandKind::FullSync(_)
    ));
    // The next command's decoded source offset must be exactly 32 bytes
    // (4 words) past the triangle's own offset -- the base-edge width,
    // proving no coefficient byte was misread as part of the boundary.
    assert_eq!(
        decoded.commands()[4].location().stream_byte_offset()
            - decoded.commands()[3].location().stream_byte_offset(),
        32
    );
}

/// A fully-populated (0x0f) triangle decoded from a real command stream
/// consumes exactly 176 bytes before a following `FullSync` is reached,
/// exercising the full base+shade+texture+depth block order end to end.
#[test]
fn fully_populated_triangle_frames_exactly_against_a_following_full_sync() {
    let prefix = 0;
    let mut words = state_words(prefix);
    let mut triangle_words = vec![
        triangle_base_word0(prefix, 0x0f, 1, 0, 10),
        (20u32) << 16 | 30,
        1,
        2,
        3,
        4,
        5,
        6,
    ];
    // 8 shade words + 8 texture words + 2 depth words = 18 more 64-bit
    // words (36 more u32 halves), for 22 words / 44 halves total.
    triangle_words.extend((0..36u32).map(|index| 0x1000_0000 + index));
    assert_eq!(triangle_words.len(), 44);
    words.extend(triangle_words);
    words.extend([word(prefix, FULL_SYNC, 0), 0]);

    let submitted = submit(packet(9, words, &[]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();

    assert_eq!(decoded.commands().len(), 5);
    let RawDpcCommandKind::RawTriangle(triangle) = decoded.commands()[3].kind() else {
        panic!("fourth command must decode as RawTriangle");
    };
    assert!(triangle.shade().is_some());
    assert!(triangle.texture().is_some());
    assert!(triangle.depth().is_some());
    assert_eq!(
        decoded.commands()[4].location().stream_byte_offset()
            - decoded.commands()[3].location().stream_byte_offset(),
        176
    );
    assert!(matches!(
        decoded.commands()[4].kind(),
        RawDpcCommandKind::FullSync(_)
    ));
}

// -- Texture rectangle decode wired into the real command stream --

/// One `TextureRectangle`/`TextureRectangleFlip` command's 4-word wire
/// payload, following `texture_rectangle.rs`'s own bit layout exactly:
/// word 0 = `(lrx << 12) | lry`, word 1 = `(tile << 24) | (ulx << 12) |
/// uly`, word 2 = `(uls << 16) | ult`, word 3 = `(dsdx << 16) | dtdy`.
/// The frozen card fixture: `ulx=0x0040` (16.0px), `uly=0`,
/// `lrx=0x0100` (64.0px), `lry=0x00C0` (48.0px) -- a 48x48 rectangle,
/// upper-left `(16, 0)`, lower-right `(64, 48)`.
fn texrect_words(prefix: u8, opcode: u8, tile: u32) -> [u32; 4] {
    let ulx: u32 = 0x0040;
    let uly: u32 = 0;
    let lrx: u32 = 0x0100;
    let lry: u32 = 0x00c0;
    let uls: u32 = 0;
    let ult: u32 = 0;
    let dsdx: u32 = 0x0100;
    let dtdy: u32 = 0x0100;
    [
        word(prefix, opcode, (lrx << 12) | lry),
        (tile & 0x7) << 24 | (ulx << 12) | uly,
        (uls << 16) | ult,
        (dsdx << 16) | dtdy,
    ]
}

/// A `TextureRectangle` (`0x24`) decoded from a real command stream
/// frames exactly against a following `FullSync` at the fixed 16-byte
/// boundary `raw_rdp_command_width` declares for both texrect opcodes --
/// proving the dispatch arm added at `decode_stream`'s `TEXRECT |
/// TEXRECT_FLIP` match consumes exactly 4 words, never truncating to
/// the 2-word tmem/state stride or over-reading into the next command.
#[test]
fn texture_rectangle_frames_exactly_against_a_following_full_sync() {
    let prefix = 0;
    let mut words = state_words(prefix);
    words.extend(texrect_words(prefix, TEXRECT, 0));
    words.extend([word(prefix, FULL_SYNC, 0), 0]);

    let submitted = submit(packet(9, words, &[]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();

    assert_eq!(decoded.commands().len(), 5);
    let RawDpcCommandKind::TextureRectangle(rectangle) = decoded.commands()[3].kind() else {
        panic!("fourth command must decode as TextureRectangle");
    };
    assert_eq!(rectangle.ulx(), 0x0040);
    assert_eq!(rectangle.uly(), 0);
    assert_eq!(rectangle.lrx(), 0x0100);
    assert_eq!(rectangle.lry(), 0x00c0);
    assert_eq!(rectangle.tile(), 0);
    assert_eq!(rectangle.uls(), 0);
    assert_eq!(rectangle.ult(), 0);
    assert_eq!(rectangle.dsdx(), 0x0100);
    assert_eq!(rectangle.dtdy(), 0x0100);
    assert!(!rectangle.flip(), "opcode 0x24 must decode flip=false");
    assert!(matches!(
        decoded.commands()[4].kind(),
        RawDpcCommandKind::FullSync(_)
    ));
    // Exactly 16 bytes (4 words) between this command and the next --
    // proving no coefficient byte was misread as part of the boundary
    // and no truncation to the fixed-2-word tmem/state stride occurred.
    assert_eq!(
        decoded.commands()[4].location().stream_byte_offset()
            - decoded.commands()[3].location().stream_byte_offset(),
        16
    );
}

/// `TextureRectangleFlip` (`0x25`) decodes with `flip=true` and the same
/// exact 16-byte framing as `0x24` -- the two opcodes share one wire
/// shape and differ only in the derived `flip` field (mod.rs's
/// `TEXRECT | TEXRECT_FLIP` dispatch arm, `RawTextureRectangle::decode`'s
/// own opcode match), never a wire bit.
#[test]
fn texture_rectangle_flip_decodes_flip_true_with_identical_framing() {
    let prefix = 0;
    let mut words = state_words(prefix);
    words.extend(texrect_words(prefix, TEXRECT_FLIP, 0));
    words.extend([word(prefix, FULL_SYNC, 0), 0]);

    let submitted = submit(packet(9, words, &[]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();

    assert_eq!(decoded.commands().len(), 5);
    let RawDpcCommandKind::TextureRectangle(rectangle) = decoded.commands()[3].kind() else {
        panic!("fourth command must decode as TextureRectangle");
    };
    assert!(rectangle.flip(), "opcode 0x25 must decode flip=true");
    assert_eq!(
        decoded.commands()[4].location().stream_byte_offset()
            - decoded.commands()[3].location().stream_byte_offset(),
        16,
        "TextureRectangleFlip must frame exactly like TextureRectangle"
    );
}

// -- Fragment constant registers (SetEnvColor/SetPrimColor/
// SetBlendColor/SetFogColor/SetPrimDepth) --------------------------

#[test]
fn set_env_color_decodes_exact_rgba_byte_order_from_w1_independent_of_w0() {
    let prefix = 0x80;
    // w0 carries only the opcode byte for this command (its low 24 bits
    // are unused by SetEnvColor); set them to a hostile nonzero pattern
    // to prove they are never consulted.
    let words = vec![word(prefix, SET_ENV_COLOR, 0x00ab_cdef), 0x11223344];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetEnvColor(color) = decoded.commands()[0].kind() else {
        panic!("expected SetEnvColor");
    };
    assert_eq!(color.rgba8(), [0x11, 0x22, 0x33, 0x44]);
    assert_eq!(decoded.staged_state().env_color(), color);
}

#[test]
fn set_env_color_zero_and_max_boundaries() {
    let prefix = 0x40;
    let decoded_zero = decode(vec![word(prefix, SET_ENV_COLOR, 0), 0]).unwrap();
    let RawDpcCommandKind::SetEnvColor(zero) = decoded_zero.commands()[0].kind() else {
        panic!("expected SetEnvColor");
    };
    assert_eq!(zero.rgba8(), [0, 0, 0, 0]);

    let decoded_max = decode(vec![word(prefix, SET_ENV_COLOR, 0), u32::MAX]).unwrap();
    let RawDpcCommandKind::SetEnvColor(max) = decoded_max.commands()[0].kind() else {
        panic!("expected SetEnvColor");
    };
    assert_eq!(max.rgba8(), [0xff, 0xff, 0xff, 0xff]);
}

#[test]
fn set_blend_color_decodes_exact_rgba_byte_order() {
    let prefix = 0;
    let words = vec![word(prefix, SET_BLEND_COLOR, 0), 0xAABBCCDD];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetBlendColor(color) = decoded.commands()[0].kind() else {
        panic!("expected SetBlendColor");
    };
    assert_eq!(color.rgba8(), [0xAA, 0xBB, 0xCC, 0xDD]);
    assert_eq!(decoded.staged_state().blend_color(), color);
}

#[test]
fn set_fog_color_decodes_exact_rgba_byte_order() {
    let prefix = 0xc0;
    let words = vec![word(prefix, SET_FOG_COLOR, 0), 0x01020304];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetFogColor(color) = decoded.commands()[0].kind() else {
        panic!("expected SetFogColor");
    };
    assert_eq!(color.rgba8(), [0x01, 0x02, 0x03, 0x04]);
    assert_eq!(decoded.staged_state().fog_color(), color);
}

// -- SetScissor (tracked state only) --------------------------------

/// Hand-derived wire words for one `SetScissor`. `w0` payload packs
/// `ulx << 12 | uly`; `w1` packs `mode << 24 | lrx << 12 | lry`.
fn set_scissor_words(prefix: u8, mode: u32, ulx: u32, uly: u32, lrx: u32, lry: u32) -> Vec<u32> {
    vec![
        word(prefix, SET_SCISSOR, ulx << 12 | uly),
        mode << 24 | lrx << 12 | lry,
    ]
}

/// **The DECLARED write rows follow the scissor, not just the painted
/// ones.**
///
/// Mutation-driven: making `plan_fill` declare the unclipped extent --
/// while the executor still clips -- survived the whole unit suite and
/// the differential sweep. It is nonetheless the hazard `plan_fill`'s
/// own doc names: `fill_completed_writes` slices the full-extent buffer
/// for every declared range WITHOUT checking the raster touched it, so a
/// declared-but-unpainted row publishes a real digest of whatever the
/// buffer held and carries it into guest RDRAM.
///
#[test]
fn a_scissored_fill_declares_only_the_rows_that_survive_the_clip() {
    let rect = |x0, y0, x1, y1| (x0, y0, x1, y1);
    let clip_rectangle_to_scissor = |(x0, y0, x1, y1): (u16, u16, u16, u16), scissor| {
        let fill = FillRectangle::from_wire_fields(x0 * 4, y0 * 4, x1 * 4, y1 * 4);
        match crate::targets::resolve_fill_bounds(fill, CycleType::Fill, scissor, 8, 8) {
            crate::targets::PrimitiveClip::Empty => None,
            crate::targets::PrimitiveClip::Visible(b) => Some((
                b.left() as u16, b.top() as u16, (b.right() - 1) as u16, (b.bottom() - 1) as u16,
            )),
        }
    };
    // Rows 0..=1 requested; scissor `lry = 4` admits `ceil(4/4) = 1`
    // row, so only row 0 survives. Full width either way.
    assert_eq!(
        clip_rectangle_to_scissor(
            rect(0, 0, 3, 1),
            Some(crate::targets::RdpScissorRect::from_wire_quarter_pixels(
                0, 0, 0, 16, 4
            )),
        ),
        Some(rect(0, 0, 3, 0)),
        "the high row edge must clip y1 from 1 to 0"
    );
    // The X counterpart, asserted separately: a clip correct in Y and
    // absent in X still narrows the rectangle, so one combined case
    // would pass with either axis broken.
    assert_eq!(
        clip_rectangle_to_scissor(
            rect(0, 0, 3, 1),
            Some(crate::targets::RdpScissorRect::from_wire_quarter_pixels(
                0, 0, 0, 8, 16
            )),
        ),
        Some(rect(0, 0, 1, 1)),
        "the high column edge must clip x1 from 3 to 1"
    );
    // Low edges, which a backend clamping only lrx/lry would miss.
    assert_eq!(
        clip_rectangle_to_scissor(
            rect(0, 0, 3, 3),
            Some(crate::targets::RdpScissorRect::from_wire_quarter_pixels(
                0, 4, 8, 16, 16
            )),
        ),
        Some(rect(1, 2, 3, 3)),
        "ulx = 4 -> first column 1; uly = 8 -> first row 2"
    );
    // Nothing survives: the rectangle sits entirely right of the
    // scissor, which must be `None` rather than a silently empty rect.
    assert_eq!(
        clip_rectangle_to_scissor(
            rect(2, 0, 3, 1),
            Some(crate::targets::RdpScissorRect::from_wire_quarter_pixels(
                0, 0, 0, 4, 16
            )),
        ),
        None,
        "an empty intersection declares nothing"
    );
    // No scissor staged: the rectangle passes through untouched, so an
    // unscissored stream declares exactly what it always did.
    assert_eq!(
        clip_rectangle_to_scissor(rect(0, 0, 3, 1), None),
        Some(rect(0, 0, 3, 1)),
        "absent scissor is not an empty scissor"
    );
}

#[test]
fn set_scissor_is_admitted_rather_than_rejected_as_unsupported() {
    // Before admission this exact stream returned
    // `UnsupportedCommand { decoded_opcode: 0x2d, width: 8 }`.
    let decoded = decode(set_scissor_words(0xc0, 0, 0, 0, 0, 0))
        .expect("SetScissor must decode, not reject as UnsupportedCommand");
    assert_eq!(decoded.commands().len(), 1);
    assert!(matches!(
        decoded.commands()[0].kind(),
        RawDpcCommandKind::SetScissor(_)
    ));
}

#[test]
fn set_scissor_opcode_constant_is_the_low_six_bits_of_g_setscissor() {
    // `G_SETSCISSOR` is 0xED (fn64-render-reference's `gbi::wire`);
    // the raw-DPC decoder keys on `opcode & 0x3f`.
    assert_eq!(SET_SCISSOR, 0x2d);
    assert_eq!(SET_SCISSOR, 0xedu8 & 0x3f);
}

/// **`SetScissor` now STAGES, where it used to be tracked-only.**
///
/// The tracked-only shape is exactly what made a texrect overhanging
/// the framebuffer a refusal rather than a clip: with no latched rect,
/// `execute_texture_rectangle` had nothing to clip against. Public
/// libultra encodes all four scissor coordinates as twelve-bit
/// quarter-pixel fields (`include/ultra64/gbi.h:4794-4837`), and pinned
/// RT64 intersects its current scissor with the draw rectangle
/// (`src/hle/rt64_rdp.cpp:1214-1223`, commit `f0728a2`). Persisting the
/// rect as staged state is fn64's own reading; its exact lifetime is not
/// independently confirmed against an allowed hardware reference.
///
/// Asserts the staged rect field by field, in the quarter-pixel wire
/// units the command carries, using four DISTINCT values so a staging
/// path that transposed two of them cannot pass.
#[test]
fn set_scissor_stages_its_rect_into_durable_rdp_state() {
    let decoded = decode(set_scissor_words(0x80, 2, 0x123, 0x456, 0x789, 0xABC)).unwrap();
    let staged = decoded
        .staged_state()
        .scissor()
        .expect("SetScissor stages a rect");
    assert_eq!(staged.mode(), 2);
    assert_eq!(staged.upper_left_x(), 0x123);
    assert_eq!(staged.upper_left_y(), 0x456);
    assert_eq!(staged.lower_right_x(), 0x789);
    assert_eq!(staged.lower_right_y(), 0xABC);
}

/// A stream with no `SetScissor` stages none -- the consumer's own
/// fallback (the colour target's extent) applies, rather than a
/// fabricated rect latched here.
/// **A scissor latched by an earlier packet survives into a later
/// one.** `decode_raw_dpc` decodes against
/// `durable_state.fork_for_decode()`, so a fork that dropped the rect
/// would unscissor every packet after the one that set it -- and a
/// display list commonly sets the scissor once per frame and then
/// submits several packets under it.
///
/// The second packet deliberately issues a DIFFERENT state command
/// (`SetEnvColor`) so its own decode really does run and really does
/// stage something, ruling out a vacuous pass.
#[test]
fn a_scissor_from_an_earlier_packet_survives_the_fork_into_a_later_one() {
    let first = decode(set_scissor_words(0x80, 2, 0x123, 0x456, 0x789, 0xABC)).unwrap();
    let latched = first
        .staged_state()
        .scissor()
        .expect("the first packet stages a rect");

    // Feed the first packet's result forward as the second's durable
    // state, which is what the backend does between packets.
    let mut durable = RdpState::default();
    let mut delta = RdpStateDelta::default();
    delta.set_scissor(latched);
    durable.apply(&delta);

    let submitted = submit(packet(7, vec![word(0, SET_ENV_COLOR, 0), 0x1122_3344], &[]));
    let second = decode_raw_dpc(submitted, &durable).unwrap();
    assert_eq!(
        second.staged_state().scissor(),
        Some(latched),
        "the second packet issued no SetScissor and must inherit the first packet's rect"
    );
    // The second packet's own command staged too, so the decode ran.
    assert_eq!(
        second.staged_state().env_color().rgba8(),
        [0x11, 0x22, 0x33, 0x44]
    );
}

#[test]
fn a_stream_with_no_set_scissor_stages_no_rect() {
    let words = vec![word(0, SET_BLEND_COLOR, 0), 0xAABBCCDD];
    let decoded = decode(words).unwrap();
    assert_eq!(decoded.staged_state().scissor(), None);
}

#[test]
fn set_scissor_decodes_each_field_from_its_own_wire_position() {
    // ulx = 0x123 (291), uly = 0x456 (1110) from w0's low 24 bits;
    // mode = 2, lrx = 0x789 (1929), lry = 0xABC (2748) from w1.
    let decoded = decode(set_scissor_words(0x80, 2, 0x123, 0x456, 0x789, 0xABC)).unwrap();
    let RawDpcCommandKind::SetScissor(scissor) = decoded.commands()[0].kind() else {
        panic!("expected SetScissor");
    };
    assert_eq!(scissor.mode, 2);
    assert_eq!(scissor.ulx, 0x123);
    assert_eq!(scissor.uly, 0x456);
    assert_eq!(scissor.lrx, 0x789);
    assert_eq!(scissor.lry, 0xABC);
}

#[test]
fn set_scissor_fields_saturate_at_their_own_widths_and_never_go_negative() {
    // Every wire bit set: the opcode byte still selects SetScissor
    // (0xff & 0x3f == 0x3f is SetColorImage, so build the word
    // explicitly rather than flooding w0's top byte). mode is 2 bits
    // (max 3), each coordinate is 12 bits (max 0xFFF = 4095).
    let words = vec![word(0xc0, SET_SCISSOR, 0x00ff_ffff), 0xffff_ffff];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetScissor(scissor) = decoded.commands()[0].kind() else {
        panic!("expected SetScissor");
    };
    assert_eq!(scissor.mode, 3);
    assert_eq!(scissor.ulx, 0xFFF);
    assert_eq!(scissor.uly, 0xFFF);
    assert_eq!(scissor.lrx, 0xFFF);
    assert_eq!(scissor.lry, 0xFFF);
    // The decoder's `int32_t` typing mirrors RT64's locals; the fields
    // are zero-extended and can never be negative.
    for value in [scissor.ulx, scissor.uly, scissor.lrx, scissor.lry] {
        assert!(value >= 0, "scissor coordinates are zero-extended");
    }
}

#[test]
fn set_scissor_matches_the_pinned_rt64_decoder_bit_for_bit() {
    // Proves this arm reuses `decode_set_scissor` rather than
    // re-deriving the layout: a hostile pattern that fills every
    // unrelated bit must agree with the ported decoder exactly.
    let w0 = word(0x40, SET_SCISSOR, 0x00ab_cdef);
    let w1 = 0x3579_2468u32;
    let decoded = decode(vec![w0, w1]).unwrap();
    let RawDpcCommandKind::SetScissor(scissor) = decoded.commands()[0].kind() else {
        panic!("expected SetScissor");
    };
    assert_eq!(
        scissor,
        crate::rt64_gbi_rdp_decode::decode_set_scissor(w0, w1)
    );
}

/// Assert two decodes staged byte-identical RDP state.
///
/// Compares every public [`StagedRdpState`] accessor rather than the
/// struct itself: `StagedRdpState` also carries the per-decode
/// `QueueIdentity`/`transaction_sequence` bookkeeping, which the
/// fixture's `decode` helper advances on each call and which has
/// nothing to do with the commands in the stream.
fn assert_same_staged_state(left: &StagedRdpState, right: &StagedRdpState) {
    assert_eq!(left.other_mode(), right.other_mode());
    assert_eq!(left.color_image(), right.color_image());
    assert_eq!(left.fill_color(), right.fill_color());
    assert_eq!(left.env_color(), right.env_color());
    assert_eq!(left.prim_color(), right.prim_color());
    assert_eq!(left.blend_color(), right.blend_color());
    assert_eq!(left.fog_color(), right.fog_color());
    assert_eq!(left.prim_depth(), right.prim_depth());
    assert_eq!(left.combine(), right.combine());
    assert_eq!(left.tmem(), right.tmem());
}

#[test]
fn set_scissor_stages_nothing_into_the_rdp_state() {
    // The core no-pixel-change guarantee at the decode layer: a stream
    // whose only command is SetScissor must leave every staged slot
    // exactly as a stream carrying only a no-op leaves it. Nothing in
    // `RdpState` can name a scissor, so nothing downstream can read one.
    let noop_only = decode(vec![word(0, 0x00, 0), 0]).unwrap();
    let scissored = decode(set_scissor_words(0, 1, 0x0a0, 0x0b0, 0x0c0, 0x0d0)).unwrap();
    assert_same_staged_state(scissored.staged_state(), noop_only.staged_state());
}

#[test]
fn set_scissor_interleaved_between_state_commands_changes_no_staged_value() {
    // Same guarantee against a realistic stream: dropping SetScissor
    // commands in between real state commands must leave every staged
    // slot exactly as the scissor-free stream produced it.
    let prefix = 0xc0;
    let without = decode(state_words(prefix)).unwrap();

    let mut with_words = Vec::new();
    with_words.extend(set_scissor_words(prefix, 0, 0, 0, 320 * 4, 240 * 4));
    with_words.extend(state_words(prefix));
    with_words.extend(set_scissor_words(prefix, 1, 16, 16, 300 * 4, 220 * 4));
    let with = decode(with_words).unwrap();

    assert_same_staged_state(with.staged_state(), without.staged_state());
    // ...and the scissor commands are genuinely present, so the
    // equality above is not vacuous.
    assert_eq!(
        with.commands().len(),
        without.commands().len() + 2,
        "both SetScissor commands must have been admitted"
    );
    // The non-scissor commands must also be unchanged, in order.
    let with_kinds: Vec<_> = with
        .commands()
        .iter()
        .map(|command| command.kind())
        .filter(|kind| !matches!(kind, RawDpcCommandKind::SetScissor(_)))
        .collect();
    let without_kinds: Vec<_> = without
        .commands()
        .iter()
        .map(|command| command.kind())
        .collect();
    assert_eq!(with_kinds, without_kinds);
}

#[test]
fn set_prim_color_decodes_lod_bytes_from_w0_and_color_from_w1() {
    let prefix = 0x80;
    // w0 low byte = lodFrac (0x3c), next 5 bits = lodMin (0x0a).
    let w0_payload = (0x0a << 8) | 0x3c;
    let words = vec![word(prefix, SET_PRIM_COLOR, w0_payload), 0x11223344];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetPrimColor(prim) = decoded.commands()[0].kind() else {
        panic!("expected SetPrimColor");
    };
    assert_eq!(prim.lod().lod_frac(), 0x3c);
    assert_eq!(prim.lod().lod_min(), 0x0a);
    assert_eq!(prim.color().rgba8(), [0x11, 0x22, 0x33, 0x44]);
    assert_eq!(decoded.staged_state().prim_color(), prim);
}

#[test]
fn set_prim_color_unrelated_w0_bits_above_lod_min_are_isolated() {
    // Set every w0 bit above the 5-bit lodMin field (bits 13:23 -- w0's
    // top byte carries the opcode and is excluded from this pattern) to
    // prove they cannot leak into lod_frac/lod_min.
    let prefix = 0;
    let hostile_payload = 0x00ff_e000u32; // bits 13:23 set, bits 0:12 clear
    let words = vec![word(prefix, SET_PRIM_COLOR, hostile_payload), 0];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetPrimColor(prim) = decoded.commands()[0].kind() else {
        panic!("expected SetPrimColor");
    };
    assert_eq!(prim.lod().lod_frac(), 0);
    assert_eq!(prim.lod().lod_min(), 0);
}

#[test]
fn set_prim_color_lod_min_masks_to_five_bits_on_the_wire() {
    // lodMin's public field is 8 bits (w0 bits 8:15) but the RDP only
    // consults 5 of them (w0 bits 8:12). Set the full 8-bit field to
    // 0xff and confirm lod_min() reports only 0x1f.
    let prefix = 0;
    let words = vec![word(prefix, SET_PRIM_COLOR, 0xff << 8), 0];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetPrimColor(prim) = decoded.commands()[0].kind() else {
        panic!("expected SetPrimColor");
    };
    assert_eq!(prim.lod().lod_min(), 0x1f);
}

#[test]
fn set_prim_color_zero_and_max_boundaries() {
    let prefix = 0;
    let decoded_zero = decode(vec![word(prefix, SET_PRIM_COLOR, 0), 0]).unwrap();
    let RawDpcCommandKind::SetPrimColor(zero) = decoded_zero.commands()[0].kind() else {
        panic!("expected SetPrimColor");
    };
    assert_eq!(zero.lod().lod_frac(), 0);
    assert_eq!(zero.lod().lod_min(), 0);
    assert_eq!(zero.color().rgba8(), [0, 0, 0, 0]);

    let max_w0 = (0x1f << 8) | 0xff;
    let decoded_max = decode(vec![word(prefix, SET_PRIM_COLOR, max_w0), u32::MAX]).unwrap();
    let RawDpcCommandKind::SetPrimColor(max) = decoded_max.commands()[0].kind() else {
        panic!("expected SetPrimColor");
    };
    assert_eq!(max.lod().lod_frac(), 0xff);
    assert_eq!(max.lod().lod_min(), 0x1f);
    assert_eq!(max.color().rgba8(), [0xff, 0xff, 0xff, 0xff]);
}

#[test]
fn set_prim_depth_decodes_z_from_high_half_and_dz_from_low_half_of_w1() {
    let prefix = 0;
    let w1 = (0x1234u32 << 16) | 0x5678;
    let words = vec![word(prefix, SET_PRIM_DEPTH, 0), w1];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetPrimDepth(depth) = decoded.commands()[0].kind() else {
        panic!("expected SetPrimDepth");
    };
    assert_eq!(depth.z(), 0x1234);
    assert_eq!(depth.dz(), 0x5678);
    assert_eq!(decoded.staged_state().prim_depth(), Some(depth));
}

#[test]
fn set_prim_depth_z_mask_discards_only_the_top_bit_masked_high_bit_hostile() {
    // z is masked to 0x7FFF (15 bits): the wire field is 16 bits
    // (p1(16,16)) but only the low 15 are consulted. A hostile z value
    // with only the top bit set must decode to zero.
    let prefix = 0;
    let hostile_w1 = 0x8000_0000u32;
    let words = vec![word(prefix, SET_PRIM_DEPTH, 0), hostile_w1];
    let decoded = decode(words).unwrap();
    let RawDpcCommandKind::SetPrimDepth(depth) = decoded.commands()[0].kind() else {
        panic!("expected SetPrimDepth");
    };
    assert_eq!(depth.z(), 0);
    assert_eq!(depth.dz(), 0);
}

#[test]
fn set_prim_depth_zero_and_max_boundaries_normalize_to_unity() {
    let prefix = 0;
    let decoded_zero = decode(vec![word(prefix, SET_PRIM_DEPTH, 0), 0]).unwrap();
    let RawDpcCommandKind::SetPrimDepth(zero) = decoded_zero.commands()[0].kind() else {
        panic!("expected SetPrimDepth");
    };
    assert_eq!(zero.z(), 0);
    assert_eq!(zero.dz(), 0);

    let decoded_max = decode(vec![word(prefix, SET_PRIM_DEPTH, 0), u32::MAX]).unwrap();
    let RawDpcCommandKind::SetPrimDepth(max) = decoded_max.commands()[0].kind() else {
        panic!("expected SetPrimDepth");
    };
    assert_eq!(max.z(), 0x7fff);
    assert_eq!(max.dz(), 0xffff);
    assert_eq!(max.z_normalized(), 1.0);
    assert_eq!(max.dz_normalized(), 1.0);
}

#[test]
fn fragment_registers_sequential_overwrite_last_command_wins_in_one_packet() {
    let prefix = 0;
    let words = vec![
        word(prefix, SET_ENV_COLOR, 0),
        0x1111_1111,
        word(prefix, SET_ENV_COLOR, 0),
        0x2222_2222,
        word(prefix, SET_PRIM_COLOR, 0x0a3c),
        0x3333_3333,
        word(prefix, SET_PRIM_COLOR, 0x0b4d),
        0x4444_4444,
        word(prefix, SET_BLEND_COLOR, 0),
        0x5555_5555,
        word(prefix, SET_BLEND_COLOR, 0),
        0x6666_6666,
        word(prefix, SET_FOG_COLOR, 0),
        0x7777_7777,
        word(prefix, SET_FOG_COLOR, 0),
        0x8888_8888,
        word(prefix, SET_PRIM_DEPTH, 0),
        (100u32 << 16) | 200,
        word(prefix, SET_PRIM_DEPTH, 0),
        (300u32 << 16) | 400,
    ];
    let decoded = decode(words).unwrap();
    assert_eq!(decoded.commands().len(), 10);
    let staged = decoded.staged_state();
    assert_eq!(
        staged.env_color().value(),
        0x2222_2222,
        "last SetEnvColor in the packet must win"
    );
    let prim = staged.prim_color();
    assert_eq!(prim.color().value(), 0x4444_4444);
    assert_eq!(prim.lod().lod_min(), 0x0b);
    assert_eq!(prim.lod().lod_frac(), 0x4d);
    assert_eq!(staged.blend_color().value(), 0x6666_6666);
    assert_eq!(staged.fog_color().value(), 0x8888_8888);
    let depth = staged.prim_depth().unwrap();
    assert_eq!(depth.z(), 300);
    assert_eq!(depth.dz(), 400);
}

#[test]
fn fragment_register_state_delta_records_only_the_decoded_command() {
    let words = vec![word(0, SET_ENV_COLOR, 0), 0xDEAD_BEEF];
    let decoded = decode(words).unwrap();
    assert_eq!(
        decoded.state_delta().env_color().unwrap().value(),
        0xDEAD_BEEF
    );
    assert!(decoded.state_delta().prim_color().is_none());
    assert!(decoded.state_delta().blend_color().is_none());
    assert!(decoded.state_delta().fog_color().is_none());
    assert!(decoded.state_delta().prim_depth().is_none());
}

#[test]
fn failed_fragment_register_packet_leaves_durable_state_unchanged() {
    // A successful SetEnvColor followed by a truncated SetPrimDepth
    // (only its opcode byte present, matching the module's own
    // `truncation_table_reports_exact_context_for_every_width_class`
    // hand-built-stream pattern) must fail the whole decode without
    // ever producing a `DecodedRawDpc`/`StagedRdpState` value the caller
    // could go on to publish: decode operates on
    // `durable_state.fork_for_decode()`, a plain owned copy, and a
    // failed decode returns only `Err`, never a partially-applied `Ok`.
    let durable = RdpState::default();
    let submitted = submit(packet(7, vec![word(0, SET_ENV_COLOR, 0), 0x1122_3344], &[]));
    let packet = submitted.packet();
    let source_identity = TmemLoadSourceIdentity::new(
        packet.identity(),
        packet.journal().identity(),
        submitted.identity(),
        packet.memory_layout(),
    );
    let mut stream = FlattenedStream::new(packet.identity(), 0, &packet.streams()[0]);
    stream.bytes = vec![0xc0 | SET_PRIM_DEPTH];
    let mut state = durable.fork_for_decode();
    let mut delta = RdpStateDelta::default();
    let mut planned = Vec::new();
    let mut commands = Vec::new();
    let error = decode_stream(
        &stream,
        packet.memory_layout(),
        &mut state,
        source_identity,
        &mut delta,
        &mut planned,
        &mut commands,
        &mut Vec::new(),
        &mut Vec::new(),
        &mut PacketTargetLedger::default(),
    )
    .unwrap_err();
    assert!(matches!(error, RawDpcDecodeError::TruncatedCommand { .. }));
    // The type system already guarantees `decode_raw_dpc`/`decode_stream`
    // cannot mutate `durable` (it is borrowed `&RdpState`, never `&mut`);
    // this assertion documents that invariant rather than proving new
    // behavior a compile error would already catch.
    assert_eq!(durable, RdpState::default());
    // The four constant-color registers are not `Option`: untouched
    // means still holding their power-on zero, not "absent".
    assert_eq!(durable.env_color(), Color4::from_wire(0));
    assert_eq!(durable.prim_color(), PrimColor::from_wire(0, 0));
    assert_eq!(durable.blend_color(), Color4::from_wire(0));
    assert_eq!(durable.fog_color(), Color4::from_wire(0));
    assert!(durable.prim_depth().is_none());
}

#[test]
fn fragment_register_decode_preserves_every_pre_existing_state_field() {
    // Seed staged state with OtherMode/ColorImage/FillColor/TMEM (via a
    // real prior decode of `state_words`), then chain one SetEnvColor
    // decode onto that staged state (`decode_raw_dpc_after`, the same
    // move-only chaining `two_packet_chaining_is_explicit_move_only_and_
    // does_not_mutate_baseline` exercises) and confirm every unrelated
    // field survives fork/delta/apply unchanged.
    let prefix = 0;
    let seed_packet = packet(7, state_words(prefix), &[]);
    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let seed_submitted = queue.submit(DecodedTicket::new(seed_packet)).unwrap();
    let seed = decode_raw_dpc(seed_submitted, &RdpState::default()).unwrap();
    let expected_other_mode = seed.staged_state().other_mode();
    let expected_color_image = seed.staged_state().color_image();
    let expected_fill_color = seed.staged_state().fill_color();

    let next_packet = packet(8, vec![word(prefix, SET_ENV_COLOR, 0), 0x0102_0304], &[]);
    let next_submitted = queue.submit(DecodedTicket::new(next_packet)).unwrap();
    let decoded = decode_raw_dpc_after(next_submitted, seed.into_staged_state()).unwrap();
    let staged = decoded.staged_state();
    assert_eq!(staged.other_mode(), expected_other_mode);
    assert_eq!(staged.color_image(), expected_color_image);
    assert_eq!(staged.fill_color(), expected_fill_color);
    assert_eq!(staged.env_color().value(), 0x0102_0304);
}

#[test]
fn fragment_register_commands_report_exact_location_and_opcode_width_agreement() {
    for (opcode_fn, opcode) in [
        (SET_ENV_COLOR, 0xfb),
        (SET_PRIM_COLOR, 0xfa),
        (SET_BLEND_COLOR, 0xf9),
        (SET_FOG_COLOR, 0xf8),
        (SET_PRIM_DEPTH, 0xee),
    ] {
        assert_eq!(
            opcode_fn,
            opcode & 0x3f,
            "opcode constant must equal its public spelling masked to 6 bits"
        );
        assert_eq!(
            raw_rdp_command_width(opcode_fn),
            Some(8),
            "every fragment constant register is exactly one 64-bit command word"
        );
        let words = vec![word(0xc0, opcode_fn, 0), 0];
        let decoded = decode(words).unwrap();
        let location = decoded.commands()[0].location();
        assert_eq!(location.wire_opcode(), 0xc0 | opcode_fn);
        assert_eq!(location.source_byte_offset(), COMMAND_START);
        assert_eq!(location.stream_byte_offset(), 0);
    }
}

// -- SetCombine (0xfc & 0x3f) ----------------------------------------

#[test]
fn set_combine_opcode_constant_matches_public_spelling_masked_to_six_bits() {
    assert_eq!(SET_COMBINE, 0xfc & 0x3f);
    assert_eq!(
        raw_rdp_command_width(SET_COMBINE),
        Some(8),
        "SetCombine is exactly one 64-bit command word"
    );
}

#[test]
fn set_combine_accepts_all_four_wire_prefixes() {
    for prefix in [0x00, 0x40, 0x80, 0xc0] {
        let words = vec![word(prefix, SET_COMBINE, 0x00ab_cdef), 0x1122_3344];
        let decoded = decode(words).unwrap();
        let RawDpcCommandKind::SetCombine(params) = decoded.commands()[0].kind() else {
            panic!("expected SetCombine");
        };
        // `w0`'s top byte carries `prefix | SET_COMBINE` here (from the
        // `word()` helper), not a hostile hand-built payload -- the
        // full-word-passthrough property is proven separately below
        // with an exact captured-style fixture.
        assert_eq!(params.low(), word(prefix, SET_COMBINE, 0x00ab_cdef));
        assert_eq!(params.high(), 0x1122_3344);
    }
}

#[test]
fn set_combine_zero_and_max_high_word_boundaries() {
    let prefix = 0x00;
    let decoded_zero = decode(vec![word(prefix, SET_COMBINE, 0), 0]).unwrap();
    let RawDpcCommandKind::SetCombine(zero) = decoded_zero.commands()[0].kind() else {
        panic!("expected SetCombine");
    };
    assert_eq!(zero.low(), word(prefix, SET_COMBINE, 0));
    assert_eq!(zero.high(), 0);

    let decoded_max = decode(vec![word(prefix, SET_COMBINE, 0), u32::MAX]).unwrap();
    let RawDpcCommandKind::SetCombine(max) = decoded_max.commands()[0].kind() else {
        panic!("expected SetCombine");
    };
    assert_eq!(max.low(), word(prefix, SET_COMBINE, 0));
    assert_eq!(max.high(), u32::MAX);
}

/// Proves the wire-fidelity property the task calls out explicitly:
/// `CombineParams::from_wire` receives `w0` completely unmasked, top
/// opcode byte included -- `low()` must report the command's actual
/// captured first wire word verbatim, not a decoder-"cleaned" value with
/// its top byte stripped. `w0 = 0xfc8f_ff1f` here is not built through
/// the `word()` helper (which would force the top byte to
/// `prefix | SET_COMBINE`); it is a standalone literal whose own top
/// byte (`0xfc`) already happens to mask to `SET_COMBINE` (`0xfc & 0x3f
/// == 0x3c == SET_COMBINE`), so it is simultaneously a wire-legal
/// `SetCombine` command word and an exact fixture for this assertion.
#[test]
fn set_combine_w0_is_passed_through_completely_unmasked() {
    let w0: u32 = 0xfc8f_ff1f;
    let w1: u32 = 0x88fc_f279;
    assert_eq!(
        w0 & 0x3f000000,
        0x3c00_0000,
        "fixture's top byte must mask to SET_COMBINE"
    );
    let decoded = decode(vec![w0, w1]).unwrap();
    let RawDpcCommandKind::SetCombine(params) = decoded.commands()[0].kind() else {
        panic!("expected SetCombine");
    };
    assert_eq!(
        params.low(),
        0xfc8f_ff1f,
        "w0 must reach CombineParams::low() byte-for-byte"
    );
    assert_eq!(
        params.high(),
        0x88fc_f279,
        "w1 must reach CombineParams::high() byte-for-byte"
    );

    // Independently hand-derived selector decode for this exact fixture
    // (bit positions verified against `combiner.rs`'s cited
    // `parseColorInputA/B/C/D`/`parseAlphaInputA/B/C/D` bit offsets, not
    // against this crate's own `decode_color`/`decode_alpha` output):
    //
    // low  = 0xfc8fff1f, high = 0x88fcf279
    // cycle 0 (second_cycle=false): colorA=(low>>20)&0xF=8, colorB=
    //   (high>>28)&0xF=8, colorC=(low>>15)&0x1F=31, colorD=(high>>15)&0x7=1,
    //   alphaA=(low>>12)&0x7=7, alphaB=(high>>12)&0x7=7,
    //   alphaC=(low>>9)&0x7=7, alphaD=(high>>9)&0x7=1
    // cycle 1 (second_cycle=true): colorA=(low>>5)&0xF=8, colorB=
    //   (high>>24)&0xF=8, colorC=low&0x1F=31, colorD=(high>>6)&0x7=1,
    //   alphaA=(high>>21)&0x7=7, alphaB=(high>>3)&0x7=7,
    //   alphaC=(high>>18)&0x7=7, alphaD=high&0x7=1
    //
    // index 8 collapses to Zero in both color-A (table has 0-7) and
    // color-B (table has 0-7); index 31 collapses to Zero in color-C
    // (table has 0-15); index 1 is Texel0 in the common/ABD tables;
    // index 7 collapses to Zero in alpha-ABD (table has 0-6) and in
    // alpha-C (table has 0-6, distinct mapping).
    use crate::{AlphaInput, AlphaInputSlot, ColorInput, ColorInputSlot};
    for second_cycle in [false, true] {
        assert_eq!(
            params.decode_color(ColorInputSlot::A, second_cycle),
            ColorInput::Zero
        );
        assert_eq!(
            params.decode_color(ColorInputSlot::B, second_cycle),
            ColorInput::Zero
        );
        assert_eq!(
            params.decode_color(ColorInputSlot::C, second_cycle),
            ColorInput::Zero
        );
        assert_eq!(
            params.decode_color(ColorInputSlot::D, second_cycle),
            ColorInput::Texel0
        );
        assert_eq!(
            params.decode_alpha(AlphaInputSlot::A, second_cycle),
            AlphaInput::Zero
        );
        assert_eq!(
            params.decode_alpha(AlphaInputSlot::B, second_cycle),
            AlphaInput::Zero
        );
        assert_eq!(
            params.decode_alpha(AlphaInputSlot::C, second_cycle),
            AlphaInput::Zero
        );
        assert_eq!(
            params.decode_alpha(AlphaInputSlot::D, second_cycle),
            AlphaInput::Texel0
        );
    }
}

#[test]
fn set_combine_state_delta_records_only_the_decoded_command() {
    let words = vec![word(0, SET_COMBINE, 0), 0xDEAD_BEEF];
    let decoded = decode(words).unwrap();
    assert_eq!(decoded.state_delta().combine().unwrap().high(), 0xDEAD_BEEF);
    assert!(decoded.state_delta().env_color().is_none());
    assert!(decoded.state_delta().prim_color().is_none());
}

#[test]
fn set_combine_sequential_overwrite_last_command_wins_in_one_packet() {
    let prefix = 0;
    let words = vec![
        word(prefix, SET_COMBINE, 0),
        0x1111_1111,
        word(prefix, SET_COMBINE, 0),
        0x2222_2222,
    ];
    let decoded = decode(words).unwrap();
    assert_eq!(decoded.commands().len(), 2);
    assert_eq!(
        decoded.staged_state().combine().high(),
        0x2222_2222,
        "last SetCombine in the packet must win"
    );
}

/// Retention across packet boundaries: a `SetCombine` decoded in packet
/// N must still be the active combine state read from `RdpState` in
/// packet N+1, with no intervening `SetCombine`, exactly matching
/// `fragment_register_decode_preserves_every_pre_existing_state_field`'s
/// cross-packet chaining shape for the other fragment registers.
#[test]
fn set_combine_is_retained_as_durable_state_across_a_packet_boundary_with_no_intervening_set_combine(
) {
    let prefix = 0;
    let seed_packet = packet(7, vec![word(prefix, SET_COMBINE, 0), 0xAABB_CCDD], &[]);
    let (mut queue, _, _) = fn64_render_ir::TicketAuthoritySet::try_new()
        .unwrap()
        .into_roles();
    let seed_submitted = queue.submit(DecodedTicket::new(seed_packet)).unwrap();
    let seed = decode_raw_dpc(seed_submitted, &RdpState::default()).unwrap();
    let expected_combine = seed.staged_state().combine();
    assert_eq!(expected_combine.high(), 0xAABB_CCDD);

    // Packet N+1 decodes an unrelated command (SetEnvColor) with no
    // SetCombine of its own.
    let next_packet = packet(8, vec![word(prefix, SET_ENV_COLOR, 0), 0x0102_0304], &[]);
    let next_submitted = queue.submit(DecodedTicket::new(next_packet)).unwrap();
    let decoded = decode_raw_dpc_after(next_submitted, seed.into_staged_state()).unwrap();
    let staged = decoded.staged_state();
    assert_eq!(
        staged.combine(),
        expected_combine,
        "SetCombine from packet N must still be the active combine state in packet N+1"
    );
    assert!(
        decoded.state_delta().combine().is_none(),
        "packet N+1's own delta must not record a SetCombine it never decoded"
    );
}

// -----------------------------------------------------------------
// Raw triangle -> declared per-row ColorFramebuffer writes
// -----------------------------------------------------------------

/// One-cycle `OtherMode` (cycle_type 0) and an RGBA16 colour image 8
/// pixels wide at address 0 -- the narrowest staging a flat raw
/// triangle needs to declare a write.
///
/// One cycle, not Fill: `plan_raw_triangle` refuses Fill cycle, where
/// the RDP consults no combiner at all.
/// `RdpState` with a host-configured colour-target height, which every
/// raw-triangle declaration test needs.
///
/// `plan_raw_triangle` bounds its per-scanline row walk by this height --
/// the same value `create_inner` gives `configured_target_extent` -- and
/// declares NOTHING when it is absent, rather than guessing one. So a
/// fixture using bare `RdpState::default()` measures the missing-height
/// refusal instead of the row walk.
///
/// Eight rows: taller than the three-row fixture triangle, so the height
/// bound is not what limits it and these tests keep measuring the edge
/// coefficients.
fn triangle_state() -> RdpState {
    let mut state = RdpState::default();
    state.set_color_target_height(8);
    state
}

fn flat_triangle_state_words(prefix: u8) -> Vec<u32> {
    vec![
        word(prefix, SET_OTHER_MODE, 0),
        0,
        // RGBA16: format 0 (RGBA) and size 2 (`PixelSize::Bits16`) in
        // bits 21:19; width 8 (the wire field is width-1); address 0.
        word(prefix, SET_COLOR_IMAGE, 2 << 19 | 7),
        0,
    ]
}

/// The eight wire words of one flat (opcode 0x08) left-major triangle
/// whose two edges are vertical at x = 2 and x = 6, spanning scanlines
/// 0..3.
///
/// Hand-derived footprint, from the wire fields and nothing else:
///   yh = 0, yl = 3<<2 = 12 (S11.2) -> yh_eighth 0, yl_eighth 24
///   min_y = ceil((0-7)/8) = 0, max_y = ceil((24-1)/8) = 3  -> rows 0,1,2
///   xh = 2<<16, dxhdy = 0 -> left edge parked at 2.0
///   xm = xl = 6<<16, slopes 0 -> right edge parked at 6.0
///   x0 = ceil((2*65536 - 7*65536/8)/65536) = ceil(1.125) = 2
///   x1 = ceil((6*65536 - 65536/8)/65536)   = ceil(5.875) = 6
/// So each row covers pixels 2..6 = 4 pixels = 8 bytes at RGBA16, and
/// row y starts at byte (y*8 + 2)*2 = 16y + 4: bytes 4, 20, 36.
fn flat_triangle_words(prefix: u8) -> Vec<u32> {
    crate::wire_words::EdgeWords {
        lft: true,
        yl: crate::wire_words::line(3),
        ym: crate::wire_words::line(3),
        yh: 0,
        xl: crate::wire_words::px(6),
        xh: crate::wire_words::px(2),
        xm: crate::wire_words::px(6),
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .words(prefix, 0x08)
    .to_vec()
}

#[test]
fn a_flat_raw_triangle_declares_one_exact_access_per_covered_row() {
    let mut words = flat_triangle_state_words(0);
    words.extend(flat_triangle_words(0));
    // The three hand-derived per-row ranges, in row order, preceded by
    // one 8x8 RGBA16 (128-byte) guest-RDRAM target seed read on a
    // brand-new ColorTargetKey. A collapsed single span would be (4, 44)
    // and this would fail.
    let submitted = submit(packet_with_seed(
        7,
        words,
        &[(4, 12), (20, 28), (36, 44)],
        Some((0, 128)),
    ));
    let decoded = decode_raw_dpc(submitted, &triangle_state()).unwrap();
    assert_eq!(
        decoded.resource_plan().accesses(),
        decoded.submitted().packet().journal().accesses(),
        "the declared run must equal the journal's, access for access"
    );
    // The command is still decoded as a triangle, not swallowed.
    assert!(matches!(
        decoded.commands().last().map(|command| command.kind()),
        Some(RawDpcCommandKind::RawTriangle(_))
    ));
}

#[test]
fn a_flat_raw_triangles_declared_rows_bind_back_as_its_own_span() {
    let mut words = flat_triangle_state_words(0);
    words.extend(flat_triangle_words(0));
    let submitted = submit(packet_with_seed(
        7,
        words,
        &[(4, 12), (20, 28), (36, 44)],
        Some((0, 128)),
    ));
    let decoded = decode_raw_dpc(submitted, &triangle_state()).unwrap();
    // The triangle is command index 2 (two state commands precede it).
    let accesses = decoded
        .resource_plan()
        .bind_raw_triangle(2)
        .expect("the triangle's own span binds");
    assert_eq!(accesses.len(), 3, "one access per covered scanline");
    for access in accesses {
        assert_eq!(access.mode(), AccessMode::Write);
        assert_eq!(access.purpose(), AccessPurpose::RenderTarget);
    }
}

#[test]
fn bind_raw_triangle_rejects_a_recorded_zero_count_span_while_texrect_admits_it() {
    let mut words = flat_triangle_state_words(0);
    // Scissor [0, 4) x [0, 4) pixels; texrect sits at [16, 64) x [0, 48), fully clipped away.
    words.extend(set_scissor_words(0, 0, 0, 0, 16, 16));
    words.extend(texrect_words(0, TEXRECT, 0));
    let submitted = submit(packet(7, words, &[]));
    let decoded = decode_raw_dpc(submitted, &triangle_state()).unwrap();

    // Command index 3 is the clipped-away TextureRectangle, which recorded a zero-count span.
    let plan = decoded.resource_plan();
    assert_eq!(
        plan.bind_span_footprint(3),
        Ok(Some(crate::PrimitiveClip::Empty))
    );
    assert_eq!(
        plan.bind_raw_triangle(3),
        Err(FillAccessSpanError::UnexpectedZeroCountSpan { command_index: 3 }),
        "raw-triangle span binding must stay strict against recorded zero-count spans"
    );
    // Unplanned command indices still return Ok(&[]) (absent span, not zero-count span).
    assert_eq!(plan.bind_raw_triangle(0), Ok(&[][..]));
}

/// One triangle of `opcode`, with the right number of zeroed
/// coefficient words for its own flag bits, decoded through the real
/// planner -- returning how many accesses the plan declared.
///
/// A plan with no triangle declares exactly ONE access (the state
/// commands' own), so "declared nothing" is `1` and "declared its rows"
/// is more.
fn declared_access_count_for_opcode(opcode: u8) -> usize {
    let mut words = flat_triangle_state_words(0);
    let mut triangle = flat_triangle_words(0);
    triangle[0] = word(0, opcode, 1 << 23 | 12);
    let extra_words = 8 * u32::from(opcode & 0x4 != 0)
        + 8 * u32::from(opcode & 0x2 != 0)
        + 2 * u32::from(opcode & 0x1 != 0);
    triangle.extend(core::iter::repeat_n(0u32, (extra_words * 2) as usize));
    words.extend(triangle);
    // The journal the packet is submitted with must be the one the
    // decoder produces, or `decode_raw_dpc` refuses with
    // `JournalMismatch` before this helper can count anything. The three
    // ranges are `flat_triangle_words`' own footprint, hand-derived the
    // same way `a_flat_raw_triangle_declares_one_exact_access_per_
    // covered_row` derives them -- and they are shared by every opcode
    // here BECAUSE the footprint is a function of the edges alone, which
    // is the very claim this helper's callers assert.
    //
    let expected: &[(u32, u32)] = &[(4, 12), (20, 28), (36, 44)];
    let submitted = submit(packet_with_seed(7, words, expected, Some((0, 128))));
    let decoded = decode_raw_dpc(submitted, &triangle_state()).unwrap();
    decoded.resource_plan().accesses().len()
}

#[test]
fn a_depth_bearing_triangle_declares_per_row_writes() {
    // All four depth-bearing opcodes (0x09, 0x0b, 0x0d, 0x0f) now declare
    // their exact per-row color writes (1 command decode + 1 target seed
    // + 3 covered rows = 5), matching the depth-free opcodes once the CPU
    // rasterizer gained per-pixel Z-plane interpolation and durable
    // SetZImage depth-buffer state.
    for opcode in [0x09u8, 0x0b, 0x0d, 0x0f] {
        assert_eq!(
            declared_access_count_for_opcode(opcode),
            5,
            "opcode {opcode:#04x} must declare 1 decode + 1 target seed + 3 covered-row writes"
        );
    }
}

/// **The texture rung's decoder half.** Every depth-free opcode --
/// including 0x0a and 0x0e, the textured ones -- now declares its own
/// per-row run.
///
/// This is the change WM2000's geometry needs: all 1,314,648 raw
/// triangles measured on the real ROM are opcode 0x0e, and this
/// predicate previously refused every one of them, so the ROM's entire
/// 3D scene declared nothing and drew nothing.
///
/// Asserted as an EQUALITY against the flat opcode's own count, not as
/// "more than one": the footprint is a function of the edge
/// coefficients alone, and every opcode here carries identical edges, so
/// a textured triangle declaring a DIFFERENT number of rows than a flat
/// one would mean the coefficient-block length changed the geometry.
#[test]
fn every_depth_free_opcode_including_the_textured_ones_declares_its_rows() {
    let flat = declared_access_count_for_opcode(0x08);
    assert!(
        flat > 1,
        "the flat opcode must declare rows for this comparison to mean anything"
    );
    for opcode in [0x0au8, 0x0c, 0x0e] {
        assert_eq!(
            declared_access_count_for_opcode(opcode),
            flat,
            "opcode {opcode:#04x} is depth-free and must declare the same per-row run \
             the identically-edged flat triangle does"
        );
    }
}

#[test]
fn a_shaded_triangle_declares_the_same_per_row_run_a_flat_one_does() {
    // Opcode 0x0c is flat's shaded sibling: identical edge coefficients
    // plus eight shade words. The footprint is a function of the EDGE
    // coefficients alone, so the declared run must be byte-identical to
    // `a_flat_raw_triangle_declares_one_exact_access_per_covered_row`'s.
    //
    // This is what the executor's shade interpolation bought: 100% of
    // the 826,056 raw triangles WM2000 issues are shaded (and textured),
    // so a decoder that refuses shaded declares nothing for the entire
    // ROM.
    let mut words = flat_triangle_state_words(0);
    let mut triangle = flat_triangle_words(0);
    triangle[0] = word(0, 0x0c, 1 << 23 | 12);
    // Eight shade coefficient words = sixteen u32 halves.
    triangle.extend(core::iter::repeat_n(0u32, 16));
    words.extend(triangle);
    let submitted = submit(packet_with_seed(
        7,
        words,
        &[(4, 12), (20, 28), (36, 44)],
        Some((0, 128)),
    ));
    let decoded = decode_raw_dpc(submitted, &triangle_state()).unwrap();
    assert_eq!(
        decoded.resource_plan().accesses(),
        decoded.submitted().packet().journal().accesses()
    );
}

#[test]
fn a_flat_triangle_in_fill_cycle_or_without_a_colour_image_declares_no_write() {
    // Fill cycle: the RDP consults no combiner, a path this executor
    // does not implement for triangles.
    let mut words = vec![word(0, SET_OTHER_MODE, 3 << 20), 0];
    words.extend([word(0, SET_COLOR_IMAGE, 2 << 19 | 7), 0]);
    words.extend(flat_triangle_words(0));
    let submitted = submit(packet(7, words, &[]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
    assert_eq!(decoded.resource_plan().accesses().len(), 1);

    // No staged colour image at all: nothing to write into.
    let mut words = vec![word(0, SET_OTHER_MODE, 0), 0];
    words.extend(flat_triangle_words(0));
    let submitted = submit(packet(7, words, &[]));
    let decoded = decode_raw_dpc(submitted, &RdpState::default()).unwrap();
    assert_eq!(decoded.resource_plan().accesses().len(), 1);
}


#[test]
fn fill_rectangle_clips_x_to_scissor_and_image_width_and_preserves_full_320x240_cover() {
    // 1. `gDPFillRectangle(0, 0, 320, 240)` on a 320x240 RGBA16 target clips
    //    `320 -> 319` and `240 -> 239`, counts as a full cover (`covers_target == true`),
    //    declares 0 seed reads, and collapses to 1 contiguous 153,600-byte write.
    {
        const BIG_LAYOUT: u32 = 0x4_0000;
        const CMD_BASE: u32 = 0x3_0000;
        const FULL_BYTES: u32 = 320 * 240 * 2;
        let layout = PhysicalMemoryLayout::try_new(BIG_LAYOUT).unwrap();
        let words = vec![
            word(0, SET_OTHER_MODE, 3 << 20),
            0,
            word(0, SET_COLOR_IMAGE, (2 << 19) | 319),
            0,
            word(0, SET_FILL_COLOR, 0),
            0x0001_0001,
            word(0, FILL_RECTANGLE, ((320 << 2) << 12) | (240 << 2)),
            0,
        ];
        let cmd_bytes = (words.len() * 4) as u32;
        let cmd_range = layout.range(CMD_BASE, CMD_BASE + cmd_bytes).unwrap();
        let stream = RawCommandStream::Dram(
            DramCommandStream::try_new(vec![DramCommandChunk::try_new(
                cmd_range,
                words,
                TemporalBoundary::new(1, DpInterruptState::Clear),
                Vec::new(),
            )
            .unwrap()])
            .unwrap(),
        );
        let accesses = vec![
            ResourceAccess::try_new(
                OperationId::new(0),
                AccessMode::Read,
                AccessPurpose::CommandDecode,
                ResourceRegion::Rdram {
                    resource: RdramResource::RawCommands,
                    range: cmd_range,
                },
            )
            .unwrap(),
            effect_access(layout, 1, 0, FULL_BYTES),
        ];
        let journal = ResourceJournal::try_new(
            ResourceJournalLimits::try_new(8, BIG_LAYOUT).unwrap(),
            accesses,
        )
        .unwrap();
        let preflight = WorkloadPacketPreflight::try_new(
            layout,
            WorkloadAdmission::RawDpc {
                transaction_sequence: 7,
            },
            vec![stream],
            journal,
        )
        .unwrap();
        assert!(
            preflight.guest_read_plan().reads().is_empty(),
            "full-cover 320x240 clipped fill must declare zero guest-RDRAM seed reads"
        );
        let submitted = submit(
            preflight
                .finalize(DeferredGuestReadCapture::new(Vec::new()))
                .unwrap(),
        );
        let mut state = RdpState::default();
        state.set_color_target_height(240);
        let decoded = decode_raw_dpc(submitted, &state).unwrap();
        assert_eq!(decoded.resource_plan().bind_fill_seed(3), Ok(None));
        let writes = decoded.resource_plan().bind_fill_rectangle(3).unwrap();
        assert_eq!(
            writes.1.len(),
            1,
            "full-width 320x240 fill collapses to one contiguous write"
        );
    }

    // 2. Partial right-edge overhang (`x0 = 2, x1 = 12` on 8x4 RGBA16) clips X to `2..=7`
    //    (12 bytes/row) and declares 1 seed read + 4 row writes.
    {
        let mut state = RdpState::default();
        state.set_color_target_height(4);
        let words = vec![
            word(0, SET_OTHER_MODE, 3 << 20),
            0,
            word(0, SET_COLOR_IMAGE, (2 << 19) | 7),
            0,
            word(0, SET_FILL_COLOR, 0),
            0xf801_f801,
            word(0, FILL_RECTANGLE, ((12 << 2) << 12) | (3 << 2)),
            (2 << 2) << 12,
        ];
        let submitted = submit(packet_with_seed(
            7,
            words,
            &[(4, 16), (20, 32), (36, 48), (52, 64)],
            Some((0, 64)),
        ));
        let decoded = decode_raw_dpc(submitted, &state).unwrap();
        assert_eq!(decoded.resource_plan().bind_fill_seed(3), Ok(Some(1)));
        assert_eq!(
            decoded
                .resource_plan()
                .bind_fill_rectangle(3)
                .unwrap()
                .1
                .len(),
            4
        );
    }

    // 3. Scissor-clipped overhang (`x0 = 0, x1 = 20` on 8x4 RGBA16 with scissor `[0, 5) x [0, 4)`)
    //    clips X to `0..=4` (10 bytes/row) rather than rejecting `x1 >= image.width()`.
    {
        let mut state = RdpState::default();
        state.set_color_target_height(4);
        let mut words = vec![
            word(0, SET_OTHER_MODE, 3 << 20),
            0,
            word(0, SET_COLOR_IMAGE, (2 << 19) | 7),
            0,
            word(0, SET_FILL_COLOR, 0),
            0x07c1_07c1,
        ];
        words.extend(set_scissor_words(0, 0, 0, 0, 20, 16));
        words.extend([word(0, FILL_RECTANGLE, ((20 << 2) << 12) | (3 << 2)), 0]);
        let submitted = submit(packet_with_seed(
            7,
            words,
            &[(0, 10), (16, 26), (32, 42), (48, 58)],
            Some((0, 64)),
        ));
        let decoded = decode_raw_dpc(submitted, &state).unwrap();
        assert_eq!(decoded.resource_plan().bind_fill_seed(4), Ok(Some(1)));
        assert_eq!(
            decoded
                .resource_plan()
                .bind_fill_rectangle(4)
                .unwrap()
                .1
                .len(),
            4
        );
    }

    // 4. Completely off-right `FillRectangle` (`x0 = 8, x1 = 12` on 8x4 RGBA16) clips to 0 pixels
    //    with 0 seed reads and 0 write accesses.
    {
        let mut state = RdpState::default();
        state.set_color_target_height(4);
        let words = vec![
            word(0, SET_OTHER_MODE, 3 << 20),
            0,
            word(0, SET_COLOR_IMAGE, (2 << 19) | 7),
            0,
            word(0, SET_FILL_COLOR, 0),
            0x003f_003f,
            word(0, FILL_RECTANGLE, ((12 << 2) << 12) | (3 << 2)),
            (8 << 2) << 12,
        ];
        let submitted = submit(packet(7, words, &[]));
        let decoded = decode_raw_dpc(submitted, &state).unwrap();
        assert_eq!(decoded.resource_plan().accesses().len(), 1);
        assert_eq!(
            decoded.resource_plan().bind_fill_rectangle(3),
            Err(FillAccessSpanError::FillNotDeclared { command_index: 3 })
        );
    }
}

#[test]
fn intensity_clear_syncs_the_tail_of_a_larger_resident_alias() {
    let mut state = RdpState::default();
    state.set_color_target_height(8);
    let layout = PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
    let wide = crate::ColorTargetKey::try_new(
        layout.address(0x2000).unwrap(),
        crate::ColorTargetExtent::try_new(8, 8).unwrap(),
        crate::ColorTargetFormat::Rgba16,
    )
    .unwrap();
    state.set_known_resident_targets(vec![wide]);
    let words = vec![
        word(0, SET_OTHER_MODE, 3 << 20),
        0,
        word(0, SET_COLOR_IMAGE, (4 << 21) | (1 << 19) | 7),
        0x2000,
        word(0, SET_FILL_COLOR, 0),
        0,
        word(0, FILL_RECTANGLE, (28 << 12) | 28),
        0,
    ];
    let decoded = decode_raw_dpc_for_planning(submit(packet(7, words, &[])), &state).unwrap();
    assert!(decoded.resource_plan().accesses().iter().any(|a| a.mode() == AccessMode::Read &&
        matches!(a.region(), ResourceRegion::Rdram {range, ..} if crate::targets::physical_ranges_overlap(range, wide.range()))));
}

/// #374/#301: a fill-cycle fill that covers every row of a key cut short by
/// the end of RDRAM covers the target, so it plans no seed read; one that
/// leaves a resident row unpainted still seeds the whole key.
#[test]
fn fill_covering_every_resident_key_row_plans_no_seed() {
    let mut state = RdpState::default();
    state.set_color_target_height(8);
    let seed_reads = |last_row: u32| {
        let words = vec![
            word(0, SET_OTHER_MODE, 3 << 20),
            0,
            word(0, SET_COLOR_IMAGE, (2 << 19) | 7),
            LAYOUT_BYTES - 0x40,
            word(0, SET_FILL_COLOR, 0),
            0,
            word(0, FILL_RECTANGLE, ((7 << 2) << 12) | (last_row << 2)),
            0,
        ];
        decode_raw_dpc_for_planning(submit(packet(7, words, &[])), &state)
            .unwrap_or_else(|error| panic!("rows 0..={last_row} must plan: {error}"))
            .resource_plan()
            .accesses()
            .iter()
            .filter(|access| {
                access.mode() == AccessMode::Read
                    && access.purpose() == AccessPurpose::TmemLoadSource
            })
            .count()
    };
    assert_eq!(seed_reads(3), 0, "all four resident rows painted");
    assert_eq!(seed_reads(2), 1, "row 3 left unpainted");
}

#[test]
fn depth_tested_triangle_requires_only_its_covered_rows_backed() {
    let mut state = RdpState::default();
    state.set_color_target_height(8);
    let triangle = crate::wire_words::EdgeWords {
        lft: true,
        yl: crate::wire_words::line(2),
        ym: crate::wire_words::line(2),
        yh: crate::wire_words::line(0),
        xl: crate::wire_words::px(4),
        xh: crate::wire_words::px(0),
        xm: crate::wire_words::px(4),
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .words(0, 0x08)
    .to_vec();
    // Z_CMP is OtherMode lo bit 4, Z_UPD bit 5.
    let plan_with_z = |fb: u32, z: u32, mode: u32| {
        let mut words = vec![word(0, SET_OTHER_MODE, 0), mode];
        words.extend([word(0, SET_Z_IMAGE, 0), z]);
        words.extend([word(0, SET_COLOR_IMAGE, (2 << 19) | 7), fb]);
        words.extend(triangle.clone());
        decode_raw_dpc_for_planning(submit(packet(7, words, &[])), &state)
    };
    let plan = |fb: u32| plan_with_z(fb, 0x2000, 1 << 4);
    // The triangle covers rows 0 and 1 of an eight-row view, 16 bytes of Z a
    // row. Only those two rows must be whole inside RDRAM (#380).
    let cut_row = "raw depth-tested triangle covers a Z image row past the last row resident in RDRAM";
    for mode in [1 << 4, 1 << 5, (1 << 4) | (1 << 5)] {
        for (z, fits) in [(0x40, true), (0x20, true), (0x1e, false), (0x10, false), (0x8, false)] {
            let result = plan_with_z(0x1000, LAYOUT_BYTES - z, mode);
            match &result {
                Ok(_) => assert!(fits, "Z {z:#x} below the end planned"),
                Err(RawDpcDecodeError::InvalidCommand { reason, .. }) => {
                    assert!(!fits && *reason == cut_row, "Z {z:#x}: {reason}")
                }
                Err(error) => panic!("Z {z:#x}: {error}"),
            }
        }
    }
    plan(LAYOUT_BYTES - 0x40).expect("the first two rows fit the four-row colour key");
    plan(0x1000).expect("the same triangle fits a full-height colour key");
}

/// #374: a colour image staged under a larger capture and inherited by a
/// triangle in a smaller one keys rows the smaller capture does not hold.
/// The row ranges are checked against the current capture and refused by
/// name, never assumed.
#[test]
fn triangle_inheriting_an_image_from_a_larger_capture_is_refused_not_panicked() {
    let big = LAYOUT_BYTES * 2;
    let staged = {
        let words = vec![
            word(0, SET_COLOR_IMAGE, (2 << 19) | 7),
            LAYOUT_BYTES + 0x1000,
        ];
        let submitted = submit(packet_with_tmem_sources_in_layout(big, 7, words, &[]));
        decode_raw_dpc(submitted, &RdpState::default())
            .expect("the image fits the larger capture")
            .staged_state()
            .color_image()
            .expect("staged")
    };
    let mut state = RdpState::default();
    state.set_color_target_height(8);
    let mut delta = RdpStateDelta::default();
    delta.set_color_image(staged);
    state.apply(&delta);
    let words = crate::wire_words::EdgeWords {
        lft: true,
        yl: crate::wire_words::line(2),
        ym: crate::wire_words::line(2),
        yh: crate::wire_words::line(0),
        xl: crate::wire_words::px(4),
        xh: crate::wire_words::px(0),
        xm: crate::wire_words::px(4),
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .words(0, 0x08)
    .to_vec();
    let result = decode_raw_dpc_for_planning(submit(packet(8, words, &[])), &state);
    assert!(
        matches!(result, Err(RawDpcDecodeError::InvalidCommand { .. })),
        "must refuse by name, got {:?}",
        result.as_ref().err()
    );
}

/// The resource-plan cap is a host bound, not an RDP one: the RDP draws any
/// number of triangles per DP buffer. A packet whose triangles cover more
/// than 16_384 rows in total (the old cap; a retail frame needed about 28k)
/// plans one write per covered row.
#[test]
fn triangles_covering_more_than_sixteen_thousand_rows_plan_every_row() {
    const WIDTH: u32 = 64;
    const HEIGHT: i16 = 256;
    const TRIANGLES: usize = 65;
    let fb = 0x1_0000;
    let mut state = RdpState::default();
    state.set_color_target_height(HEIGHT as u32);
    let triangle = crate::wire_words::EdgeWords {
        lft: true,
        yl: crate::wire_words::line(HEIGHT),
        ym: crate::wire_words::line(HEIGHT),
        yh: crate::wire_words::line(0),
        xl: crate::wire_words::px(4),
        xh: crate::wire_words::px(0),
        xm: crate::wire_words::px(4),
        ..crate::wire_words::EdgeWords::zeroed()
    }
    .words(0, 0x08);
    let mut words = vec![word(0, SET_COLOR_IMAGE, (2 << 19) | (WIDTH - 1)), fb];
    for _ in 0..TRIANGLES {
        words.extend(triangle);
    }
    let decoded = decode_raw_dpc_for_planning(
        submit(packet_in_layout_planned_from(&state, 0x8_0000, 7, words, &[])),
        &state,
    )
    .unwrap_or_else(|error| panic!("every row of every triangle must plan: {error}"));
    let row_writes = decoded
        .resource_plan()
        .accesses()
        .iter()
        .filter(|access| access.mode().writes())
        .count();
    assert_eq!(row_writes, TRIANGLES * HEIGHT as usize);
    assert!(row_writes > 16_384);
}

/// #374: an inherited colour image is keyed against the RDRAM of the packet
/// that draws, not the capture that staged it. Staged 0x40 bytes below the end
/// of a smaller capture (four resident rows there), the same image has eight
/// resident rows in a larger one, so a full-width fill over all eight rows
/// plans as one span.
#[test]
fn inherited_color_image_is_keyed_against_the_drawing_packets_rdram() {
    const FILL: u32 = 3 << 20;
    const ROW_BYTES: u32 = 16;
    let big = LAYOUT_BYTES * 2;
    let fb = LAYOUT_BYTES - 0x40;
    let staged = {
        let words = vec![word(0, SET_COLOR_IMAGE, (2 << 19) | 7), fb];
        decode_raw_dpc(submit(packet(7, words, &[])), &RdpState::default())
            .expect("the image's first rows fit the smaller capture")
            .staged_state()
            .color_image()
            .expect("staged")
    };
    let mut state = RdpState::default();
    state.set_color_target_height(8);
    let mut delta = RdpStateDelta::default();
    delta.set_color_image(staged);
    state.apply(&delta);
    let words = vec![
        word(0, SET_OTHER_MODE, FILL),
        0,
        word(0, SET_FILL_COLOR, 0),
        0,
        word(0, FILL_RECTANGLE, ((7 << 2) << 12) | (7 << 2)),
        0,
    ];
    let decoded = decode_raw_dpc_for_planning(
        submit(packet_in_layout_planned_from(&state, big, 8, words, &[])),
        &state,
    )
    .unwrap_or_else(|error| panic!("all eight rows are resident in this packet: {error}"));
    let writes = decoded
        .resource_plan()
        .accesses()
        .iter()
        .filter(|access| access.mode() == AccessMode::Write)
        .map(|access| match access.region() {
            ResourceRegion::Rdram { range, .. } => {
                assert_eq!(range.start().layout().bytes(), big, "keyed in the drawing packet's RDRAM");
                range.start().get()..range.end()
            }
            region => panic!("unexpected region {region:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(writes, vec![fb..fb + 8 * ROW_BYTES], "one full-width span over all eight rows");
}

/// A draw raises its image's rows to the rows it writes: its own lower edge,
/// clipped by the scissor and by the image's last row in installed RDRAM. An
/// 8-pixel RGBA16 image 0x40 bytes below the end holds four rows, so a fill
/// to row 999 under a 1024-row ("unbounded") scissor keys four rows; with
/// room, a fill to row 11 keys 12; and a tall scissor over a short fill keys
/// nothing past the configured height.
#[test]
fn a_draw_raises_its_image_only_to_the_rows_it_writes() {
    let mut state = RdpState::default();
    state.set_color_target_height(2);
    let rows_after = |fb: u32, lower_right_y: u32, last_row: u32| {
        let words = vec![
            word(0, SET_OTHER_MODE, 3 << 20),
            0,
            word(0, SET_COLOR_IMAGE, (2 << 19) | 7),
            fb,
            word(0, SET_SCISSOR, 0),
            (8 << 2 << 12) | lower_right_y,
            word(0, SET_FILL_COLOR, 0),
            0,
            word(0, FILL_RECTANGLE, ((3 << 2) << 12) | (last_row << 2)),
            0,
        ];
        let decoded = decode_raw_dpc_for_planning(submit(packet(1, words, &[])), &state)
            .unwrap_or_else(|error| panic!("the fill plans: {error}"));
        let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(LAYOUT_BYTES).unwrap();
        let image = ColorImage::from_wire(ImageFormat::Rgba, PixelSize::Bits16, 8, layout.address(fb).unwrap());
        decoded.color_target_rows(image)
    };
    assert_eq!(rows_after(LAYOUT_BYTES - 0x40, 4092, 999), Some(4));
    assert_eq!(rows_after(0x1000, 12 << 2, 11), Some(12));
    assert_eq!(rows_after(0x1000, 4092, 1), Some(2));
    assert_eq!(rows_after(0x1000, 2 << 2, 11), Some(2));
}

/// #374: an 8-pixel RGBA16 image 0x40 bytes below the end of RDRAM has four
/// resident rows against a configured height of eight. The key stops at the
/// last resident row, so a draw inside those rows writes exactly its own rows
/// and seeds exactly the key, a scissor-visible draw reaching row 4 or later
/// is refused by name for each primitive kind, and triangle rows the scissor
/// removes are not refused.
#[test]
fn overhanging_color_target_admits_resident_rows_and_refuses_rows_past_rdram() {
    const ROW_BYTES: u32 = 16;
    const COPY: u32 = 2 << 20;
    const FILL: u32 = 3 << 20;
    let fb = LAYOUT_BYTES - 0x40;
    let mut state = RdpState::default();
    state.set_color_target_height(8);
    let plan = |id: u64, mode: u32, fb: u32, prelude: Vec<u32>, draw: Vec<u32>| {
        let mut words = vec![word(0, SET_OTHER_MODE, mode), 0];
        words.extend(prelude);
        words.extend([word(0, SET_COLOR_IMAGE, (2 << 19) | 7), fb]);
        words.extend(draw);
        decode_raw_dpc_for_planning(submit(packet(id, words, &[])), &state)
    };
    let accesses = |decoded: &PlanningDecodedRawDpc, mode: AccessMode| {
        decoded
            .resource_plan()
            .accesses()
            .iter()
            .filter(|access| access.mode() == mode)
            .map(|access| match access.region() {
                ResourceRegion::Rdram { range, .. } => range.start().get()..range.end(),
                region => panic!("unexpected region {region:?}"),
            })
            .collect::<Vec<_>>()
    };
    let triangle = |first: i16, end: i16| {
        crate::wire_words::EdgeWords {
            lft: true,
            yl: crate::wire_words::line(end),
            ym: crate::wire_words::line(end),
            yh: crate::wire_words::line(first),
            xl: crate::wire_words::px(4),
            xh: crate::wire_words::px(0),
            xm: crate::wire_words::px(4),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, 0x08)
        .to_vec()
    };
    // Copy-mode TextureRectangle (0x24) and FillRectangle over columns 0..=3
    // and rows first..=last, both corners inclusive in these cycle types.
    let texrect = |first: u32, last: u32| {
        vec![
            word(0, 0x24, ((3 << 2) << 12) | (last << 2)),
            first << 2,
            0,
            0,
        ]
    };
    let fill = |first: u32, last: u32| {
        vec![
            word(0, SET_FILL_COLOR, 0),
            0,
            word(0, FILL_RECTANGLE, ((3 << 2) << 12) | (last << 2)),
            first << 2,
        ]
    };
    let rows_0_and_1 = vec![fb..fb + 8, fb + ROW_BYTES..fb + ROW_BYTES + 8];
    for (name, mode, draw) in [
        ("triangle", 0, triangle(0, 2)),
        ("texrect", COPY, texrect(0, 1)),
        ("fill", FILL, fill(0, 1)),
    ] {
        let decoded = plan(7, mode, fb, Vec::new(), draw)
            .unwrap_or_else(|error| panic!("{name} inside the resident rows must plan: {error}"));
        assert_eq!(
            accesses(&decoded, AccessMode::Write),
            rows_0_and_1,
            "{name} writes exactly rows 0 and 1, columns 0..=3"
        );
        let seeds = accesses(&decoded, AccessMode::Read)
            .into_iter()
            .filter(|range| range.start == fb)
            .collect::<Vec<_>>();
        assert_eq!(seeds, vec![fb..LAYOUT_BYTES], "{name} seeds the four-row key");
    }

    let triangle_reason = "raw triangle covers a row past the last row resident in RDRAM";
    let rectangle_reason = "destination rectangle covers a row past the last row resident in RDRAM";
    // 0x48 below the end leaves four whole rows and four pixels of row 4:
    // touching only those resident pixels is still a row past the key.
    for (name, mode, image, draw, expected) in [
        ("triangle", 0, fb, triangle(0, 6), triangle_reason),
        ("texrect", COPY, fb, texrect(0, 5), rectangle_reason),
        ("fill", FILL, fb, fill(0, 5), rectangle_reason),
        ("partial-row triangle", 0, LAYOUT_BYTES - 0x48, triangle(4, 5), triangle_reason),
        ("partial-row texrect", COPY, LAYOUT_BYTES - 0x48, texrect(4, 4), rectangle_reason),
        ("partial-row fill", FILL, LAYOUT_BYTES - 0x48, fill(4, 4), rectangle_reason),
    ] {
        let result = plan(8, mode, image, Vec::new(), draw);
        assert!(
            matches!(result, Err(RawDpcDecodeError::InvalidCommand { reason, .. }) if reason == expected),
            "{name} past the resident rows must refuse with {expected:?}, got {:?}",
            result.as_ref().err()
        );
    }

    // Scissor rows 0..4: the rows past the key are scissored away, so the
    // triangle writes rows 0..=3 only, and one wholly below it writes none.
    let scissor = || set_scissor_words(0, 0, 0, 0, 8 << 2, 4 << 2);
    let decoded = plan(9, 0, fb, scissor(), triangle(0, 6))
        .unwrap_or_else(|error| panic!("scissored triangle must plan: {error}"));
    let writes = accesses(&decoded, AccessMode::Write);
    assert_eq!(writes.len(), 4, "rows 0..=3 declared: {writes:?}");
    assert!(writes.iter().all(|range| range.end <= LAYOUT_BYTES));
    let decoded = plan(10, 0, fb, scissor(), triangle(4, 6))
        .unwrap_or_else(|error| panic!("fully scissored triangle must plan: {error}"));
    assert!(accesses(&decoded, AccessMode::Write).is_empty());

    // #391: A horizontal clip also applies to the rows inside a short key.
    for image in [fb, 0x2000] {
        let clip = |mode, left, bottom| {
            let rect = set_scissor_words(0, mode, left, 0, 8 << 2, bottom);
            plan(14, 0, image, rect, triangle(0, 6)).unwrap()
        };
        let outside = clip(0, 4 << 2, 8 << 2);
        assert!(accesses(&outside, AccessMode::Write).is_empty());
        assert!(!outside.resource_plan().accesses().iter().any(|access| matches!(
            access.region(),
            ResourceRegion::Rdram { resource: RdramResource::ColorFramebuffer, .. }
        )));
        let partial = clip(3, 2 << 2, 4 << 2);
        assert_eq!(
            accesses(&partial, AccessMode::Write),
            [image + 20..image + 24, image + 52..image + 56],
        );
    }

    // Both rectangle paths trim disabled rows before checking backing.
    for (name, mode, draw) in [("texrect", COPY, texrect as fn(u32, u32) -> Vec<u32>), ("fill", FILL, fill)] {
        let odd = set_scissor_words(0, 3, 0, 0, 32, 32);
        let decoded = plan(15, mode, fb, odd.clone(), draw(0, 4)).unwrap();
        assert_eq!(accesses(&decoded, AccessMode::Write), [fb + 16..fb + 24, fb + 48..fb + 56], "{name}");
        let empty = plan(16, mode, fb, odd, draw(4, 4)).unwrap();
        assert!(empty.resource_plan().accesses().iter().all(
            |a| a.purpose() == AccessPurpose::CommandDecode
        ), "{name}");
        let fractional = plan(17, mode, fb, set_scissor_words(0, 0, 1, 1, 13, 16), draw(0, 1)).unwrap();
        assert_eq!(accesses(&fractional, AccessMode::Write), [fb..fb + 6, fb + 16..fb + 22], "{name}");
    }

    let mut full = fill(0, 3);
    full[2] = word(0, FILL_RECTANGLE, (28 << 12) | 12);
    let even = plan(18, FILL, fb, set_scissor_words(0, 2, 0, 0, 32, 16), full).unwrap();
    let seeds: Vec<_> = even.resource_plan().accesses().iter()
        .filter(|a| a.purpose() == AccessPurpose::TmemLoadSource)
        .map(|a| a.region())
        .collect();
    assert!(matches!(seeds.as_slice(), [ResourceRegion::Rdram {
        resource: RdramResource::ColorFramebuffer, range
    }] if range.start().get() == fb && range.len() == 64));
    assert_eq!(accesses(&even, AccessMode::Write), [fb..fb + 16, fb + 32..fb + 48]);

    // The row test is the reference's, per sample row and field parity. Row 4
    // of the image 0x48 below the end holds four resident pixels.
    let partial = LAYOUT_BYTES - 0x48;
    // Scissor top at 4.25 still admits row 4's samples at 4.375 and later.
    let result = plan(11, 0, partial, set_scissor_words(0, 0, 0, 17, 8 << 2, 8 << 2), triangle(4, 5));
    assert!(
        matches!(result, Err(RawDpcDecodeError::InvalidCommand { reason, .. }) if reason == triangle_reason),
        "fractional scissor top must still refuse row 4, got {:?}",
        result.as_ref().err()
    );
    // Odd-field scissor (mode 0b11) drops even row 4; an empty X range
    // [2, 2) or a reversed one admits no pixel. None of these refuse.
    for (name, scissor) in [
        ("odd field", set_scissor_words(0, 0b11, 0, 0, 8 << 2, 8 << 2)),
        ("empty columns", set_scissor_words(0, 0, 2 << 2, 0, 2 << 2, 8 << 2)),
        ("reversed columns", set_scissor_words(0, 0, 6 << 2, 0, 2 << 2, 8 << 2)),
    ] {
        let decoded = plan(12, 0, partial, scissor, triangle(4, 5))
            .unwrap_or_else(|error| panic!("{name}: row 4 is not admitted, must plan: {error}"));
        assert!(accesses(&decoded, AccessMode::Write).is_empty(), "{name}");
    }
    // Columns [5, 8) miss the triangle's [0, 4) span on row 4.
    let decoded = plan(13, 0, partial, set_scissor_words(0, 0, 5 << 2, 0, 8 << 2, 8 << 2), triangle(4, 5))
        .unwrap_or_else(|error| panic!("horizontally scissored row must plan: {error}"));
    assert!(accesses(&decoded, AccessMode::Write).is_empty());
}

#[test]
fn register_coverage_detached_targets_survive_packet_boundaries() {
    let first = decode(vec![
        0xff10_0001,
        0x100,
        0xfe00_0000,
        0x200,
        0xff88_1c07,
        0x0080_0000,
        0xfe00_0000,
        0x0080_0000,
    ])
    .unwrap();
    let (state, ..) = first.into_staged_state().into_parts();
    assert_eq!(state.color_image().unwrap().address().get(), 0x0080_0000);
    assert_eq!(state.z_image().unwrap().address().get(), 0x0080_0000);
    let mut words = fixture_words(0);
    words[3] = 0x300;
    words.splice(0..0, [0xfe00_0000, 0x400]);
    let next = decode_raw_dpc(submit(packet(8, words, &[(0x300, 0x310)])), &state).unwrap();
    assert_eq!(
        next.staged_state().color_image().unwrap().address().get(),
        0x300
    );
    assert_eq!(
        next.into_staged_state()
            .into_parts()
            .0
            .z_image()
            .unwrap()
            .address()
            .get(),
        0x400
    );
}

#[test]
fn register_coverage_marker_preserves_fill_and_sync() {
    for prefix in [0, 0x40, 0x80, 0xc0] {
        let mut words = fixture_words(0);
        words.splice(6..6, [word(prefix, 0x31, 0x123456), u32::MAX]);
        let decoded =
            decode_raw_dpc(submit(packet(7, words, &[(0, 16)])), &RdpState::default()).unwrap();
        assert!(matches!(
            decoded.commands()[3].kind(),
            RawDpcCommandKind::NoOp { variant: 0x31 }
        ));
        assert_eq!(decoded.commands()[4].location().stream_byte_offset(), 32);
        assert!(matches!(
            decoded.commands()[5].kind(),
            RawDpcCommandKind::FullSync(_)
        ));
    }
}
