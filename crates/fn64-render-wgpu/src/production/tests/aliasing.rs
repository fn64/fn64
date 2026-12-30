//! Overlapping color targets: a `SetColorImage` whose RDRAM range overlaps a
//! resident target of a different key (format, width or address) supersedes
//! it. Every scenario here runs the same submissions through
//! `fn64_render_reference::ReferenceBackend`, which reads and writes guest
//! RDRAM directly, and requires byte-identical RDRAM and resident bytes.

use super::*;
use fn64_render::RenderConfig;
use fn64_runtime::{RdramAddr, RdramView, RdramViewMut, TvType};

const W: u32 = FILL_TARGET_WIDTH;
const H: u32 = FILL_TARGET_HEIGHT;
const BASE: u32 = FILL_TARGET_ADDRESS;
/// Two RGBA16 rows below `BASE`: a shifted key overlapping both views.
const SHIFTED: u32 = BASE + 2 * W * 2;
/// Covers the RGBA32 view of `BASE` (`W * H * 4` bytes) and the shifted
/// RGBA16 view, plus untouched margin on either side.
const REGION_START: u32 = BASE - 0x40;
const REGION_BYTES: usize = (W * H * 4) as usize + 0x80;

fn set_color_image(size: u32, address: u32) -> [u32; 2] {
    [word(SET_COLOR_IMAGE, size << 19 | (W - 1)), address]
}

fn fill_words(size: u32, address: u32, color: u32, rect: (u32, u32, u32, u32)) -> Vec<u32> {
    let mut words = Vec::new();
    words.extend(fill_cycle_other_mode(0));
    words.extend(set_color_image(size, address));
    words.extend(set_fill_color(color));
    words.extend(fill_rectangle(rect.0, rect.1, rect.2, rect.3));
    words
}

/// One-cycle opaque flat triangle (`G_CC_PRIMITIVE`, `G_RM_OPA_SURF`, no
/// depth) over rows 0..3, columns 2..6 of an RGBA16 image at `address`.
fn triangle_words(address: u32, prim: u32) -> Vec<u32> {
    let mut words = Vec::new();
    words.extend(set_other_mode(0, 0x0f0a_0000));
    words.extend(set_combine(0x00ff_ffff, 0xfffd_f6db));
    words.extend(set_prim_color(0, 0, prim));
    words.extend(set_color_image(2, address));
    words.extend(flat_triangle_in_target_words());
    words
}

fn nonzero_region() -> Vec<u8> {
    (0..REGION_BYTES)
        .map(|index| (index as u8).wrapping_mul(29).wrapping_add(0x5b) | 1)
        .collect()
}

struct Differential {
    reference: fn64_render_reference::ReferenceBackend,
    reference_rdram: Vec<u8>,
    backend: WgpuBackend,
    session: RawDpcAbiSession,
    rdram: Vec<u8>,
}

impl Differential {
    fn new() -> Self {
        let mut reference_rdram = vec![0u8; LAYOUT_BYTES as usize];
        RdramViewMut::from_storage(&mut reference_rdram)
            .write_logical_bytes(RdramAddr::from_offset(REGION_START), &nonzero_region());
        let rdram = reference_rdram.clone();
        let mut reference = fn64_render_reference::ReferenceBackend::new();
        reference
            .create(&RenderConfig {
                width: W,
                height: H,
                tv_type: TvType::default(),
            })
            .unwrap();
        let (mut backend, session) = WgpuBackend::try_new().unwrap();
        backend.disable_gpu_triangle_draw_for_test();
        configure_fill_target_height(&mut backend);
        Self {
            reference,
            reference_rdram,
            backend,
            session,
            rdram,
        }
    }

