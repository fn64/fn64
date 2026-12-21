//! Census and probe unit tests: typestate/Send bounds, the ordered CPU
//! accumulators, `word_source_bytes`, the captured-read index and the
//! graphics-task LLE deferral.

use super::*;

#[test]
fn production_backend_and_raw_dpc_typestates_are_sendable_to_one_worker() {
    fn assert_send<T: Send>() {}
    assert_send::<super::WgpuBackend>();
    assert_send::<fn64_render::BoundSubmittedRawDpc>();
    assert_send::<fn64_render::BackendPreparedRawDpc>();
}

/// `CommandIndex` round-trips through `new`/`get` and indexes
/// `Vec<ScheduledRawTriangle>` the same way a plain `usize` would --
/// pinned directly because no production call site threads a typed
/// `CommandIndex` yet (every `raw_triangle_commands` reader still takes
/// a bare `usize` "schedule position", the same parameter several of
/// them also use to index `texrect_commands`, a different Vec this type
/// does not cover); the `Index<CommandIndex>` impl exists as the
/// documented contract for a future caller that narrows to the
/// `raw_triangle_commands`-only path.
#[test]
fn command_index_round_trips_and_indexes_scheduled_raw_triangles() {
    let commands = vec![
        super::ScheduledRawTriangle {
            span: fn64_render::TriangleAccessSpan {
                first_access_index: 0,
                access_count: 0,
                seed_access_index: None,
            },
            triangle_index: super::TriangleIndex::new(0),
            command_index: 0,
            color_image: None,
            z_image_address: None,
            decoded: Err(super::ScheduledRawTriangleDecodeError::MissingOpcode),
        },
        super::ScheduledRawTriangle {
            span: fn64_render::TriangleAccessSpan {
                first_access_index: 0,
                access_count: 0,
                seed_access_index: None,
            },
            triangle_index: super::TriangleIndex::new(1),
            command_index: 7,
            color_image: None,
            z_image_address: None,
            decoded: Err(super::ScheduledRawTriangleDecodeError::MissingOpcode),
        },
    ];
    let index = super::CommandIndex::new(1);
    assert_eq!(index.get(), 1);
    assert_eq!(commands[index].command_index, 7);
    assert_eq!(commands[index].triangle_index, super::TriangleIndex::new(1));
}

#[test]
fn ordered_cpu_batch_moves_accumulators_and_flushes_both_compute_boundaries() {
    let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(0x20_0000).unwrap();
    let key = crate::targets::ColorTargetKey::try_new(
        layout.address(0x1000).unwrap(),
        crate::targets::ColorTargetExtent::try_new(8, 2).unwrap(),
        crate::targets::ColorTargetFormat::Rgba16,
    )
    .unwrap();
    let mut registry = crate::targets::ColorTargetRegistry::try_new(layout, 2).unwrap();
    let mut batch = super::OrderedCpuColorBatch::new();

    let (first, first_input) = batch.begin_member(&mut registry, key).unwrap();
    assert!(
        matches!(first_input, super::OrderedMemberInput::GuestSeed),
        "a first generation seeds from guest memory"
    );
    let first_seed = vec![0x11; key.range().len() as usize];
    let mut first_coverage = crate::targets::ColorCoverageState::unknown(key.extent());
    for pixel in 0..key.extent().pixels() as usize {
        first_coverage.set_exact(pixel, crate::Coverage::FULL);
    }
    let expected_coverage = first_coverage.clone();
    let first_pointer = first_seed.as_ptr();
    let first = completed_cpu_accumulator(first, first_seed, first_coverage);
    let reservation = batch.active.take().unwrap();
    batch.continuity =
        Some(crate::targets::OrderedCpuColorContinuity::start(reservation, &first, &[]).unwrap());
    batch.tail = Some(first);

    let (second, second_input) = batch.begin_member(&mut registry, key).unwrap();
    let super::OrderedMemberInput::TailAccumulator((mut second_seed, second_coverage)) =
        second_input
    else {
        panic!("successor consumes the prior CPU accumulator, got {second_input:?}");
    };
    assert_eq!(second_seed.as_ptr(), first_pointer);
    assert_eq!(second_coverage, expected_coverage);
    assert_eq!(second.generation().get(), 2);
    second_seed[8..16].fill(0x33);
    let second_pointer = second_seed.as_ptr();
    let second = completed_cpu_accumulator(second, second_seed, second_coverage);
    let reservation = batch.active.take().unwrap();
    batch.continuity = Some(
        batch
            .continuity
            .take()
            .unwrap()
            .append(reservation, &second, &[])
            .unwrap(),
    );
    batch.tail = Some(second);

    // CPU -> compute: the hard boundary moves the tail into the private
    // registry, preserving both allocation identity and generation.
    batch.flush(&mut registry).unwrap();
    let resident = &registry.residents()[0];
    assert_eq!(resident.generation().get(), 2);
    assert_eq!(
        resident.device_bytes().device_bytes().as_ptr(),
        second_pointer
    );
    assert_eq!(resident.coverage(), &expected_coverage);

    // Compute -> CPU: beginning a new CPU segment observes the flushed
    // private resident and reserves its exact successor.
    let (third, third_input) = batch.begin_member(&mut registry, key).unwrap();
    assert_eq!(third.generation().get(), 3);
    assert!(
        matches!(third_input, super::OrderedMemberInput::DurableResident),
        "a durable resident is seeded by the ordinary path"
    );
}

