//! Deterministic per-target-run publication schedule for raw-DPC task batches.
//!
//! Under `RdpWorkModel::WORK_V3`, a graphics task batch may write an earlier
//! color/depth target (e.g. a Z-buffer or offscreen clear) and then switch
//! `SetColorImage` to draw the main scene. Deferring every write of the batch
//! until `DpcRetire` lets an earlier clear clobber a PI DMA or CPU store that
//! landed after the clear finished on hardware.
//!
//! This module walks the batch's wire command stream alongside each member's
//! validated semantic plan (`ExactValidatedRawDpcPlan`), partitioning all
//! declared `ColorFramebuffer` `RenderTarget` writes into contiguous runs
//! sharing one physical color-target layout (`format`, `size`, `width`,
//! `address`), closing a run on target change, `FullSync`, or batch end.
//! Each run receives the exact cumulative `WORK_V3` CPU-cycle timestamp of its
//! last draw.

use std::collections::VecDeque;

use crate::ir::{AccessMode, AccessPurpose, RdramResource, ResourceAccess, ResourceRegion};
use crate::{
    raw_rdp_command_width, NeutralColorImage, RawDpcCommandLocation,
    RawDpcSemanticCommandRef as Cmd, RawRdpScan, RdpCpuCycles, RdpStateCommand as State, RdpWork,
    RdpWorkModel, RdpWorkWalker, RenderError, TriangleSource,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ColorImageKey {
    format: u8,
    size: u8,
    width: u32,
    address: u32,
}

impl ColorImageKey {
    const fn from_wire([w0, w1]: [u32; 2]) -> Self {
        Self {
            format: ((w0 >> 21) & 0x7) as u8,
            size: ((w0 >> 19) & 0x3) as u8,
            width: crate::raw_rdp_image_width(w0) as u32,
            address: w1 & 0x00ff_ffff,
        }
    }

    const fn from_neutral(image: NeutralColorImage) -> Self {
        Self {
            format: image.format.wire_code(),
            size: image.size as u8,
            width: image.width,
            address: image.address.get(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WirePoint {
    member: usize,
    stream: u32,
    offset: usize,
    opcode: u8,
    prefix_cycles: RdpCpuCycles,
}

/// One uninterrupted run of draws targeting the same physical color image
/// layout, closed by a target change, `FullSync`, or batch end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledTargetRun {
    /// Cumulative `WORK_V3` CPU cycles through the last draw of this run.
    pub prefix_cycles: RdpCpuCycles,
    /// Declared `ColorFramebuffer` `RenderTarget` writes belonging to this run,
    /// in exact `(member_index, member_stream_order)` order.
    pub writes: Vec<(usize, ResourceAccess)>,
}

/// Deterministic ordered target-run schedule for a multi-run raw-DPC batch.
///
/// Only constructed when a batch contains at least two write-bearing target
/// runs; single-run and zero-write batches need no intermediate publications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchRunSchedule {
    runs: Vec<ScheduledTargetRun>,
}

impl BatchRunSchedule {
    pub fn runs(&self) -> &[ScheduledTargetRun] {
        &self.runs
    }

    pub fn into_runs(self) -> Vec<ScheduledTargetRun> {
        self.runs
    }
}

/// Accumulates wire `WORK_V3` timestamps and semantic plans across all members
/// of one raw-DPC task batch to produce a [`BatchRunSchedule`].
pub struct BatchRunPlanner {
    wire: VecDeque<WirePoint>,
    idle_quarter_cycles: u128,
    counted: usize,
    planned: usize,
    total: RdpWork,
    invalid: bool,
    current_color: Option<ColorImageKey>,
    open_color: Option<ColorImageKey>,
    runs: Vec<ScheduledTargetRun>,
}

impl BatchRunPlanner {
    /// Create a planner seeded with the durable `SetColorImage` carry-in from
    /// `initial_walker` before member 0 of this batch.
    pub fn new(initial_walker: RdpWorkWalker) -> Self {
        Self {
            wire: VecDeque::new(),
            idle_quarter_cycles: 0,
            counted: 0,
            planned: 0,
            total: RdpWork::default(),
            invalid: false,
            current_color: initial_walker
                .color_image_words()
                .map(ColorImageKey::from_wire),
            open_color: None,
            runs: Vec::new(),
        }
    }

    /// Earlier work on the same pipeline can overlap production of this batch.
    pub fn busy_for(&mut self, remaining: RdpCpuCycles) {
        assert_eq!(self.counted, 0);
        self.idle_quarter_cycles = u128::from(remaining.get()) * 4;
    }

    /// Walk member `words` with `walker`, recording exact cumulative `WORK_V3`
    /// timestamps for every draw and `FullSync` wire command.
    pub fn walk(
        &mut self,
        walker: &mut RdpWorkWalker,
        words: &[u32],
        prior: RdpWork,
    ) -> Result<RawRdpScan<RdpWork, usize>, RenderError> {
        self.walk_released(walker, words, prior, |_| 0)
    }

    /// Price each command when its final byte is available. The callback takes
    /// an exclusive byte offset in this member and returns an RCP cycle.
    pub fn walk_released(
        &mut self,
        walker: &mut RdpWorkWalker,
        words: &[u32],
        prior: RdpWork,
        mut released: impl FnMut(usize) -> u64,
    ) -> Result<RawRdpScan<RdpWork, usize>, RenderError> {
        self.invalid |= self.total != prior;
        let mut previous = prior;
        let mut last_release = 0;
        let member = self.counted;
        self.counted += 1;
        let result = walker.walk_with(words, |offset, opcode, work| {
            let end =
                offset + raw_rdp_command_width(opcode).expect("validated wire width") as usize;
            let release = released(end);
            if release > last_release {
                // One half RCP clock is three quarters of a CPU cycle.
                let elapsed = RdpWorkModel::WORK_V3.terms(&previous).half_clocks() * 3;
                self.idle_quarter_cycles = self
                    .idle_quarter_cycles
                    .max((6 * u128::from(release)).saturating_sub(elapsed));
                last_release = release;
            }
            previous = prior.merge(*work);
            if matches!(opcode & 0x3f, 0x08..=0x0f | 0x24 | 0x25 | 0x29 | 0x36) {
                let prefix_cycles = self.finish_cycles(&previous);
                self.wire.push_back(WirePoint {
                    member,
                    stream: 0,
                    offset,
                    opcode,
                    prefix_cycles,
                });
            }
        });
        if let Ok(RawRdpScan::Complete(work)) = &result {
            self.total = prior.merge(*work);
        } else {
            self.invalid = true;
        }
        result
    }

    fn finish_cycles(&self, work: &RdpWork) -> RdpCpuCycles {
        let quarters =
            RdpWorkModel::WORK_V3.terms(work).half_clocks() * 3 + self.idle_quarter_cycles;
        RdpCpuCycles::new(u64::try_from(quarters.div_ceil(4)).unwrap_or(u64::MAX))
    }

    pub fn completion_cycles(&self) -> RdpCpuCycles {
        self.finish_cycles(&self.total)
    }

    fn take_point(&mut self, location: RawDpcCommandLocation) -> Option<WirePoint> {
        let point = self.wire.pop_front()?;
        (point.member == self.planned
            && point.stream == location.stream_index
            && point.offset == location.source_byte_offset as usize
            && point.opcode == location.wire_opcode
            && raw_rdp_command_width(point.opcode)? == location.source_byte_len)
            .then_some(point)
    }

    fn close_open_run(&mut self) {
        self.open_color = None;
    }

    fn record_draw(
        &mut self,
        member: usize,
        color: Option<ColorImageKey>,
        prefix_cycles: RdpCpuCycles,
        accesses: &[ResourceAccess],
    ) -> Option<()> {
        if !accesses.is_empty() {
            let color = color?;
            if self.open_color != Some(color) {
                self.open_color = Some(color);
                self.runs.push(ScheduledTargetRun {
                    prefix_cycles,
                    writes: Vec::with_capacity(accesses.len()),
                });
            }
            let run = self.runs.last_mut()?;
            // Prefix cycles are monotonically non-decreasing across wire order.
            if prefix_cycles < run.prefix_cycles {
                return None;
            }
            run.prefix_cycles = prefix_cycles;
            for &access in accesses {
                if access.mode() != AccessMode::Write
                    || access.purpose() != AccessPurpose::RenderTarget
                {
                    return None;
                }
                let ResourceRegion::Rdram {
                    resource: RdramResource::ColorFramebuffer,
                    ..
                } = access.region()
                else {
                    return None;
                };
                run.writes.push((member, access));
            }
        } else if let Some(color) = color {
            // A 0-access clipped draw still updates the open run's end stamp if
            // it targets the same open image, or closes the prior run on target
            // switch without creating an empty-write run.
            if self.open_color == Some(color) {
                if let Some(run) = self.runs.last_mut() {
                    if prefix_cycles < run.prefix_cycles {
                        return None;
                    }
                    run.prefix_cycles = prefix_cycles;
                }
            } else {
                self.close_open_run();
            }
        }
        Some(())
    }

    pub(crate) fn plan_member<'a>(
        &mut self,
        member: usize,
        commands: impl Iterator<Item = Cmd<'a>>,
        accesses: &[ResourceAccess],
    ) {
        if member != self.planned || self.consume_member(member, commands, accesses).is_none() {
            self.invalid = true;
        }
        self.planned += 1;
    }

    fn consume_member<'a>(
        &mut self,
        member: usize,
        commands: impl Iterator<Item = Cmd<'a>>,
        accesses: &[ResourceAccess],
    ) -> Option<()> {
        let mut cursor = 0usize;
        let mut last_texrect: Option<(u32, u32, Option<crate::TriangleAccessSpan>)> = None;
        for cmd in commands {
            match cmd {
                Cmd::State(state) => {
                    last_texrect = None;
                    if let State::SetColorImage { image, .. } = state {
                        self.current_color = Some(ColorImageKey::from_neutral(*image));
                    }
                }
                Cmd::TmemLoad(_) => {
                    last_texrect = None;
                }
                Cmd::FullSyncSite(site) => {
                    last_texrect = None;
                    self.take_point(site.location)?;
                    self.close_open_run();
                }
                Cmd::FillRectangle(fill) => {
                    last_texrect = None;
                    let point = self.take_point(fill.location)?;
                    let color = ColorImageKey::from_neutral(fill.color_image);
                    if self.current_color.is_some_and(|staged| staged != color) {
                        return None;
                    }
                    self.current_color = Some(color);
                    let start = fill.first_access_index as usize;
                    let end = start.checked_add(fill.access_count as usize)?;
                    if fill.access_count > 0 {
                        if start < cursor {
                            return None;
                        }
                        cursor = end;
                    }
                    let slice = if fill.access_count == 0 {
                        &[]
                    } else {
                        accesses.get(start..end)?
                    };
                    self.record_draw(member, Some(color), point.prefix_cycles, slice)?;
                }
                Cmd::Triangle(tri) => match tri.source {
                    TriangleSource::RawTriangle => {
                        last_texrect = None;
                        let point = self.take_point(tri.location)?;
                        let slice = match tri.texrect_accesses {
                            Some(span) if span.access_count > 0 => {
                                let start = span.first_access_index as usize;
                                let end = start.checked_add(span.access_count as usize)?;
                                if start < cursor {
                                    return None;
                                }
                                cursor = end;
                                accesses.get(start..end)?
                            }
                            _ => &[],
                        };
                        self.record_draw(member, self.current_color, point.prefix_cycles, slice)?;
                    }
                    TriangleSource::TextureRectangle => {
                        // A TextureRectangle emits two triangle halves sharing
                        // the exact same wire location and access span. Match
                        // the wire command and attribute its writes once.
                        let key = (
                            tri.location.stream_index,
                            tri.location.source_byte_offset,
                            tri.texrect_accesses,
                        );
                        if last_texrect == Some(key) {
                            last_texrect = None;
                            continue;
                        }
                        last_texrect = Some(key);
                        let point = self.take_point(tri.location)?;
                        let slice = match tri.texrect_accesses {
                            Some(span) if span.access_count > 0 => {
                                let start = span.first_access_index as usize;
                                let end = start.checked_add(span.access_count as usize)?;
                                if start < cursor {
                                    return None;
                                }
                                cursor = end;
                                accesses.get(start..end)?
                            }
                            _ => &[],
                        };
                        self.record_draw(member, self.current_color, point.prefix_cycles, slice)?;
                    }
                },
            }
        }
        // Verify no wire draw/FullSync points from this member were left unconsumed.
        self.wire
            .front()
            .is_none_or(|point| point.member > self.planned)
            .then_some(())
    }

    /// Finalize the schedule. Returns `Some(schedule)` only when the batch
    /// cleanly matched every member with zero unsized commands and produced at
    /// least two write-bearing target runs.
    pub fn finish(self, members: usize) -> Option<BatchRunSchedule> {
        let valid = !self.invalid
            && self.wire.is_empty()
            && self.total.unsized_commands == 0
            && self.counted == members
            && self.planned == members
            && members != 0
            && self.runs.len() >= 2;
        valid.then_some(BatchRunSchedule { runs: self.runs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{
        OperationId, PhysicalMemoryLayout, ResourceAccess, ResourceRegion,
    };
    use crate::{
        NeutralImageFormat, NeutralPixelSize, RdpFillRectangleCommand, RdpFullSyncSite,
        RdpTriangleCommand,
    };

    const SET_SCISSOR: u32 = 0x2d;
    const SET_OTHER_MODES: u32 = 0x2f;
    const SET_COLOR_IMAGE: u32 = 0x3f;
    const SET_FILL_COLOR: u32 = 0x37;
    const FILL_RECTANGLE: u32 = 0x36;
    const PIPE_SYNC: u32 = 0x27;
    const FULL_SYNC: u32 = 0x29;

    fn cmd(op: u32, hi: u32, lo: u32) -> [u32; 2] {
        [(op << 24) | hi, lo]
    }

    fn set_color_words(addr: u32, width: u32) -> [u32; 2] {
        // RGBA16: format=0, size=2
        cmd(SET_COLOR_IMAGE, (2 << 19) | (width - 1), addr)
    }

    fn fill_words(x0: u32, y0: u32, x1: u32, y1: u32) -> [u32; 2] {
        cmd(
            FILL_RECTANGLE,
            ((x1 * 4) << 12) | (y1 * 4),
            ((x0 * 4) << 12) | (y0 * 4),
        )
    }

    fn neutral_image(layout: PhysicalMemoryLayout, addr: u32, width: u32) -> NeutralColorImage {
        NeutralColorImage {
            format: NeutralImageFormat::Rgba,
            size: NeutralPixelSize::Bits16,
            width,
            address: layout.address(addr).unwrap(),
        }
    }

    fn color_write(layout: PhysicalMemoryLayout, op: u32, start: u32, len: u32) -> ResourceAccess {
        ResourceAccess::try_new(
            OperationId::new(op),
            AccessMode::Write,
            AccessPurpose::RenderTarget,
            ResourceRegion::Rdram {
                resource: RdramResource::ColorFramebuffer,
                range: layout.range(start, start + len).unwrap(),
            },
        )
        .unwrap()
    }

    fn loc(layout: PhysicalMemoryLayout, offset: u32, opcode: u8, len: u32) -> RawDpcCommandLocation {
        RawDpcCommandLocation {
            command_index: 0,
            stream_index: 0,
            chunk_index: 0,
            source_address: layout.address(0x100).unwrap(),
            source_byte_offset: offset,
            source_byte_len: len,
            wire_opcode: opcode,
        }
    }

    fn fill_cmd(
        layout: PhysicalMemoryLayout,
        offset: u32,
        image: NeutralColorImage,
        first_access_index: u32,
        access_count: u32,
    ) -> RdpFillRectangleCommand {
        RdpFillRectangleCommand {
            location: loc(layout, offset, FILL_RECTANGLE as u8, 8),
            raw_words: Box::new([0, 0]),
            upper_left_x: 0,
            upper_left_y: 0,
            lower_right_x: 15 * 4,
            lower_right_y: 7 * 4,
            color_image: image,
            fill_color: None,
            first_access_index,
            access_count,
            seed_access_index: None,
            before: None,
            after: crate::RdpStateIdentity::of_color_image(image),
        }
    }

    #[test]
    fn hw1_late_clear_cannot_retire_at_the_sp_floor() {
        let words: Vec<_> = [
            cmd(SET_SCISSOR, 0, (320 * 4) << 12 | (240 * 4)),
            cmd(SET_OTHER_MODES, 3 << 20, 0),
            set_color_words(0x1000, 320),
            cmd(SET_FILL_COLOR, 0, 0),
            fill_words(0, 0, 319, 239),
            cmd(FULL_SYNC, 0, 0),
        ]
        .into_iter()
        .flatten()
        .collect();
        let price = |release| {
            let mut walker = RdpWorkWalker::new();
            let mut planner = BatchRunPlanner::new(walker);
            planner
                .walk_released(&mut walker, &words, RdpWork::default(), |_| release)
                .unwrap();
            (
                planner.wire[0].prefix_cycles.get(),
                planner.completion_cycles().get(),
            )
        };
        let (early, done) = price(0);
        assert!(done < 100_001);
        assert_eq!(price(60_000), (early + 90_000, done + 90_000));
        assert!(price(60_000).0 >= 118_800);
    }

    #[test]
    fn hw1_cut_command_waits_for_its_last_bytes_and_respects_prior_work() {
        let mut walker = RdpWorkWalker::new();
        let mut planner = BatchRunPlanner::new(walker);
        planner.busy_for(RdpCpuCycles::new(300));
        let words = [0x2400_0000, 0, 0, 0, 0x2900_0000, 0];
        planner
            .walk_released(&mut walker, &words, RdpWork::default(), |end| {
                if end <= 8 {
                    0
                } else {
                    1_000
                }
            })
            .unwrap();
        let charged = RdpWorkModel::WORK_V3
            .terms(&planner.total)
            .cpu_cycles()
            .get();
        assert_eq!(planner.completion_cycles().get(), 1_500 + charged);
        assert!(planner.wire[0].prefix_cycles.get() > 1_500);
    }

    #[test]
    fn single_run_returns_none_and_two_targets_produce_ordered_runs() {
        let layout = PhysicalMemoryLayout::try_new(0x40000).unwrap();
        let img_a = neutral_image(layout, 0x1000, 16);
        let img_b = neutral_image(layout, 0x8000, 16);

        let setup: Vec<u32> = [
            cmd(SET_SCISSOR, 0, (16 * 4) << 12 | (256 * 4)),
            cmd(SET_OTHER_MODES, 3 << 20, 0),
            set_color_words(0x1000, 16),
            cmd(SET_FILL_COLOR, 0, 0x1111_1111),
            fill_words(0, 0, 15, 7),
        ]
        .into_iter()
        .flatten()
        .collect();
        let fill_a_off = 4 * 8;

        // Single target run returns None (no early publications needed).
        {
            let mut walker = RdpWorkWalker::new();
            let mut planner = BatchRunPlanner::new(walker);
            let RawRdpScan::Complete(w) = planner.walk(&mut walker, &setup, RdpWork::default()).unwrap() else {
                panic!("complete");
            };
            assert!(w.command_words > 0);
            let acc_a = [color_write(layout, 0, 0x1000, 256)];
            let fill_a = fill_cmd(layout, fill_a_off, img_a, 0, 1);
            let state_a = State::SetColorImage {
                location: loc(layout, 16, SET_COLOR_IMAGE as u8, 8),
                raw_words: Box::new([0, 0]),
                image: img_a,
                before: None,
                after: crate::RdpStateIdentity::of_color_image(img_a),
            };
            planner.plan_member(
                0,
                [Cmd::State(&state_a), Cmd::FillRectangle(&fill_a)].into_iter(),
                &acc_a,
            );
            assert!(planner.finish(1).is_none());
        }

        // Two targets across two members produce two runs with monotone prefix cycles.
        {
            let member1: Vec<u32> = [
                cmd(PIPE_SYNC, 0, 0),
                set_color_words(0x8000, 16),
                fill_words(0, 0, 15, 63),
                cmd(FULL_SYNC, 0, 0),
            ]
            .into_iter()
            .flatten()
            .collect();
            let mut walker = RdpWorkWalker::new();
            let mut plain = walker;
            let mut planner = BatchRunPlanner::new(walker);
            let RawRdpScan::Complete(w0) = planner.walk(&mut walker, &setup, RdpWork::default()).unwrap() else {
                panic!();
            };
            let RawRdpScan::Complete(w1) = planner.walk(&mut walker, &member1, w0).unwrap() else {
                panic!();
            };
            assert_eq!(plain.walk(&setup).unwrap().complete().unwrap(), w0);
            assert_eq!(plain.walk(&member1).unwrap().complete().unwrap(), w1);
            assert!(plain == walker);

            let acc_a = [color_write(layout, 0, 0x1000, 256)];
            let acc_b = [color_write(layout, 0, 0x8000, 2048)];
            let state_a = State::SetColorImage {
                location: loc(layout, 16, SET_COLOR_IMAGE as u8, 8),
                raw_words: Box::new([0, 0]),
                image: img_a,
                before: None,
                after: crate::RdpStateIdentity::of_color_image(img_a),
            };
            let state_b = State::SetColorImage {
                location: loc(layout, 8, SET_COLOR_IMAGE as u8, 8),
                raw_words: Box::new([0, 0]),
                image: img_b,
                before: None,
                after: crate::RdpStateIdentity::of_color_image(img_b),
            };
            let fill_a = fill_cmd(layout, fill_a_off, img_a, 0, 1);
            let fill_b = fill_cmd(layout, 16, img_b, 0, 1);
            let sync = RdpFullSyncSite {
                location: loc(layout, 24, FULL_SYNC as u8, 8),
                raw_words: Box::new([0, 0]),
                ordinal: 0,
                boundary: crate::ir::FullSyncBoundary::new(
                    0,
                    0,
                    crate::ir::DpInterruptState::Clear,
                    crate::ir::DpInterruptState::Asserted,
                ),
                dp_slot_reserved: true,
            };
            planner.plan_member(
                0,
                [Cmd::State(&state_a), Cmd::FillRectangle(&fill_a)].into_iter(),
                &acc_a,
            );
            planner.plan_member(
                1,
                [
                    Cmd::State(&state_b),
                    Cmd::FillRectangle(&fill_b),
                    Cmd::FullSyncSite(&sync),
                ]
                .into_iter(),
                &acc_b,
            );
            let schedule = planner.finish(2).expect("two targets must schedule");
            assert_eq!(schedule.runs().len(), 2);
            assert!(schedule.runs()[0].prefix_cycles < schedule.runs()[1].prefix_cycles);
            assert_eq!(schedule.runs()[0].writes, vec![(0, acc_a[0])]);
            assert_eq!(schedule.runs()[1].writes, vec![(1, acc_b[0])]);
        }
    }

    #[test]
    fn same_target_across_members_merges_unless_full_sync_splits() {
        let layout = PhysicalMemoryLayout::try_new(0x40000).unwrap();
        let img_a = neutral_image(layout, 0x1000, 16);
        let m0: Vec<u32> = [
            cmd(SET_SCISSOR, 0, (16 * 4) << 12 | (16 * 4)),
            cmd(SET_OTHER_MODES, 3 << 20, 0),
            set_color_words(0x1000, 16),
            fill_words(0, 0, 15, 7),
        ]
        .into_iter()
        .flatten()
        .collect();
        let m1_no_sync: Vec<u32> = fill_words(0, 0, 15, 3).to_vec();
        let m1_with_sync: Vec<u32> = [cmd(FULL_SYNC, 0, 0), fill_words(0, 0, 15, 3)]
            .into_iter()
            .flatten()
            .collect();

        // Without FullSync between them, Member 0 and Member 1 stay one run -> None.
        {
            let mut walker = RdpWorkWalker::new();
            let mut planner = BatchRunPlanner::new(walker);
            let w0 = planner.walk(&mut walker, &m0, RdpWork::default()).unwrap().complete().unwrap();
            let _ = planner.walk(&mut walker, &m1_no_sync, w0).unwrap().complete().unwrap();
            let acc0 = [color_write(layout, 0, 0x1000, 256)];
            let acc1 = [color_write(layout, 0, 0x1000, 128)];
            let state_a = State::SetColorImage {
                location: loc(layout, 16, SET_COLOR_IMAGE as u8, 8),
                raw_words: Box::new([0, 0]),
                image: img_a,
                before: None,
                after: crate::RdpStateIdentity::of_color_image(img_a),
            };
            let f0 = fill_cmd(layout, 24, img_a, 0, 1);
            let f1 = fill_cmd(layout, 0, img_a, 0, 1);
            planner.plan_member(0, [Cmd::State(&state_a), Cmd::FillRectangle(&f0)].into_iter(), &acc0);
            planner.plan_member(1, [Cmd::FillRectangle(&f1)].into_iter(), &acc1);
            assert!(planner.finish(2).is_none());
        }

        // With FullSync between them, they split into 2 runs!
        {
            let mut walker = RdpWorkWalker::new();
            let mut planner = BatchRunPlanner::new(walker);
            let w0 = planner.walk(&mut walker, &m0, RdpWork::default()).unwrap().complete().unwrap();
            let _ = planner.walk(&mut walker, &m1_with_sync, w0).unwrap().complete().unwrap();
            let acc0 = [color_write(layout, 0, 0x1000, 256)];
            let acc1 = [color_write(layout, 0, 0x1000, 128)];
            let state_a = State::SetColorImage {
                location: loc(layout, 16, SET_COLOR_IMAGE as u8, 8),
                raw_words: Box::new([0, 0]),
                image: img_a,
                before: None,
                after: crate::RdpStateIdentity::of_color_image(img_a),
            };
            let f0 = fill_cmd(layout, 24, img_a, 0, 1);
            let sync = RdpFullSyncSite {
                location: loc(layout, 0, FULL_SYNC as u8, 8),
                raw_words: Box::new([0, 0]),
                ordinal: 0,
                boundary: crate::ir::FullSyncBoundary::new(
                    0,
                    0,
                    crate::ir::DpInterruptState::Clear,
                    crate::ir::DpInterruptState::Asserted,
                ),
                dp_slot_reserved: true,
            };
            let f1 = fill_cmd(layout, 8, img_a, 0, 1);
            planner.plan_member(0, [Cmd::State(&state_a), Cmd::FillRectangle(&f0)].into_iter(), &acc0);
            planner.plan_member(1, [Cmd::FullSyncSite(&sync), Cmd::FillRectangle(&f1)].into_iter(), &acc1);
            let schedule = planner.finish(2).expect("FullSync must split runs");
            assert_eq!(schedule.runs().len(), 2);
            assert_eq!(schedule.runs()[0].writes, vec![(0, acc0[0])]);
            assert_eq!(schedule.runs()[1].writes, vec![(1, acc1[0])]);
        }
    }

    #[test]
    fn texrect_two_halves_deduplicate_and_carry_in_color_works() {
        let layout = PhysicalMemoryLayout::try_new(0x40000).unwrap();
        let img_a = neutral_image(layout, 0x1000, 16);
        let img_b = neutral_image(layout, 0x8000, 16);
        // Prior task staged scissor, other_mode (1-cycle), and SetColorImage(A).
        let mut walker = RdpWorkWalker::new();
        let carry: Vec<u32> = [
            cmd(SET_SCISSOR, 0, (16 * 4) << 12 | (16 * 4)),
            cmd(SET_OTHER_MODES, 0, 0),
            set_color_words(0x1000, 16),
        ]
        .into_iter()
        .flatten()
        .collect();
        walker.walk(&carry).unwrap();

        // Current batch starts with a TextureRectangle (0x24, 16 bytes) on carried-in A,
        // then switches to B and fills B.
        let batch_words: Vec<u32> = [
            0x2400_0000 | ((16 * 4) << 12) | (8 * 4),
            0,
            0,
            0,
            set_color_words(0x8000, 16)[0],
            set_color_words(0x8000, 16)[1],
            fill_words(0, 0, 15, 7)[0],
            fill_words(0, 0, 15, 7)[1],
        ]
        .to_vec();
        let mut planner = BatchRunPlanner::new(walker);
        let _ = planner.walk(&mut walker, &batch_words, RdpWork::default()).unwrap();

        let acc = [
            color_write(layout, 0, 0x1000, 256),
            color_write(layout, 1, 0x8000, 256),
        ];
        let v = crate::NeutralTriangleVertex {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
            color: [0.0; 4],
            texcoord: [0.0; 2],
        };
        let span = crate::TriangleAccessSpan {
            first_access_index: 0,
            access_count: 1,
            seed_access_index: None,
        };
        let tri0 = RdpTriangleCommand {
            location: loc(layout, 0, 0x24, 16),
            raw_words: Box::new([0; 4]),
            vertices: [v; 3],
            source: TriangleSource::TextureRectangle,
            viewport: None,
            texrect_accesses: Some(span),
        };
        let tri1 = tri0.clone();
        let state_b = State::SetColorImage {
            location: loc(layout, 16, SET_COLOR_IMAGE as u8, 8),
            raw_words: Box::new([0, 0]),
            image: img_b,
            before: Some(crate::RdpStateIdentity::of_color_image(img_a)),
            after: crate::RdpStateIdentity::of_color_image(img_b),
        };
        let fill_b = fill_cmd(layout, 24, img_b, 1, 1);
        planner.plan_member(
            0,
            [
                Cmd::Triangle(&tri0),
                Cmd::Triangle(&tri1),
                Cmd::State(&state_b),
                Cmd::FillRectangle(&fill_b),
            ]
            .into_iter(),
            &acc,
        );
        let schedule = planner.finish(1).expect("carried-in A then B must schedule");
        assert_eq!(schedule.runs().len(), 2);
        assert_eq!(schedule.runs()[0].writes, vec![(0, acc[0])]);
        assert_eq!(schedule.runs()[1].writes, vec![(0, acc[1])]);
    }
}