    fn reference_packet(&mut self, words: &[u32]) {
        for (index, &value) in words.iter().enumerate() {
            let offset = COMMAND_START as usize + index * 4;
            self.reference_rdram[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
        }
        self.reference
            .process_rdp_commands(
                &mut self.reference_rdram,
                COMMAND_START,
                COMMAND_START + (words.len() * 4) as u32,
                BASE,
                true,
            )
            .unwrap();
    }

    fn capture_reads(&self, planned: &PlannedRawDpcSubmission) -> DeferredGuestReadCapture {
        DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let mut bytes = vec![0u8; read.range().len() as usize];
                    RdramView::from_storage(&self.rdram).copy_logical_bytes(
                        RdramAddr::from_offset(read.range().start().get()),
                        &mut bytes,
                    );
                    CapturedGuestRead::try_new(*read, bytes).unwrap()
                })
                .collect(),
        )
    }

    fn commit_and_publish(
        &mut self,
        prepared: BackendPreparedRawDpc,
        submission: fn64_render_ir::SubmissionIdentity,
    ) {
        let staged = self.backend.staged_guest_render_target_writes(submission);
        let ranges: Vec<_> = staged
            .iter()
            .map(|write| match write.access().region() {
                fn64_render_ir::ResourceRegion::Rdram { range, .. } => range,
                other => panic!("expected an RDRAM write, got {other:?}"),
            })
            .collect();
        let committed = self
            .session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let payloads = self.backend.committed_guest_render_target_bytes(submission);
        assert_eq!(payloads.len(), ranges.len());
        for (range, bytes) in ranges.iter().zip(&payloads) {
            RdramViewMut::from_storage(&mut self.rdram)
                .write_logical_bytes(RdramAddr::from_offset(range.start().get()), bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        self.backend
            .publish_raw_dpc(self.session.seal_publication(committed, ready).unwrap());
    }

    /// Plans, executes, commits, and publishes one packet on its own.
    fn packet(&mut self, words: Vec<u32>) -> usize {
        self.reference_packet(&words);
        let planned = self
            .backend
            .plan_raw_dpc(self.session.plan_request(capture(words)))
            .unwrap();
        let seeds = framebuffer_seed_reads(&planned);
        let reads = self.capture_reads(&planned);
        let bound = self.session.finalize_and_submit(planned, reads).unwrap();
        let submission = bound.submission();
        let prepared = self.backend.execute_raw_dpc(bound).unwrap();
        self.commit_and_publish(prepared, submission);
        seeds
    }

    /// Runs `members` as one task batch: every guest read is captured before
    /// any member executes, as the ABI does, and publication is in order.
    fn task_batch(&mut self, members: Vec<Vec<u32>>) -> Vec<usize> {
        for words in &members {
            self.reference_packet(words);
        }
        let requests = members
            .into_iter()
            .map(|words| self.session.plan_request(capture(words)))
            .collect();
        let planned = self.backend.plan_raw_dpc_task_batch(requests).unwrap();
        let seeds = planned.iter().map(framebuffer_seed_reads).collect();
        let mut bounds = Vec::new();
        let mut submissions = Vec::new();
        for member in planned {
            let reads = self.capture_reads(&member);
            let bound = self.session.finalize_and_submit(member, reads).unwrap();
            submissions.push(bound.submission());
            bounds.push(bound);
        }
        let prepared = self.backend.execute_raw_dpc_task_batch(bounds).unwrap();
        let _ = self.backend.take_raw_dpc_task_batch_execution_mechanism();
        for (member, submission) in prepared.into_iter().zip(submissions) {
            self.commit_and_publish(member, submission);
        }
        seeds
    }

    fn region(rdram: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; REGION_BYTES];
        RdramView::from_storage(rdram)
            .copy_logical_bytes(RdramAddr::from_offset(REGION_START), &mut bytes);
        bytes
    }

    fn assert_rdram_matches_reference(&self, context: &str) {
        let wgpu = Self::region(&self.rdram);
        let reference = Self::region(&self.reference_rdram);
        if let Some(first) = wgpu.iter().zip(&reference).position(|(a, b)| a != b) {
            panic!(
                "{context}: guest RDRAM diverges from ReferenceBackend at {:#06x}: wgpu={:#04x} reference={:#04x}",
                REGION_START as usize + first,
                wgpu[first],
                reference[first]
            );
        }
    }

    /// Every resident's full image must equal the reference RDRAM over its
    /// range: no resident may hold bytes a later overlapping write replaced,
    /// nor bytes no submission ever wrote.
    fn assert_residents_match_reference(&self) -> Vec<(crate::targets::ColorTargetKey, u64)> {
        let registry = self.backend.color_targets().unwrap();
        let residents = registry.residents();
        for (index, left) in residents.iter().enumerate() {
            for right in &residents[index + 1..] {
                assert!(
                    !crate::targets::physical_ranges_overlap(
                        left.key().range(),
                        right.key().range()
                    ),
                    "residents {:?} and {:?} overlap",
                    left.key(),
                    right.key()
                );
            }
        }
        for resident in residents {
            let range = resident.key().range();
            let mut expected = vec![0u8; range.len() as usize];
            RdramView::from_storage(&self.reference_rdram)
                .copy_logical_bytes(RdramAddr::from_offset(range.start().get()), &mut expected);
            assert_eq!(
                resident.device_bytes().device_bytes(),
                &expected[..],
                "resident {:?} must equal ReferenceBackend RDRAM over its range",
                resident.key()
            );
        }
        residents
            .iter()
            .map(|resident| (resident.key(), resident.generation().get()))
            .collect()
    }
}