#[test]
fn task_guest_read_pool_shares_only_identical_range_and_bytes() {
    let range = fn64_render_ir::PhysicalRange::try_new(0x1000, 0x1004).unwrap();
    let other_range = fn64_render_ir::PhysicalRange::try_new(0x2000, 0x2004).unwrap();
    let bytes = [1, 2, 3, 4];
    let content = fn64_render_ir::FastContentDigest::hash(b"task-read-test", &[&bytes]);
    let mut pool = super::TaskGuestReadCapturePool::default();

    let first = pool.intern_parts(range, content, &bytes);
    let duplicate = pool.intern_parts(range, content, &bytes);
    assert!(first.shares_allocation_with(&duplicate));

    // The fast digest is a bucket selector, not reuse authority. This
    // deliberately supplies the same digest for different bytes to pin
    // the collision check that guards correctness.
    let collision = pool.intern_parts(range, content, &[4, 3, 2, 1]);
    assert!(!first.shares_allocation_with(&collision));

    let other_address = pool.intern_parts(other_range, content, &bytes);
    assert!(!first.shares_allocation_with(&other_address));
}

#[test]
fn owned_color_command_input_transfers_the_same_allocation() {
    let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(16 * 1024 * 1024).unwrap();
    let key = crate::targets::ColorTargetKey::try_new(
        layout.address(0x1000).unwrap(),
        crate::targets::ColorTargetExtent::try_new(1, 2).unwrap(),
        crate::targets::ColorTargetFormat::Rgba16,
    )
    .unwrap();
    let candidate = crate::targets::ColorTargetRegistry::try_new(layout, 4)
        .unwrap()
        .begin_candidate(key)
        .unwrap();
    let mut accumulated = Some(vec![1, 2, 3, 4]);
    let pointer = accumulated.as_ref().unwrap().as_ptr();
    let input = super::color_command_input_for_candidate(&mut accumulated, true, &candidate)
        .unwrap();

    let std::borrow::Cow::Owned(bytes) = input else {
        panic!("the ownership lane must not downgrade to a borrowed slice");
    };
    assert!(
        accumulated.is_none(),
        "owned input consumes the accumulator"
    );
    assert_eq!(bytes, [1, 2, 3, 4]);
    assert_eq!(
        bytes.as_ptr(),
        pointer,
        "ownership transfer must retain the exact allocation"
    );
    assert!(matches!(
        super::color_command_input_for_candidate(&mut accumulated, true, &candidate),
        Err(crate::targets::TexrectExecutionError::MissingSeedBytes { key: err_key }) if err_key == key
    ));
}

#[test]
fn borrowed_color_command_control_leaves_the_accumulator_owned_by_the_schedule() {
    let layout = fn64_render_ir::PhysicalMemoryLayout::try_new(16 * 1024 * 1024).unwrap();
    let key = crate::targets::ColorTargetKey::try_new(
        layout.address(0x1000).unwrap(),
        crate::targets::ColorTargetExtent::try_new(1, 2).unwrap(),
        crate::targets::ColorTargetFormat::Rgba16,
    )
    .unwrap();
    let candidate = crate::targets::ColorTargetRegistry::try_new(layout, 4)
        .unwrap()
        .begin_candidate(key)
        .unwrap();
    let mut accumulated = Some(vec![1, 2, 3, 4]);
    let pointer = accumulated.as_ref().unwrap().as_ptr();
    let input = super::color_command_input_for_candidate(&mut accumulated, false, &candidate)
        .unwrap();

    let std::borrow::Cow::Borrowed(bytes) = input else {
        panic!("the control lane must retain the former borrowed input");
    };
    assert_eq!(bytes.as_ptr(), pointer);
    drop(input);
    assert_eq!(accumulated.unwrap(), [1, 2, 3, 4]);
}

