//! GPU device time of the presentation passes, from `TIMESTAMP_QUERY` samples.
//!
//! [`GpuPassClock`] exists only while the geometry trace is armed, on a device that
//! exposes the feature. Without one, [`PassTimer`] holds nothing: no query set, no
//! buffer, and every pass descriptor keeps `timestamp_writes: None`.
//!
//! A [`PassTimer`] covers one *section*: the consecutive passes one caller encodes into
//! one command buffer. Raster and compose share a command buffer and a section.
//! Post-process encodes into the window presenter's command buffer, so its section
//! excludes the presenter's own passes. `span` runs from the earliest pass start to the
//! latest pass end, whichever passes those are: the device may run passes that share no
//! data at once, and finish the one encoded last first. It excludes copies outside the
//! passes, and is not `MTLCommandBuffer.GPUEndTime - GPUStartTime`, which wgpu exposes
//! only through unsafe HAL access. Passes overlap, so durations may sum past `busy`,
//! their union.
//!
//! Nothing here waits on the device. Samples are resolved by a small command buffer of
//! their own once the timed one completes, and arrive on whichever thread next polls.
//! The queue owns those callbacks, so they refer to the clock weakly: a section still in
//! flight when its clock drops goes unreported.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use crate::production::presentation_geometry::trace;

/// Passes one section can time. A section encoding more reports the rest as `untimed`.
const MAX_PASSES: usize = 32;
/// Query sets in flight per clock. Metal limits how many counter sample buffers can
/// live at once, so a stalled queue must not grow the pool.
const MAX_SECTIONS: usize = 8;
/// Metal can leave the query set's outermost slots unwritten, so neither is used.
const FIRST_QUERY: u32 = 1;
const QUERY_COUNT: u32 = MAX_PASSES as u32 * 2 + 2;
const SAMPLE_BYTES: u64 = wgpu::QUERY_SIZE as u64;
/// `MTLCounterErrorValue`, which Metal resolves for a sample it failed to take.
const COUNTER_ERROR: u64 = u64::MAX;

/// A timed pass. The discriminant is the trace's pass code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum GpuPass {
    SpanClear = 1,
    SeedClear = 2,
    Seed = 3,
    TriangleRun = 4,
    HostReplay = 5,
    StatusReduce = 6,
    Compose = 7,
    HudCopy = 8,
    ViDeblur = 9,
    Deband = 10,
    Fxaa = 11,
    Present = 12,
    PresentToIntermediate = 13,
    BloomExtract = 14,
    BloomBlurH = 15,
    BloomBlurV = 16,
    Remaster = 17,
    Crt = 18,
    HdrOverlay = 19,
}

/// What encoded a section. The discriminant is the trace's section code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum GpuSection {
    /// Presentation raster, plus the compose appended to its command buffer.
    Raster = 1,
    /// Compose alone, over a raster already resident from an earlier field.
    Compose = 2,
    MotionScratch = 3,
    PostProcess = 4,
    HdrComposite = 5,
}

