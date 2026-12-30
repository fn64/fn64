//! Depth images whose configured extent runs past the end of RDRAM (#380), and
//! the guest bytes a depth draw may change.
//!
//! Every sequence runs on the adapterless CPU path and on the deferred GPU
//! path, against `fn64-render-reference` over the same initial memory. The
//! whole guest Z footprint is compared, so a write to a cell no command
//! touched fails even when both framebuffers agree.

use super::*;
use crate::targets::ColorTargetExtent;

const W: u32 = 16;
const H: u32 = 8;
const ROW_BYTES: u32 = W * 2;
const COLOR: u32 = TARGET_ADDRESS;
const NARROW_COLOR: u32 = 0x3000;
/// Six whole Z rows stay in RDRAM of the eight the target height configures.
const RESIDENT_ROWS: u32 = 6;
const Z: u32 = LAYOUT_BYTES - RESIDENT_ROWS * ROW_BYTES;
/// A Z image that fits at the configured height, so its draws may run on the
/// GPU.
const BACKED_Z: u32 = 0x3800;

const FAR: u32 = 0x5000;
const MID: u32 = 0x3000;
const NEAR: u32 = 0x1000;
const RED: u32 = 0xf800_00ff;
const GREEN: u32 = 0x00f8_00ff;
const BLUE: u32 = 0x0000_f8ff;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DepthUse {
    /// `Z_CMP`
    Compare,
    /// `Z_CMP | Z_UPD`
    Update,
    /// `Z_UPD`
    Replace,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Lane {
    Cpu,
    DeferredGpu,
}

const LANES: [Lane; 2] = [Lane::Cpu, Lane::DeferredGpu];

fn color_image(address: u32, width: u32) -> [u32; 2] {
    [(0x3f << 24) | (2 << 19) | (width - 1), address]
}

fn prologue(z: u32) -> Vec<u32> {
    vec![0x2d << 24, ((W * 4) << 12) | (H * 4), 0x3e << 24, z]
}

fn fill(address: u32, value: u16, rows: core::ops::Range<u32>) -> Vec<u32> {
    let mut words = prologue(address);
    words.extend(color_image(address, W));
    words.extend([
        0x2f30_0000,
        0,
        0x37 << 24,
        (u32::from(value) << 16) | u32::from(value),
        (0x36 << 24) | (((W - 1) * 4) << 12) | ((rows.end - 1) * 4),
        rows.start * 4,
    ]);
    words
}

fn clear_z(z: u32, rows: core::ops::Range<u32>) -> Vec<u32> {
    fill(z, 0xfffc, rows)
}

/// A flat box over all columns of `rows` at constant depth.
#[derive(Copy, Clone)]
struct Draw {
    color: u32,
    width: u32,
    z: u32,
    depth: DepthUse,
    prim: u32,
    rows: (u32, u32),
    at: u32,
}

impl Draw {
    fn words(self) -> Vec<u32> {
        let (y0, y1) = self.rows;
        let mut words = prologue(self.z);
        words.extend(color_image(self.color, self.width));
        // G_CC_PRIMITIVE, 1-cycle, full coverage.
        words.extend([(0x3c << 24) | 0x00ff_ffff, 0xfffd_f6db]);
        let depth = match self.depth {
            DepthUse::Compare => 1 << 4,
            DepthUse::Update => (1 << 4) | (1 << 5),
            DepthUse::Replace => 1 << 5,
        };
        words.extend([0x2f00_0030, depth | (2 << 8)]);
        words.extend([0x3a << 24, self.prim]);
        words.extend([
            (0x09 << 24) | (1 << 23) | (y1 * 4),
            ((y1 * 4) << 16) | (y0 * 4),
            self.width << 16,
            0,
            0,
            0,
            self.width << 16,
            0,
            self.at << 16,
            0,
            0,
            0,
        ]);
        words
    }
}

fn draw(z: u32, depth: DepthUse, prim: u32, rows: (u32, u32), at: u32) -> Draw {
    Draw {
        color: COLOR,
        width: W,
        z,
        depth,
        prim,
        rows,
        at,
    }
}

fn narrow(draw: Draw) -> Draw {
    Draw {
        color: NARROW_COLOR,
        width: W / 2,
        ..draw
    }
}

/// A backend and its guest memory, driven the way the ABI drives them: stale
/// guest ranges sync before a captured read, and before an external write.
struct Guest {
    backend: WgpuBackend,
    session: RawDpcAbiSession,
    rdram: Vec<u8>,
}

impl Guest {
    fn new(lane: Lane, rdram: Vec<u8>) -> Self {
        let (mut backend, session) = WgpuBackend::try_new_with_knobs(&crate::WgpuKnobs {
            dpc_readback_mode: crate::DpcReadbackMode::DeferredGpuResident,
            ..Default::default()
        })
        .unwrap();
        match lane {
            Lane::Cpu => {
                backend.disable_adapterless_gpu_diagnostic();
                backend.resize(W, H);
            }
            Lane::DeferredGpu => configure_extent(&mut backend, W, H),
        }
        Self {
            backend,
            session,
            rdram,
        }
    }

    fn sync(&mut self, start: u32, end: u32) {
        let range = fn64_render_ir::PhysicalRange::try_new(start, end).unwrap();
        self.backend
            .sync_gpu_resident_rdram_range(range, &mut self.rdram)
            .unwrap();
    }

    fn external_write(&mut self, start: u32, bytes: &[u8]) {
        let end = start + bytes.len() as u32;
        self.sync(start, end);
        let range = fn64_render_ir::PhysicalRange::try_new(start, end).unwrap();
        self.backend.invalidate_gpu_resident_rdram_range(range);
        write(&mut self.rdram, start, bytes);
    }

    fn run(&mut self, words: Vec<u32>) -> Result<(), String> {
        let request = self.session.plan_request(capture(words));
        let planned = self
            .backend
            .plan_raw_dpc(request)
            .map_err(|e| e.to_string())?;
        let bound = self.bind(planned);
        let prepared = self
            .backend
            .execute_raw_dpc(bound)
            .map_err(|e| e.to_string())?;
        self.publish(prepared);
        Ok(())
    }

    fn run_batch(&mut self, packets: &[Vec<u32>]) -> Result<(), String> {
        let requests = packets
            .iter()
            .map(|words| self.session.plan_request(capture(words.clone())))
            .collect();
        let planned = self
            .backend
            .plan_raw_dpc_task_batch(requests)
            .map_err(|e| e.to_string())?;
        let bounds = planned
            .into_iter()
            .map(|member| self.bind(member))
            .collect();
        let prepared = self
            .backend
            .execute_raw_dpc_task_batch(bounds)
            .map_err(|e| e.to_string())?;
        for member in prepared {
            self.publish(member);
        }
        self.backend.take_raw_dpc_task_batch_execution_mechanism();
        Ok(())
    }

    fn bind(
        &mut self,
        planned: fn64_render::PlannedRawDpcSubmission,
    ) -> fn64_render::BoundSubmittedRawDpc {
        let ranges: Vec<_> = planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| read.range())
            .collect();
        for range in &ranges {
            self.sync(range.start().get(), range.end());
        }
        let reads = planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|r| {
                let range = r.range();
                CapturedGuestRead::try_new(*r, read(&self.rdram, range.start().get(), range.end()))
                    .unwrap()
            })
            .collect();
        self.session
            .finalize_and_submit(planned, DeferredGuestReadCapture::new(reads))
            .unwrap()
    }

    fn publish(&mut self, prepared: fn64_render::BackendPreparedRawDpc) {
        let submission = prepared.submission();
        let staged = self.backend.staged_guest_render_target_writes(submission);
        let payloads = self.backend.committed_guest_render_target_bytes(submission);
        for (staged, bytes) in staged.iter().zip(&payloads) {
            let fn64_render_ir::ResourceRegion::Rdram { range, .. } = staged.access().region()
            else {
                panic!("expected an RDRAM write");
            };
            write(&mut self.rdram, range.start().get(), bytes);
        }
        let committed = self
            .session
            .commit_guest_render_target_writes(prepared, staged)
            .unwrap();
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = self.session.seal_publication(committed, ready).unwrap();
        self.backend.publish_raw_dpc(capsule);
    }

    fn durable_depth(
        &self,
        address: u32,
    ) -> Option<(ColorTargetExtent, Vec<crate::targets::DepthCell>)> {
        self.backend
            .color_targets()?
            .depth_at(address)
            .map(|(extent, cells)| (extent, cells.to_vec()))
    }
}