/// **Captured guest-RDRAM target seeds preserve N64-logical byte order end-to-end.**
///
/// After commit `4262c610`, every real `CapturedGuestRead` producer (`fn64-abi`
/// and `ConformanceSession`) captures guest RDRAM via
/// `RdramView::copy_logical_bytes`, delivering N64-logical bytes directly.
/// Re-applying a `^ 3` word-lane swap inside `logical_bytes_from_captured_rdram`
/// double-swizzles non-palindromic framebuffer seeds (hidden by `0xffff`
/// palindromes), swapping adjacent RGBA16 pixels and byte-reversing each
/// halfword relative to `ReferenceBackend`.
#[test]
fn a_captured_rdram_seed_preserves_logical_byte_order_against_reference() {
    use fn64_render::{RenderBackend as _, RenderConfig};
    use fn64_runtime::{RdramAddr, RdramView, RdramViewMut, TvType};

    const W: u32 = 8;
    const H: u32 = 4;
    const FB_ADDR: u32 = 0x2000;
    const FB_BYTES: usize = (W * H * 2) as usize;
    const RDRAM_BYTES: usize = 0x4000;

    // Non-palindromic valid RGBA5551 halfwords where every 32-bit word has 4
    // distinct bytes, so any byte-lane permutation (`^ 1`, `^ 2`, `^ 3`)
    // diverges immediately on untouched pixels.
    let mut initial_logical = Vec::with_capacity(FB_BYTES);
    for p in 0..(W * H) {
        let r = ((p + 1) & 0x1f) as u16;
        let g = ((p * 3 + 5) & 0x1f) as u16;
        let b = ((p * 7 + 11) & 0x1f) as u16;
        let pixel = (r << 11) | (g << 6) | (b << 1) | 1;
        initial_logical.extend_from_slice(&pixel.to_be_bytes());
    }
    for word_bytes in initial_logical.chunks_exact(4) {
        assert!(
            word_bytes[0] != word_bytes[1]
                && word_bytes[0] != word_bytes[2]
                && word_bytes[0] != word_bytes[3]
                && word_bytes[1] != word_bytes[2]
                && word_bytes[1] != word_bytes[3]
                && word_bytes[2] != word_bytes[3],
            "fixture must have 4 distinct bytes per word to catch all 24 permutations: {word_bytes:02x?}"
        );
    }

    let mut ref_storage = vec![0u8; RDRAM_BYTES];
    RdramViewMut::from_storage(&mut ref_storage)
        .write_logical_bytes(RdramAddr::from_offset(FB_ADDR), &initial_logical);
    let wgpu_storage = ref_storage.clone();

    // Partial FillRectangle covering only columns 2..=5 on rows 1..=2.
    let words = vec![
        0x2f30_0000,
        0x0000_0000, // Fill cycle
        (0x3fu32 << 24) | (2 << 19) | (W - 1),
        FB_ADDR,
        0x3700_0000,
        0xf801_07c1,
        (0x36u32 << 24) | ((5 << 2) << 12) | (2 << 2),
        ((2 << 2) << 12) | (1 << 2),
    ];

    // ReferenceBackend over ABI-storage RDRAM.
    for (i, &w) in words.iter().enumerate() {
        let off = 0x1000 + i * 4;
        ref_storage[off..off + 4].copy_from_slice(&w.to_ne_bytes());
    }
    let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
    ref_backend
        .create(&RenderConfig {
            width: W,
            height: H,
            tv_type: TvType::default(),
        })
        .unwrap();
    ref_backend
        .process_rdp_commands(
            &mut ref_storage,
            0x1000,
            0x1000 + (words.len() * 4) as u32,
            FB_ADDR,
            true,
        )
        .unwrap();
    let mut expected_logical = vec![0u8; FB_BYTES];
    RdramView::from_storage(&ref_storage)
        .copy_logical_bytes(RdramAddr::from_offset(FB_ADDR), &mut expected_logical);

    // WgpuBackend over identical ABI-storage RDRAM, capturing declared reads
    // through `RdramView::copy_logical_bytes` identically to `fn64-abi` and
    // `ConformanceSession`.
    let (mut wgpu_backend, mut session) = WgpuBackend::try_new().unwrap();
    wgpu_backend.rdp_state.set_color_target_height(H);
    wgpu_backend.configured_target_extent =
        Some(crate::targets::TriangleTargetExtent { width: W, height: H });
    let planned = wgpu_backend
        .plan_raw_dpc(session.plan_request(capture(words)))
        .unwrap();
    let read_capture = DeferredGuestReadCapture::new(
        planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                let mut bytes = vec![0u8; read.range().len() as usize];
                RdramView::from_storage(&wgpu_storage).copy_logical_bytes(
                    RdramAddr::from_offset(read.range().start().get()),
                    &mut bytes,
                );
                CapturedGuestRead::try_new(*read, bytes).unwrap()
            })
            .collect(),
    );
    let bound = session.finalize_and_submit(planned, read_capture).unwrap();
    let submission = bound.submission();
    let prepared = wgpu_backend.execute_raw_dpc(bound).unwrap();
    let staged = wgpu_backend.staged_guest_render_target_writes(submission);
    let committed = session
        .commit_guest_render_target_writes(prepared, staged)
        .unwrap();
    let mut fabric = admitted_fabric();
    let token = fabric.pending_dpc_submission().unwrap().token;
    let ready = fabric.prepare_dpc_commit(token).unwrap();
    let capsule = session.seal_publication(committed, ready).unwrap();
    wgpu_backend.publish_raw_dpc(capsule);

    let resident_bytes = wgpu_backend
        .color_targets()
        .unwrap()
        .residents()
        .iter()
        .find(|resident| resident.key().address().get() == FB_ADDR)
        .unwrap()
        .device_bytes()
        .device_bytes();

    assert_eq!(
        resident_bytes, &expected_logical[..],
        "seeded resident bytes must match ReferenceBackend byte-for-byte on both covered and untouched non-palindromic pixels"
    );
}