fn framebuffer_seed_reads(planned: &PlannedRawDpcSubmission) -> usize {
    planned
        .guest_read_plan()
        .reads()
        .iter()
        .filter(|read| read.resource() == fn64_render_ir::RdramResource::ColorFramebuffer)
        .count()
}

/// RGBA16 -> RGBA32 at the same address -> RGBA16 shifted by two rows ->
/// the original RGBA16 key again, each a partial fill.
///
/// The RGBA32 fill's alpha byte is 0xff because the wgpu fill executor
/// expands only its low five bits (`decode_fill_cycle_pixel`) while the
/// reference stores the raw fill word; that divergence is independent of
/// target aliasing.
fn format_width_and_address_switches() -> Vec<Vec<u32>> {
    vec![
        fill_words(2, BASE, 0xf801_f801, (2, 1, 9, 4)),
        fill_words(3, BASE, 0x1122_33ff, (4, 2, 11, 5)),
        fill_words(2, SHIFTED, 0x07c1_07c1, (1, 0, 6, 3)),
        fill_words(2, BASE, 0x003f_003f, (10, 5, 14, 7)),
    ]
}

fn base_rgba16_key(backend: &WgpuBackend) -> crate::targets::ColorTargetKey {
    crate::targets::ColorTargetKey::try_new(
        backend
            .color_targets()
            .unwrap()
            .layout()
            .address(BASE)
            .unwrap(),
        crate::targets::ColorTargetExtent::try_new(W, H).unwrap(),
        crate::targets::ColorTargetFormat::Rgba16,
    )
    .unwrap()
}

#[test]
fn overlapping_targets_across_submissions_supersede_and_match_reference() {
    let mut differential = Differential::new();
    for (index, words) in format_width_and_address_switches().into_iter().enumerate() {
        let seeds = differential.packet(words);
        assert_eq!(
            seeds, 1,
            "submission {index} targets a non-resident key and must seed from guest RDRAM"
        );
        differential.assert_rdram_matches_reference(&format!("after submission {index}"));
        differential.assert_residents_match_reference();
    }
    let key = base_rgba16_key(&differential.backend);
    assert_eq!(
        differential.assert_residents_match_reference(),
        vec![(key, 2)],
        "the returning RGBA16 key supersedes the shifted key and continues its generations"
    );
}

#[test]
fn overlapping_targets_within_one_task_batch_overlay_earlier_members_and_match_reference() {
    let mut differential = Differential::new();
    let seeds = differential.task_batch(format_width_and_address_switches());
    assert_eq!(
        seeds,
        vec![1, 1, 1, 1],
        "a key superseded earlier in the batch must declare a fresh seed"
    );
    differential.assert_rdram_matches_reference("after the task batch");
    let key = base_rgba16_key(&differential.backend);
    assert_eq!(
        differential.assert_residents_match_reference(),
        vec![(key, 2)]
    );
}

#[test]
fn overlapping_targets_within_one_packet_overlay_earlier_runs_and_match_reference() {
    let mut differential = Differential::new();
    let words = format_width_and_address_switches()
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(differential.packet(words), 4);
    differential.assert_rdram_matches_reference("after the multi-target packet");
    let key = base_rgba16_key(&differential.backend);
    assert_eq!(
        differential.assert_residents_match_reference(),
        vec![(key, 2)]
    );
}

/// Triangle-only members take the ordered CPU accumulator. The shifted key
/// and the returning base key both begin a first generation whose seed must
/// carry the earlier members' writes, and whose published resident must be
/// the complete executed image rather than its patches over zeros.
#[test]
fn ordered_cpu_triangles_on_overlapping_targets_match_reference() {
    let mut differential = Differential::new();
    let seeds = differential.task_batch(vec![
        fill_words(2, BASE, 0xf801_f801, (0, 1, 9, 6)),
        triangle_words(SHIFTED, 0x80ff_4080),
        triangle_words(BASE, 0x2040_c0ff),
    ]);
    assert_eq!(seeds, vec![1, 1, 1]);
    differential.assert_rdram_matches_reference("after the ordered triangle batch");
    let key = base_rgba16_key(&differential.backend);
    assert_eq!(
        differential.assert_residents_match_reference(),
        vec![(key, 2)]
    );
}