struct Reference {
    backend: fn64_render_reference::ReferenceBackend,
    rdram: Vec<u8>,
}

impl Reference {
    fn new(rdram: Vec<u8>) -> Self {
        let mut backend = fn64_render_reference::ReferenceBackend::new();
        backend
            .create(&fn64_render::RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        Self { backend, rdram }
    }

    fn run(&mut self, words: &[u32]) {
        for (index, word) in words.iter().enumerate() {
            let at = COMMAND_START as usize + index * 4;
            self.rdram[at..at + 4].copy_from_slice(&word.to_ne_bytes());
        }
        let end = COMMAND_START + words.len() as u32 * 4;
        self.backend
            .process_rdp_commands(&mut self.rdram, COMMAND_START, end, COLOR, true)
            .unwrap();
    }
}

fn read(rdram: &[u8], start: u32, end: u32) -> Vec<u8> {
    let mut bytes = vec![0; (end - start) as usize];
    fn64_runtime::RdramView::from_storage(rdram)
        .copy_logical_bytes(fn64_runtime::RdramAddr::from_offset(start), &mut bytes);
    bytes
}

fn write(rdram: &mut [u8], start: u32, bytes: &[u8]) {
    fn64_runtime::RdramViewMut::from_storage(rdram)
        .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(start), bytes);
}