#[test]
fn compute_replacement_threshold_is_inclusive_and_keeps_small_work_on_cpu() {
    assert!(!compute_raster_replacement_admitted(16_383, 16_384));
    assert!(compute_raster_replacement_admitted(16_384, 16_384));
    assert!(compute_raster_replacement_admitted(16_385, 16_384));
}

/// A transfer word's `source_access_byte_offset` is relative to **its
/// own** source access, never to a flattened concatenation of the
/// load's whole source run (`tmem::physical`'s word projection
/// subtracts the preceding accesses' byte total before storing it).
/// A partial-width `LoadTile` declares one source read per row, so
/// resolving every word against row 0 would silently feed the wrong
/// row's pixels to every word after the first -- a wrong picture, not
/// a crash.
///
/// Each row here is filled with its own row index, so a
/// misresolved row is directly observable in the returned bytes.
#[test]
fn word_source_bytes_slices_the_row_the_word_names_not_the_first_row() {
    const ROWS: u32 = 4;
    const ROW_BYTES: usize = 8;
    const FIRST_ACCESS: u32 = 1;

    let rows: Vec<Vec<u8>> = (0..ROWS).map(|row| vec![row as u8; ROW_BYTES]).collect();
    let (reads, source_accesses) = indexed_source_rows(FIRST_ACCESS, &rows);

    for row in 0..ROWS {
        let word = TmemTransferWord::new(
            crate::tmem::TmemTransferWordIndex::new(row),
            row * ROW_BYTES as u32,
            FIRST_ACCESS + row,
            0,
            0xff,
            0xff,
            row as u16,
            0,
            false,
            crate::TmemTransferPhysicalWord::Linear(
                fn64_render_ir::TmemRange::try_new(row * 8, row * 8 + 8).unwrap(),
            ),
        );
        let bytes = word_source_bytes(&reads, &source_accesses, FIRST_ACCESS, word)
            .expect("every word binds to a row in the run");
        assert_eq!(
            bytes,
            &[row as u8; ROW_BYTES],
            "word naming access {} must read row {row}, not row 0",
            FIRST_ACCESS + row
        );
    }
}

/// The offset is applied *within* the named row, and a word that would
/// read past that row's end is refused rather than silently spilling
/// into the next row's captured bytes.
#[test]
fn word_source_bytes_refuses_a_word_that_overruns_its_own_row() {
    const ROW_BYTES: usize = 8;
    let rows = [vec![0xaa_u8; ROW_BYTES], vec![0xbb_u8; ROW_BYTES]];
    let (reads, source_accesses) = indexed_source_rows(1, &rows);

    // Offset 4 with 8 defined bytes runs 4 bytes past row 0's end. If
    // the rows were flattened this would happily return 4 bytes of
    // row 0 followed by 4 bytes of row 1.
    let overrun = TmemTransferWord::new(
        crate::tmem::TmemTransferWordIndex::new(0),
        4,
        1,
        4,
        0xff,
        0xff,
        0,
        0,
        false,
        crate::TmemTransferPhysicalWord::Linear(
            fn64_render_ir::TmemRange::try_new(0, 8).unwrap(),
        ),
    );
    assert!(
        word_source_bytes(&reads, &source_accesses, 1, overrun).is_none(),
        "a word may not read past the end of the row it names"
    );
    let mut scratch = [0u8; 8];
    assert!(
        word_source_bytes_buf(&reads, &source_accesses, 1, overrun, &mut scratch).is_none(),
        "word_source_bytes_buf must still refuse a non-boundary overrun"
    );
}