/// Publication-time supersession, then a next submission on the stale key:
/// it seeds from guest RDRAM, never from the superseded resident.
#[test]
fn a_superseded_key_reseeds_from_guest_rdram_in_a_later_task_batch() {
    let mut differential = Differential::new();
    differential.task_batch(vec![
        fill_words(2, BASE, 0xf801_f801, (0, 0, W - 1, H - 1)),
        fill_words(3, BASE, 0x1122_33ff, (3, 1, 8, 2)),
    ]);
    differential.assert_rdram_matches_reference("after the superseding batch");
    let seeds = differential.task_batch(vec![triangle_words(BASE, 0x2040_c0ff)]);
    assert_eq!(
        seeds,
        vec![1],
        "the superseded RGBA16 key is no longer known resident"
    );
    differential.assert_rdram_matches_reference("after the returning batch");
    differential.assert_residents_match_reference();
}

/// B2 regression: partial RGBA16 hidden-coverage counts (2, 4, 5, 7) written
/// by an earlier member in a task batch must survive when a later shifted
/// RGBA16 target overlaps those rows without redrawing them.
#[test]
fn hidden_coverage_counts_2_4_5_7_survive_shifted_rgba16_alias_in_batch() {
    let (combine_low, combine_high) =
        crate::wire_words::passthrough_combine(crate::wire_words::D_SLOT_PRIMITIVE);
    // Four 1-row-tall triangles on rows 2, 3, 4, 5 of BASE (rows 0..4 of SHIFTED)
    // whose left edges sit at fractional x offsets producing exact N64 coverage
    // counts 2, 4, 5, and 7 at column 4 (stored 3-bit values 1, 3, 4, 6 ->
    // visible bit0 = 0/0/1/1 and hidden bits = 01/11/00/10).
    let mut partial_tri_words = Vec::new();
    partial_tri_words.extend(fill_words(2, BASE, 0x0001_0001, (0, 0, W - 1, H - 1)));
    partial_tri_words.extend(set_other_mode(0, 1 << 3));
    partial_tri_words.extend(set_combine(combine_low, combine_high));
    partial_tri_words.extend(set_prim_color(0, 0, 0x00ff_00ff));
    partial_tri_words.extend(set_color_image(2, BASE));
    // Left-edge x offsets + gentle slopes produce exact subpixel coverage
    // counts 2, 4, 5, and 7 at column 4 on rows 2..6 (stored 3-bit values
    // 1, 3, 4, 6 -> visible bit0 = 0/0/1/1, hidden bits = 01/11/00/10).
    let offsets = [
        (2i16, crate::wire_words::px(4) + (crate::wire_words::px(3) / 4), 0i32),
        (3i16, crate::wire_words::px(4) + (crate::wire_words::px(1) / 2), 0i32),
        (
            4i16,
            crate::wire_words::px(4) + (3 * crate::wire_words::px(1) / 16),
            crate::wire_words::px(1) / 2,
        ),
        (
            5i16,
            crate::wire_words::px(4) + (crate::wire_words::px(1) / 16),
            crate::wire_words::px(1) / 4,
        ),
    ];
    for (row, xh, dxhdy) in offsets {
        partial_tri_words.extend(
            crate::wire_words::EdgeWords {
                lft: true,
                yl: crate::wire_words::line(row + 1),
                ym: crate::wire_words::line(row + 1),
                yh: crate::wire_words::line(row),
                xl: crate::wire_words::px(10),
                xh,
                dxhdy,
                xm: crate::wire_words::px(10),
                ..crate::wire_words::EdgeWords::zeroed()
            }
            .words(0, RAW_TRIANGLE_BASE_EDGE),
        );
    }

    // Control: run member 0 alone to capture the exact partial coverage counts.
    let mut control = Differential::new();
    control.packet(partial_tri_words.clone());
    let control_hidden = control
        .backend
        .color_targets
        .as_ref()
        .expect("control registry")
        .hidden_coverage();
    let mut expected_counts = Vec::new();
    for (row, _, _) in offsets {
        let addr = BASE + ((row as u32) * W + 4) * 2;
        let mut vis_bytes = [0u8; 2];
        RdramView::from_storage(&control.rdram)
            .copy_logical_bytes(RdramAddr::from_offset(addr), &mut vis_bytes);
        let vis = u16::from_be_bytes(vis_bytes);
        let count = control_hidden.rgba16_coverage(addr, vis).count();
        expected_counts.push((addr, vis, count));
    }
    let observed_set: Vec<u8> = expected_counts.iter().map(|&(_, _, c)| c).collect();
    assert_eq!(
        observed_set,
        vec![2, 4, 5, 7],
        "fixture must exercise exact partial coverage counts 2, 4, 5, and 7"
    );

    // Run member 0 followed by a shifted RGBA16 fill touching only row H-1
    // (outside rows 0..4 of SHIFTED) in the SAME task batch.
    let mut differential = Differential::new();
    differential.task_batch(vec![
        partial_tri_words,
        fill_words(2, SHIFTED, 0xf801_f801, (0, H - 1, W - 1, H - 1)),
    ]);
    let hidden = differential
        .backend
        .color_targets
        .as_ref()
        .expect("registry")
        .hidden_coverage();
    for (addr, vis, expected) in expected_counts {
        let mut actual_bytes = [0u8; 2];
        RdramView::from_storage(&differential.rdram)
            .copy_logical_bytes(RdramAddr::from_offset(addr), &mut actual_bytes);
        assert_eq!(
            u16::from_be_bytes(actual_bytes),
            vis,
            "visible pixel at {addr:#x} must match control after shifted RGBA16 supersession"
        );
        assert_eq!(
            hidden.rgba16_coverage(addr, vis).count(),
            expected,
            "hidden coverage at {addr:#x} must survive shifted RGBA16 supersession"
        );
    }
}