/// Every halfword above the command buffer is distinct, so any stray write
/// shows.
fn sentinel_memory() -> Vec<u8> {
    let mut rdram = vec![0; LAYOUT_BYTES as usize];
    let bytes: Vec<u8> = (COLOR..LAYOUT_BYTES)
        .step_by(2)
        .flat_map(|at| (0x4001 | (at as u16)).to_be_bytes())
        .collect();
    write(&mut rdram, COLOR, &bytes);
    rdram
}

#[derive(Clone)]
enum Step {
    Dpc(Vec<u32>),
    Batch(Vec<Vec<u32>>),
    Sync,
    ExternalWrite(u32, Vec<u8>),
}

fn assert_guest_matches_reference(name: &str, steps: &[Step]) {
    for lane in LANES {
        let mut guest = Guest::new(lane, sentinel_memory());
        let mut reference = Reference::new(sentinel_memory());
        for (index, step) in steps.iter().enumerate() {
            match step {
                Step::Dpc(words) => {
                    guest
                        .run(words.clone())
                        .unwrap_or_else(|error| panic!("{name} {lane:?} step {index}: {error}"));
                    reference.run(words);
                }
                Step::Batch(packets) => {
                    guest
                        .run_batch(packets)
                        .unwrap_or_else(|error| panic!("{name} {lane:?} step {index}: {error}"));
                    packets.iter().for_each(|words| reference.run(words));
                }
                Step::Sync => guest.sync(COLOR, LAYOUT_BYTES),
                Step::ExternalWrite(start, bytes) => {
                    guest.external_write(*start, bytes);
                    write(&mut reference.rdram, *start, bytes);
                }
            }
        }
        guest.sync(COLOR, LAYOUT_BYTES);
        let (ours, theirs) = (
            read(&guest.rdram, COLOR, LAYOUT_BYTES),
            read(&reference.rdram, COLOR, LAYOUT_BYTES),
        );
        for (at, (ours, theirs)) in ours.chunks(2).zip(theirs.chunks(2)).enumerate() {
            let address = COLOR + at as u32 * 2;
            assert_eq!(ours, theirs, "{name} {lane:?}: guest halfword {address:#x}");
        }
    }
}

fn pixel(rdram: &[u8], address: u32) -> u16 {
    let bytes = read(rdram, address, address + 2);
    u16::from_be_bytes([bytes[0], bytes[1]])
}