#[test]
fn word_source_bytes_buf_bridges_24bit_bus_wrap_and_8mib_split() {
    use fn64_render_ir::{OperationId, PhysicalMemoryLayout, PhysicalRange, RdramResource};

    let layout = PhysicalMemoryLayout::try_new(8 * 1024 * 1024).unwrap();
    // Row split at 24-bit bus wrap: 1 unpopulated byte at 0x00ff_ffff..0x0100_0000
    // followed by 15 backed bytes at 0x0000_0000..0x0000_000f.
    let unpop_access = ResourceAccess::try_new(
        OperationId::new(1),
        AccessMode::Read,
        AccessPurpose::TmemUnpopulatedSource,
        ResourceRegion::UnpopulatedRdram(PhysicalRange::try_new(0x00ff_ffff, 0x0100_0000).unwrap()),
    )
    .unwrap();
    let backed_range = layout.range(0x0000_0000, 0x0000_000f).unwrap();
    let backed_access = ResourceAccess::try_new(
        OperationId::new(2),
        AccessMode::Read,
        AccessPurpose::TmemLoadSource,
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: backed_range,
        },
    )
    .unwrap();
    let source_accesses = [unpop_access, backed_access];
    let backed_bytes: Vec<u8> = (1u8..=15).collect();
    let mut reads = CapturedGuestReadAuthority::default();
    reads.by_access.resize_with(3, || None);
    reads.by_access[2] = Some(IndexedCapturedGuestRead {
        access: backed_access,
        bytes: CapturedGuestReadBytes::copied(&backed_bytes),
    });
    let word0 = TmemTransferWord::new(
        crate::tmem::TmemTransferWordIndex::new(0),
        0,
        1,
        0,
        0xff,
        0xff,
        0,
        0,
        false,
        crate::TmemTransferPhysicalWord::Linear(
            fn64_render_ir::TmemRange::try_new(0, 8).unwrap(),
        ),
    );
    let mut scratch = [0xffu8; 8];
    let bytes0 = word_source_bytes_buf(&reads, &source_accesses, 1, word0, &mut scratch)
        .expect("word straddling 0x0100_0000 must bridge unpopulated + wrapped backed bytes");
    assert_eq!(bytes0, &[0, 1, 2, 3, 4, 5, 6, 7]);

    let word1 = TmemTransferWord::new(
        crate::tmem::TmemTransferWordIndex::new(1),
        8,
        2,
        7,
        0xff,
        0xff,
        1,
        0,
        false,
        crate::TmemTransferPhysicalWord::Linear(
            fn64_render_ir::TmemRange::try_new(8, 16).unwrap(),
        ),
    );
    let bytes1 = word_source_bytes_buf(&reads, &source_accesses, 1, word1, &mut scratch)
        .expect("word wholly inside wrapped segment must read directly");
    assert_eq!(bytes1, &[8, 9, 10, 11, 12, 13, 14, 15]);
}