/// B3 regression: clearing a Z-buffer through RGBA16 key A, then publishing a
/// shifted key B whose host-configured footprint overlaps A while its actual
/// writes lie strictly outside A, must preserve A's Z-buffer clear for later
/// depth-tested draws.
#[test]
fn depth_buffer_clear_survives_aliased_color_write_outside_z_footprint() {
    const COLOR_BUF: u32 = BASE + 0x0400;
    let mut differential = Differential::new();

    // 1. Clear Z-buffer at BASE to far depth (0xfffc) via RGBA16 FillRect.
    //    Also clear COLOR_BUF to black (0x0001).
    differential.packet(fill_words(2, BASE, 0xfffc_fffc, (0, 0, W - 1, H - 1)));
    differential.packet(fill_words(2, COLOR_BUF, 0x0001_0001, (0, 0, W - 1, H - 1)));

    // 2. Publish SHIFTED (BASE + 2*W*2, overlapping BASE rows 2..H) writing
    //    ONLY rows H-2..=H-1 of SHIFTED, which lie strictly PAST BASE's end.
    differential.packet(fill_words(
        2,
        SHIFTED,
        0x07c1_07c1,
        (0, H - 2, W - 1, H - 1),
    ));

    // 3. Draw a depth-tested triangle (Z_CMP | Z_UPD | DepthSource::Primitive,
    //    prim_depth = 0x4000 < 0xfffc) into COLOR_BUF with SetZImage(BASE).
    //    If BASE's depth surface was erroneously discarded on SHIFTED's
    //    footprint overlap, depth would re-seed to 0 and reject the triangle!
    let mut depth_tri = Vec::new();
    // Z_SOURCE_SEL (1<<2) | Z_CMP (1<<4) | Z_UPD (1<<5) | G_RM_ZB_OPA_SURF
    depth_tri.extend(set_other_mode(0, 0x0f0a_0034));
    depth_tri.extend(set_combine(0x00ff_ffff, 0xfffd_f6db));
    depth_tri.extend(set_prim_color(0, 0, 0xff20_20ff));
    depth_tri.extend([word(0x2e, 0), 0x4000_0000]); // SetPrimDepth(z=0x4000, dz=0)
    depth_tri.extend([word(0x3e, 0), BASE]); // SetZImage(BASE)
    depth_tri.extend(set_color_image(2, COLOR_BUF));
    depth_tri.extend(flat_triangle_in_target_words());
    differential.packet(depth_tri);

    // Verify COLOR_BUF matches ReferenceBackend byte-for-byte AND was modified
    // (proving the 0xfffc Z-buffer clear survived supersession).
    let mut ref_color = vec![0u8; (W * H * 2) as usize];
    let mut wgpu_color = vec![0u8; (W * H * 2) as usize];
    RdramView::from_storage(&differential.reference_rdram)
        .copy_logical_bytes(RdramAddr::from_offset(COLOR_BUF), &mut ref_color);
    RdramView::from_storage(&differential.rdram)
        .copy_logical_bytes(RdramAddr::from_offset(COLOR_BUF), &mut wgpu_color);
    assert_eq!(
        wgpu_color, ref_color,
        "depth-tested draw after non-overlapping aliased write must match ReferenceBackend"
    );
    let black: Vec<u8> = (0..(W * H)).flat_map(|_| 0x0001u16.to_be_bytes()).collect();
    assert_ne!(
        wgpu_color, black,
        "depth-tested triangle must pass against preserved 0xfffc Z-buffer clear"
    );
}