#[test]
fn draws_whose_z_rows_are_resident_match_the_reference() {
    use DepthUse::{Compare, Update};
    for z in [Z, BACKED_Z] {
        let packets = [
            clear_z(z, 0..RESIDENT_ROWS),
            fill(COLOR, 0x0001, 0..H),
            draw(z, Update, RED, (0, RESIDENT_ROWS), MID).words(),
            draw(z, Compare, GREEN, (1, 3), NEAR).words(),
            draw(z, Compare, BLUE, (3, 5), FAR).words(),
            // The compares left MID in memory, so this still passes in rows 1..3.
            draw(z, Update, BLUE, (2, RESIDENT_ROWS), 0x2000).words(),
        ];
        let split: Vec<_> = packets.iter().cloned().map(Step::Dpc).collect();
        assert_guest_matches_reference("split", &split);
        assert_guest_matches_reference("one packet", &[Step::Dpc(packets.concat())]);

        let mut guest = Guest::new(Lane::Cpu, sentinel_memory());
        for packet in &packets[..5] {
            guest.run(packet.clone()).unwrap();
        }
        let row = |y: u32| pixel(&guest.rdram, COLOR + y * ROW_BYTES);
        assert_eq!(row(0), 0xf801, "the update draws");
        assert_eq!(row(1), 0x07c1, "a nearer compare-only draw passes");
        assert_eq!(row(3), 0xf801, "a farther compare-only draw is hidden");
        assert_eq!(
            row(RESIDENT_ROWS),
            0x0001,
            "rows past the draw keep the clear"
        );
    }
}

/// R1-02: a compare must not create, grow or replace the durable depth image,
/// and must not cost the next draw its guest Z.
#[test]
fn compare_only_draw_leaves_the_durable_depth_extent_alone() {
    use DepthUse::{Compare, Update};
    for z in [Z, BACKED_Z] {
        let clear = clear_z(z, 0..RESIDENT_ROWS);
        let wide_compare = draw(z, Compare, GREEN, (0, RESIDENT_ROWS), NEAR);
        let narrow_update = |at| narrow(draw(z, Update, RED, (0, 4), at));

        for lane in LANES {
            let mut guest = Guest::new(lane, sentinel_memory());
            guest.run(wide_compare.words()).unwrap();
            assert_eq!(
                guest.durable_depth(z),
                None,
                "{lane:?} {z:#x}: a compare created depth"
            );

            guest
                .run([clear.clone(), narrow_update(MID).words()].concat())
                .unwrap();
            guest.sync(COLOR, LAYOUT_BYTES);
            let before = guest.durable_depth(z).unwrap();
            guest.run(wide_compare.words()).unwrap();
            assert_eq!(guest.durable_depth(z).unwrap(), before, "{lane:?} {z:#x}");
        }

        // Same packet: the longer compare must not lengthen the staged update.
        let mut guest = Guest::new(Lane::Cpu, sentinel_memory());
        guest
            .run([narrow_update(MID).words(), wide_compare.words()].concat())
            .unwrap();
        let (extent, _) = guest.durable_depth(z).unwrap();
        assert_eq!((extent.width(), extent.height()), (W / 2, H), "{z:#x}");

        assert_guest_matches_reference(
            "narrow update after sync and wide compare",
            &[
                Step::Dpc(clear),
                Step::Dpc(narrow_update(FAR).words()),
                Step::Sync,
                Step::Dpc(wide_compare.words()),
                Step::Sync,
                Step::Dpc(narrow_update(MID).words()),
                Step::Sync,
                Step::Dpc(wide_compare.words()),
                Step::Dpc(narrow_update(NEAR).words()),
            ],
        );
    }
}

/// A wide compare on a backed Z image caches a GPU attachment. The narrow
/// update after it must still run on the GPU.
#[cfg(feature = "host-gpu-tests")]
#[test]
fn compare_only_draw_does_not_force_a_narrow_update_to_the_cpu() {
    use crate::targets::rdp_raster::{session::GpuZHostSyncState, ZBufferKey};
    for z in [Z, BACKED_Z] {
        let mut guest = Guest::new(Lane::DeferredGpu, sentinel_memory());
        guest
            .run(draw(z, DepthUse::Compare, GREEN, (0, 4), NEAR).words())
            .unwrap();
        guest.sync(COLOR, LAYOUT_BYTES);
        guest
            .run(narrow(draw(z, DepthUse::Update, RED, (0, 4), 0)).words())
            .unwrap();
        let key = ZBufferKey::try_new(
            fn64_render_ir::PhysicalAddress::try_new(z).unwrap(),
            ColorTargetExtent::try_new(W / 2, H).unwrap(),
        )
        .unwrap();
        assert!(
            matches!(
                guest.backend.gpu_rdp_z_host_sync_state(key),
                Some(GpuZHostSyncState::DirtyOnGpu(_))
            ),
            "Z {z:#x}"
        );
    }
}