#[test]
fn word_source_bytes_buf_rejects_malformed_cross_row_bridge_at_8mib_and_24bit_boundaries() {
    use fn64_render_ir::{OperationId, PhysicalMemoryLayout, PhysicalRange, RdramResource};

    let layout = PhysicalMemoryLayout::try_new(8 * 1024 * 1024).unwrap();
    let row0_bytes = [0xaa_u8; 8];
    let row1_bytes = [0xbb_u8; 8];

    // Case 1: two independent adjacent 8-byte rows meeting at 0x0080_0000.
    let row0_8m = ResourceAccess::try_new(
        OperationId::new(1),
        AccessMode::Read,
        AccessPurpose::TmemLoadSource,
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout.range(0x007f_fff8, 0x0080_0000).unwrap(),
        },
    )
    .unwrap();
    let row1_8m = ResourceAccess::try_new(
        OperationId::new(2),
        AccessMode::Read,
        AccessPurpose::TmemUnpopulatedSource,
        ResourceRegion::UnpopulatedRdram(PhysicalRange::try_new(0x0080_0000, 0x0080_0008).unwrap()),
    )
    .unwrap();
    let accesses_8m = [row0_8m, row1_8m];
    let mut reads_8m = CapturedGuestReadAuthority::default();
    reads_8m.by_access.resize_with(3, || None);
    reads_8m.by_access[1] = Some(IndexedCapturedGuestRead {
        access: row0_8m,
        bytes: CapturedGuestReadBytes::copied(&row0_bytes),
    });

    // Case 2: two independent adjacent 8-byte rows meeting at 0x0100_0000 (wrapping to 0x0000_0000).
    let row0_24b = ResourceAccess::try_new(
        OperationId::new(1),
        AccessMode::Read,
        AccessPurpose::TmemUnpopulatedSource,
        ResourceRegion::UnpopulatedRdram(PhysicalRange::try_new(0x00ff_fff8, 0x0100_0000).unwrap()),
    )
    .unwrap();
    let row1_24b = ResourceAccess::try_new(
        OperationId::new(2),
        AccessMode::Read,
        AccessPurpose::TmemLoadSource,
        ResourceRegion::Rdram {
            resource: RdramResource::Buffer,
            range: layout.range(0x0000_0000, 0x0000_0008).unwrap(),
        },
    )
    .unwrap();
    let accesses_24b = [row0_24b, row1_24b];
    let mut reads_24b = CapturedGuestReadAuthority::default();
    reads_24b.by_access.resize_with(3, || None);
    reads_24b.by_access[2] = Some(IndexedCapturedGuestRead {
        access: row1_24b,
        bytes: CapturedGuestReadBytes::copied(&row1_bytes),
    });

    for (label, reads, accesses, expected_row0, expected_row1) in [
        ("0x0080_0000", &reads_8m, &accesses_8m, row0_bytes, [0u8; 8]),
        ("0x0100_0000", &reads_24b, &accesses_24b, [0u8; 8], row1_bytes),
    ] {
        let mut scratch = [0xffu8; 8];
        // Valid row-aligned reads still succeed directly.
        let valid0 = TmemTransferWord::new(
            crate::tmem::TmemTransferWordIndex::new(0),
            0,
            1,
            0,
            0xff,
            0xff,
            0,
            0,
            false,
            crate::TmemTransferPhysicalWord::Linear(
                fn64_render_ir::TmemRange::try_new(0, 8).unwrap(),
            ),
        );
        let valid1 = TmemTransferWord::new(
            crate::tmem::TmemTransferWordIndex::new(1),
            8,
            2,
            0,
            0xff,
            0xff,
            1,
            1,
            true,
            crate::TmemTransferPhysicalWord::Linear(
                fn64_render_ir::TmemRange::try_new(8, 16).unwrap(),
            ),
        );
        assert_eq!(
            word_source_bytes_buf(reads, accesses, 1, valid0, &mut scratch),
            Some(expected_row0.as_slice()),
            "{label}: valid row 0 must still read cleanly"
        );
        assert_eq!(
            word_source_bytes_buf(reads, accesses, 1, valid1, &mut scratch),
            Some(expected_row1.as_slice()),
            "{label}: valid row 1 must still read cleanly"
        );

        // Malformed offset-4 words attempting to bridge across independent rows must be rejected.
        for word_index in [0u32, 1u32] {
            let malformed = TmemTransferWord::new(
                crate::tmem::TmemTransferWordIndex::new(word_index),
                4,
                1,
                4,
                0xff,
                0xff,
                0,
                0,
                false,
                crate::TmemTransferPhysicalWord::Linear(
                    fn64_render_ir::TmemRange::try_new(0, 8).unwrap(),
                ),
            );
            assert!(
                word_source_bytes_buf(reads, accesses, 1, malformed, &mut scratch).is_none(),
                "{label}: malformed offset-4 word (index {word_index}) must not bridge across independent adjacent rows"
            );
        }
    }
}

#[test]
fn word_source_bytes_refuses_out_of_run_access_indices() {
    const ROW_BYTES: usize = 8;
    let rows = [vec![0xaa_u8; ROW_BYTES], vec![0xbb_u8; ROW_BYTES]];
    let (reads, source_accesses) = indexed_source_rows(1, &rows);

    // A word naming an access outside the run is refused too, in both
    // directions.
    let before_run = TmemTransferWord::new(
        crate::tmem::TmemTransferWordIndex::new(0),
        0,
        0,
        0,
        0xff,
        0xff,
        0,
        0,
        false,
        crate::TmemTransferPhysicalWord::Linear(
            fn64_render_ir::TmemRange::try_new(0, 8).unwrap(),
        ),
    );
    assert!(word_source_bytes(&reads, &source_accesses, 1, before_run).is_none());
    let past_run = TmemTransferWord::new(
        crate::tmem::TmemTransferWordIndex::new(0),
        0,
        9,
        0,
        0xff,
        0xff,
        0,
        0,
        false,
        crate::TmemTransferPhysicalWord::Linear(
            fn64_render_ir::TmemRange::try_new(0, 8).unwrap(),
        ),
    );
    assert!(word_source_bytes(&reads, &source_accesses, 1, past_run).is_none());
}