/// Why a pass has no usable duration. The discriminant is the trace's fault code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum SampleFault {
    /// A sample the device never wrote: zero, [`COUNTER_ERROR`], or left from the query
    /// set's previous use.
    Missing = 1,
    /// The end sample does not follow the start sample.
    NotIncreasing = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PassTiming {
    pub(crate) pass: GpuPass,
    /// Nanoseconds after the section's earliest sample, then the pass's duration.
    pub(crate) sample: Result<(u64, u64), SampleFault>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SectionTiming {
    /// Process-unique, joining a section's trace rows.
    pub(crate) id: u64,
    pub(crate) section: GpuSection,
    /// VI tick of the field, or [`trace::NONE`].
    pub(crate) tick: u64,
    pub(crate) passes: Vec<PassTiming>,
    /// Passes encoded past [`MAX_PASSES`].
    pub(crate) untimed: u32,
    /// Earliest start to latest end of the passes with usable samples, if any.
    pub(crate) span_ns: Option<u64>,
    pub(crate) busy_ns: u64,
    /// Host time from opening the section to seeing its commands complete. The device cannot have
    /// spent longer than this, so it bounds `span_ns` independently of the samples.
    pub(crate) host_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TimingFault {
    #[error("{pass:?} reports no usable GPU time: {fault:?}")]
    Pass { pass: GpuPass, fault: SampleFault },
    #[error("{count} passes ran untimed")]
    Untimed { count: u32 },
    #[error("section spans {span_ns} ns of GPU time but was observed for only {host_ns} ns")]
    ExceedsHost { span_ns: u64, host_ns: u64 },
}

impl SectionTiming {
    /// The section's first violation of: every pass has a nonzero duration, and the span
    /// enclosing them all fits the host's observation of the section.
    pub(crate) fn check(&self) -> Result<(), TimingFault> {
        for timing in &self.passes {
            if let Err(fault) = timing.sample {
                return Err(TimingFault::Pass {
                    pass: timing.pass,
                    fault,
                });
            }
        }
        if self.untimed > 0 {
            return Err(TimingFault::Untimed {
                count: self.untimed,
            });
        }
        match self.span_ns {
            Some(span_ns) if span_ns > self.host_ns => Err(TimingFault::ExceedsHost {
                span_ns,
                host_ns: self.host_ns,
            }),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Decoded {
    passes: Vec<PassTiming>,
    span_ns: Option<u64>,
    busy_ns: u64,
}

/// `ticks` holds a start and an end sample per pass, and `previous` what the same slots
/// held before: Metal keeps old samples in unwritten slots. Ticks can wrap, so an old
/// sample is recognized by equality, not order.
fn decode(passes: &[GpuPass], ticks: &[u64], period_ns: f64, previous: &[u64]) -> Decoded {
    assert_eq!(ticks.len(), passes.len() * 2, "two samples per pass");
    assert_eq!(previous.len(), ticks.len(), "one previous tick per sample");
    let ns = |ticks: u64| (ticks as f64 * period_ns).round() as u64;
    let written = |tick: u64, previous: u64| tick != 0 && tick != COUNTER_ERROR && tick != previous;
    let samples: Vec<Result<(u64, u64), SampleFault>> = ticks
        .as_chunks()
        .0
        .iter()
        .zip(previous.as_chunks().0)
        .map(|(&[start, end], &[previous_start, previous_end])| {
            if !written(start, previous_start) || !written(end, previous_end) {
                Err(SampleFault::Missing)
            } else if end <= start {
                Err(SampleFault::NotIncreasing)
            } else {
                Ok((start, end))
            }
        })
        .collect();
    let mut intervals: Vec<(u64, u64)> = samples.iter().filter_map(|s| s.ok()).collect();
    intervals.sort_unstable();
    let origin = intervals.first().map_or(0, |interval| interval.0);
    let (mut busy, mut covered) = (0, origin);
    for &(start, end) in &intervals {
        busy += end.saturating_sub(start.max(covered));
        covered = covered.max(end);
    }
    Decoded {
        passes: passes
            .iter()
            .zip(samples)
            .map(|(&pass, sample)| PassTiming {
                pass,
                sample: sample.map(|(start, end)| (ns(start - origin), ns(end - start))),
            })
            .collect(),
        span_ns: (!intervals.is_empty()).then(|| ns(covered - origin)),
        busy_ns: ns(busy),
    }
}

/// The feature to request for pass timing: nothing unless `armed`, and nothing an
/// adapter lacks, so asking can never fail device creation.
pub(crate) fn optional_features(available: wgpu::Features, armed: bool) -> wgpu::Features {
    if armed {
        available & wgpu::Features::TIMESTAMP_QUERY
    } else {
        wgpu::Features::empty()
    }
}

/// [`optional_features`] for a device whose adapter the caller has not named. Offers the
/// feature only when every native adapter has it, whichever one the caller then picks.
pub(crate) fn optional_shared_features() -> wgpu::Features {
    if !trace::armed() {
        return wgpu::Features::empty();
    }
    let backends = crate::HeadlessBackend::AnyNative.native_wgpu_backends();
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let available = pollster::block_on(instance.enumerate_adapters(backends))
        .iter()
        .map(wgpu::Adapter::features)
        .reduce(|common, features| common & features)
        .unwrap_or_else(wgpu::Features::empty);
    optional_features(available, true)
}

struct QuerySlots {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// The last tick resolved from each pass's slots.
    previous: [u64; MAX_PASSES * 2],
}

impl QuerySlots {
    fn new(device: &wgpu::Device) -> Self {
        let size = u64::from(QUERY_COUNT) * SAMPLE_BYTES;
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        Self {
            set: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("fn64-pass-timing"),
                ty: wgpu::QueryType::Timestamp,
                count: QUERY_COUNT,
            }),
            resolve: buffer(
                "fn64-pass-timing-resolve",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            readback: buffer(
                "fn64-pass-timing-readback",
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ),
            previous: [0; MAX_PASSES * 2],
        }
    }
}

#[derive(Default)]
struct Pool {
    idle: Vec<QuerySlots>,
    allocated: usize,
}

/// Returns its slots on drop, so an encoder abandoned on an error path, or a command
/// buffer never submitted, cannot drain the pool.
struct Lease {
    slots: Option<QuerySlots>,
    pool: Weak<Mutex<Pool>>,
}

impl Lease {
    fn slots(&mut self) -> &mut QuerySlots {
        self.slots
            .as_mut()
            .expect("a lease holds its slots until drop")
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            let mut pool = pool.lock().unwrap_or_else(PoisonError::into_inner);
            pool.idle.extend(self.slots.take());
        }
    }
}

type Sink = Arc<dyn Fn(Result<SectionTiming, GpuSection>) + Send + Sync>;

/// Query pool and destination for one device's pass timings.
#[derive(Clone)]
pub(crate) struct GpuPassClock(Arc<ClockInner>);

/// Owns the queue, so a callback the queue owns must not own this.
struct ClockInner {
    device: wgpu::Device,
    queue: wgpu::Queue,
    period_ns: f64,
    pool: Arc<Mutex<Pool>>,
    /// Receives each completed section, or the kind of one the full pool turned away.
    sink: Sink,
}

/// Nanoseconds per tick, unless the device reports a period no duration can be scaled by.
fn usable_period(period_ns: f32) -> Option<f64> {
    (period_ns.is_finite() && period_ns > 0.0).then(|| f64::from(period_ns))
}

impl GpuPassClock {
    /// `None` unless the geometry trace is armed. An armed trace on a device without
    /// timestamps records that and stays `None`.
    pub(crate) fn from_trace(device: &wgpu::Device, queue: &wgpu::Queue) -> Option<Self> {
        if !trace::armed() {
            return None;
        }
        let clock = Self::new(device, queue, Arc::new(trace::record_gpu_section));
        if clock.is_none() {
            trace::record(
                trace::Kind::GpuTimingUnavailable,
                trace::NONE,
                0,
                trace::NONE,
            );
        }
        clock
    }

    /// `None` when the device was created without `TIMESTAMP_QUERY`, or reports no
    /// usable timestamp period.
    pub(crate) fn new(device: &wgpu::Device, queue: &wgpu::Queue, sink: Sink) -> Option<Self> {
        if !device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        Some(Self(Arc::new(ClockInner {
            device: device.clone(),
            queue: queue.clone(),
            period_ns: usable_period(queue.get_timestamp_period())?,
            pool: Arc::default(),
            sink,
        })))
    }

    fn lease(&self) -> Option<Lease> {
        let mut pool = self.0.pool.lock().unwrap_or_else(PoisonError::into_inner);
        let slots = match pool.idle.pop() {
            Some(slots) => slots,
            None if pool.allocated < MAX_SECTIONS => {
                pool.allocated += 1;
                QuerySlots::new(&self.0.device)
            }
            None => return None,
        };
        Some(Lease {
            slots: Some(slots),
            pool: Arc::downgrade(&self.0.pool),
        })
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn with_period_scaled(&self, factor: f64) -> Self {
        Self(Arc::new(ClockInner {
            device: self.0.device.clone(),
            queue: self.0.queue.clone(),
            period_ns: self.0.period_ns * factor,
            pool: Arc::clone(&self.0.pool),
            sink: Arc::clone(&self.0.sink),
        }))
    }

    #[cfg(all(test, feature = "host-gpu-tests"))]
    pub(crate) fn allocated_sections(&self) -> usize {
        self.0.pool.lock().unwrap().allocated
    }
}

struct Recording {
    clock: Weak<ClockInner>,
    lease: Lease,
    section: GpuSection,
    tick: u64,
    passes: Vec<GpuPass>,
    untimed: u32,
    opened: Instant,
}

/// Times one section's passes, or nothing when built without a clock.
pub(crate) struct PassTimer(Option<Box<Recording>>);

impl PassTimer {
    pub(crate) const fn off() -> Self {
        Self(None)
    }

    pub(crate) fn begin(clock: Option<&GpuPassClock>, section: GpuSection) -> Self {
        let Some(clock) = clock else {
            return Self::off();
        };
        let Some(lease) = clock.lease() else {
            (clock.0.sink)(Err(section));
            return Self::off();
        };
        Self(Some(Box::new(Recording {
            clock: Arc::downgrade(&clock.0),
            lease,
            section,
            tick: trace::NONE,
            passes: Vec::with_capacity(MAX_PASSES),
            untimed: 0,
            opened: Instant::now(),
        })))
    }

    /// Name the VI tick this section's field belongs to.
    pub(crate) fn set_tick(&mut self, tick: u64) {
        if let Some(recording) = &mut self.0 {
            recording.tick = tick;
        }
    }

    /// Reserve the samples of the next pass. The caller must open that pass with them.
    pub(crate) fn pass(&mut self, pass: GpuPass) -> PassSamples {
        let Some(recording) = &mut self.0 else {
            return PassSamples(None);
        };
        if recording.passes.len() == MAX_PASSES {
            recording.untimed += 1;
            return PassSamples(None);
        }
        let begin = FIRST_QUERY + recording.passes.len() as u32 * 2;
        recording.passes.push(pass);
        PassSamples(Some((recording.lease.slots().set.clone(), begin)))
    }

    /// Close the section, to be reported once `encoder`'s commands complete. Call after
    /// the section's last pass.
    pub(crate) fn finish(self, encoder: &mut wgpu::CommandEncoder) {
        // Metal does not order a resolve after the passes that write its samples: one
        // encoded here can read the last pass's end before the device stores it.
        if let Some(recording) = self.0.filter(|recording| !recording.passes.is_empty()) {
            encoder.on_submitted_work_done(move || (*recording).resolve());
        }
    }
}

impl Recording {
    fn resolve(self) {
        let Recording {
            clock,
            mut lease,
            section,
            tick,
            passes,
            untimed,
            opened,
        } = self;
        let host_ns = opened.elapsed().as_nanos() as u64;
        let Some(live) = clock.upgrade() else {
            return;
        };
        let queries = passes.len() as u32 * 2;
        let bytes = u64::from(queries) * SAMPLE_BYTES;
        let slots = lease.slots();
        let mut encoder = live
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fn64-pass-timing-resolve"),
            });
        // Vulkan waits for every resolved query, so resolve only the written ones.
        encoder.resolve_query_set(
            &slots.set,
            FIRST_QUERY..FIRST_QUERY + queries,
            &slots.resolve,
            0,
        );
        encoder.copy_buffer_to_buffer(&slots.resolve, 0, &slots.readback, 0, bytes);
        let readback = slots.readback.clone();
        encoder.map_buffer_on_submit(&readback, wgpu::MapMode::Read, 0..bytes, move |mapped| {
            let slots = lease.slots();
            // A destroyed or lost device fails the map, or releases the buffer between the
            // map and this callback. Unmapping it then would raise a validation error.
            let ticks: Option<Vec<u64>> = mapped.ok().and_then(|()| {
                let view = slots.readback.slice(0..bytes).get_mapped_range().ok()?;
                let (samples, _) = view.as_chunks();
                let ticks = samples.iter().copied().map(u64::from_le_bytes).collect();
                drop(view);
                slots.readback.unmap();
                Some(ticks)
            });
            let mut previous = [0; MAX_PASSES * 2];
            let previous = &mut previous[..queries as usize];
            if let Some(ticks) = &ticks {
                previous.copy_from_slice(&slots.previous[..ticks.len()]);
                slots.previous[..ticks.len()].copy_from_slice(ticks);
            }
            drop(lease);
            let Some(clock) = clock.upgrade() else {
                return;
            };
            let ticks = ticks.unwrap_or_else(|| vec![0; queries as usize]);
            let decoded = decode(&passes, &ticks, clock.period_ns, previous);
            static NEXT: AtomicU64 = AtomicU64::new(1);
            (clock.sink)(Ok(SectionTiming {
                id: NEXT.fetch_add(1, Ordering::Relaxed),
                section,
                tick,
                passes: decoded.passes,
                untimed,
                span_ns: decoded.span_ns,
                busy_ns: decoded.busy_ns,
                host_ns,
            }));
        });
        live.queue.submit([encoder.finish()]);
    }
}

/// One pass's pair of query slots, or nothing when the pass is untimed.
pub(crate) struct PassSamples(Option<(wgpu::QuerySet, u32)>);

impl PassSamples {
    pub(crate) fn render(&self) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        self.0
            .as_ref()
            .map(|(query_set, begin)| wgpu::RenderPassTimestampWrites {
                query_set,
                beginning_of_pass_write_index: Some(*begin),
                end_of_pass_write_index: Some(*begin + 1),
            })
    }

    pub(crate) fn compute(&self) -> Option<wgpu::ComputePassTimestampWrites<'_>> {
        self.0
            .as_ref()
            .map(|(query_set, begin)| wgpu::ComputePassTimestampWrites {
                query_set,
                beginning_of_pass_write_index: Some(*begin),
                end_of_pass_write_index: Some(*begin + 1),
            })
    }
}

