//! Opt-in per-field event trace for the presentation-geometry pipeline.
//!
//! `FN64_GEOMETRY_TRACE=<path>` arms it for the process. Unarmed, each probe is one
//! `OnceLock` read and a branch. Armed, events append to a preallocated buffer under an
//! uncontended mutex; a writer thread drains it off the render, worker and shell threads,
//! and `flush` drains the rest synchronously at shell exit. Producer rows carry the
//! submission digest. Field rows join on the VI tick (`ViPresentation::noise_seed`).

use crate::device::pass_timing::{GpuSection, SectionTiming};
use std::io::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const NONE: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Render thread: field accepted into the pending slot. a = replaced pending tick.
    Submit,
    /// Render thread: submission refused. a = 1 slot lock busy, 2 worker closed.
    SubmitRefused,
    /// VI origin, stride, field width and height, X and Y scale registers, bank count.
    Scanout,
    /// Raw VI status and field bit, including scans with zero candidates.
    ViStatus,
    /// Base, exclusive end, physical width, height, bytes/pixel, rejection bits, generation.
    Candidate,
    /// Bank base, extent height and operation count.
    Target,
    /// Render thread: `prepare_field` refused. a = refusal discriminant.
    OfferRefused,
    /// Emulation thread: a target's replay history restarted. a = `replay::Loss`, b = target address.
    HistoryLost,
    /// Worker: job taken from pending. a = 1 when its epoch is already stale.
    JobStart,
    /// Worker: GPU raster submitted. a = raster ns, b = 0 full, 1 reused, 2 appended.
    Raster,
    /// Worker: job finished. a = service ns, b = 0 published, 1 discarded, 2 refused image.
    JobEnd,
    /// Worker: exact submission retired. a = wait ns.
    Retired,
    /// Worker: publishing replaced an untaken ready result. a = dropped tick.
    ReadyReplaced,
    /// Shell: take attempt. a = 0 none due, 1 lock busy, 2 taken, 3 stale/expired/closed.
    Take,
    /// Shell: one playback selection. See [`SelectRow`].
    Select,
    /// Selected density, run, required, last refusal, last blocker was
    /// resync, prior field tick and expected field interval.
    Recovery,
    // Producer rows: v0..3 = big-endian submission digest, v4 = target base.
    MissingPlan,
    EmptyPlan,
    StalePlan,
    MissingInput,
    Prepared,
    Nonresident,
    NoColorTarget,
    Unprepared,
    GenerationGap,
    ChangedBackground,
    OverlappingWrite,
    LostStep,
    Published,
    /// Motion scratch worker: slot job started. a = deadline_index, b = 1 if stale epoch.
    MotionJobStart,
    /// Motion scratch worker: scratch GPU raster + compose submitted. a = ns, b = flags.
    MotionRaster,
    /// Motion scratch worker: slot job completed. a = ns, b = 0 published, 1 stale, 2 refused.
    MotionJobEnd,
    /// Motion scratch worker: slot refused. a = refusal code.
    MotionRefused,
    /// Device time of one pass: section id, `GpuSection`, `GpuPass`, start after the
    /// section's earliest sample in ns, duration in ns (`-` when unusable), `SampleFault` or 0.
    GpuPass,
    /// Device time of one section: id, `GpuSection`, span ns, busy ns, timed passes,
    /// untimed passes, host ns bounding the span.
    GpuSection,
    /// A section went untimed because the query pool was full. a = `GpuSection`.
    GpuSectionDropped,
    /// This device has no timestamp queries; its passes stay untimed.
    GpuTimingUnavailable,
}

#[derive(Clone, Copy)]
struct Event {
    t_ns: u64,
    kind: Kind,
    thread: u8,
    tick: u64,
    v: [u64; 7],
}

/// One shell selection. `current_tick` is the field offered this pump.
#[derive(Clone, Copy, Debug)]
pub struct SelectRow {
    pub current_tick: u64,
    pub completed_tick: u64,
    /// 0 enhanced, 1 native, 2 hold, 3 current.
    pub choice: u8,
    /// 0 no completion, 1 used, 2 wrong allocation, 3 older than due,
    /// 4 scale mismatch, 5 refused image, 6 pending image, 7 discontinuity,
    /// 8 on time, held back during the run of good fields required for recovery.
    pub completion: u8,
    pub eligible: u64,
    pub displayed_tick: u64,
    pub pending_front: u64,
    pub pending_back: u64,
    pub selected_scale: u32,
    pub consecutive: u16,
    pub required: u16,
    pub last_refusal: Option<fn64_render::PresentationGeometryUnavailable>,
    pub resync: bool,
    pub prior_tick: u64,
    pub interval: u64,
}