#[test]
fn word_source_bytes_refuses_a_different_exact_source_access() {
    let rows = [vec![0xaa_u8; 8]];
    let (reads, mut source_accesses) = indexed_source_rows(1, &rows);
    let original = source_accesses[0];
    source_accesses[0] = ResourceAccess::try_new(
        original.operation(),
        AccessMode::Read,
        AccessPurpose::UploadSource,
        original.region(),
    )
    .unwrap();
    let word = TmemTransferWord::new(
        crate::tmem::TmemTransferWordIndex::new(0),
        0,
        1,
        0,
        0xff,
        0xff,
        0,
        0,
        false,
        crate::TmemTransferPhysicalWord::Linear(
            fn64_render_ir::TmemRange::try_new(0, 8).unwrap(),
        ),
    );
    assert!(word_source_bytes(&reads, &source_accesses, 1, word).is_none());
    source_accesses[0] = ResourceAccess::try_new(
        original.operation(),
        AccessMode::Read,
        AccessPurpose::TmemUnpopulatedSource,
        ResourceRegion::UnpopulatedRdram(
            fn64_render_ir::PhysicalRange::try_new(0x800000, 0x800008).unwrap(),
        ),
    ).unwrap();
    assert!(word_source_bytes(&reads, &source_accesses, 1, word).is_none());
    let empty = CapturedGuestReadAuthority::default();
    assert!(word_source_bytes(&empty, &source_accesses, 1, word).is_none());
}

#[test]
fn captured_read_index_refuses_missing_binding() {
    let (_, accesses, _) = captured_binding_fixture();
    let mut authority = CapturedGuestReadAuthority::default();
    assert!(matches!(
        authority.bind_accesses(&accesses),
        Err(WgpuRawDpcExecutionError::MissingCapturedSourceAccess { .. })
    ));
}

#[test]
fn captured_read_index_refuses_duplicate_binding() {
    let (read, accesses, bytes) = captured_binding_fixture();
    let mut authority = CapturedGuestReadAuthority::default();
    authority.push(read, CapturedGuestReadBytes::copied(&bytes));
    authority.push(read, CapturedGuestReadBytes::copied(&bytes));
    assert!(matches!(
        authority.bind_accesses(&accesses),
        Err(WgpuRawDpcExecutionError::DuplicateCapturedSource { .. })
    ));
}

#[test]
fn captured_read_index_refuses_out_of_range_binding() {
    let (read, _, bytes) = captured_binding_fixture();
    let mut authority = CapturedGuestReadAuthority::default();
    authority.push(read, CapturedGuestReadBytes::copied(&bytes));
    assert!(matches!(
        authority.bind_accesses(&[]),
        Err(WgpuRawDpcExecutionError::CapturedSourceAccessOutOfRange { .. })
    ));
}

#[test]
fn captured_read_index_refuses_wrong_access_binding() {
    let (read, mut accesses, bytes) = captured_binding_fixture();
    let wrong = ResourceAccess::try_new(
        read.operation(),
        AccessMode::Read,
        AccessPurpose::UploadSource,
        ResourceRegion::Rdram {
            resource: read.resource(),
            range: read.range(),
        },
    )
    .unwrap();
    accesses[read.access_index() as usize] = wrong;
    let mut authority = CapturedGuestReadAuthority::default();
    authority.push(read, CapturedGuestReadBytes::copied(&bytes));
    assert!(matches!(
        authority.bind_accesses(&accesses),
        Err(WgpuRawDpcExecutionError::CapturedSourceAccessMismatch { .. })
    ));
}