/// R1-01: reuse after a sync and a partial clear changes only the cleared and
/// drawn cells. The rest hold, in turn, bytes no RDP command wrote, triangle Z
/// from before and after a sync, and bytes a DMA wrote.
#[test]
fn partial_clear_and_reuse_after_sync_preserve_every_other_depth_cell() {
    use DepthUse::Update;
    for z in [Z, BACKED_Z] {
        let top = |prim, at| Step::Dpc(draw(z, Update, prim, (0, 2), at).words());
        let reuse = [
            Step::Dpc(clear_z(z, 0..2)),
            top(GREEN, FAR),
            Step::Sync,
            Step::Dpc(clear_z(z, 0..1)),
            top(BLUE, NEAR),
        ];
        assert_guest_matches_reference("untouched guest bytes", &reuse);

        let drawn = [
            Step::Dpc(clear_z(z, 0..RESIDENT_ROWS)),
            Step::Dpc(draw(z, Update, RED, (0, RESIDENT_ROWS), MID).words()),
        ];
        assert_guest_matches_reference("unsynced triangle Z", &[&drawn[..], &reuse].concat());
        let synced = [&drawn[..], &[Step::Sync]].concat();
        assert_guest_matches_reference("synced triangle Z", &[&synced[..], &reuse].concat());
        let dma = Step::ExternalWrite(z + 3 * ROW_BYTES, [0x5a, 0xa6].repeat(W as usize * 2));
        let written = [&synced[..], &[dma]].concat();
        assert_guest_matches_reference("external bytes", &[&written[..], &reuse].concat());
    }
}

/// An update-only draw over memory no RDP command has written yields those
/// cells and nothing else, including a drawn halfword equal to the zero that
/// stands in for unwritten memory.
#[test]
fn drawn_zero_depth_reaches_guest_memory_without_its_neighbours() {
    for (lane, z) in LANES
        .into_iter()
        .flat_map(|lane| [(lane, Z), (lane, BACKED_Z)])
    {
        let mut guest = Guest::new(lane, sentinel_memory());
        let mut expected = read(&guest.rdram, z, LAYOUT_BYTES);
        expected[ROW_BYTES as usize..2 * ROW_BYTES as usize].fill(0);
        guest
            .run(draw(z, DepthUse::Replace, RED, (1, 2), 0).words())
            .unwrap();
        guest.sync(COLOR, LAYOUT_BYTES);
        assert_eq!(
            read(&guest.rdram, z, LAYOUT_BYTES),
            expected,
            "{lane:?} {z:#x}"
        );
    }
}

#[test]
fn rdram_edge_missing_z_reads_zero_and_never_persists_writes() {
    for z in [Z, Z - ROW_BYTES / 2, LAYOUT_BYTES - ROW_BYTES / 2] {
        for depth in [DepthUse::Compare, DepthUse::Update, DepthUse::Replace] {
            assert_guest_matches_reference(
                "short Z",
                &[
                    Step::Dpc(clear_z(z, 0..H)),
                    Step::Dpc(draw(z, depth, RED, (0, H), MID).words()),
                    Step::Dpc(draw(z, DepthUse::Compare, GREEN, (0, H), FAR).words()),
                ],
            );
        }
    }
}