#[test]
fn field_clear_preserves_triangle_depth_in_task_shadows() {
    const COLOR: u32 = BASE + 0x400;
    let draw = |depth: u32, color| {
        let mut words = vec![word(0x2d, 0), (W << 14) | (H << 2)];
        words.extend(set_other_mode(0, 0x0f0a_0034));
        words.extend(set_combine(0x00ff_ffff, 0xfffd_f6db));
        words.extend(set_prim_color(0, 0, color));
        words.extend([word(0x2e, 0), depth << 16, word(0x3e, 0), BASE]);
        words.extend(set_color_image(2, COLOR));
        words.extend(flat_triangle_in_target_words());
        words
    };
    for prior_target in [false, true] {
        let mut diff = Differential::new();
        let full = (0, 0, W - 1, H - 1);
        diff.packet(fill_words(2, BASE, 0xfffc_fffc, full));
        diff.packet(fill_words(2, COLOR, 0x0001_0001, full));
        diff.packet(draw(0x2000, 0x00ff_00ff));
        let mut clear = vec![word(0x2d, 0), (2 << 24) | (W << 14) | (H << 2)];
        clear.extend(fill_words(2, BASE, 0xfffc_fffc, full));
        if prior_target {
            clear.extend(fill_words(2, COLOR, 0x0001_0001, (0, 0, 1, 0)));
        }
        diff.task_batch(vec![clear, draw(0x5000, 0xff00_00ff)]);
        for (y, expected) in [(0, 0xf801u16), (1, 0x07c1), (2, 0xf801)] {
            let addr = RdramAddr::from_offset(COLOR + (y * W + 3) * 2);
            for memory in [&diff.reference_rdram, &diff.rdram] {
                let mut pixel = [0; 2];
                RdramView::from_storage(memory).copy_logical_bytes(addr, &mut pixel);
                assert_eq!(u16::from_be_bytes(pixel), expected, "prior={prior_target}, row={y}");
            }
        }
    }
}

/// B3 in-batch regression: when an ordered CPU accumulator flushes a depth-free
/// triangle on shifted key B whose actual written rows lie strictly outside
/// RGBA16 Z-buffer A, `install_prepared_owned_task_shadow` must sync only the
/// accumulator's actual written rectangles so the next depth-tested member in
/// the same task batch still sees A's preserved `0xfffc` Z-buffer clear.
#[test]
fn depth_buffer_clear_survives_in_batch_ordered_cpu_triangle_outside_z_footprint() {
    const COLOR_BUF: u32 = BASE + 0x0400;
    let mut differential = Differential::new();

    // 1. Establish resident Z-buffer clear (0xfffc) at BASE and black COLOR_BUF.
    differential.packet(fill_words(2, BASE, 0xfffc_fffc, (0, 0, W - 1, H - 1)));
    differential.packet(fill_words(2, COLOR_BUF, 0x0001_0001, (0, 0, W - 1, H - 1)));

    // 2. Single task batch:
    //    - Member 0: depth-free triangle on SHIFTED covering ONLY rows H-2..H
    //      (strictly past BASE's end), taking the ordered CPU accumulator path.
    //    - Member 1: depth-tested triangle into COLOR_BUF with SetZImage(BASE)
    //      and prim_depth = 0x4000 < 0xfffc.
    let mut shifted_tri = Vec::new();
    shifted_tri.extend(set_other_mode(0, 0x0f0a_0000));
    shifted_tri.extend(set_combine(0x00ff_ffff, 0xfffd_f6db));
    shifted_tri.extend(set_prim_color(0, 0, 0x20ff_20ff));
    shifted_tri.extend(set_color_image(2, SHIFTED));
    shifted_tri.extend(
        crate::wire_words::EdgeWords {
            lft: true,
            yl: crate::wire_words::line(H as i16),
            ym: crate::wire_words::line(H as i16),
            yh: crate::wire_words::line((H - 2) as i16),
            xl: crate::wire_words::px(10),
            xh: crate::wire_words::px(2),
            xm: crate::wire_words::px(10),
            ..crate::wire_words::EdgeWords::zeroed()
        }
        .words(0, RAW_TRIANGLE_BASE_EDGE),
    );

    let mut depth_tri = Vec::new();
    depth_tri.extend(set_other_mode(0, 0x0f0a_0034));
    depth_tri.extend(set_combine(0x00ff_ffff, 0xfffd_f6db));
    depth_tri.extend(set_prim_color(0, 0, 0xff20_20ff));
    depth_tri.extend([word(0x2e, 0), 0x4000_0000]);
    depth_tri.extend([word(0x3e, 0), BASE]);
    depth_tri.extend(set_color_image(2, COLOR_BUF));
    depth_tri.extend(flat_triangle_in_target_words());

    differential.task_batch(vec![shifted_tri, depth_tri]);

    let mut ref_color = vec![0u8; (W * H * 2) as usize];
    let mut wgpu_color = vec![0u8; (W * H * 2) as usize];
    RdramView::from_storage(&differential.reference_rdram)
        .copy_logical_bytes(RdramAddr::from_offset(COLOR_BUF), &mut ref_color);
    RdramView::from_storage(&differential.rdram)
        .copy_logical_bytes(RdramAddr::from_offset(COLOR_BUF), &mut wgpu_color);
    assert_eq!(
        wgpu_color, ref_color,
        "in-batch depth-tested draw after ordered-CPU aliased write outside Z must match ReferenceBackend"
    );
    let black: Vec<u8> = (0..(W * H)).flat_map(|_| 0x0001u16.to_be_bytes()).collect();
    assert_ne!(
        wgpu_color, black,
        "in-batch depth-tested triangle must pass against preserved 0xfffc Z-buffer clear"
    );
}