struct Recorder {
    path: String,
    origin: Instant,
    events: Mutex<Vec<Event>>,
    written: Mutex<std::fs::File>,
}

const CAPACITY: usize = 1 << 15;

fn recorder() -> Option<&'static Recorder> {
    static RECORDER: OnceLock<Option<&'static Recorder>> = OnceLock::new();
    *RECORDER.get_or_init(|| {
        let path = crate::diag_env::diag_env("FN64_GEOMETRY_TRACE")?;
        let mut file = std::fs::File::create(&path)
            .unwrap_or_else(|error| panic!("FN64_GEOMETRY_TRACE={path}: cannot create: {error}"));
        writeln!(file, "t_ns\tthread\tkind\ttick\tv0\tv1\tv2\tv3\tv4\tv5\tv6")
            .expect("geometry trace header");
        let recorder: &'static Recorder = Box::leak(Box::new(Recorder {
            path: path.clone(),
            origin: Instant::now(),
            events: Mutex::new(Vec::with_capacity(CAPACITY)),
            written: Mutex::new(file),
        }));
        eprintln!("[fn64-geometry-trace] armed FN64_GEOMETRY_TRACE={path}");
        std::thread::Builder::new()
            .name("fn64-geometry-trace".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(250));
                recorder.drain();
            })
            .expect("geometry trace writer thread");
        Some(recorder)
    })
}

thread_local! {
    static THREAD: u8 = match std::thread::current().name() {
        Some("fn64-presentation-geometry") => b'w',
        Some("main") => b'm',
        _ => b'r',
    };
}

impl Recorder {
    fn push(&self, kind: Kind, tick: u64, v: [u64; 7]) {
        let t_ns = self.origin.elapsed().as_nanos() as u64;
        let thread = THREAD.with(|t| *t);
        self.events.lock().unwrap().push(Event {
            t_ns,
            kind,
            thread,
            tick,
            v,
        });
    }

    fn drain(&self) {
        let mut file = self.written.lock().unwrap();
        let events = std::mem::replace(
            &mut *self.events.lock().unwrap(),
            Vec::with_capacity(CAPACITY),
        );
        let mut out = std::io::BufWriter::new(&mut *file);
        let field = |v: u64| {
            if v == NONE {
                "-".to_string()
            } else {
                v.to_string()
            }
        };
        for e in events {
            let mut row = format!(
                "{}\t{}\t{:?}\t{}",
                e.t_ns,
                e.thread as char,
                e.kind,
                field(e.tick)
            );
            for v in e.v {
                row.push('\t');
                row.push_str(&field(v));
            }
            writeln!(out, "{row}")
                .unwrap_or_else(|error| panic!("FN64_GEOMETRY_TRACE={}: {error}", self.path));
        }
        out.flush()
            .unwrap_or_else(|error| panic!("FN64_GEOMETRY_TRACE={}: {error}", self.path));
    }
}

#[inline]
pub fn armed() -> bool {
    recorder().is_some()
}

#[inline]
pub fn record(kind: Kind, tick: u64, a: u64, b: u64) {
    if let Some(recorder) = recorder() {
        recorder.push(kind, tick, [a, b, NONE, NONE, NONE, NONE, NONE]);
    }
}

#[inline]
pub(in crate::production) fn producer(
    submission: &fn64_render_ir::SubmissionIdentity,
    kind: Kind,
    key: Option<crate::ColorTargetKey>,
    detail: u64,
    extra: u64,
) {
    if let Some(recorder) = recorder() {
        let mut values = [NONE; 7];
        for (word, bytes) in values
            .iter_mut()
            .zip(submission.digest().as_bytes().chunks_exact(8))
        {
            *word = u64::from_be_bytes(bytes.try_into().unwrap());
        }
        values[4] = key.map_or(NONE, |key| u64::from(key.address().get()));
        values[5] = detail;
        values[6] = extra;
        recorder.push(kind, NONE, values);
    }
}

