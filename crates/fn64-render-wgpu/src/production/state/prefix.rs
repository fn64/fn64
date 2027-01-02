//! CPU raster lookahead. The first packet is planned again from the real
//! capture and issues its own tickets. Only a validated color accumulator
//! crosses that boundary. TMEM, geometry, effects and the publication order
//! are derived exclusively from the complete packet (see stage_and_report).
use super::*;
use std::sync::mpsc;

#[cfg(test)]
thread_local! {
    static RESUMED_SUFFIX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Retry only at task boundaries. The decision comes from the ordered
// batch's validation result, never from how quickly the worker ran.
#[derive(Default)]
pub(super) struct Policy {
    skip: u8,
    misses: u8,
}

impl Policy {
    pub(super) fn start_batch(
        &mut self,
        pending: Option<Pending>,
        first: &RawDpcPlanRequest,
    ) -> Option<Pending> {
        let Some(pending) = pending else {
            self.skip = self.skip.saturating_sub(1);
            return None;
        };
        if !pending.matches(first) {
            self.record(false);
            return None;
        }
        // Even a hit pays for a private memory image and a second plan.
        // Amortize the fixed cost over two following batches and charge
        // one more per 4 KiB of commands decoded twice.
        let pages = pending.words.len().div_ceil(1024);
        self.skip = 2 + pages.min(4) as u8;
        Some(pending)
    }

    pub(super) fn record(&mut self, reused: bool) {
        if reused {
            self.misses = 0;
        } else {
            self.misses = (self.misses + 1).min(5);
            self.skip = 4 << self.misses;
        }
    }
}

pub(super) struct Pending {
    start: u32,
    words: Vec<u32>,
    invalidations: Vec<PhysicalRange>,
    result: mpsc::Receiver<(Vec<u8>, Option<Box<Raster>>)>,
}

impl Pending {
    fn matches(&self, first: &RawDpcPlanRequest) -> bool {
        let stream = first.capture().submission();
        stream.source() == fn64_render::RawDpcSource::Rdram
            && stream.segments()[0].start() == self.start
            && stream.command_words().starts_with(&self.words)
    }

    pub(super) fn invalidate(&mut self, range: PhysicalRange) {
        self.invalidations.push(range);
    }

    pub(super) fn receive(
        self,
        carry: RawDpcCarryIn,
        storage: &mut Vec<u8>,
    ) -> Option<Box<Raster>> {
        // Prefix and batch are FIFO commands on the same worker. There is no
        // poll of host progress that could change the emulation schedule.
        let (buffer, raster) = self
            .result
            .try_recv()
            .expect("prefix must execute before its batch");
        *storage = buffer;
        let raster = raster?;
        if raster.carry != carry {
            return None;
        }
        if self.invalidations.iter().any(|&range| {
            raster
                .watched
                .iter()
                .any(|&watched| crate::targets::physical_ranges_overlap(range, watched))
        }) {
            return None;
        }
        Some(raster)
    }
}

pub(super) fn prepare(
    backend: &mut WgpuBackend,
    capture: fn64_render::OwnedRawDpcCapture,
    storage: &[u8],
    on_raster_start: Option<Box<dyn FnOnce() + Send>>,
) -> Option<Box<dyn FnOnce() + Send>> {
    if backend.prefix_policy.skip != 0
        || !backend.probes.task_cpu_color_batch_enabled
        || backend.probes.task_compute_raster_enabled
        || backend.probes.compute_raster_replace_enabled
        || backend.probes.compute_raster_probe_enabled
        || backend.probes.dpc_readback_mode != crate::DpcReadbackMode::MaterializeHostDigest
        || backend.coordinator.has_unpublished_completion()
        || backend.pending_raw_dpc_task_batch.is_some()
        || backend.private_prefix.is_some()
        || !backend.rdram_stale_color_targets.is_empty()
        || !backend.rdram_stale_z_buffers.is_empty()
        || capture.submission().source() != fn64_render::RawDpcSource::Rdram
        || !capture.full_sync_boundaries().is_empty()
    {
        return None;
    }
    let extent = backend.configured_target_extent?;
    let start = capture.submission().segments()[0].start();
    let words = capture.submission().command_words();
    let (session, authority) = fn64_render::new_raw_dpc_roles().ok()?;
    let mut physical = PhysicalTmemState::try_new().ok()?;
    physical.load_state(backend.coordinator.physical().save_state());
    let coordinator = authority.into_coordinator(physical);
    let mut state = backend.rdp_state.fork_for_decode();
    state.set_known_resident_targets(backend.resident_color_target_keys());
    let scratch = Scratch {
        session,
        coordinator,
        state,
        extent,
        registry: backend.color_targets.clone(),
    };
    // Transferring one reusable image lets the worker do the decode and
    // discover the sparse texture inputs without borrowing live guest RAM.
    let mut buffer = std::mem::take(&mut backend.prefix_storage);
    buffer.clear();
    buffer.extend_from_slice(storage);
    let (tx, result) = mpsc::sync_channel(1);
    backend.private_prefix = Some(Pending {
        start,
        words,
        invalidations: Vec::new(),
        result,
    });
    Some(Box::new(move || {
        let result = scratch.rasterize(capture, &buffer, on_raster_start);
        // The emulation thread can abandon the capture during rasterization.
        let _ = tx.send((buffer, result));
    }))
}

struct Scratch {
    session: RawDpcAbiSession,
    coordinator: RawDpcCoordinator<PhysicalTmemState>,
    state: RdpState,
    extent: TriangleTargetExtent,
    registry: Option<ColorTargetRegistry>,
}

impl Scratch {
    fn rasterize(
        self,
        capture: fn64_render::OwnedRawDpcCapture,
        storage: &[u8],
        on_raster_start: Option<Box<dyn FnOnce() + Send>>,
    ) -> Option<Box<Raster>> {
        let Self {
            mut session,
            coordinator,
            mut state,
            extent,
            mut registry,
        } = self;
        let carry = RawDpcCarryIn::capture(&state);
        let (planned, delta, _, _, targets) = plan_raw_dpc_inner(
            &coordinator,
            &state,
            session.plan_request(capture),
            None,
            #[cfg(feature = "host-gpu-tests")]
            None,
        )
        .ok()?;
        if targets.is_empty() {
            return None;
        }
        state.apply(&delta);
        let carry = carry.with_planned_rows(&state);
        let view = fn64_runtime::RdramView::from_storage(storage);
        let mut reads = Vec::new();
        // A resident Z buffer may elide its guest read. Invalidate it even if
        // no color resident was evicted when an SP DMA split that depth surface.
        let depth = if let Some(image) = state.z_image() {
            let start = image.address().get();
            let pixels = targets.iter().map(|key| key.extent().pixels()).max()?;
            let end = start
                .saturating_add(pixels.saturating_mul(2))
                .min(storage.len() as u32);
            let range = PhysicalRange::try_new(start, end).ok()?;
            reads.push(range);
            Some(range)
        } else {
            None
        };
        let mut captured = Vec::new();
        for read in planned.guest_read_plan().reads() {
            let range = read.range();
            if range.end() as usize > storage.len() {
                return None;
            }
            let bytes = view.read_logical_bytes(
                fn64_runtime::RdramAddr::from_offset(range.start().get()),
                range.len(),
            );
            // RDRAM inputs are compared byte-for-byte against the later
            // temporal capture. Only resident surfaces have hidden state.
            if matches!(
                read.resource(),
                fn64_render_ir::RdramResource::ColorFramebuffer
                    | fn64_render_ir::RdramResource::DepthFramebuffer
            ) {
                reads.push(range);
            }
            captured.push(CapturedGuestRead::try_new(*read, bytes).ok()?);
        }
        reads.extend(targets.iter().map(|k| k.range()));
        let bound = session
            .finalize_and_submit(
                planned,
                fn64_render_ir::DeferredGuestReadCapture::new(captured),
            )
            .ok()?;
        let mut inputs = Inputs::default();
        let observe = on_raster_start.is_some();
        if let Some(started) = on_raster_start {
            started();
        }
        let member = execute::stage_raw_dpc_member(
            &coordinator,
            None,
            bound,
            carry,
            &mut registry,
            Some(extent),
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            crate::DpcReadbackMode::MaterializeHostDigest,
            None,
            Some(&VecDeque::new()),
            Some(&mut inputs),
        )
        .ok()?;
        let fill = match member.outcome {
            StagedOutcome::GuestWritesOnly(_, fill)
            | StagedOutcome::MixedFillAndTmemLoads(_, _, fill) => fill,
            _ => return None,
        };
        if !matches!(fill.color, PendingColorPublication::Full(_)) {
            return None;
        }
        // A narrow draw republishes the entire backing surface. An SP DMA
        // after the snapshot can split its tail even outside the draw's Z view.
        for staged in &fill.staged_depths {
            let len = staged.extent.pixels().checked_mul(2)?;
            let end = staged.address.checked_add(len)?;
            reads.push(PhysicalRange::try_new(staged.address, end).ok()?);
        }
        reads.sort_unstable_by_key(|r| (r.start().get(), r.end()));
        reads.dedup();
        if observe {
            eprintln!("[rdp-prefix-raster] rasterized");
        }
        Some(Box::new(Raster {
            observe,
            inputs,
            fill,
            carry,
            watched: reads,
            depth,
        }))
    }
}

#[derive(Default)]
pub(in crate::production) struct Inputs {
    accesses: Vec<ResourceAccess>,
    reads: Vec<(u32, CapturedGuestReadBytes)>,
    fills: usize,
    rectangles: usize,
    triangles: usize,
}

impl Inputs {
    // Move the journal and already-bound immutable bytes out of the scratch
    // execution. A second plan visit would decode every triangle again.
    pub(in crate::production) fn take_from(&mut self, view: &mut ExecutionCollector<'_>) {
        let plan = &mut view.plan;
        self.fills = plan.fills.len();
        self.rectangles = plan.texrect_commands.len();
        self.triangles = plan.raw_triangle_commands.len();
        self.accesses = std::mem::take(&mut plan.accesses);
        self.reads = view
            .reads
            .by_access
            .drain(..)
            .enumerate()
            .filter_map(|(i, binding)| binding.map(|b| (i as u32, b.bytes)))
            .collect();
    }
}

pub(in crate::production) struct Raster {
    observe: bool,
    carry: RawDpcCarryIn,
    watched: Vec<PhysicalRange>,
    inputs: Inputs,
    fill: StagedFill,
    depth: Option<PhysicalRange>,
}

pub(in crate::production) fn stage_color(
    collector: &mut ExecutionCollector<'_>,
    packet: &WorkloadPacket,
    tmem: TexrectTmemSource<'_>,
) -> Result<Option<StagedFill>, WgpuRawDpcExecutionError> {
    if let Some(prefix) = collector
        .ordered_cpu_color_batch
        .as_deref_mut()
        .and_then(|batch| batch.prefix.take())
    {
        let observe = prefix.observe;
        if let Some(result) = prefix.resume(collector, packet, &tmem) {
            if observe {
                eprintln!("[rdp-prefix-raster] reused");
            }
            if let Some(batch) = collector.ordered_cpu_color_batch.as_deref_mut() {
                batch.prefix_reused = true;
            }
            #[cfg(test)]
            REUSED.set(true);
            return Ok(Some(result));
        }
    }
    stage_color_commands(collector, packet, tmem)
}

// convert::execute_scheduled_fill seeds noise with the fill ordinal. All
// three primitive families salt it with the target generation. A temporary
// shadow generation must never reach a draw that can sample that noise.
fn samples_draw_noise(mode: OtherMode, combine: CombineParams) -> bool {
    use crate::combiner::{ColorInput, ColorInputSlot};
    mode.alpha_compare() == AlphaCompare::Dither
        || [false, true]
            .into_iter()
            .any(|second| combine.decode_color(ColorInputSlot::A, second) == ColorInput::Noise)
}

impl Raster {
    fn resume(
        mut self,
        collector: &mut ExecutionCollector<'_>,
        packet: &WorkloadPacket,
        tmem: &TexrectTmemSource<'_>,
    ) -> Option<StagedFill> {
        let input = &self.inputs;
        let plan = &collector.plan;
        // The first command fetch grows as the FIFO advances. Its words
        // and start address were checked by Pending::matches. Every later
        // access must still have the identical operation, region and mode.
        if input.accesses.first()?.purpose() != fn64_render_ir::AccessPurpose::CommandDecode
            || plan.accesses.first()?.purpose() != fn64_render_ir::AccessPurpose::CommandDecode
            || !plan.accesses[1..].starts_with(&input.accesses[1..])
            || input.fills > plan.fills.len()
            || input.rectangles > plan.texrect_commands.len()
            || input.triangles > plan.raw_triangle_commands.len()
        {
            return None;
        }
        for (index, bytes) in &input.reads {
            let access = *input.accesses.get(*index as usize)?;
            if collector.reads.bytes(*index, access)? != bytes.as_slice() {
                return None;
            }
        }
        // Aliased Z and color or multiple Z views require the original
        // packet-wide depth workspace, including its shared dirty cells.
        let depth = self.depth.map(|range| range.start().get());
        let compatible = |mode: OtherMode, address: Option<u32>| {
            !matches!(mode.cycle_type(), CycleType::OneCycle | CycleType::TwoCycle)
                || !(mode.depth_compare_enabled() || mode.depth_update_enabled())
                || (depth.is_some() && depth == address)
        };
        if !plan.fills.iter().all(|f| compatible(f.2, f.9))
            || !plan
                .texrect_commands
                .iter()
                .all(|r| compatible(plan.triangles[r.1].draw.other_mode, r.7))
            || !plan.raw_triangle_commands.iter().all(|t| {
                compatible(
                    plan.triangles[t.triangle_index].draw.other_mode,
                    t.z_image_address,
                )
            })
            || self.depth.is_some_and(|range| {
                crate::targets::physical_ranges_overlap(range, self.fill.color.key().range())
            })
        {
            return None;
        }
        let done = input.fills == plan.fills.len()
            && input.rectangles == plan.texrect_commands.len()
            && input.triangles == plan.raw_triangle_commands.len();
        let noisy_triangle = |index: usize| {
            let draw = &plan.triangles[index].draw;
            samples_draw_noise(draw.other_mode, draw.combine_params)
        };
        if !done
            && (self.fill.color.key().format() == ColorTargetFormat::Index8
                || plan.fills[input.fills..]
                    .iter()
                    .any(|f| samples_draw_noise(f.2, f.4))
                || plan.texrect_commands[input.rectangles..]
                    .iter()
                    .any(|r| noisy_triangle(r.1))
                || plan.raw_triangle_commands[input.triangles..]
                    .iter()
                    .any(|t| noisy_triangle(t.triangle_index.get())))
        {
            return None;
        }
        // Only continue a single final color run. A new image, an alias,
        // or a sync between draws needs the whole packet's run partition.
        let last_sync = plan.full_sync_sites.first().map_or(u32::MAX, |s| s.0);
        if plan.fills[input.fills..].iter().any(|s| s.0 >= last_sync)
            || plan.texrect_commands[input.rectangles..]
                .iter()
                .any(|s| s.3 >= last_sync)
            || plan.raw_triangle_commands[input.triangles..]
                .iter()
                .any(|s| s.command_index >= last_sync)
        {
            return None;
        }
        // A different suffix image would cause the resumed raster to be
        // discarded after drawing the entire suffix. Reject it up front.
        let key = self.fill.color.key();
        let height = collector.configured_target_extent?.height;
        let same_target = |image: ColorImage| {
            let rows = plan.target_rows.rows(image, height);
            ColorTargetKey::bind_packet_image(image, rows, packet.memory_layout()).ok() == Some(key)
        };
        if !plan.fills[input.fills..].iter().all(|f| {
            let image = f.1.color_image;
            same_target(ColorImage::from_wire(
                convert::image_format(image.format),
                convert::pixel_size(image.size),
                image.width,
                image.address,
            ))
        }) || !plan.texrect_commands[input.rectangles..]
            .iter()
            .all(|r| r.5.is_some_and(same_target))
            || !plan.raw_triangle_commands[input.triangles..]
                .iter()
                .all(|t| t.color_image.is_some_and(same_target))
        {
            return None;
        }
        if collector.color_targets.is_none() {
            *collector.color_targets = Some(
                ColorTargetRegistry::try_new(
                    packet.memory_layout(),
                    COLOR_TARGET_REGISTRY_CAPACITY,
                )
                .ok()?,
            );
        }
        let registry = collector.color_targets.as_ref()?;
        let mut shadow = registry.clone();
        let mut generations = ColorTargetExecutionBatch::new();
        let mut writes = self.fill.guest_writes.as_slice();
        for (prior, &count) in self
            .fill
            .prior_targets
            .iter()
            .zip(&self.fill.prior_target_write_counts)
        {
            let (next, _) = generations.begin_candidate(registry, prior.key()).ok()?;
            if next.generation() != prior.generation()
                || crate::targets::physical_ranges_overlap(prior.key().range(), key.range())
            {
                return None;
            }
            let (own, rest) = writes.split_at(count);
            shadow
                .commit_task_shadow_segment(
                    CompletedTaskColorSegment::new(prior),
                    own.iter().copied(),
                )
                .ok()?;
            writes = rest;
        }
        let (candidate, _) = generations.begin_candidate(registry, key).ok()?;
        let original = self.fill.color.full();
        if candidate.generation() != original.generation() {
            return None;
        }
        if done {
            return Some(self.fill);
        }
        shadow
            .commit_task_shadow_segment(
                CompletedTaskColorSegment::new(original),
                writes.iter().copied(),
            )
            .ok()?;
        for depth in &self.fill.staged_depths {
            shadow.publish_depth_surface(depth);
        }
        // Keep draw-to-TMEM indices and the full geometry stream. Only
        // the three lists used by the CPU color scheduler lose their heads.
        let mut fills = collector.plan.fills.split_off(input.fills);
        let mut rects = collector.plan.texrect_commands.split_off(input.rectangles);
        let mut tris = collector
            .plan
            .raw_triangle_commands
            .split_off(input.triangles);
        std::mem::swap(&mut collector.plan.fills, &mut fills);
        std::mem::swap(&mut collector.plan.texrect_commands, &mut rects);
        std::mem::swap(&mut collector.plan.raw_triangle_commands, &mut tris);
        let registry = collector.color_targets.replace(shadow);
        let batch = collector.ordered_cpu_color_batch.take();
        #[cfg(test)]
        RESUMED_SUFFIX.set(true);
        let staged = stage_color_commands(
            collector,
            packet,
            match tmem {
                TexrectTmemSource::Pending { pending, prefixes } => {
                    TexrectTmemSource::Pending { pending, prefixes }
                }
                TexrectTmemSource::Committed(physical) => TexrectTmemSource::Committed(physical),
            },
        );
        collector.ordered_cpu_color_batch = batch;
        *collector.color_targets = registry;
        fills.append(&mut collector.plan.fills);
        rects.append(&mut collector.plan.texrect_commands);
        tris.append(&mut collector.plan.raw_triangle_commands);
        collector.plan.fills = fills;
        collector.plan.texrect_commands = rects;
        collector.plan.raw_triangle_commands = tris;
        let suffix = staged.ok()??;
        if suffix.color.key() != key || !suffix.prior_targets.is_empty() {
            return None;
        }
        let PendingColorPublication::Full(after) = suffix.color else {
            return None;
        };
        let rectangle = color::union_target_rectangle(
            after.initialized_rectangle(),
            Some(original.initialized_rectangle()),
        );
        let (pixels, coverage) = after.into_task_accumulator();
        let bytes = crate::DeviceColorBytes::new_for_fill(
            key,
            candidate.generation(),
            key.format(),
            pixels,
        )
        .ok()?;
        let completed = CompletedColorTargetWrite::new_for_fill(
            key,
            candidate.generation(),
            key.range(),
            rectangle,
            bytes,
            Some(coverage),
        );
        let mut full = candidate.admit_completed_initialization(completed).ok()?;
        // Only prefix spans may have been overwritten. Suffix digests
        // already describe the final accumulator, including overlaps.
        let declared: Vec<_> = writes.iter().map(|w| w.access()).collect();
        let mut final_writes =
            convert::fill_completed_writes(key, full.device_bytes(), &declared).ok()?;
        final_writes.extend(suffix.guest_writes);
        full.prevalidate_hidden_for_writes(&final_writes).ok()?;
        self.fill
            .guest_writes
            .truncate(self.fill.guest_writes.len() - writes.len());
        self.fill.guest_writes.extend(final_writes);
        self.fill.color = PendingColorPublication::Full(full);
        for depth in suffix.staged_depths {
            self.fill
                .staged_depths
                .retain(|d| d.address != depth.address || d.extent != depth.extent);
            self.fill.staged_depths.push(depth);
        }
        Some(self.fill)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_render_ir::{
        DeferredGuestReadCapture, DpInterruptState, PhysicalMemoryLayout, TemporalBoundary,
    };
    use fn64_runtime::{RdramAddr, RdramView, RdramViewMut};

    fn capture(words: Vec<u32>) -> fn64_render::OwnedRawDpcCapture {
        fn64_render::OwnedRawDpcCapture::new(
            fn64_render::OwnedRawDpcSubmission::from_rdram_words(
                0x100,
                0x100 + words.len() as u32 * 4,
                words,
            )
            .unwrap(),
            PhysicalMemoryLayout::try_new(0x80_0000).unwrap(),
            1,
            TemporalBoundary::new(1, DpInterruptState::Clear),
        )
    }

    const FILL: [u32; 8] = [
        0xef30_0000,
        0,
        0xff10_000f,
        0x2000,
        0xf700_0000,
        0x0842_1085,
        0xf603_c01c,
        0,
    ];

    fn render(prefix: Option<Vec<u32>>, words: Vec<u32>, seed: u8) -> (bool, Vec<CompletedWrite>) {
        REUSED.set(false);
        let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
        backend.rdp_state.set_color_target_height(8);
        backend.configured_target_extent = Some(TriangleTargetExtent {
            width: 16,
            height: 8,
        });
        if let Some(prefix) = prefix {
            let job = backend
                .prepare_raw_dpc_prefix(capture(prefix), &vec![0; 0x80_0000], None)
                .unwrap();
            job();
            assert!(backend.color_targets.is_none());
            assert!(!backend.coordinator.has_unpublished_completion());
        }
        let planned = backend
            .plan_raw_dpc_task_batch(vec![session.plan_request(capture(words))])
            .unwrap()
            .pop()
            .unwrap();
        let reads = planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                CapturedGuestRead::try_new(*read, vec![seed; read.range().len() as usize]).unwrap()
            })
            .collect();
        let bound = session
            .finalize_and_submit(planned, DeferredGuestReadCapture::new(reads))
            .unwrap();
        let submission = bound.submission();
        let _completions = backend.execute_raw_dpc_task_batch(vec![bound]).unwrap();
        (
            REUSED.get(),
            backend.staged_guest_render_target_writes(submission),
        )
    }

    #[test]
    fn raw_dpc_early_rdp_reuses_only_matching_inputs_and_rejoins_overlapping_writes() {
        let mut first = FILL.to_vec();
        first[6] = 0xf601_c01c;
        let mut combined = first.clone();
        combined.extend([0xf700_0000, 0xdead_beef, 0xf602_8014, 0x0001_0004]);
        for (words, seed, reuse) in [
            (first.clone(), 0, true),
            (combined.clone(), 0, true),
            (combined, 0x77, false),
            (FILL.to_vec(), 0, false),
        ] {
            let baseline = render(None, words.clone(), seed);
            let actual = render(Some(first.clone()), words, seed);
            assert_eq!(actual.0, reuse);
            assert!(!actual.1.is_empty());
            assert_eq!(actual.1, baseline.1);
        }
    }

    fn publish_task(
        backend: &mut WgpuBackend,
        session: &mut RawDpcAbiSession,
        rdram: &mut [u8],
        words: Vec<u32>,
    ) {
        use fn64_runtime::{rom, Cycles, DeviceFabric, DpcSubmissionSource, FixedPiTiming};

        let mut fabric = DeviceFabric::new(
            rom::PiDma::new(rom::InMemoryRom::new(Vec::new())),
            FixedPiTiming(Cycles::new(0)),
        );
        let dpc = fabric
            .request_dpc_submission(
                DpcSubmissionSource::Rdram,
                0x100,
                0x100 + words.len() as u32 * 4,
            )
            .unwrap()
            .unwrap();
        let planned = backend
            .plan_raw_dpc_task_batch(vec![session.plan_request(capture(words))])
            .unwrap()
            .pop()
            .unwrap();
        let reads = planned
            .guest_read_plan()
            .reads()
            .iter()
            .map(|read| {
                let range = read.range();
                backend.sync_gpu_resident_rdram_range(range, rdram).unwrap();
                let bytes = RdramView::from_storage(rdram)
                    .read_logical_bytes(RdramAddr::from_offset(range.start().get()), range.len());
                CapturedGuestRead::try_new(*read, bytes).unwrap()
            })
            .collect();
        let bound = session
            .finalize_and_submit(planned, DeferredGuestReadCapture::new(reads))
            .unwrap();
        let id = bound.submission();
        let prepared = backend
            .execute_raw_dpc_task_batch(vec![bound])
            .unwrap()
            .pop()
            .unwrap();
        backend.take_raw_dpc_task_batch_execution_mechanism();
        let writes = backend.staged_guest_render_target_writes(id);
        let payloads = backend.committed_guest_render_target_bytes(id);
        assert_eq!(writes.len(), payloads.len());
        for (write, bytes) in writes.iter().zip(payloads) {
            let ResourceRegion::Rdram { range, .. } = write.access().region() else {
                panic!("expected a guest framebuffer write");
            };
            RdramViewMut::from_storage(rdram)
                .write_logical_bytes(RdramAddr::from_offset(range.start().get()), &bytes);
        }
        let committed = session
            .commit_guest_render_target_writes(prepared, writes)
            .unwrap();
        let ready = fabric.prepare_dpc_commit(dpc.token).unwrap();
        backend.publish_raw_dpc(session.seal_publication(committed, ready).unwrap());
    }

    #[test]
    fn raw_dpc_early_rdp_changed_target_never_rasters_the_suffix_twice() {
        let mut combined = FILL.to_vec();
        combined.extend([0xf700_0000, 0xface_cafe, 0xf603_c01c, 0]);
        let mut second = FILL;
        second[3] = 0x4000;
        combined.extend(second);

        let baseline = render(None, combined.clone(), 0);
        RESUMED_SUFFIX.set(false);
        let streamed = render(Some(FILL.to_vec()), combined, 0);
        assert!(!RESUMED_SUFFIX.get());
        assert_eq!(streamed, baseline);

        let mut same = FILL.to_vec();
        same.extend([0xf700_0000, 0xface_cafe, 0xf603_c01c, 0]);
        assert!(render(Some(FILL.to_vec()), same, 0).0);
        assert!(RESUMED_SUFFIX.get());
    }

    #[test]
    fn raw_dpc_early_rdp_backs_off_once_per_batch_and_recovers() {
        let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
        backend.rdp_state.set_color_target_height(8);
        backend.configured_target_extent = Some(TriangleTargetExtent {
            width: 16,
            height: 8,
        });
        let mut rdram = vec![0; 0x80_0000];
        let mut other = FILL;
        other[3] = 0x4000;
        let mut switched = FILL.to_vec();
        switched.extend(other);
        for delay in [8, 16] {
            backend
                .prepare_raw_dpc_prefix(capture(FILL.to_vec()), &rdram, None)
                .unwrap()();
            REUSED.set(false);
            publish_task(&mut backend, &mut session, &mut rdram, switched.clone());
            assert!(!REUSED.get());
            for _ in 0..delay {
                for _ in 0..2 {
                    assert!(backend
                        .prepare_raw_dpc_prefix(capture(FILL.to_vec()), &rdram, None)
                        .is_none());
                }
                publish_task(&mut backend, &mut session, &mut rdram, FILL.to_vec());
            }
        }
        backend
            .prepare_raw_dpc_prefix(capture(FILL.to_vec()), &rdram, None)
            .unwrap()();
        publish_task(&mut backend, &mut session, &mut rdram, FILL.to_vec());
        assert!(REUSED.get());
        assert_eq!(backend.prefix_policy.misses, 0);
        assert_eq!(backend.prefix_policy.skip, 3);
        for _ in 0..16 {
            backend.prefix_policy.record(false);
        }
        assert_eq!(backend.prefix_policy.skip, 128);
    }

    fn check_z_tail_dma(width: u32, height: u32) {
        const Z: u32 = 0x5000;
        const OUTPUT: u32 = 0x4000;
        const ROW_BYTES: u32 = 32 * 2;
        const FULL_BYTES: u32 = ROW_BYTES * 40;
        let offset = width * height * 2 + ROW_BYTES;

        let draw = |address, w: u32, h: u32, depth: u32, mode: u32| {
            use crate::wire_words::{set_combine, set_other_mode_bits, set_prim_color, word};
            let bounds = (w << 14) | (h << 2);
            let mut words = vec![word(0x2d, 0), bounds, word(0x3e, 0), Z];
            words.extend([word(0x3f, (2 << 19) | (w - 1)), address]);
            words.extend(set_other_mode_bits(0, 0xf0, 0x0f0a_0004 | mode));
            words.extend(set_combine(0x00ff_ffff, 0xfffd_f6db));
            words.extend(set_prim_color(0, 0, 0xff00_00ff));
            words.extend([word(0x2e, 0), depth << 16, word(0x36, bounds), 0]);
            words
        };
        let run = |prefix: bool, dma_offset: u32| {
            let (mut backend, mut session) = WgpuBackend::try_new().unwrap();
            let mut rdram = vec![0; 0x80_0000];
            backend.resize(32, 40);
            let near = draw(0x2000, 32, 40, 0x1000, 1 << 5);
            publish_task(&mut backend, &mut session, &mut rdram, near);

            backend.resize(32, height);
            let small = draw(0x3000, width, height, 0x1000, 1 << 5);
            REUSED.set(false);
            if prefix {
                let job = backend
                    .prepare_raw_dpc_prefix(capture(small.clone()), &rdram, None)
                    .unwrap();
                job();
            }
            // SP DMA clears one full row after the private raster but before
            // the real task capture. Only that row should pass the far draw.
            let start = Z + dma_offset;
            let range = PhysicalRange::try_new(start, start + ROW_BYTES).unwrap();
            backend
                .sync_gpu_resident_rdram_range(range, &mut rdram)
                .unwrap();
            backend.invalidate_gpu_resident_rdram_range(range);
            RdramViewMut::from_storage(&mut rdram)
                .write_logical_bytes(RdramAddr::from_offset(start), &[0xff, 0xfc].repeat(32));
            publish_task(&mut backend, &mut session, &mut rdram, small);
            let reused = REUSED.get();

            backend.resize(32, 40);
            let far = draw(OUTPUT, 32, 40, 0x4000, 1 << 4);
            publish_task(&mut backend, &mut session, &mut rdram, far);
            (reused, rdram)
        };
        assert!(
            run(true, FULL_BYTES).0,
            "DMA just beyond Z should permit reuse"
        );
        let (_, baseline) = run(false, offset);
        let (reused, actual) = run(true, offset);
        let output = |bytes: &[u8]| {
            RdramView::from_storage(bytes)
                .read_logical_bytes(RdramAddr::from_offset(OUTPUT), FULL_BYTES)
        };
        let expected = output(&baseline);
        let changed = output(&actual)
            .chunks_exact(2)
            .zip(expected.chunks_exact(2))
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(changed, 0, "Z tail diverged with prefix reuse={reused}");
        assert!(!reused);
        assert_eq!(
            &expected[offset as usize..][..ROW_BYTES as usize],
            &[0xf8, 1].repeat(32)
        );
        assert!(actual == baseline, "guest RDRAM differs after Z tail DMA");
    }

    #[test]
    fn raw_dpc_early_rdp_z_tail_dma_after_height_drop() {
        check_z_tail_dma(32, 16);
    }

    #[test]
    fn raw_dpc_early_rdp_z_tail_dma_with_narrow_offscreen_target() {
        check_z_tail_dma(8, 40);
    }

    #[test]
    fn raw_dpc_early_rdp_preserves_dither_seed_and_alias_transitions() {
        for tail in [
            // One-cycle primitive color with G_AC_DITHER. Both the target
            // generation and the original fill ordinal feed the threshold.
            vec![
                0xfcff_ffff,
                0xfffd_f6db,
                0xfa00_0000,
                0xff00_0080,
                0xef00_00f0,
                0x0f0a_0003,
                0xf603_c01c,
                0,
            ],
            vec![
                0xff10_000f,
                0x2008,
                0xf700_0000,
                0x01c1_ff01,
                0xf603_c01c,
                0,
            ],
        ] {
            let mut words = FILL.to_vec();
            words.extend(tail);
            let baseline = render(None, words.clone(), 0);
            let streamed = render(Some(FILL.to_vec()), words, 0);
            assert!(!streamed.0);
            assert_eq!(streamed.1, baseline.1);
        }
    }

    #[test]
    fn raw_dpc_early_rdp_refuses_deferred_residency_and_discards_unsubmitted_work() {
        let (mut backend, test_session) = WgpuBackend::try_new().unwrap();
        backend.rdp_state.set_color_target_height(8);
        backend.configured_target_extent = Some(TriangleTargetExtent {
            width: 16,
            height: 8,
        });
        let bytes = vec![0; 0x80_0000];
        backend
            .set_dpc_readback_mode(crate::DpcReadbackMode::DeferredGpuResident)
            .unwrap();
        assert!(backend
            .prepare_raw_dpc_prefix(capture(FILL.to_vec()), &bytes, None)
            .is_none());
        backend
            .set_dpc_readback_mode(crate::DpcReadbackMode::MaterializeHostDigest)
            .unwrap();
        backend.set_task_compute_raster_enabled(true);
        assert!(backend
            .prepare_raw_dpc_prefix(capture(FILL.to_vec()), &bytes, None)
            .is_none());
        backend.set_task_compute_raster_enabled(false);
        let job = backend
            .prepare_raw_dpc_prefix(capture(FILL.to_vec()), &bytes, None)
            .unwrap();
        backend
            .invalidate_gpu_resident_rdram_range(PhysicalRange::try_new(0x3000, 0x3010).unwrap());
        assert!(backend.private_prefix.is_some());
        backend
            .invalidate_gpu_resident_rdram_range(PhysicalRange::try_new(0x2002, 0x2004).unwrap());
        job();
        let pending = backend.private_prefix.take().unwrap();
        let mut state = backend.rdp_state.fork_for_decode();
        let (_, delta, _, _, _) = plan_raw_dpc_inner(
            &backend.coordinator,
            &state,
            test_session.plan_request(capture(FILL.to_vec())),
            None,
            #[cfg(feature = "host-gpu-tests")]
            None,
        )
        .unwrap();
        let carry = RawDpcCarryIn::capture(&state);
        state.apply(&delta);
        assert!(pending
            .receive(carry.with_planned_rows(&state), &mut backend.prefix_storage)
            .is_none());
        let job = backend
            .prepare_raw_dpc_prefix(capture(FILL.to_vec()), &bytes, None)
            .unwrap();
        backend.discard_raw_dpc_prefix();
        job();
        assert!(backend.private_prefix.is_none() && backend.color_targets.is_none());
        assert!(!backend.coordinator.has_unpublished_completion());
    }
}