/// B4 regression: a compute-eligible multi-target packet containing overlapping
/// A -> B textured triangles must be explicitly refused by deferred compute
/// admission (`ExactAdmissionRejected(SupersededTargetInSegment)`), then fall
/// back to the ordered CPU path and match ReferenceBackend byte-for-byte.
#[test]
fn deferred_compute_refuses_multi_target_aliased_packet_and_preserves_prior_writes() {
    let mut differential = Differential::new();
    // Seed durable BASE and SHIFTED targets and load TMEM so textured triangles
    // are compute-eligible.
    differential.packet(fill_words(2, BASE, 0x0001_0001, (0, 0, W - 1, H - 1)));
    differential.packet(fill_words(2, SHIFTED, 0x003f_003f, (0, 0, W - 1, H - 1)));

    // Load a 16x16 RGBA16 texture into TMEM on both backends.
    let mut tmem_words = Vec::new();
    let tex_addr = BASE + 0x0800;
    let tex_bytes: Vec<u8> = (0..(16 * 16))
        .flat_map(|i| (((i as u16).wrapping_mul(0x0421) | 1)).to_be_bytes())
        .collect();
    RdramViewMut::from_storage(&mut differential.reference_rdram)
        .write_logical_bytes(RdramAddr::from_offset(tex_addr), &tex_bytes);
    RdramViewMut::from_storage(&mut differential.rdram)
        .write_logical_bytes(RdramAddr::from_offset(tex_addr), &tex_bytes);
    tmem_words.extend(set_texture_image(0, 2, 16, tex_addr));
    tmem_words.extend(set_tile(0, 2, 0));
    tmem_words.extend([word(LOAD_BLOCK, 0), (255 << 12) | 512]);
    // Also populate the TLUT half of TMEM (0x800..) since full_coverage_triangle_packet_words
    // enables G_TT_RGBA16.
    tmem_words.extend(set_texture_image(0, 2, 16, tex_addr));
    tmem_words.extend([word(0x35, (2 << 19) | 0x100), 1 << 24]);
    tmem_words.extend([word(0x30, 0), (1 << 24) | ((255 << 2) << 12)]);
    tmem_words.extend([word(0x35, (2 << 19) | (4 << 9)), (4 << 14) | (4 << 4)]);
    tmem_words.extend(set_tile_size_words(0, 15 << 2, 15 << 2));
    differential.packet(tmem_words);

    // Build a single compute-eligible multi-target packet: textured triangle
    // into BASE followed by textured triangle into overlapping SHIFTED.
    let tri_base = full_coverage_triangle_packet_words();
    let mut multi_target = tri_base.clone();
    multi_target.extend(set_color_image(2, SHIFTED));
    // Re-emit the same compute-eligible textured triangle onto SHIFTED.
    let tri_tail: Vec<u32> = tri_base
        .iter()
        .copied()
        .skip_while(|&w| !matches!((w >> 24) & 0x3f, 0x08..=0x0f))
        .collect();
    assert!(
        !tri_tail.is_empty(),
        "full_coverage_triangle_packet_words must contain a RawTriangle command"
    );
    multi_target.extend(tri_tail);

    // Enable task compute and verify both the planning candidate disposition
    // AND the exact `SupersededTargetInSegment` refusal on deferred admission.
    differential.backend.set_task_compute_raster_enabled(true);
    let planned = differential
        .backend
        .plan_raw_dpc_task_batch(vec![
            differential
                .session
                .plan_request(capture(multi_target.clone())),
        ])
        .unwrap();
    assert_eq!(
        differential
            .backend
            .pending_raw_dpc_task_batch
            .as_ref()
            .unwrap()
            .members[0]
            .execution,
        PlannedTaskExecution::ComputeCandidate,
        "multi-target textured triangle packet must reach ComputeCandidate planning"
    );
    let read_capture = differential.capture_reads(&planned[0]);
    let bound = differential
        .session
        .finalize_and_submit(planned.into_iter().next().unwrap(), read_capture)
        .unwrap();
    let carry_in = differential
        .backend
        .pending_raw_dpc_task_batch
        .as_ref()
        .unwrap()
        .members[0]
        .carry_in;
    let mut batch = crate::targets::ColorTargetExecutionBatch::new();
    let mut pool = TaskGuestReadCapturePool::default();
    let earlier = VecDeque::new();
    let disposition = super::super::execute::admit_task_compute_member(
        &differential.backend.coordinator,
        None,
        bound,
        carry_in,
        &mut differential.backend.color_targets,
        differential.backend.configured_target_extent,
        differential.backend.probes.project_gpu_tmem,
        &mut batch,
        &mut pool,
        &earlier,
    )
    .unwrap();
    let bound = match disposition {
        super::super::execute::TaskComputeDisposition::Cpu {
            bound,
            reason:
                super::super::execute::TaskComputeCpuReason::ExactAdmissionRejected(
                    TaskComputeAdmissionRefusal::SupersededTargetInSegment,
                ),
        } => bound,
        super::super::execute::TaskComputeDisposition::Cpu { reason, .. } => {
            panic!("expected ExactAdmissionRejected(SupersededTargetInSegment), got Cpu({reason:?})")
        }
        super::super::execute::TaskComputeDisposition::Compute(_) => {
            panic!("multi-target aliased packet must not be admitted for deferred compute")
        }
    };

    // Execute the full task batch with task compute enabled and confirm the
    // CPU fallback preserves BASE's prior writes and matches ReferenceBackend.
    differential.reference_packet(&multi_target);
    let submission = bound.submission();
    let prepared = differential
        .backend
        .execute_raw_dpc_task_batch(vec![bound])
        .unwrap();
    let staged = differential
        .backend
        .staged_guest_render_target_writes(submission);
    let staged_ranges: Vec<_> = staged
        .iter()
        .map(|w| match w.access().region() {
            fn64_render_ir::ResourceRegion::Rdram { range, .. } => range,
            other => panic!("expected RDRAM write, got {other:?}"),
        })
        .collect();
    let committed = differential
        .session
        .commit_guest_render_target_writes(prepared.into_iter().next().unwrap(), staged)
        .unwrap();
    let payloads = differential
        .backend
        .committed_guest_render_target_bytes(submission);
    for (range, bytes) in staged_ranges.iter().zip(payloads.iter()) {
        RdramViewMut::from_storage(&mut differential.rdram)
            .write_logical_bytes(RdramAddr::from_offset(range.start().get()), bytes);
    }
    let mut fabric = admitted_fabric();
    let token = fabric.pending_dpc_submission().unwrap().token;
    let ready = fabric.prepare_dpc_commit(token).unwrap();
    differential
        .backend
        .publish_raw_dpc(differential.session.seal_publication(committed, ready).unwrap());
    differential.assert_rdram_matches_reference("after compute-refused multi-target aliased packet");
    differential.assert_residents_match_reference();
}