/// A graphics task is a disposition, not an error: this backend has no
/// HLE display-list front end, so it reports `NeedsLle` and `fn64-abi`
/// runs the microcode on the RSP. Measured on WM2000 (NWXE), whose gfx
/// tasks carry a real F3DEX2 display list under an uncatalogued IMEM
/// digest -- `ReferenceBackend` returns `NeedsLle` for those same tasks.
#[test]
fn a_graphics_task_defers_to_lle_with_the_live_imem_digest() {
    let mut backend = WgpuBackend::try_new().unwrap().0;
    let mut rdram = vec![0u8; LAYOUT_BYTES as usize];
    let mut rsp_memory = rsp_memory_with_imem(b"wm2000-uncatalogued-geometry-microcode");
    let expected =
        fn64_render::UcodeDigest::from_text(rsp_memory.bank(fn64_runtime::RspMemoryBank::Imem))
            .as_bytes();

    let task = fn64_render::OsTask {
        task_type: fn64_render::M_GFXTASK,
        data_ptr: COMMAND_START,
        data_size: 64,
        ..fn64_render::OsTask::default()
    };
    let status = backend
        .process_task(&mut rdram, &mut rsp_memory, &task, 0)
        .expect("a graphics task is a disposition, not a backend error");

    assert_eq!(
        status,
        fn64_render::FrameStatus::NeedsLle {
            ucode_sha256: expected
        },
        "the reported microcode identity must be the live IMEM digest"
    );
}

/// The digest is read from live IMEM, not from the task header or a
/// constant, so a different microcode reports a different identity. A
/// mutant returning a fixed digest, or hashing the task's `ucode` image
/// instead, fails here.
#[test]
fn the_deferred_ucode_digest_tracks_live_imem_not_a_constant() {
    let mut backend = WgpuBackend::try_new().unwrap().0;
    let mut rdram = vec![0u8; LAYOUT_BYTES as usize];
    let task = fn64_render::OsTask {
        task_type: fn64_render::M_GFXTASK,
        ..fn64_render::OsTask::default()
    };

    let mut first = rsp_memory_with_imem(b"microcode-a");
    let mut second = rsp_memory_with_imem(b"microcode-b");
    let a = backend
        .process_task(&mut rdram, &mut first, &task, 0)
        .unwrap();
    let b = backend
        .process_task(&mut rdram, &mut second, &task, 0)
        .unwrap();

    assert_ne!(
        a, b,
        "two different live microcodes must not report one identity"
    );
    for (memory, status) in [(&mut first, a), (&mut second, b)] {
        let fn64_render::FrameStatus::NeedsLle { ucode_sha256 } = status else {
            panic!("a graphics task must defer to LLE, got {status:?}");
        };
        assert_eq!(
            ucode_sha256,
            fn64_render::UcodeDigest::from_text(memory.bank(fn64_runtime::RspMemoryBank::Imem))
                .as_bytes(),
            "the digest must be the live IMEM bank's"
        );
    }
}

/// Deferring a graphics task must not become a shrug that swallows a
/// routing bug. A non-graphics task is still a loud named error, and the
/// message names the type it received rather than saying "out of scope".
#[test]
fn a_non_graphics_task_is_still_refused_by_name() {
    let mut backend = WgpuBackend::try_new().unwrap().0;
    let mut rdram = vec![0u8; LAYOUT_BYTES as usize];
    let mut rsp_memory = fn64_runtime::RspMemory::new();
    let audio = fn64_render::OsTask {
        task_type: fn64_render::M_GFXTASK + 1,
        ..fn64_render::OsTask::default()
    };

    let error = backend
        .process_task(&mut rdram, &mut rsp_memory, &audio, 0)
        .expect_err("a non-graphics task at this seam is a routing bug");
    let reason = error.to_string();
    assert!(
        reason.contains(&(fn64_render::M_GFXTASK + 1).to_string()),
        "the refusal must name the task type it received: {reason}"
    );
}

/// A graphics task must not mutate guest memory on the way to its
/// deferral: `fn64-abi` runs the very same task through LLE afterwards,
/// and a half-applied prefix would be executed twice.
#[test]
fn deferring_a_graphics_task_leaves_guest_memory_untouched() {
    let mut backend = WgpuBackend::try_new().unwrap().0;
    let mut rdram = vec![0u8; LAYOUT_BYTES as usize];
    for (index, byte) in rdram.iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }
    let before = rdram.clone();
    let mut rsp_memory = rsp_memory_with_imem(b"uncatalogued");
    let rsp_before = rsp_memory.clone();

    let task = fn64_render::OsTask {
        task_type: fn64_render::M_GFXTASK,
        data_ptr: COMMAND_START,
        data_size: 64,
        ..fn64_render::OsTask::default()
    };
    backend
        .process_task(&mut rdram, &mut rsp_memory, &task, 0)
        .expect("a graphics task defers rather than failing");

    assert_eq!(rdram, before, "deferral must not write guest RDRAM");
    assert_eq!(
        rsp_memory.bank(fn64_runtime::RspMemoryBank::Imem),
        rsp_before.bank(fn64_runtime::RspMemoryBank::Imem),
        "deferral must not write RSP IMEM"
    );
}