/// Two partial clears without a depth read between them.
#[test]
fn consecutive_partial_clears_both_replace_earlier_triangle_depth() {
    use DepthUse::Update;
    for z in [Z, BACKED_Z] {
        assert_guest_matches_reference(
            "consecutive partial clears",
            &[
                Step::Dpc(clear_z(z, 0..RESIDENT_ROWS)),
                Step::Dpc(draw(z, Update, RED, (0, RESIDENT_ROWS), MID).words()),
                Step::Dpc(clear_z(z, 0..1)),
                Step::Dpc(clear_z(z, 3..4)),
                Step::Dpc(draw(z, Update, BLUE, (0, RESIDENT_ROWS), FAR).words()),
            ],
        );
        let draw_then_clear = [
            draw(z, Update, RED, (0, RESIDENT_ROWS), MID).words(),
            clear_z(z, 3..4),
        ];
        assert_guest_matches_reference(
            "partial clear closing the packet that drew the depth",
            &[
                Step::Dpc(clear_z(z, 0..RESIDENT_ROWS)),
                Step::Dpc(draw_then_clear.concat()),
                Step::Dpc(draw(z, Update, BLUE, (0, RESIDENT_ROWS), FAR).words()),
            ],
        );
    }
}

/// Generated orders of clears, compares, updates, packet boundaries and syncs.
/// Every resident row is cleared first: Z memory no RDP command wrote compares
/// as zero here, which the reference does not share.
#[test]
fn generated_depth_sequences_match_the_reference() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut pick = |bound: u32| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 32) as u32 % bound
    };
    for case in 0..48 {
        let z = [Z, BACKED_Z][case % 2];
        let mut steps = vec![Step::Dpc(clear_z(z, 0..RESIDENT_ROWS))];
        for _ in 0..10 {
            if pick(4) == 0 {
                steps.push(Step::Sync);
                continue;
            }
            // A third of the draws reach the image through an overlapping base.
            let down = if pick(3) == 0 { 1 + pick(3) } else { 0 };
            let z = z + down * ROW_BYTES / 2;
            let rows_here = RESIDENT_ROWS - down.div_ceil(2);
            let first = pick(rows_here);
            let rows = first..first + 1 + pick(rows_here - first);
            let words = if pick(4) == 0 {
                clear_z(z, rows)
            } else {
                let depth =
                    [DepthUse::Compare, DepthUse::Update, DepthUse::Replace][pick(3) as usize];
                let prim = [RED, GREEN, BLUE][pick(3) as usize];
                let at = 0x800 * (1 + pick(14));
                let wide = draw(z, depth, prim, (rows.start, rows.end), at);
                if pick(3) == 0 {
                    narrow(wide).words()
                } else {
                    wide.words()
                }
            };
            match steps.last_mut() {
                Some(Step::Dpc(packet)) if pick(3) == 0 => packet.extend(words),
                _ => steps.push(Step::Dpc(words)),
            }
        }
        assert_guest_matches_reference(&format!("generated case {case}"), &steps);

        let mut batched: Vec<Step> = Vec::new();
        for step in steps {
            match (step, batched.last_mut()) {
                (Step::Dpc(words), Some(Step::Batch(members))) => members.push(words),
                (Step::Dpc(words), _) => batched.push(Step::Batch(vec![words])),
                (step, _) => batched.push(step),
            }
        }
        assert_guest_matches_reference(&format!("generated batch {case}"), &batched);
    }
}

/// Two Z images one row apart name overlapping memory. Binding the second must
/// not lose what was drawn through the first, whichever of the two is read,
/// redrawn or cleared next.
#[test]
fn z_images_at_overlapping_bases_share_memory() {
    use DepthUse::{Compare, Replace, Update};
    for z in [Z, BACKED_Z] {
        let below = z + ROW_BYTES;
        let first = draw(z, Replace, RED, (0, 1), MID).words();
        let second = draw(below, Replace, GREEN, (0, 1), FAR).words();
        assert_guest_matches_reference(
            "two bases in one packet",
            &[Step::Dpc([first.clone(), second.clone()].concat())],
        );
        let split = [first.clone(), second.clone()];
        assert_guest_matches_reference("two bases", &split.clone().map(Step::Dpc));
        assert_guest_matches_reference("two bases in one batch", &[Step::Batch(split.into())]);

        let through_either = [
            clear_z(z, 0..RESIDENT_ROWS),
            draw(z, Update, RED, (0, 3), MID).words(),
            // Rows 0 and 1 here are rows 1 and 2 above.
            draw(below, Compare, GREEN, (0, 3), FAR).words(),
            draw(below, Update, BLUE, (0, 1), NEAR).words(),
            draw(z, Update, GREEN, (0, 3), 0x2000).words(),
            clear_z(below, 1..2),
            draw(z, Update, BLUE, (0, 3), FAR).words(),
        ];
        assert_guest_matches_reference("rebinding", &through_either.clone().map(Step::Dpc));
        assert_guest_matches_reference("rebinding batch", &[Step::Batch(through_either.to_vec())]);
        assert_guest_matches_reference("rebinding packet", &[Step::Dpc(through_either.concat())]);
    }
}