#[test]
fn guest_initialized_z_image_controls_depth_without_a_color_clear_of_z() {
    const Z: u32 = BASE + 0x400;
    let mut differential = Differential::new();
    let depth = [0xff, 0xfc, 0, 0].repeat((W * H / 2) as usize);
    for storage in [&mut differential.rdram, &mut differential.reference_rdram] {
        RdramViewMut::from_storage(storage).write_logical_bytes(RdramAddr::from_offset(Z), &depth);
    }
    let mut clear = vec![word(0x3e, 0), Z];
    clear.extend(fill_words(2, BASE, 0x0001_0001, (0, 0, W - 1, H - 1)));
    differential.packet(clear);

    let mut draw = Vec::new();
    draw.extend(set_other_mode(0, 0x0f0a_0030));
    draw.extend(set_combine(0x00ff_ffff, 0xfffd_f6db));
    let mut edges = flat_triangle_in_target_words();
    edges[0] |= 1 << 24;
    for (color, z) in [(0x00f8_00ff, 0x2000_0000), (0xf800_00ff, 0x5000_0000)] {
        draw.extend(set_prim_color(0, 0, color));
        draw.extend(edges);
        draw.extend([z, 0, 0, 0]);
    }
    differential.packet(draw);
    differential.assert_rdram_matches_reference("guest Z alternates far and near");
    let mut pixels = [0; 4];
    RdramView::from_storage(&differential.rdram)
        .copy_logical_bytes(RdramAddr::from_offset(BASE + 4), &mut pixels);
    assert_eq!(pixels, [0x07, 0xc1, 0, 1]);
}