pub(super) fn record_scanout(
    field: &fn64_render::PresentedPostViField,
    regs: fn64_render::ViScanoutRegisters,
    banks: &[super::replay::Bank],
    scale: super::PresentationGeometryScale,
    mode: super::PresentationComposeMode,
) {
    if let Some(recorder) = recorder() {
        recorder.push(
            Kind::Scanout,
            field.presentation().noise_seed,
            [
                regs.origin().into(),
                regs.width().into(),
                field.width().into(),
                field.height().into(),
                regs.x_scale_register().into(),
                regs.y_scale_register().into(),
                banks.len() as u64,
            ],
        );
        let tick = field.presentation().noise_seed;
        recorder.push(
            Kind::ViStatus,
            tick,
            [
                regs.status().into(),
                (regs.words()[4] & 1).into(),
                NONE,
                NONE,
                NONE,
                NONE,
                NONE,
            ],
        );
        for bank in banks {
            let key = bank.key;
            let base = key.address().get();
            let end = key.range().end();
            let width = key.extent().width();
            let mut bits = u64::from(regs.origin() < base)
                | (u64::from(regs.origin() >= end) << 1)
                | (u64::from(super::detail::row_step(regs, width).is_none()) << 2)
                | (u64::from(super::extents(key, scale).is_none()) << 3);
            if let Err(reason) = super::detail::check_support(field, key, scale.factor(), mode) {
                bits |= 1 << (4 + reason as u32);
            }
            recorder.push(
                Kind::Candidate,
                tick,
                [
                    base.into(),
                    end.into(),
                    width.into(),
                    key.extent().height().into(),
                    key.format().bytes_per_pixel().into(),
                    bits,
                    bank.generation,
                ],
            );
        }
    }
}

pub(super) fn record_target(tick: u64, key: crate::ColorTargetKey, ops: usize) {
    if let Some(recorder) = recorder() {
        recorder.push(
            Kind::Target,
            tick,
            [
                key.address().get().into(),
                key.extent().height().into(),
                ops as u64,
                NONE,
                NONE,
                NONE,
                NONE,
            ],
        );
    }
}

pub fn record_select(row: SelectRow) {
    if let Some(recorder) = recorder() {
        recorder.push(
            Kind::Select,
            row.current_tick,
            [
                row.completed_tick,
                u64::from(row.choice),
                u64::from(row.completion),
                row.eligible,
                row.displayed_tick,
                row.pending_front,
                row.pending_back,
            ],
        );
        recorder.push(
            Kind::Recovery,
            row.current_tick,
            [
                row.selected_scale.into(),
                row.consecutive.into(),
                row.required.into(),
                row.last_refusal.map_or(NONE, |reason| reason as u64),
                row.resync.into(),
                row.prior_tick,
                row.interval,
            ],
        );
    }
}

pub(crate) fn record_gpu_section(section: Result<SectionTiming, GpuSection>) {
    let Some(recorder) = recorder() else {
        return;
    };
    let section = match section {
        Ok(section) => section,
        Err(dropped) => return record(Kind::GpuSectionDropped, NONE, dropped as u64, NONE),
    };
    for timing in &section.passes {
        let (start, duration, fault) = match timing.sample {
            Ok((start, duration)) => (start, duration, 0),
            Err(fault) => (NONE, NONE, fault as u64),
        };
        recorder.push(
            Kind::GpuPass,
            section.tick,
            [
                section.id,
                section.section as u64,
                timing.pass as u64,
                start,
                duration,
                fault,
                NONE,
            ],
        );
    }
    recorder.push(
        Kind::GpuSection,
        section.tick,
        [
            section.id,
            section.section as u64,
            section.span_ns.unwrap_or(NONE),
            section.busy_ns,
            section.passes.len() as u64,
            section.untimed.into(),
            section.host_ns,
        ],
    );
    if let Err(fault) = section.check() {
        eprintln!(
            "[fn64-geometry-trace] GPU section {} ({:?}): {fault}",
            section.id, section.section
        );
    }
}

/// Write every buffered row now. Call once the shell has emitted its final counters.
pub fn flush() {
    if let Some(recorder) = recorder() {
        recorder.drain();
    }
}

#[cfg(test)]
pub(super) const PATH_KNOB: &str = "FN64_GEOMETRY_TRACE";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unarmed_trace_is_inert() {
        // The test harness never sets FN64_GEOMETRY_TRACE.
        if !crate::diag_env::diag_env_present(PATH_KNOB) {
            assert!(!armed());
            record(Kind::Submit, 1, NONE, NONE);
            flush();
        }
    }
}
