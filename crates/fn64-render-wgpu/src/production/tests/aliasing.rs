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