/// A command encoder whose passes form one section.
pub(crate) struct TimedEncoder {
    encoder: wgpu::CommandEncoder,
    pub(crate) timer: PassTimer,
}

impl TimedEncoder {
    pub(crate) fn new(
        encoder: wgpu::CommandEncoder,
        clock: Option<&GpuPassClock>,
        section: GpuSection,
    ) -> Self {
        Self {
            encoder,
            timer: PassTimer::begin(clock, section),
        }
    }

    pub(crate) const fn untimed(encoder: wgpu::CommandEncoder) -> Self {
        Self {
            encoder,
            timer: PassTimer::off(),
        }
    }

    pub(crate) fn finish(mut self) -> wgpu::CommandBuffer {
        self.timer.finish(&mut self.encoder);
        self.encoder.finish()
    }
}

impl Deref for TimedEncoder {
    type Target = wgpu::CommandEncoder;

    fn deref(&self) -> &wgpu::CommandEncoder {
        &self.encoder
    }
}

impl DerefMut for TimedEncoder {
    fn deref_mut(&mut self) -> &mut wgpu::CommandEncoder {
        &mut self.encoder
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RASTER: [GpuPass; 2] = [GpuPass::HostReplay, GpuPass::Compose];

    fn section(ticks: &[u64], host_ns: u64) -> SectionTiming {
        let decoded = decode(&RASTER, ticks, 1.0, &[0; 4]);
        SectionTiming {
            id: 1,
            section: GpuSection::Raster,
            tick: 7,
            passes: decoded.passes,
            untimed: 0,
            span_ns: decoded.span_ns,
            busy_ns: decoded.busy_ns,
            host_ns,
        }
    }

    #[test]
    fn overlapping_passes_keep_their_durations_and_count_once_in_busy() {
        let timing = section(&[1_000, 1_600, 1_500, 2_000], 5_000);
        assert_eq!(timing.check(), Ok(()));
        assert_eq!(timing.span_ns, Some(1_000));
        assert_eq!(timing.busy_ns, 1_000);
        assert_eq!(timing.passes[0].sample, Ok((0, 600)));
        assert_eq!(timing.passes[1].sample, Ok((500, 500)));

        let gap = section(&[1_000, 1_200, 1_900, 2_000], 5_000);
        assert_eq!((gap.span_ns, gap.busy_ns), (Some(1_000), 300));
    }

    #[test]
    fn the_timestamp_period_scales_every_duration() {
        let decoded = decode(&RASTER, &[10, 20, 20, 40], 83.333, &[0; 4]);
        assert_eq!(decoded.passes[1].sample, Ok((833, 1_667)));
        assert_eq!(decoded.span_ns, Some(2_500));
    }

    #[test]
    fn a_pass_without_time_fails_the_check() {
        for (ticks, pass, fault) in [
            (
                [0, 1_600, 1_600, 2_000],
                GpuPass::HostReplay,
                SampleFault::Missing,
            ),
            (
                [1_000, 1_600, 1_600, 0],
                GpuPass::Compose,
                SampleFault::Missing,
            ),
            (
                [COUNTER_ERROR, 1_600, 1_600, 2_000],
                GpuPass::HostReplay,
                SampleFault::Missing,
            ),
            (
                [1_000, 1_600, 1_600, COUNTER_ERROR],
                GpuPass::Compose,
                SampleFault::Missing,
            ),
            (
                [1_000, 1_600, 1_700, 1_700],
                GpuPass::Compose,
                SampleFault::NotIncreasing,
            ),
            (
                [1_000, 1_600, 1_700, 1_650],
                GpuPass::Compose,
                SampleFault::NotIncreasing,
            ),
        ] {
            let timing = section(&ticks, 5_000);
            assert_eq!(
                timing.check(),
                Err(TimingFault::Pass { pass, fault }),
                "{ticks:?}"
            );
        }
    }

    #[test]
    fn passes_may_finish_out_of_encoding_order() {
        // The pass encoded last runs inside the first, then entirely before it.
        for (ticks, span, busy) in [
            ([1_000, 9_000, 1_600, 2_000], 8_000, 8_000),
            ([5_000, 9_000, 1_000, 2_000], 8_000, 5_000),
        ] {
            let timing = section(&ticks, 8_000);
            assert_eq!(timing.check(), Ok(()), "{ticks:?}");
            assert_eq!((timing.span_ns, timing.busy_ns), (Some(span), busy));
        }
    }

    #[test]
    fn a_section_longer_than_the_host_saw_fails_the_check() {
        // Whichever pass claims the excess.
        for ticks in [
            [1_000, 9_500, 9_000, 9_400],
            [1_000, 9_000, 9_000, 9_500],
            [9_000, 9_500, 1_000, 2_000],
        ] {
            assert_eq!(
                section(&ticks, 5_000).check(),
                Err(TimingFault::ExceedsHost {
                    span_ns: 8_500,
                    host_ns: 5_000
                }),
                "{ticks:?}"
            );
        }
    }

    #[test]
    fn samples_left_by_the_previous_section_are_missing() {
        let previous = [1_000, 1_600, 1_700, 2_000];
        // The second pass wrote neither sample, only its start, then only its end.
        for second in [[1_700, 2_000], [5_200, 2_000], [1_700, 5_300]] {
            let ticks = [5_000, 5_100, second[0], second[1]];
            let decoded = decode(&RASTER, &ticks, 1.0, &previous);
            assert_eq!(decoded.passes[0].sample, Ok((0, 100)));
            assert_eq!(decoded.passes[1].sample, Err(SampleFault::Missing));
            assert_eq!(decoded.span_ns, Some(100));
        }
        let decoded = decode(&RASTER, &previous, 1.0, &previous);
        assert_eq!((decoded.span_ns, decoded.busy_ns), (None, 0));
    }

    #[test]
    fn a_counter_error_or_a_wrap_spoils_only_its_own_section() {
        const WRAP: u64 = 1 << 36;
        let after = [100, 200, 200, 400];
        for (before, fault) in [
            ([1_000, COUNTER_ERROR, 1_600, 2_000], SampleFault::Missing),
            ([WRAP - 50, 20, 30, 60], SampleFault::NotIncreasing),
        ] {
            let spoiled = decode(&RASTER, &before, 1.0, &[0; 4]);
            assert_eq!(spoiled.passes[0].sample, Err(fault));
            let decoded = decode(&RASTER, &after, 1.0, &before);
            assert_eq!(decoded.passes[0].sample, Ok((0, 100)));
            assert_eq!(decoded.passes[1].sample, Ok((100, 200)));
        }
    }

    #[test]
    fn an_unusable_timestamp_period_is_refused() {
        for period in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(usable_period(period), None, "{period}");
        }
        assert_eq!(usable_period(1.0), Some(1.0));
    }

    #[test]
    fn untimed_passes_fail_the_check() {
        let mut timing = section(&[1_000, 1_600, 1_600, 2_000], 5_000);
        timing.untimed = 3;
        assert_eq!(timing.check(), Err(TimingFault::Untimed { count: 3 }));
    }

    #[test]
    fn the_feature_is_requested_only_when_armed_and_available() {
        let all = wgpu::Features::all();
        let none = wgpu::Features::empty();
        assert_eq!(
            optional_features(all, true),
            wgpu::Features::TIMESTAMP_QUERY
        );
        assert_eq!(optional_features(all, false), none);
        assert_eq!(optional_features(none, true), none);
    }

    #[test]
    fn a_timer_without_a_clock_times_nothing() {
        let mut timer = PassTimer::begin(None, GpuSection::Raster);
        let samples = timer.pass(GpuPass::HostReplay);
        assert!(samples.render().is_none() && samples.compute().is_none());
        assert!(timer.0.is_none());
    }
}