#[test]
fn rdram_edge_color_preserves_the_resident_prefix() {
    for color in [Z, Z - ROW_BYTES / 2, LAYOUT_BYTES - ROW_BYTES / 2] {
        assert_guest_matches_reference("edge fill", &[Step::Dpc(fill(color, 0xf801, 0..H))]);
        assert_guest_matches_reference("edge partial fill", &[Step::Dpc(fill(color, 0xf801, 1..H))]);
        let mut tri = draw(BACKED_Z, DepthUse::Replace, RED, (0, H), MID).words();
        tri[5] = color;
        if color == Z - ROW_BYTES / 2 {
            let mut backed = draw(BACKED_Z, DepthUse::Replace, RED, (0, RESIDENT_ROWS + 1), MID);
            backed.color = color;
            assert_guest_matches_reference(
                "edge triangle with independently backed depth",
                &[Step::Dpc(backed.words())],
            );
        }
        tri[9] &= !(1 << 5);
        assert_guest_matches_reference("edge triangle", &[Step::Dpc(tri)]);
    }
}

#[test]
fn rdram_edge_depth_keeps_color_and_only_resident_z_writes() {
    for z in [Z, Z - ROW_BYTES / 2] {
        assert_guest_matches_reference(
            "edge depth",
            &[Step::Dpc(draw(z, DepthUse::Replace, RED, (1, H), MID).words())],
        );
    }
}

#[test]
fn raw_noop_block_does_not_change_state_or_hide_next_fill() {
    let mut words = fill(COLOR, 0xf801, 0..H);
    let at = words.len() - 2;
    words.splice(at..at, (0x10..=0x23).chain([0x31]).flat_map(|id| {
        [0, 0x40, 0x80, 0xc0].into_iter().flat_map(move |prefix| {
            [((prefix | id) << 24) | 0x00ff_ffff, 0xe900_0000]
        })
    }));
    assert_guest_matches_reference("raw no-ops", &[Step::Dpc(words)]);
}

#[test]
fn rdram_edge_stride_ignores_image_metadata_on_color_and_z() {
    for height_tag in [1, 2, 239, 319, 511] {
        let mut clear = clear_z(Z, 0..RESIDENT_ROWS);
        let mut triangle = draw(Z, DepthUse::Update, RED, (1, RESIDENT_ROWS), MID).words();
        for words in [&mut clear, &mut triangle] {
            words[4] |= height_tag << 10;
        }
        assert_guest_matches_reference("tagged stride", &[Step::Dpc(clear), Step::Dpc(triangle)]);
    }
}

pub(super) fn compare_edge_rectangles(words: Vec<u32>) {
    assert_guest_matches_reference("rectangle with short Z", &[Step::Dpc(words)]);
}

#[test]
fn external_z_clear_replaces_only_the_written_depth_cells() {
    for z in [Z, BACKED_Z] {
        let far = [0xff, 0xfc].repeat((W * RESIDENT_ROWS) as usize);
        let near_draw = draw(z, DepthUse::Update, GREEN, (0, RESIDENT_ROWS), NEAR);
        let far_draw = draw(z, DepthUse::Update, RED, (0, RESIDENT_ROWS), FAR);
        for rows in [1..3, 0..RESIDENT_ROWS] {
            let start = z + rows.start * ROW_BYTES;
            let len = (rows.end - rows.start) * ROW_BYTES;
            assert_guest_matches_reference(
                "external Z clear between draws",
                &[
                    Step::ExternalWrite(z, far.clone()),
                    Step::Dpc(near_draw.words()),
                    Step::ExternalWrite(start, far[..len as usize].to_vec()),
                    Step::Dpc(far_draw.words()),
                ],
            );
        }
    }
}
