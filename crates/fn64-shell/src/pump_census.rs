//! Per-pump cost attribution for the live shell, gated by `FN64_PUMP_CENSUS=1`.
//!
//! # Why this exists
//!
//! `df9ad487` established the SHAPE of the shell's choppiness: the emulator
//! runs at 94.8% of real time, the interval p50 sits on the 16.67 ms deadline,
//! and 57.3% of pumps still exceed it. Because `pump_one_frame()` runs
//! synchronously on the winit event thread, a 35 ms pump has already blown the
//! next deadline when it returns, the scheduler re-anchors, and the frame is
//! dropped. That work deliberately stopped there: it had no DECOMPOSITION of
//! the slow pumps, only their distribution.
//!
//! `frame_census` cannot supply it. That instrument samples at emulated VI
//! FIELD boundaries on the headless block route; the shell's unit of latency is
//! a PUMP, and one pump is not one field-boundary sample. The shell's own
//! `TimingWindow` measures a pump's wall time and nothing about its contents.
//! Between them sits the question this module answers: what is inside a slow
//! pump that is not inside a fast one?
//!
//! # What it measures
//!
//! `fn64_abi::phase_timing()` already maintains every counter needed, as
//! monotonic per-thread running totals (see `counter_tree::TREE`). The guest
//! runs on the event thread -- `run_one_step` resumes corosensei coroutines on
//! the caller's stack -- so those thread-locals are the same ones the pump
//! advanced. This module therefore adds NO new timers to any hot path: it
//! reads the running totals once before and once after each pump and
//! attributes the difference to that pump. The per-pump cost is 2 reads of a
//! plain-`Cell` struct plus a push into a preallocated `Vec`.
//!
//! The phase counters themselves are armed by their OWN gates
//! (`FN64_PHASE_TIMING`, `FN64_EXECUTOR_SPLIT`, `FN64_RESUME_SPLIT`,
//! `FN64_DPC_COPY_CENSUS`). This module never arms them. An unarmed counter
//! reads a constant zero, and the report says NOT ARMED rather than presenting
//! the zero as "this phase costs nothing" -- the check-that-cannot-fail error
//! perf-method rule 6a exists to prevent.
//!
//! # Closure
//!
//! Per perf-method rule 31 the report refuses to present a split that does not
//! close. Every bucket is checked against its declared parent and the residual
//! is printed unconditionally. The outermost check is the one that matters
//! here and is unique to this instrument: the sum of the attributed phases must
//! not exceed the WALL time of the pump that contains them, because the wall
//! clock around `pump_one_frame` is an independent measurement of the same
//! interval. A subtree claiming more than its containing pump means the
//! attribution is wrong, not that a phase is expensive.
//!
//! # Gates
//!
//! - `FN64_PUMP_CENSUS=1` -- arm. Absent, empty, `0`: off, and every call in
//!   this module compiles to a `bool` load and a return.
//! - `FN64_PUMP_CENSUS_WARMUP=<n>` -- discard the first `n` pumps (default
//!   120). Boot pumps link sections and fault in pages; one of them dominates
//!   `max` forever.
//! - `FN64_PUMP_CENSUS_PUMPS=<n>` -- print the report and exit after `n`
//!   post-warmup pumps. Makes a windowed run bounded and repeatable without a
//!   human closing the window, which is what "repeated runs" requires.
//! - `FN64_PUMP_CENSUS_SEQUENCE=<n>` -- also dump the first `n` post-warmup
//!   pumps as raw per-pump rows. A series of summary percentiles cannot
//!   distinguish "the game entered a slow regime" from "the emulator
//!   alternates"; only the raw sequence can.
//!
//! The same sequence gate also emits `[wall-cadence-seq]` rows. Each row is
//! finalized at the following pump start and joins the exact scheduled
//! deadline, start debt, wake overshoot, reanchor decision, prior pump and
//! redraw costs, intended wait, and the remaining outside-loop residual under
//! the prior pump's index. Separate `[wall-swap-seq]` rows are indexed by the
//! ending swapped pump; keeping that backward-looking interval out of the
//! forward-looking cadence row prevents a false same-row correlation. The
//! final pump has no following start and is deliberately absent rather than
//! assigned a fabricated interval. All clocks are the `Instant`s the shell
//! already reads for its heartbeat pump/present timing; this collector adds no
//! hot clock read.
//!
//! Every census `*_ms`/`*_ns` time is an offset from `wall_origin`, which has
//! no meaning outside this process. On Darwin the report therefore starts with
//! one `[pump-census-clock]` line placing that origin on CLOCK_MONOTONIC_RAW,
//! the clock external traces (System Trace signposts, the raw-renderer slow
//! batch probe) are joined on. The bracket is read once when the origin is
//! fixed and once more at report time; the second read is a rate check, not a
//! second anchor. Arming adds six clock reads per run, none per pump.

#[cfg(feature = "field-costs")]
pub(crate) mod field_costs;

#[cfg(feature = "field-costs")]
pub(crate) fn collect_field_costs() -> bool {
    enabled() && pump_limit() != 0
}

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::framebuffer::{
    PresentCacheMode, PresentDependencyObservation, PresentDependencyReceipt,
};

/// One pump's wall time and the counter deltas attributed to it.
///
/// `u64` nanoseconds throughout: these are differences of monotonic running
/// totals, and a `saturating_sub` on a wrapped or reordered read yields 0
/// rather than a pinned maximum (the same choice `note_executor_split`
/// documents).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PumpSample {
    pub wall_ns: u64,
    pub steps: u64,
    pub swapped: bool,

    // ---- FN64_PHASE_TIMING
    pub executor_ns: u64,
    pub executor_calls: u64,
    pub gfx_ns: u64,
    pub gfx_calls: u64,
    pub gfx_lle_ns: u64,
    pub gfx_lle_calls: u64,
    pub gfx_lle_rsp_ns: u64,
    pub gfx_lle_rdp_ns: u64,
    pub render_join_wait_ns: u64,
    pub render_join_waits: u64,
    pub render_join_wait_later_graphics_ns: u64,
    pub render_join_later_graphics_waits: u64,
    pub render_join_wait_dmem_dependency_ns: u64,
    pub render_join_dmem_dependency_waits: u64,
    pub render_join_wait_later_graphics_and_dmem_dependency_ns: u64,
    pub render_join_later_graphics_and_dmem_dependency_waits: u64,
    /// Blocking joins at a raw-DPC retirement deadline. Outside
    /// `render_join_wait_ns`: they happen between guest slices, not inside
    /// the executor.
    pub render_join_rdp_deadline_waits: u64,
    pub render_join_wait_rdp_deadline_ns: u64,
    pub render_join_wait_max_ns: u64,
    /// Worker-thread wall time: visible for comparison, never additive with
    /// pump wall time or phase-tree closure.
    pub render_batch_worker_ns: u64,
    pub render_batch_worker_cpu_ns: u64,
    pub render_batch_worker_cpu_missing: u64,
    pub render_batches: u64,
    /// Worker completions published between the previous pump's exit read and
    /// this pump's entry read (process start for the first pump ever). Kept
    /// apart from the in-pump fields above so a completion is never joined to
    /// a DMEM wait in a pump it did not finish inside.
    pub prior_interval: WorkerTotals,
    pub audio_lle_ns: u64,
    pub audio_lle_rsp_ns: u64,
    pub audio_lle_calls: u64,
    pub vi_present_ns: u64,
    pub vi_present_calls: u64,
    /// Presentations that ran INSIDE `run_one_step`, and are therefore
    /// counted a SECOND time inside `executor_ns`. Ungated and expected zero:
    /// `counter_tree` declares `vi_present_ns` a root precisely because
    /// presentation runs on the harness's `advance_virtual_time` arm. A
    /// nonzero value refutes that for those pumps, and the two roots may not
    /// be added for them -- which is why this is read rather than assumed.
    pub vi_present_in_executor_calls: u64,

    // ---- FN64_EXECUTOR_SPLIT
    pub exec_resume_ns: u64,
    pub exec_mirror_ns: u64,
    pub exec_devtime_ns: u64,
    pub exec_guard_suspend_ns: u64,
    pub exec_guard_device_ns: u64,

    // ---- FN64_RESUME_SPLIT
    pub resume_reconcile_ns: u64,
    pub resume_cop0_ns: u64,
    pub resume_dispatch_ns: u64,
    pub resume_invalidate_ns: u64,
    pub resume_exit_ns: u64,
    pub resume_suspend_ns: u64,
    pub resume_resolve_ns: u64,
    pub resume_hostcall_ns: u64,
    pub resume_hostcall_calls: u64,

    // ---- task structure, always available
    pub gfx_tasks: u64,
    pub audio_tasks: u64,

    // ---- FN64_TASK_CPU_PHASE_CENSUS, renderer completion ordinals
    pub task_cpu_armed: bool,
    pub task_cpu_completion_before: u64,
    pub task_cpu_completion_after: u64,
    pub task_cpu_envelope_ns: u64,
    pub task_cpu_members: u64,
    pub task_cpu_member_ns: u64,
    pub task_cpu_all_cpu_member_ns: u64,
    pub task_cpu_compute_segment_ns: u64,
    pub task_cpu_renderer_work_ns: u64,
    pub task_cpu_member_accounted_ns: u64,
    pub task_cpu_execution_view_plan_residual_ns: u64,
    pub task_cpu_finalize_coordinator_ns: u64,
    pub task_cpu_post_view_wrapper_residual_ns: u64,
    pub task_cpu_outer_residual_ns: u64,
    pub task_cpu_rdp_front_half_ns: u64,

    // ---- existing ABI session/task-batch clocks joined at pump boundaries
    pub abi_phase_armed: bool,
    pub session_plan_ns: u64,
    pub session_finalize_ns: u64,
    pub session_execute_ns: u64,
    pub session_commit_ns: u64,
    pub task_batch_total_ns: u64,
    pub task_batch_setup_ns: u64,
    pub task_batch_plan_bind_ns: u64,
    pub task_batch_guest_reads_ns: u64,
    pub task_batch_staged_writes_ns: u64,
    pub task_batch_copyback_ns: u64,
    pub task_batch_publication_ns: u64,
    pub task_batch_tasks: u64,

    // ---- FN64_DPC_COPY_CENSUS
    pub rsp_steps_gfx: u64,
    pub rsp_steps_audio: u64,
    pub rsp_entries: u64,
    pub dpc_calls: u64,
}

/// Joined wall-clock attribution for one completed pump-to-pump interval.
///
/// The row is finalized only when the following pump starts. All durations
/// therefore share the exact pump index from [`PumpSample`] without guessing
/// which redraw callback belonged to which interval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WallCadenceSample {
    pub pump_index: usize,
    pub pump_start_ns: u64,
    pub scheduled_deadline_ns: u64,
    pub interval_ns: u64,
    pub start_debt_ns: u64,
    pub wake_overshoot_ns: u64,
    pub reanchored: bool,
    pub prior_pump_ns: u64,
    pub prior_present_ns: u64,
    pub intended_wait_ns: u64,
    pub outside_residual_ns: u64,
}

#[derive(Clone, Copy, Debug)]
struct PendingWallCadence {
    sample_index: Option<usize>,
    pump_start: Instant,
    pump_end: Instant,
    scheduled_deadline: Instant,
    next_deadline: Instant,
    start_debt_ns: u64,
    reanchored: bool,
    present_ns: u64,
}

/// Host-side wall time between two pumps, excluding the recorded present spans.
/// The OS/framework portion also includes descheduling; it is not a CPU clock.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CallbackPhase {
    PumpTail,
    AboutToWait,
    Redraw,
    Window,
    Lifecycle,
    AwaitWake,
    Dispatch,
}

const CALLBACK_PHASES: [&str; 7] = [
    "pump_tail",
    "about_to_wait",
    "redraw",
    "window",
    "lifecycle",
    "await_wake",
    "dispatch",
];

#[derive(Default)]
struct CallbackRow {
    /// Always zero since presentation moved to the window thread: no
    /// `fn64-emu` span precedes a present on this thread. Kept so the
    /// `[wall-callback]` columns stay stable for existing parsers.
    before_last_present: [u64; 7],
    after_deadline: [u64; 7],
    slowest_callback: (&'static str, u64),
    longest_gap: (&'static str, u64),
}

struct CallbackInterval {
    cursor: Instant,
    deadline: Instant,
    phase: CallbackPhase,
    name: &'static str,
    current_ns: u64,
    row: CallbackRow,
}

impl CallbackInterval {
    fn new(pump_end: Instant, deadline: Instant) -> Self {
        Self {
            cursor: pump_end,
            deadline,
            phase: CallbackPhase::PumpTail,
            name: "pump_tail",
            current_ns: 0,
            row: CallbackRow::default(),
        }
    }

    fn advance(&mut self, at: Instant) {
        let elapsed = at.duration_since(self.cursor).as_nanos() as u64;
        let late = at
            .saturating_duration_since(self.cursor.max(self.deadline))
            .as_nanos() as u64;
        let bucket = self.phase as usize;
        self.current_ns += elapsed;
        self.row.after_deadline[bucket] += late;
        self.cursor = at;
    }

    fn boundary(&mut self, at: Instant, phase: CallbackPhase, name: &'static str) {
        self.advance(at);
        if matches!(
            self.phase,
            CallbackPhase::AwaitWake | CallbackPhase::Dispatch
        ) {
            if self.current_ns > self.row.longest_gap.1 {
                self.row.longest_gap = (name, self.current_ns);
            }
        } else if self.current_ns > self.row.slowest_callback.1 {
            self.row.slowest_callback = (self.name, self.current_ns);
        }
        self.phase = phase;
        self.name = name;
        self.current_ns = 0;
    }

    fn finish(mut self, at: Instant) -> CallbackRow {
        self.boundary(at, CallbackPhase::AboutToWait, "next_pump");
        self.row
    }
}

fn render_callback_report(rows: &[(usize, CallbackRow)]) -> String {
    use std::fmt::Write as _;
    if rows.is_empty() {
        return String::new();
    }
    let mut out = String::from("[wall-callback] sequence: idx");
    for prefix in ["before_last_present", "after_wait_deadline"] {
        for name in CALLBACK_PHASES {
            write!(out, ",{prefix}_{name}_ns").unwrap();
        }
    }
    out.push_str(
        ",slowest_callback,slowest_callback_nonpresent_ns,longest_gap_ended_by,longest_gap_ns\n",
    );
    for (index, row) in rows {
        write!(out, "[wall-callback-seq] {index}").unwrap();
        for ns in row.before_last_present.iter().chain(&row.after_deadline) {
            write!(out, ",{ns}").unwrap();
        }
        writeln!(
            out,
            ",{},{},{},{}",
            row.slowest_callback.0, row.slowest_callback.1, row.longest_gap.0, row.longest_gap.1
        )
        .unwrap();
    }
    out
}

/// Cumulative raw-DPC worker completions. The worker publishes its count and
/// both clocks under one lock at batch completion, so these move together and
/// any two reads of the same series difference exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkerTotals {
    pub batches: u64,
    pub wall_ns: u64,
    pub cpu_ns: u64,
    pub cpu_missing: u64,
}

impl WorkerTotals {
    fn of(p: &PhaseSnapshot) -> Self {
        Self {
            batches: p.render_batches,
            wall_ns: p.render_batch_worker_ns,
            cpu_ns: p.render_batch_worker_cpu_ns,
            cpu_missing: p.render_batch_worker_cpu_missing,
        }
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            batches: self.batches.saturating_sub(earlier.batches),
            wall_ns: self.wall_ns.saturating_sub(earlier.wall_ns),
            cpu_ns: self.cpu_ns.saturating_sub(earlier.cpu_ns),
            cpu_missing: self.cpu_missing.saturating_sub(earlier.cpu_missing),
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            batches: self.batches + other.batches,
            wall_ns: self.wall_ns + other.wall_ns,
            cpu_ns: self.cpu_ns + other.cpu_ns,
            cpu_missing: self.cpu_missing + other.cpu_missing,
        }
    }
}

/// Whole-window worker accounting from cumulative reads at every pump entry
/// and exit. The window opens at the first sampled pump's entry and closes at
/// the report read. Every completion falls in exactly one of: before the
/// window (warmup and startup), inside a sampled pump, between two sampled
/// pumps (presentation, callbacks and the planned wait), or after the last
/// sampled pump's exit. Their sum must equal the closing cumulative read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WorkerWindow {
    last_exit: WorkerTotals,
    entry: WorkerTotals,
    opened: Option<WorkerTotals>,
    sampled: u64,
    in_pumps: WorkerTotals,
    between_pumps: WorkerTotals,
}

impl WorkerWindow {
    /// Returns the completions since the previous pump's exit.
    fn pump_entry(&mut self, at: WorkerTotals) -> WorkerTotals {
        self.entry = at;
        at.since(self.last_exit)
    }

    fn pump_exit(&mut self, at: WorkerTotals, sampled: bool) {
        if sampled {
            match self.opened {
                None => self.opened = Some(self.entry),
                Some(_) => {
                    self.between_pumps = self.between_pumps.plus(self.entry.since(self.last_exit))
                }
            }
            self.in_pumps = self.in_pumps.plus(at.since(self.entry));
            self.sampled += 1;
        }
        self.last_exit = at;
    }

    fn close(&self, at: WorkerTotals) -> Option<WorkerWindowReport> {
        let opened = self.opened?;
        let trailing = at.since(self.last_exit);
        let window = self.in_pumps.plus(self.between_pumps).plus(trailing);
        Some(WorkerWindowReport {
            sampled: self.sampled,
            pre_window: opened,
            in_pumps: self.in_pumps,
            between_pumps: self.between_pumps,
            trailing,
            window,
            closing: at,
            closes: opened.plus(window) == at,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkerWindowReport {
    sampled: u64,
    pre_window: WorkerTotals,
    in_pumps: WorkerTotals,
    between_pumps: WorkerTotals,
    trailing: WorkerTotals,
    window: WorkerTotals,
    closing: WorkerTotals,
    closes: bool,
}

fn render_worker_window_report(report: Option<WorkerWindowReport>) -> String {
    use std::fmt::Write as _;
    let Some(r) = report else {
        return String::new();
    };
    if r.closing.batches == 0 && r.window.batches == 0 && r.pre_window.batches == 0 {
        return String::new();
    }
    let mut out = String::from(
        "[raw-dpc] Whole-window worker completions from cumulative reads at every pump entry and exit.\n\
         [raw-dpc] in_pumps is the per-pump sequence total; between_pumps and trailing were never inside a pump.\n\
         [raw-dpc] A batch still running at the closing read is not counted.\n\
         [raw-dpc] window: scope,intervals,completed_batches,worker_wall_ns,worker_cpu_ns,worker_cpu_missing_batches\n",
    );
    let between = r.sampled.saturating_sub(1);
    for (scope, intervals, t) in [
        ("pre_window", 1, r.pre_window),
        ("in_pumps", r.sampled, r.in_pumps),
        ("between_pumps", between, r.between_pumps),
        ("trailing", 1, r.trailing),
        ("window", r.sampled + between + 1, r.window),
        ("closing_cumulative", 1, r.closing),
    ] {
        writeln!(
            out,
            "[raw-dpc-window] {scope},{intervals},{},{},{},{}",
            t.batches, t.wall_ns, t.cpu_ns, t.cpu_missing
        )
        .unwrap();
    }
    writeln!(
        out,
        "[raw-dpc] window closure: pre_window + window {} closing_cumulative",
        if r.closes { "==" } else { "!= (VIOLATION)" }
    )
    .unwrap();
    out
}

#[derive(Clone, Copy, Default, Debug, serde::Serialize)]
pub struct Segment {
    pub segments: u64,
    pub wall_ns: u64,
    pub interpreter_ns: u64,
    pub steps: u64,
}

impl Segment {
    fn delta(a: fn64_abi::SegmentTotals, b: fn64_abi::SegmentTotals) -> Self {
        Self {
            segments: a.segments.saturating_sub(b.segments),
            wall_ns: a.wall_ns.saturating_sub(b.wall_ns),
            interpreter_ns: a.interpreter_ns.saturating_sub(b.interpreter_ns),
            steps: a.steps.saturating_sub(b.steps),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, serde::Serialize)]
pub struct Segments {
    pub paced_audio_suspended: Segment,
    pub paced_audio_terminal: Segment,
    pub other_audio_suspended: Segment,
    pub other_audio_terminal: Segment,
    pub non_audio_suspended: Segment,
    pub non_audio_terminal: Segment,
}

impl PumpSample {
    pub fn for_recorder(
        before: fn64_abi::PumpTotals,
        after: fn64_abi::PumpTotals,
        wall_ns: u64,
    ) -> (Self, Segments) {
        let (a, b) = (after.rsp, before.rsp);
        let rsp = Segments {
            paced_audio_suspended: Segment::delta(a.paced_audio.suspended, b.paced_audio.suspended),
            paced_audio_terminal: Segment::delta(a.paced_audio.terminal, b.paced_audio.terminal),
            other_audio_suspended: Segment::delta(a.other_audio.suspended, b.other_audio.suspended),
            other_audio_terminal: Segment::delta(a.other_audio.terminal, b.other_audio.terminal),
            non_audio_suspended: Segment::delta(a.non_audio.suspended, b.non_audio.suspended),
            non_audio_terminal: Segment::delta(a.non_audio.terminal, b.non_audio.terminal),
        };
        let audio = [
            rsp.paced_audio_suspended,
            rsp.paced_audio_terminal,
            rsp.other_audio_suspended,
            rsp.other_audio_terminal,
        ];
        (
            Self {
                wall_ns,
                executor_ns: after.executor_ns.saturating_sub(before.executor_ns),
                audio_lle_ns: audio.iter().map(|s| s.wall_ns).sum(),
                audio_lle_rsp_ns: audio.iter().map(|s| s.interpreter_ns).sum(),
                render_join_wait_ns: after.join_ns.saturating_sub(before.join_ns),
                render_join_wait_rdp_deadline_ns: after
                    .deadline_ns
                    .saturating_sub(before.deadline_ns),
                ..Self::default()
            },
            rsp,
        )
    }
}

/// The raw running totals, read once at each pump boundary.
#[derive(Clone, Copy, Debug, Default)]
struct Totals {
    phase: PhaseSnapshot,
    gfx_tasks: u64,
    audio_tasks: u64,
    rsp_steps_gfx: u64,
    rsp_steps_audio: u64,
    rsp_entries: u64,
    dpc_calls: u64,
    task_cpu: Option<fn64_render_wgpu::TaskCpuPhaseRunningTotals>,
    session: fn64_abi::SessionPhaseTotals,
    task_batch: Option<fn64_abi::TaskBatchPhaseRunningTotals>,
}

/// Only the `PhaseTiming` fields this census attributes. A local copy rather
/// than storing `fn64_abi::PhaseTiming` directly, so adding a field upstream
/// cannot silently widen what this instrument claims to have measured.
#[derive(Clone, Copy, Debug, Default)]
struct PhaseSnapshot {
    executor_ns: u64,
    executor_calls: u64,
    gfx_ns: u64,
    gfx_calls: u64,
    gfx_lle_ns: u64,
    gfx_lle_calls: u64,
    gfx_lle_rsp_ns: u64,
    gfx_lle_rdp_ns: u64,
    render_join_wait_ns: u64,
    render_join_waits: u64,
    render_join_wait_later_graphics_ns: u64,
    render_join_later_graphics_waits: u64,
    render_join_wait_dmem_dependency_ns: u64,
    render_join_dmem_dependency_waits: u64,
    render_join_wait_later_graphics_and_dmem_dependency_ns: u64,
    render_join_later_graphics_and_dmem_dependency_waits: u64,
    render_join_rdp_deadline_waits: u64,
    render_join_wait_rdp_deadline_ns: u64,
    render_join_wait_max_ns: u64,
    render_batch_worker_ns: u64,
    render_batch_worker_cpu_ns: u64,
    render_batch_worker_cpu_missing: u64,
    render_batches: u64,
    audio_lle_ns: u64,
    audio_lle_rsp_ns: u64,
    audio_lle_calls: u64,
    vi_present_ns: u64,
    vi_present_calls: u64,
    vi_present_in_executor_calls: u64,
    exec_resume_ns: u64,
    exec_mirror_ns: u64,
    exec_devtime_ns: u64,
    exec_guard_suspend_ns: u64,
    exec_guard_device_ns: u64,
    resume_reconcile_ns: u64,
    resume_cop0_ns: u64,
    resume_dispatch_ns: u64,
    resume_invalidate_ns: u64,
    resume_exit_ns: u64,
    resume_suspend_ns: u64,
    resume_resolve_ns: u64,
    resume_hostcall_ns: u64,
    resume_hostcall_calls: u64,
}

impl Totals {
    fn read() -> Self {
        let p = fn64_abi::phase_timing();
        let (gfx_tasks, audio_tasks) = fn64_abi::task_counts();
        let fn64_abi::DpcCensusRunningTotals {
            rsp_steps_gfx,
            rsp_steps_audio,
            rsp_entries,
            dpc_calls,
        } = fn64_abi::dpc_census_running_totals();
        let task_cpu = fn64_render_wgpu::task_cpu_phase_running_totals();
        let session = fn64_abi::session_phase_running_totals();
        let task_batch = fn64_abi::task_batch_phase_running_totals();
        Self {
            phase: PhaseSnapshot {
                executor_ns: p.executor_ns,
                executor_calls: p.executor_calls,
                gfx_ns: p.gfx_ns,
                gfx_calls: p.gfx_calls,
                gfx_lle_ns: p.gfx_lle_ns,
                gfx_lle_calls: p.gfx_lle_calls,
                gfx_lle_rsp_ns: p.gfx_lle_rsp_ns,
                gfx_lle_rdp_ns: p.gfx_lle_rdp_ns,
                render_join_wait_ns: p.render_join_wait_ns,
                render_join_waits: p.render_join_waits,
                render_join_wait_later_graphics_ns: p.render_join_wait_later_graphics_ns,
                render_join_later_graphics_waits: p.render_join_later_graphics_waits,
                render_join_wait_dmem_dependency_ns: p.render_join_wait_dmem_dependency_ns,
                render_join_dmem_dependency_waits: p.render_join_dmem_dependency_waits,
                render_join_wait_later_graphics_and_dmem_dependency_ns: p
                    .render_join_wait_later_graphics_and_dmem_dependency_ns,
                render_join_later_graphics_and_dmem_dependency_waits: p
                    .render_join_later_graphics_and_dmem_dependency_waits,
                render_join_rdp_deadline_waits: p.render_join_rdp_deadline_waits,
                render_join_wait_rdp_deadline_ns: p.render_join_wait_rdp_deadline_ns,
                render_join_wait_max_ns: p.render_join_wait_max_ns,
                render_batch_worker_ns: p.render_batch_worker_ns,
                render_batch_worker_cpu_ns: p.render_batch_worker_cpu_ns,
                render_batch_worker_cpu_missing: p.render_batch_worker_cpu_missing,
                render_batches: p.render_batches,
                audio_lle_ns: p.audio_lle_ns,
                audio_lle_rsp_ns: p.audio_lle_rsp_ns,
                audio_lle_calls: p.audio_lle_calls,
                vi_present_ns: p.vi_present_ns,
                vi_present_calls: p.vi_present_calls,
                vi_present_in_executor_calls: p.vi_present_in_executor_calls,
                exec_resume_ns: p.exec_resume_ns,
                exec_mirror_ns: p.exec_mirror_ns,
                exec_devtime_ns: p.exec_devtime_ns,
                exec_guard_suspend_ns: p.exec_guard_suspend_ns,
                exec_guard_device_ns: p.exec_guard_device_ns,
                resume_reconcile_ns: p.resume_reconcile_ns,
                resume_cop0_ns: p.resume_cop0_ns,
                resume_dispatch_ns: p.resume_dispatch_ns,
                resume_invalidate_ns: p.resume_invalidate_ns,
                resume_exit_ns: p.resume_exit_ns,
                resume_suspend_ns: p.resume_suspend_ns,
                resume_resolve_ns: p.resume_resolve_ns,
                resume_hostcall_ns: p.resume_hostcall_ns,
                resume_hostcall_calls: p.resume_hostcall_calls,
            },
            gfx_tasks,
            audio_tasks,
            rsp_steps_gfx,
            rsp_steps_audio,
            rsp_entries,
            dpc_calls,
            task_cpu,
            session,
            task_batch,
        }
    }

    fn delta(&self, before: &Self, wall_ns: u64, steps: u64, swapped: bool) -> PumpSample {
        let (a, b) = (&self.phase, &before.phase);
        let task_cpu_armed = self.task_cpu.is_some() || before.task_cpu.is_some();
        let task_after = self.task_cpu.unwrap_or_default();
        let task_before = before.task_cpu.unwrap_or_default();
        let task_delta = fn64_render_wgpu::TaskCpuPhaseRunningTotals {
            completed_tasks: task_after
                .completed_tasks
                .saturating_sub(task_before.completed_tasks),
            task_envelope_ns: task_after
                .task_envelope_ns
                .saturating_sub(task_before.task_envelope_ns),
            attributed_members: task_after
                .attributed_members
                .saturating_sub(task_before.attributed_members),
            cpu_member_ns: task_after
                .cpu_member_ns
                .saturating_sub(task_before.cpu_member_ns),
            all_cpu_member_ns: task_after
                .all_cpu_member_ns
                .saturating_sub(task_before.all_cpu_member_ns),
            compute_segment_ns: task_after
                .compute_segment_ns
                .saturating_sub(task_before.compute_segment_ns),
            source_binding_load_ns: task_after
                .source_binding_load_ns
                .saturating_sub(task_before.source_binding_load_ns),
            prefix_capture_ns: task_after
                .prefix_capture_ns
                .saturating_sub(task_before.prefix_capture_ns),
            schedule_decode_row_prep_raster_ns: task_after
                .schedule_decode_row_prep_raster_ns
                .saturating_sub(task_before.schedule_decode_row_prep_raster_ns),
            candidate_seed_copy_ns: task_after
                .candidate_seed_copy_ns
                .saturating_sub(task_before.candidate_seed_copy_ns),
            execution_view_gross_ns: task_after
                .execution_view_gross_ns
                .saturating_sub(task_before.execution_view_gross_ns),
            finalize_coordinator_ns: task_after
                .finalize_coordinator_ns
                .saturating_sub(task_before.finalize_coordinator_ns),
        };
        let session_after = self.session;
        let session_before = before.session;
        let batch_after = self.task_batch.unwrap_or_default();
        let batch_before = before.task_batch.unwrap_or_default();
        PumpSample {
            wall_ns,
            steps,
            swapped,
            executor_ns: a.executor_ns.saturating_sub(b.executor_ns),
            executor_calls: a.executor_calls.saturating_sub(b.executor_calls),
            gfx_ns: a.gfx_ns.saturating_sub(b.gfx_ns),
            gfx_calls: a.gfx_calls.saturating_sub(b.gfx_calls),
            gfx_lle_ns: a.gfx_lle_ns.saturating_sub(b.gfx_lle_ns),
            gfx_lle_calls: a.gfx_lle_calls.saturating_sub(b.gfx_lle_calls),
            gfx_lle_rsp_ns: a.gfx_lle_rsp_ns.saturating_sub(b.gfx_lle_rsp_ns),
            gfx_lle_rdp_ns: a.gfx_lle_rdp_ns.saturating_sub(b.gfx_lle_rdp_ns),
            render_join_wait_ns: a.render_join_wait_ns.saturating_sub(b.render_join_wait_ns),
            render_join_waits: a.render_join_waits.saturating_sub(b.render_join_waits),
            render_join_wait_later_graphics_ns: a
                .render_join_wait_later_graphics_ns
                .saturating_sub(b.render_join_wait_later_graphics_ns),
            render_join_later_graphics_waits: a
                .render_join_later_graphics_waits
                .saturating_sub(b.render_join_later_graphics_waits),
            render_join_wait_dmem_dependency_ns: a
                .render_join_wait_dmem_dependency_ns
                .saturating_sub(b.render_join_wait_dmem_dependency_ns),
            render_join_dmem_dependency_waits: a
                .render_join_dmem_dependency_waits
                .saturating_sub(b.render_join_dmem_dependency_waits),
            render_join_wait_later_graphics_and_dmem_dependency_ns: a
                .render_join_wait_later_graphics_and_dmem_dependency_ns
                .saturating_sub(b.render_join_wait_later_graphics_and_dmem_dependency_ns),
            render_join_later_graphics_and_dmem_dependency_waits: a
                .render_join_later_graphics_and_dmem_dependency_waits
                .saturating_sub(b.render_join_later_graphics_and_dmem_dependency_waits),
            render_join_rdp_deadline_waits: a
                .render_join_rdp_deadline_waits
                .saturating_sub(b.render_join_rdp_deadline_waits),
            render_join_wait_rdp_deadline_ns: a
                .render_join_wait_rdp_deadline_ns
                .saturating_sub(b.render_join_wait_rdp_deadline_ns),
            render_join_wait_max_ns: a.render_join_wait_max_ns,
            render_batch_worker_ns: a
                .render_batch_worker_ns
                .saturating_sub(b.render_batch_worker_ns),
            render_batch_worker_cpu_ns: a
                .render_batch_worker_cpu_ns
                .saturating_sub(b.render_batch_worker_cpu_ns),
            render_batch_worker_cpu_missing: a
                .render_batch_worker_cpu_missing
                .saturating_sub(b.render_batch_worker_cpu_missing),
            render_batches: a.render_batches.saturating_sub(b.render_batches),
            // Set by the collector, which owns the inter-pump read.
            prior_interval: WorkerTotals::default(),
            audio_lle_ns: a.audio_lle_ns.saturating_sub(b.audio_lle_ns),
            audio_lle_rsp_ns: a.audio_lle_rsp_ns.saturating_sub(b.audio_lle_rsp_ns),
            audio_lle_calls: a.audio_lle_calls.saturating_sub(b.audio_lle_calls),
            vi_present_ns: a.vi_present_ns.saturating_sub(b.vi_present_ns),
            vi_present_calls: a.vi_present_calls.saturating_sub(b.vi_present_calls),
            vi_present_in_executor_calls: a
                .vi_present_in_executor_calls
                .saturating_sub(b.vi_present_in_executor_calls),
            exec_resume_ns: a.exec_resume_ns.saturating_sub(b.exec_resume_ns),
            exec_mirror_ns: a.exec_mirror_ns.saturating_sub(b.exec_mirror_ns),
            exec_devtime_ns: a.exec_devtime_ns.saturating_sub(b.exec_devtime_ns),
            exec_guard_suspend_ns: a
                .exec_guard_suspend_ns
                .saturating_sub(b.exec_guard_suspend_ns),
            exec_guard_device_ns: a
                .exec_guard_device_ns
                .saturating_sub(b.exec_guard_device_ns),
            resume_reconcile_ns: a.resume_reconcile_ns.saturating_sub(b.resume_reconcile_ns),
            resume_cop0_ns: a.resume_cop0_ns.saturating_sub(b.resume_cop0_ns),
            resume_dispatch_ns: a.resume_dispatch_ns.saturating_sub(b.resume_dispatch_ns),
            resume_invalidate_ns: a
                .resume_invalidate_ns
                .saturating_sub(b.resume_invalidate_ns),
            resume_exit_ns: a.resume_exit_ns.saturating_sub(b.resume_exit_ns),
            resume_suspend_ns: a.resume_suspend_ns.saturating_sub(b.resume_suspend_ns),
            resume_resolve_ns: a.resume_resolve_ns.saturating_sub(b.resume_resolve_ns),
            resume_hostcall_ns: a.resume_hostcall_ns.saturating_sub(b.resume_hostcall_ns),
            resume_hostcall_calls: a
                .resume_hostcall_calls
                .saturating_sub(b.resume_hostcall_calls),
            gfx_tasks: self.gfx_tasks.saturating_sub(before.gfx_tasks),
            audio_tasks: self.audio_tasks.saturating_sub(before.audio_tasks),
            task_cpu_armed,
            task_cpu_completion_before: task_before.completed_tasks,
            task_cpu_completion_after: task_after.completed_tasks,
            task_cpu_envelope_ns: task_delta.task_envelope_ns,
            task_cpu_members: task_delta.attributed_members,
            task_cpu_member_ns: task_delta.cpu_member_ns,
            task_cpu_all_cpu_member_ns: task_delta.all_cpu_member_ns,
            task_cpu_compute_segment_ns: task_delta.compute_segment_ns,
            task_cpu_renderer_work_ns: task_delta.renderer_work_ns(),
            task_cpu_member_accounted_ns: task_delta.member_accounted_ns(),
            task_cpu_execution_view_plan_residual_ns: task_delta
                .execution_view_captured_read_plan_residual_ns(),
            task_cpu_finalize_coordinator_ns: task_delta.finalize_coordinator_ns,
            task_cpu_post_view_wrapper_residual_ns: task_delta.post_view_wrapper_residual_ns(),
            task_cpu_outer_residual_ns: task_delta.outer_task_residual_ns(),
            // The threaded RDP front half ends when the worker is enqueued;
            // the task envelope starts on that worker and can overlap later
            // guest execution. They are independent different-thread clocks,
            // not parent/child clocks, so subtracting either is invalid.
            task_cpu_rdp_front_half_ns: a.gfx_lle_rdp_ns.saturating_sub(b.gfx_lle_rdp_ns),
            abi_phase_armed: (session_after.submissions > 0 || session_before.submissions > 0)
                && (self.task_batch.is_some() || before.task_batch.is_some()),
            session_plan_ns: session_after.plan_ns.saturating_sub(session_before.plan_ns),
            session_finalize_ns: session_after
                .finalize_ns
                .saturating_sub(session_before.finalize_ns),
            session_execute_ns: session_after
                .execute_ns
                .saturating_sub(session_before.execute_ns),
            session_commit_ns: session_after
                .commit_ns
                .saturating_sub(session_before.commit_ns),
            task_batch_total_ns: batch_after.total_ns.saturating_sub(batch_before.total_ns),
            task_batch_setup_ns: batch_after.setup_ns.saturating_sub(batch_before.setup_ns),
            task_batch_plan_bind_ns: batch_after
                .plan_bind_ns
                .saturating_sub(batch_before.plan_bind_ns),
            task_batch_guest_reads_ns: batch_after
                .guest_reads_ns
                .saturating_sub(batch_before.guest_reads_ns),
            task_batch_staged_writes_ns: batch_after
                .staged_writes_ns
                .saturating_sub(batch_before.staged_writes_ns),
            task_batch_copyback_ns: batch_after
                .copyback_ns
                .saturating_sub(batch_before.copyback_ns),
            task_batch_publication_ns: batch_after
                .publication_ns
                .saturating_sub(batch_before.publication_ns),
            task_batch_tasks: batch_after.tasks.saturating_sub(batch_before.tasks),
            rsp_steps_gfx: self.rsp_steps_gfx.saturating_sub(before.rsp_steps_gfx),
            rsp_steps_audio: self.rsp_steps_audio.saturating_sub(before.rsp_steps_audio),
            rsp_entries: self.rsp_entries.saturating_sub(before.rsp_entries),
            dpc_calls: self.dpc_calls.saturating_sub(before.dpc_calls),
        }
    }
}

/// The census settings, installed once at boot from the resolved
/// configuration.
///
/// A `OnceLock` rather than a parameter threaded to every call site: `enabled()`
/// is consulted from deep inside the pump loop, on paths that have no `Knobs`
/// in scope and must stay free of an extra argument. The read is still made
/// exactly once, and no longer from the process environment -- `install` is
/// called from `boot()` before the first pump.
static SETTINGS: OnceLock<Settings> = OnceLock::new();

#[derive(Debug, Default)]
struct Settings {
    enabled: bool,
    warmup: usize,
    pump_limit: usize,
    sequence_len: usize,
}

fn flag(value: &Option<String>) -> bool {
    value.as_deref() == Some("1")
}

fn count(value: &Option<String>, default: usize) -> usize {
    value
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Install the resolved census settings. Called once from `boot()`; a second
/// call is ignored, which is the same "read once at startup" semantics the
/// per-knob `OnceLock`s had.
pub fn install(sinks: &crate::cli::SinkKnobs) {
    let _ = SETTINGS.set(Settings {
        enabled: flag(&sinks.pump_census),
        warmup: count(&sinks.pump_census_warmup, 120),
        pump_limit: count(&sinks.pump_census_pumps, 0),
        sequence_len: count(&sinks.pump_census_sequence, 0),
    });
}

/// The installed settings, or all-defaults (census off) if `install` was never
/// called -- which is the case in unit tests and in any harness that links
/// this module without booting a shell.
fn settings() -> &'static Settings {
    static FALLBACK: Settings = Settings {
        enabled: false,
        warmup: 120,
        pump_limit: 0,
        sequence_len: 0,
    };
    SETTINGS.get().unwrap_or(&FALLBACK)
}

pub fn enabled() -> bool {
    settings().enabled
}

fn warmup() -> usize {
    settings().warmup
}

/// Post-warmup pumps after which the run reports and exits. `0` = never.
fn pump_limit() -> usize {
    settings().pump_limit
}

fn sequence_len() -> usize {
    settings().sequence_len
}

/// One 60 Hz field. The budget the over-budget fraction is taken against, and
/// the fast/slow population boundary -- the SAME threshold `df9ad487`'s
/// `over_budget` counter uses, so the two numbers are comparable.
pub const FIELD_BUDGET_MS: f64 = 1000.0 / 60.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ExecutorYieldPopulation {
    pumps: u64,
    totals: fn64_runtime::ExecutorYieldCensusTotals,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExecutorYieldPumpSplit {
    previous: fn64_runtime::ExecutorYieldCensusTotals,
    fast: ExecutorYieldPopulation,
    slow: ExecutorYieldPopulation,
}

impl ExecutorYieldPumpSplit {
    fn new(previous: fn64_runtime::ExecutorYieldCensusTotals) -> Self {
        Self {
            previous,
            fast: ExecutorYieldPopulation::default(),
            slow: ExecutorYieldPopulation::default(),
        }
    }

    fn record(&mut self, current: fn64_runtime::ExecutorYieldCensusTotals, slow: bool) {
        let population = if slow { &mut self.slow } else { &mut self.fast };
        population.pumps = population.pumps.saturating_add(1);
        add_executor_yield_totals(
            &mut population.totals,
            executor_yield_delta(current, self.previous),
        );
        self.previous = current;
    }
}

fn executor_yield_delta(
    after: fn64_runtime::ExecutorYieldCensusTotals,
    before: fn64_runtime::ExecutorYieldCensusTotals,
) -> fn64_runtime::ExecutorYieldCensusTotals {
    let mut delta = fn64_runtime::ExecutorYieldCensusTotals {
        returns: after.returns.saturating_sub(before.returns),
        total_resumes: after.total_resumes.saturating_sub(before.total_resumes),
        total_resume_wall_ns: after
            .total_resume_wall_ns
            .saturating_sub(before.total_resume_wall_ns),
        ..Default::default()
    };
    for ((out, after), before) in delta
        .resumes
        .iter_mut()
        .zip(after.resumes)
        .zip(before.resumes)
    {
        *out = after.saturating_sub(before);
    }
    for ((out, after), before) in delta.yields.iter_mut().zip(after.yields).zip(before.yields) {
        *out = after.saturating_sub(before);
    }
    delta
}

fn add_executor_yield_totals(
    into: &mut fn64_runtime::ExecutorYieldCensusTotals,
    add: fn64_runtime::ExecutorYieldCensusTotals,
) {
    macro_rules! add_field {
        ($field:ident) => {
            into.$field = into.$field.saturating_add(add.$field)
        };
    }
    add_field!(returns);
    add_field!(total_resumes);
    add_field!(total_resume_wall_ns);
    for (into, add) in into.resumes.iter_mut().zip(add.resumes) {
        *into = into.saturating_add(add);
    }
    for (into, add) in into.yields.iter_mut().zip(add.yields) {
        *into = into.saturating_add(add);
    }
}

/// `raw_before_ns <= raw(instant) <= raw_after_ns`, where `instant` lies
/// `since_origin_ns` after the census `wall_origin`. The offset is unsigned
/// because the origin is `min(first pump start, its deadline)` and every read
/// happens at or after that pump start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClockBracket {
    raw_before_ns: u64,
    since_origin_ns: u64,
    raw_after_ns: u64,
}

impl ClockBracket {
    #[cfg(target_os = "macos")]
    fn read(origin: Instant) -> Option<Self> {
        let raw_before_ns = monotonic_raw_ns();
        let instant = Instant::now();
        let raw_after_ns = monotonic_raw_ns();
        let since_origin_ns = instant
            .checked_duration_since(origin)
            .expect("census wall_origin is never after a later Instant read")
            .as_nanos() as u64;
        Some(Self {
            raw_before_ns,
            since_origin_ns,
            raw_after_ns,
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn read(_origin: Instant) -> Option<Self> {
        None
    }

    /// Inclusive CLOCK_MONOTONIC_RAW bounds on the instant of `wall_origin`.
    fn origin_raw_ns(&self) -> (u64, u64) {
        let at = |raw: u64| {
            raw.checked_sub(self.since_origin_ns)
                .expect("census origin precedes CLOCK_MONOTONIC_RAW zero")
        };
        (at(self.raw_before_ns), at(self.raw_after_ns))
    }
}

#[cfg(target_os = "macos")]
fn monotonic_raw_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // The caller owns writable timespec storage and the kernel retains no pointer.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    assert_eq!(
        rc,
        0,
        "pump census CLOCK_MONOTONIC_RAW failed: {}",
        std::io::Error::last_os_error()
    );
    u64::try_from(ts.tv_sec)
        .ok()
        .and_then(|s| s.checked_mul(1_000_000_000))
        .and_then(|s| s.checked_add(u64::try_from(ts.tv_nsec).ok()?))
        .expect("CLOCK_MONOTONIC_RAW does not fit u64 nanoseconds")
}

/// Each origin estimate subtracts an `Instant` difference (one floor to whole
/// ns) from a CLOCK_MONOTONIC_RAW read (another floor, from a different
/// tick-to-ns conversion), so it is off by up to 1 ns. The open and close
/// estimates both carry that, which bounds how far the two origin intervals can
/// miss each other with the clocks in perfect step. The brackets are often
/// zero-width (all three reads inside one 24 MHz tick), so without this slack
/// about 1 comparison in 5 reports `DIVERGED` by exactly 1 ns, load or no load.
const ORIGIN_ROUNDING_SLACK_NS: i128 = 2;

/// A census time `t` ns after `wall_origin` maps to CLOCK_MONOTONIC_RAW
/// `[origin_raw_lo_ns + t, origin_raw_hi_ns + t]` while `rate_check` is
/// `consistent`. `DIVERGED` means the two clocks did not advance together
/// between the reads (for example across system sleep), so no single offset
/// holds for the whole run.
fn render_clock_anchor(
    pid: u32,
    opening: Option<ClockBracket>,
    closing: Option<ClockBracket>,
) -> String {
    let Some(open) = opening else {
        return if cfg!(target_os = "macos") {
            String::new()
        } else {
            "[pump-census-clock] NOT EMITTED: the CLOCK_MONOTONIC_RAW origin anchor is Darwin-only\n"
                .to_owned()
        };
    };
    let (lo, hi) = open.origin_raw_ns();
    let mut line = format!(
        "[pump-census-clock] schema=fn64.pump-census-clock.v1 pid={pid} clock=CLOCK_MONOTONIC_RAW \
         origin=wall_origin raw_before_ns={} instant_since_origin_ns={} raw_after_ns={} \
         origin_raw_lo_ns={lo} origin_raw_hi_ns={hi} bracket_ns={}",
        open.raw_before_ns,
        open.since_origin_ns,
        open.raw_after_ns,
        hi - lo,
    );
    match closing {
        Some(close) => {
            let (close_lo, close_hi) = close.origin_raw_ns();
            let drift_lo = i128::from(close_lo) - i128::from(hi);
            let drift_hi = i128::from(close_hi) - i128::from(lo);
            let slack = ORIGIN_ROUNDING_SLACK_NS;
            let verdict = if drift_lo <= slack && -slack <= drift_hi {
                "consistent"
            } else {
                "DIVERGED"
            };
            line.push_str(&format!(
                " close_raw_before_ns={} close_instant_since_origin_ns={} close_raw_after_ns={} \
                 origin_drift_ns=[{drift_lo},{drift_hi}] rate_check={verdict}\n",
                close.raw_before_ns, close.since_origin_ns, close.raw_after_ns,
            ));
        }
        None => line.push_str(" rate_check=NOT_MEASURED\n"),
    }
    line
}

/// The collector. Owned by `Shell`; not a global, because the shell has
/// exactly one pump loop and a thread-local would hide that.
pub struct PumpCensus {
    armed: bool,
    seen: usize,
    before: Totals,
    #[cfg(feature = "field-costs")]
    pub(crate) costs: field_costs::Rows,
    samples: Vec<PumpSample>,
    wall_origin: Option<Instant>,
    clock_anchor: Option<ClockBracket>,
    pending_wall: Option<PendingWallCadence>,
    wall_samples: Vec<WallCadenceSample>,
    callback_interval: Option<CallbackInterval>,
    callback_rows: Vec<(usize, CallbackRow)>,
    swap_wall_samples: Vec<(usize, u64)>,
    present_dependencies: Vec<(usize, PresentDependencyReceipt)>,
    last_swap_started: Option<Instant>,
    executor_yield: Option<ExecutorYieldPumpSplit>,
    executor_yield_checked: bool,
    worker_window: WorkerWindow,
    prior_interval: WorkerTotals,
    reported: bool,
}

impl PumpCensus {
    pub fn new() -> Self {
        Self {
            armed: enabled(),
            seen: 0,
            before: Totals::default(),
            #[cfg(feature = "field-costs")]
            costs: field_costs::Rows::default(),
            samples: Vec::new(),
            wall_origin: None,
            clock_anchor: None,
            pending_wall: None,
            wall_samples: Vec::new(),
            callback_interval: None,
            callback_rows: Vec::new(),
            swap_wall_samples: Vec::new(),
            present_dependencies: Vec::new(),
            last_swap_started: None,
            executor_yield: None,
            executor_yield_checked: false,
            worker_window: WorkerWindow::default(),
            prior_interval: WorkerTotals::default(),
            reported: false,
        }
    }

    pub fn armed(&self) -> bool {
        self.armed
    }

    /// The instant every census `*_ms`/`*_ns` offset is measured from, once
    /// the first armed pump has fixed it.
    pub fn wall_origin(&self) -> Option<Instant> {
        self.wall_origin
    }

    /// Read the running totals immediately before a pump. Cheap enough to be
    /// unconditional when armed; a no-op when not.
    pub fn before_pump(&mut self, started: Instant, scheduled_deadline: Instant) {
        if !self.armed {
            return;
        }
        self.finish_wall_interval(started);
        if self.wall_origin.is_none() {
            let origin = started.min(scheduled_deadline);
            self.wall_origin = Some(origin);
            self.clock_anchor = ClockBracket::read(origin);
        }
        if self.samples.capacity() == 0 {
            // One allocation for the whole run, taken on the first armed pump
            // rather than at construction so an unarmed shell allocates
            // nothing. Sized to the bounded run when one was requested.
            let cap = if pump_limit() > 0 { pump_limit() } else { 8192 };
            self.samples.reserve(cap);
            self.wall_samples.reserve(cap);
            self.swap_wall_samples.reserve(cap / 2);
            self.present_dependencies.reserve(cap);
        }
        #[cfg(feature = "field-costs")]
        if collect_field_costs() && self.seen >= warmup() {
            self.costs.before(pump_limit());
        }
        self.before = Totals::read();
        self.prior_interval = self
            .worker_window
            .pump_entry(WorkerTotals::of(&self.before.phase));
        if !self.executor_yield_checked {
            self.executor_yield_checked = true;
            if fn64_abi::executor_yield_census_armed() {
                self.executor_yield = Some(ExecutorYieldPumpSplit::new(
                    fn64_abi::executor_yield_census_totals()
                        .expect("armed executor yield census had no aggregate totals"),
                ));
            }
        }
    }

    /// Attribute the counter deltas since `before_pump` to this pump.
    /// Returns true when the requested pump budget is exhausted.
    #[allow(clippy::too_many_arguments)]
    pub fn after_pump(
        &mut self,
        wall: Duration,
        steps: u64,
        swapped: bool,
        started: Instant,
        scheduled_deadline: Instant,
        next_deadline: Instant,
        reanchored: bool,
        present_dependency: Option<PresentDependencyReceipt>,
    ) -> bool {
        if !self.armed {
            return false;
        }
        self.seen += 1;
        let after = Totals::read();
        let executor_yield_after = self.executor_yield.as_ref().map(|_| {
            fn64_abi::executor_yield_census_totals()
                .expect("armed executor yield census became unarmed during a pump")
        });
        let sample_index = if self.seen <= warmup() {
            None
        } else {
            #[cfg(feature = "field-costs")]
            if collect_field_costs() {
                self.costs.after(
                    self.wall_origin.expect("armed pump has an origin"),
                    started + wall,
                    next_deadline,
                );
            }
            let mut sample = after.delta(&self.before, wall.as_nanos() as u64, steps, swapped);
            sample.prior_interval = self.prior_interval;
            self.samples.push(sample);
            Some(self.samples.len() - 1)
        };
        self.worker_window
            .pump_exit(WorkerTotals::of(&after.phase), sample_index.is_some());
        let swap_to_swap_ns = (sample_index.is_some() && swapped)
            .then(|| {
                self.last_swap_started
                    .and_then(|previous| started.checked_duration_since(previous))
                    .map(|duration| duration.as_nanos() as u64)
            })
            .flatten();
        if let (Some(index), Some(duration)) = (sample_index, swap_to_swap_ns) {
            self.swap_wall_samples.push((index, duration));
        }
        if let (Some(index), Some(receipt)) = (sample_index, present_dependency) {
            self.present_dependencies.push((index, receipt));
        }
        if sample_index.is_some() && swapped {
            self.last_swap_started = Some(started);
        } else if sample_index.is_none() {
            self.last_swap_started = None;
        }
        debug_assert!(self.pending_wall.is_none());
        if sample_index.is_some_and(|index| index < sequence_len()) {
            self.callback_interval = Some(CallbackInterval::new(started + wall, next_deadline));
        }
        self.pending_wall = Some(PendingWallCadence {
            sample_index,
            pump_start: started,
            pump_end: started + wall,
            scheduled_deadline,
            next_deadline,
            start_debt_ns: started
                .checked_duration_since(scheduled_deadline)
                .unwrap_or_default()
                .as_nanos() as u64,
            reanchored,
            present_ns: 0,
        });
        let limit = pump_limit();
        if let (Some(split), Some(totals)) = (&mut self.executor_yield, executor_yield_after) {
            if self.seen > warmup() {
                split.record(
                    totals,
                    wall.as_nanos() as u64 > (FIELD_BUDGET_MS * 1e6) as u64,
                );
            } else {
                split.previous = totals;
            }
        }
        limit > 0 && self.samples.len() >= limit
    }

    /// The sampled pump whose interval is open: the one that prepared any
    /// frame published now. A frame carries it so its window present is
    /// attributed to that pump however late its report arrives.
    pub fn present_origin(&self) -> Option<usize> {
        self.pending_wall.and_then(|pending| pending.sample_index)
    }

    /// Attribute a window-thread present to the pump that prepared its frame.
    ///
    /// The present ran on the window thread, concurrently with `fn64-emu`,
    /// and its report reaches this thread at an arbitrary later point --
    /// possibly after `origin`'s interval closed, and with timestamps older
    /// than this thread's callback cursor. It therefore never feeds the
    /// callback cursor or the interval's wait arithmetic; it only adds window
    /// time to `origin`'s `prior_present_ns`.
    pub fn record_window_present(&mut self, origin: Option<usize>, wall: Duration) {
        if !self.armed {
            return;
        }
        let Some(origin) = origin else {
            return;
        };
        let ns = wall.as_nanos() as u64;
        if let Some(pending) = self
            .pending_wall
            .as_mut()
            .filter(|pending| pending.sample_index == Some(origin))
        {
            pending.present_ns = pending.present_ns.saturating_add(ns);
            return;
        }
        if let Ok(position) = self
            .wall_samples
            .binary_search_by_key(&origin, |sample| sample.pump_index)
        {
            let sample = &mut self.wall_samples[position];
            sample.prior_present_ns = sample.prior_present_ns.saturating_add(ns);
        }
    }

    pub fn callback_boundary(&mut self, phase: CallbackPhase, name: &'static str) {
        if let Some(interval) = &mut self.callback_interval {
            interval.boundary(Instant::now(), phase, name);
        }
    }

    pub fn measuring_callbacks(&self) -> bool {
        self.callback_interval.is_some()
    }

    fn finish_wall_interval(&mut self, next_started: Instant) {
        let Some(pending) = self.pending_wall.take() else {
            return;
        };
        let Some(pump_index) = pending.sample_index else {
            return;
        };
        if let Some(interval) = self.callback_interval.take() {
            self.callback_rows.push((pump_index, interval.finish(next_started)));
        }
        let origin = self
            .wall_origin
            .expect("armed wall cadence must retain its first pump origin");
        // Presents run on the window thread and never delay this one.
        let ready = pending.pump_end;
        let intended_wait = pending
            .next_deadline
            .checked_duration_since(ready)
            .unwrap_or_default();
        let wake_boundary = pending.next_deadline.max(ready);
        let interval = next_started
            .checked_duration_since(pending.pump_start)
            .unwrap_or_default();
        let outside_residual_ns = (interval.as_nanos() as u64)
            .saturating_sub(
                pending
                    .pump_end
                    .duration_since(pending.pump_start)
                    .as_nanos() as u64,
            )
            .saturating_sub(intended_wait.as_nanos() as u64);
        self.wall_samples.push(WallCadenceSample {
            pump_index,
            pump_start_ns: pending.pump_start.duration_since(origin).as_nanos() as u64,
            scheduled_deadline_ns: pending
                .scheduled_deadline
                .checked_duration_since(origin)
                .unwrap_or_default()
                .as_nanos() as u64,
            interval_ns: interval.as_nanos() as u64,
            start_debt_ns: pending.start_debt_ns,
            wake_overshoot_ns: next_started
                .checked_duration_since(wake_boundary)
                .unwrap_or_default()
                .as_nanos() as u64,
            reanchored: pending.reanchored,
            prior_pump_ns: pending
                .pump_end
                .duration_since(pending.pump_start)
                .as_nanos() as u64,
            prior_present_ns: pending.present_ns,
            intended_wait_ns: intended_wait.as_nanos() as u64,
            outside_residual_ns,
        });
    }

    pub fn samples(&self) -> &[PumpSample] {
        &self.samples
    }

    pub fn wall_samples(&self) -> &[WallCadenceSample] {
        &self.wall_samples
    }

    /// Print once. Idempotent: the bounded-run exit path and any later
    /// teardown both call it, and a report printed twice reads as two runs.
    pub fn report_once(&mut self, renderer: &str) {
        if !self.armed || self.reported {
            return;
        }
        self.reported = true;
        let closing_anchor = self.wall_origin.and_then(ClockBracket::read);
        print!(
            "{}",
            render_clock_anchor(std::process::id(), self.clock_anchor, closing_anchor)
        );
        print!("{}", render_report(&self.samples, renderer, sequence_len()));
        let closing = fn64_abi::phase_timing();
        print!(
            "{}",
            render_worker_window_report(self.worker_window.close(WorkerTotals {
                batches: closing.render_batches,
                wall_ns: closing.render_batch_worker_ns,
                cpu_ns: closing.render_batch_worker_cpu_ns,
                cpu_missing: closing.render_batch_worker_cpu_missing,
            }))
        );
        print!("{}", render_callback_report(&self.callback_rows));
        print!(
            "{}",
            render_wall_report(&self.wall_samples, &self.swap_wall_samples, sequence_len())
        );
        print!(
            "{}",
            render_present_dependency_report(&self.present_dependencies, sequence_len())
        );
        print!("{}", render_session_phase_report());
        print!(
            "{}",
            render_executor_yield_census_report(self.executor_yield.as_ref())
        );
        #[cfg(feature = "field-costs")]
        if collect_field_costs() {
            self.costs.report(&self.samples);
        }
    }
}

/// The executor owns the only complete view of which typed `Resume` entered
/// each guest thread and which typed `Yield` came back. Keep this beside the
/// pump report so a bounded live run prints the census before its exit path.
fn render_executor_yield_census_report(split: Option<&ExecutorYieldPumpSplit>) -> String {
    render_executor_yield_census_snapshot(fn64_abi::executor_yield_census_snapshot(), split)
}

fn render_executor_yield_census_snapshot(
    snapshot: fn64_runtime::ExecutorYieldCensusSnapshot,
    split: Option<&ExecutorYieldPumpSplit>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let fn64_runtime::ExecutorYieldCensusSnapshot::Armed(report) = snapshot else {
        let _ = writeln!(
            out,
            "[executor-yield-census] NOT ARMED ({})",
            fn64_runtime::EXECUTOR_YIELD_CENSUS_ENV
        );
        let _ = writeln!(
            out,
            "[executor-yield-census] fast|slow split NOT MEASURED: zeros are not costs."
        );
        return out;
    };

    let _ = writeln!(
        out,
        "[executor-yield-census] threads={} total_resumes={} outer_resume_ms={:.3} \
         max_resume_ms={:.3} per_thread_complete={} checkpoint_charges_complete={}",
        report.threads.len(),
        report.total_resumes,
        report.total_resume_wall_ns as f64 / 1e6,
        report.max_resume_wall_ns as f64 / 1e6,
        report.complete_per_thread(),
        report.complete_checkpoint_charges(),
    );
    out.push_str(&render_executor_yield_split(split));
    for row in &report.threads {
        let resumes: u64 = row.resumes.iter().sum();
        let mean_ns = if resumes == 0 {
            0.0
        } else {
            row.resume_wall_ns as f64 / resumes as f64
        };
        let _ = write!(
            out,
            "[executor-yield-thread] id={} resumes={} outer_ms={:.3} mean_us={:.3} \
             max_ms={:.3} returns={}",
            row.thread,
            resumes,
            row.resume_wall_ns as f64 / 1e6,
            mean_ns / 1e3,
            row.max_resume_wall_ns as f64 / 1e6,
            row.returns,
        );
        for (name, count) in fn64_runtime::RESUME_KIND_NAMES.iter().zip(row.resumes) {
            if count != 0 {
                let _ = write!(out, " resume_{name}={count}");
            }
        }
        for (name, count) in fn64_runtime::YIELD_KIND_NAMES.iter().zip(row.yields) {
            if count != 0 {
                let _ = write!(out, " yield_{name}={count}");
            }
        }
        for charge in &row.checkpoint_charges {
            let _ = write!(
                out,
                " checkpoint_charge_{}={}",
                charge.instructions, charge.count
            );
        }
        if row.checkpoint_charge_overflow != 0 {
            let _ = write!(
                out,
                " checkpoint_charge_overflow={}",
                row.checkpoint_charge_overflow
            );
        }
        if row.checkpoint_owner_next_resume_immediate != 0
            || row.checkpoint_owner_next_resume_interposed != 0
            || row.checkpoint_owner_next_resume_pending != 0
        {
            let _ = write!(
                out,
                " checkpoint_owner_immediate={} checkpoint_owner_interposed={} \
                 checkpoint_owner_pending={} checkpoint_max_interposed={}",
                row.checkpoint_owner_next_resume_immediate,
                row.checkpoint_owner_next_resume_interposed,
                row.checkpoint_owner_next_resume_pending,
                row.checkpoint_max_interposed_resumes,
            );
            for (name, count) in fn64_runtime::YIELD_KIND_NAMES
                .iter()
                .zip(row.checkpoint_owner_next_yields)
            {
                if count != 0 {
                    let _ = write!(out, " checkpoint_next_yield_{name}={count}");
                }
            }
            if row.checkpoint_owner_next_returns != 0 {
                let _ = write!(
                    out,
                    " checkpoint_next_returns={}",
                    row.checkpoint_owner_next_returns
                );
            }
        }
        out.push('\n');
    }
    if report.overflow.row_limit_exceeded {
        let overflow_resumes: u64 = report.overflow.resumes.iter().sum();
        let _ = write!(
            out,
            "[executor-yield-overflow] INCOMPLETE PER-THREAD EVIDENCE: row_limit={} \
             overflow_resumes={} outer_ms={:.3} max_ms={:.3} returns={}",
            fn64_runtime::EXECUTOR_YIELD_CENSUS_THREAD_LIMIT,
            overflow_resumes,
            report.overflow.resume_wall_ns as f64 / 1e6,
            report.overflow.max_resume_wall_ns as f64 / 1e6,
            report.overflow.returns,
        );
        for (name, count) in fn64_runtime::RESUME_KIND_NAMES
            .iter()
            .zip(report.overflow.resumes)
        {
            if count != 0 {
                let _ = write!(out, " resume_{name}={count}");
            }
        }
        for (name, count) in fn64_runtime::YIELD_KIND_NAMES
            .iter()
            .zip(report.overflow.yields)
        {
            if count != 0 {
                let _ = write!(out, " yield_{name}={count}");
            }
        }
        out.push('\n');
    }
    out
}

fn render_executor_yield_split(split: Option<&ExecutorYieldPumpSplit>) -> String {
    use std::fmt::Write as _;

    let Some(split) = split else {
        return format!(
            "[executor-yield-census] fast|slow split NOT MEASURED: {} was not armed at a pump boundary; zeros are not costs.\n",
            fn64_runtime::EXECUTOR_YIELD_CENSUS_ENV
        );
    };
    let mut out = String::new();
    if split.fast.pumps == 0 || split.slow.pumps == 0 {
        let missing = if split.fast.pumps == 0 {
            "fast"
        } else {
            "slow"
        };
        let _ = writeln!(
            out,
            "[executor-yield-census] fast|slow split NOT COMPUTED: no {missing} pumps observed \
             (fast_n={} slow_n={}); zeros are not costs.",
            split.fast.pumps, split.slow.pumps,
        );
        return out;
    }
    let _ = writeln!(
        out,
        "[executor-yield-census] per-pump means (fast | slow | slow-fast delta; fast_n={} slow_n={}):",
        split.fast.pumps, split.slow.pumps,
    );
    let mean = |value: f64, pumps: u64| value / pumps as f64;
    let mut row = |name: &str, fast: f64, slow: f64| {
        let fast = mean(fast, split.fast.pumps);
        let slow = mean(slow, split.slow.pumps);
        let _ = writeln!(
            out,
            "[executor-yield-census]   {name:<38} {fast:>8.3} | {slow:>8.3} | {:+8.3}",
            slow - fast
        );
    };
    row(
        "total_resumes",
        split.fast.totals.total_resumes as f64,
        split.slow.totals.total_resumes as f64,
    );
    row(
        "outer_resume_ms",
        split.fast.totals.total_resume_wall_ns as f64 / 1e6,
        split.slow.totals.total_resume_wall_ns as f64 / 1e6,
    );
    row(
        "returns",
        split.fast.totals.returns as f64,
        split.slow.totals.returns as f64,
    );
    for (name, (fast, slow)) in fn64_runtime::RESUME_KIND_NAMES.iter().zip(
        split
            .fast
            .totals
            .resumes
            .into_iter()
            .zip(split.slow.totals.resumes),
    ) {
        row(&format!("resume_{name}"), fast as f64, slow as f64);
    }
    for (name, (fast, slow)) in fn64_runtime::YIELD_KIND_NAMES.iter().zip(
        split
            .fast
            .totals
            .yields
            .into_iter()
            .zip(split.slow.totals.yields),
    ) {
        row(&format!("yield_{name}"), fast as f64, slow as f64);
    }
    let _ = writeln!(
        out,
        "[executor-yield-census] per-thread rows and checkpoint_charge_* fields remain cumulative only: a fast|slow split for those heap-backed detail rows was not measured rather than fabricated."
    );
    out
}

/// The raw-DPC SESSION phase split, printed beside the pump census.
///
/// WHY IT PRINTS FROM HERE rather than from its own `atexit` hook in
/// `fn64-abi`: the hook demonstrably did not fire on this route -- a run with
/// `FN64_SESSION_PHASE_CENSUS=1` produced a full pump census attributing
/// 66.021 ms to `gfx_lle_rdp_ns` and not one line of phase split. Rather than
/// argue about why (`std::process::exit` and per-image handler ordering both
/// have plausible stories, and perf-method's "cause unknown beats a mechanism
/// that fits" applies), this reads the running totals directly at the one
/// boundary already proven to print. Same reason this module reads
/// `dpc_census_running_totals` rather than waiting for that census's at-exit
/// summary.
///
/// NOT ARMED is reported as NOT ARMED. An unarmed counter reads a constant
/// zero, and presenting that zero as "these phases cost nothing" is the
/// check-that-cannot-fail error (perf-method rule 6a) every gate in this file
/// exists to keep visible.
fn render_session_phase_report() -> String {
    use std::fmt::Write as _;
    let fn64_abi::SessionPhaseTotals {
        plan_ns: plan,
        finalize_ns: finalize,
        execute_ns: execute,
        commit_ns: commit,
        submissions,
    } = fn64_abi::session_phase_running_totals();
    let mut out = String::new();
    if submissions == 0 {
        let _ = writeln!(
            out,
            "[session-phase] NOT ARMED or no session submissions observed \
             (FN64_SESSION_PHASE_CENSUS): the zeros below are not costs."
        );
        return out;
    }
    let total = plan + finalize + execute + commit;
    let ms = |ns: u64| ns as f64 / 1e6;
    let share = |ns: u64| {
        if total == 0 {
            0.0
        } else {
            100.0 * ns as f64 / total as f64
        }
    };
    let _ = writeln!(
        out,
        "[session-phase] physical_members={submissions} attributed_total={:.1} ms \
         (plan/finalize are pre-worker, execute is worker, commit is post-join; \
         this cross-thread sum is not process wall time)",
        ms(total)
    );
    for (name, ns) in [
        ("plan", plan),
        ("finalize", finalize),
        ("execute", execute),
        ("commit", commit),
    ] {
        let _ = writeln!(
            out,
            "[session-phase]   {name:<9} {:>10.1} ms  {:>5.1}%  {:>8.3} ms/physical-member",
            ms(ns),
            share(ns),
            ms(ns) / submissions as f64,
        );
    }
    out
}

/// Summary statistics over one population of pumps.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Population {
    pub name: &'static str,
    pub pumps: usize,
    pub wall_total_ms: f64,
    pub wall_mean_ms: f64,
    pub wall_p50_ms: f64,
    pub wall_p95_ms: f64,
    pub wall_max_ms: f64,
}

fn nearest_rank(sorted: &[f64], percentile: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (percentile * sorted.len()).div_ceil(100);
    sorted[rank.saturating_sub(1)]
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

fn population(name: &'static str, pumps: &[&PumpSample]) -> Population {
    let mut walls: Vec<f64> = pumps.iter().map(|p| ms(p.wall_ns)).collect();
    walls.sort_by(f64::total_cmp);
    let total: f64 = walls.iter().sum();
    Population {
        name,
        pumps: pumps.len(),
        wall_total_ms: total,
        wall_mean_ms: if walls.is_empty() {
            0.0
        } else {
            total / walls.len() as f64
        },
        wall_p50_ms: nearest_rank(&walls, 50),
        wall_p95_ms: nearest_rank(&walls, 95),
        wall_max_ms: *walls.last().unwrap_or(&0.0),
    }
}

/// One attributable cost centre: its name, its declared parent, the gate that
/// arms it, and how to pull its nanoseconds out of a sample.
struct Row {
    name: &'static str,
    parent: Option<&'static str>,
    gate: &'static str,
    get: fn(&PumpSample) -> u64,
}

/// The rows this census attributes, in the nesting `counter_tree::TREE`
/// declares. Kept in that order so a reader can follow the containment
/// top-to-bottom, and checked against it by a test -- a bucket whose parent
/// here disagrees with the ABI's tree is a mislabelled measurement, which is
/// exactly the defect rule 31's third case was.
const ROWS: &[Row] = &[
    Row {
        name: "executor_ns",
        parent: None,
        gate: "FN64_PHASE_TIMING",
        get: |s| s.executor_ns,
    },
    Row {
        name: "exec_resume_ns",
        parent: Some("executor_ns"),
        gate: "FN64_EXECUTOR_SPLIT",
        get: |s| s.exec_resume_ns,
    },
    Row {
        name: "exec_mirror_ns",
        parent: Some("exec_resume_ns"),
        gate: "FN64_EXECUTOR_SPLIT",
        get: |s| s.exec_mirror_ns,
    },
    Row {
        name: "exec_guard_suspend_ns",
        parent: Some("exec_resume_ns"),
        gate: "FN64_EXECUTOR_SPLIT",
        get: |s| s.exec_guard_suspend_ns,
    },
    Row {
        name: "exec_devtime_ns",
        parent: Some("executor_ns"),
        gate: "FN64_EXECUTOR_SPLIT",
        get: |s| s.exec_devtime_ns,
    },
    Row {
        name: "exec_guard_device_ns",
        parent: Some("exec_devtime_ns"),
        gate: "FN64_EXECUTOR_SPLIT",
        get: |s| s.exec_guard_device_ns,
    },
    Row {
        name: "resume_reconcile_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_reconcile_ns,
    },
    Row {
        name: "resume_cop0_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_cop0_ns,
    },
    Row {
        name: "resume_dispatch_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_dispatch_ns,
    },
    Row {
        name: "resume_invalidate_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_invalidate_ns,
    },
    Row {
        name: "resume_exit_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_exit_ns,
    },
    Row {
        name: "resume_suspend_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_suspend_ns,
    },
    Row {
        name: "resume_resolve_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_resolve_ns,
    },
    Row {
        name: "resume_hostcall_ns",
        parent: Some("resume_net"),
        gate: "FN64_RESUME_SPLIT",
        get: |s| s.resume_hostcall_ns,
    },
    Row {
        name: "gfx_ns",
        parent: Some("resume_hostcall_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.gfx_ns,
    },
    Row {
        name: "gfx_lle_ns",
        parent: Some("gfx_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.gfx_lle_ns,
    },
    Row {
        name: "gfx_lle_rsp_ns",
        parent: Some("gfx_lle_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.gfx_lle_rsp_ns,
    },
    Row {
        name: "gfx_lle_rdp_ns",
        parent: Some("gfx_lle_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.gfx_lle_rdp_ns,
    },
    Row {
        name: "render_join_wait_ns",
        parent: Some("resume_hostcall_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.render_join_wait_ns,
    },
    Row {
        name: "render_join_wait_later_graphics_ns",
        parent: Some("render_join_wait_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.render_join_wait_later_graphics_ns,
    },
    Row {
        name: "render_join_wait_dmem_dependency_ns",
        parent: Some("render_join_wait_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.render_join_wait_dmem_dependency_ns,
    },
    Row {
        name: "render_join_wait_later_graphics_and_dmem_dependency_ns",
        parent: Some("render_join_wait_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.render_join_wait_later_graphics_and_dmem_dependency_ns,
    },
    // This runs on `fn64-rdp` while the emulation thread may still run. It is
    // a measured comparison row, not a pump-wall-time closure contribution.
    Row {
        name: "render_batch_worker_ns",
        parent: Some("gfx_lle_rdp_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.render_batch_worker_ns,
    },
    Row {
        name: "render_batch_worker_cpu_ns",
        parent: Some("render_batch_worker_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.render_batch_worker_cpu_ns,
    },
    Row {
        name: "audio_lle_ns",
        parent: Some("resume_hostcall_ns"),
        gate: "FN64_PHASE_TIMING",
        get: |s| s.audio_lle_ns,
    },
    // Presentation is a ROOT, not a child of `executor_ns`: it runs on the
    // harness's `advance_virtual_time` arm. Parenting it under the executor
    // would be the inference `counter_tree` explicitly forbids. It is still
    // inside the PUMP, which is why it appears here at all.
    Row {
        name: "vi_present_ns",
        parent: None,
        gate: "FN64_PHASE_TIMING",
        get: |s| s.vi_present_ns,
    },
];

/// `resume NET` = `exec_resume_ns - exec_mirror_ns - exec_guard_suspend_ns`.
/// Derived, not measured: the resume-split phases exclude the mirror and the
/// suspend guard by construction, so they must be checked against the net.
fn resume_net_ns(s: &PumpSample) -> u64 {
    s.exec_resume_ns
        .saturating_sub(s.exec_mirror_ns)
        .saturating_sub(s.exec_guard_suspend_ns)
}

fn sum_ns(pumps: &[&PumpSample], get: fn(&PumpSample) -> u64) -> u64 {
    pumps.iter().map(|p| get(p)).sum()
}

/// Per-population totals for one row, plus the derived `resume_net`.
fn totals_for(pumps: &[&PumpSample]) -> Vec<(&'static str, u64)> {
    let mut out: Vec<(&'static str, u64)> = ROWS
        .iter()
        .map(|row| (row.name, sum_ns(pumps, row.get)))
        .collect();
    out.push(("resume_net", pumps.iter().map(|p| resume_net_ns(p)).sum()));
    out
}

fn lookup(totals: &[(&'static str, u64)], name: &str) -> u64 {
    totals
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| *v)
        .unwrap_or(0)
}

/// A parent whose declared children claim more nanoseconds than it holds.
/// Printed unconditionally, and the offending subtree is labelled rather than
/// quietly presented -- perf-method rule 31.
fn closure_violations(totals: &[(&'static str, u64)]) -> Vec<String> {
    let mut out = Vec::new();
    let mut parents: Vec<&'static str> = ROWS.iter().filter_map(|r| r.parent).collect();
    parents.push("resume_net");
    parents.sort_unstable();
    parents.dedup();
    for parent in parents {
        let parent_ns = lookup(totals, parent);
        if parent_ns == 0 {
            continue;
        }
        let children: Vec<(&'static str, u64)> = ROWS
            .iter()
            .filter(|r| {
                r.parent == Some(parent)
                    && matches!(
                        fn64_abi::counter_tree::node(r.name).map(|node| node.kind),
                        Some(fn64_abi::counter_tree::Kind::Measured)
                    )
            })
            .map(|r| (r.name, lookup(totals, r.name)))
            .filter(|(_, v)| *v > 0)
            .collect();
        let child_sum: u64 = children.iter().map(|(_, v)| *v).sum();
        if child_sum > parent_ns {
            out.push(format!(
                "  VIOLATION under {parent}: children sum to {:.3}ms but the parent holds \
                 {:.3}ms ({:.2}x) -- children: {}",
                ms(child_sum),
                ms(parent_ns),
                child_sum as f64 / parent_ns as f64,
                children
                    .iter()
                    .map(|(n, v)| format!("{n}={:.3}ms", ms(*v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    out
}

/// Which gates carried data in this run. A row whose gate is unarmed reads a
/// constant zero and is reported as NOT ARMED, never as a zero cost.
fn gate_armed(totals: &[(&'static str, u64)], gate: &str) -> bool {
    ROWS.iter()
        .filter(|r| r.gate == gate)
        .any(|r| lookup(totals, r.name) > 0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TaskCpuFrameSpan {
    pumps: u64,
    completion_before: u64,
    completion_after: u64,
    envelope_ns: u64,
    member_ns: u64,
    all_cpu_member_ns: u64,
    compute_segment_ns: u64,
    renderer_work_ns: u64,
    member_accounted_ns: u64,
    execution_view_plan_residual_ns: u64,
    finalize_coordinator_ns: u64,
    post_view_wrapper_residual_ns: u64,
    outer_residual_ns: u64,
    rdp_front_half_ns: u64,
    session_plan_ns: u64,
    session_finalize_ns: u64,
    session_execute_ns: u64,
    session_commit_ns: u64,
    task_batch_total_ns: u64,
    task_batch_setup_ns: u64,
    task_batch_plan_bind_ns: u64,
    task_batch_guest_reads_ns: u64,
    task_batch_staged_writes_ns: u64,
    task_batch_copyback_ns: u64,
    task_batch_publication_ns: u64,
    task_batch_tasks: u64,
}

impl TaskCpuFrameSpan {
    fn push(&mut self, sample: &PumpSample) {
        if self.pumps == 0 {
            self.completion_before = sample.task_cpu_completion_before;
        }
        self.pumps = self.pumps.saturating_add(1);
        self.completion_after = sample.task_cpu_completion_after;
        self.envelope_ns = self.envelope_ns.saturating_add(sample.task_cpu_envelope_ns);
        self.member_ns = self.member_ns.saturating_add(sample.task_cpu_member_ns);
        self.all_cpu_member_ns = self
            .all_cpu_member_ns
            .saturating_add(sample.task_cpu_all_cpu_member_ns);
        self.compute_segment_ns = self
            .compute_segment_ns
            .saturating_add(sample.task_cpu_compute_segment_ns);
        self.renderer_work_ns = self
            .renderer_work_ns
            .saturating_add(sample.task_cpu_renderer_work_ns);
        self.member_accounted_ns = self
            .member_accounted_ns
            .saturating_add(sample.task_cpu_member_accounted_ns);
        self.execution_view_plan_residual_ns = self
            .execution_view_plan_residual_ns
            .saturating_add(sample.task_cpu_execution_view_plan_residual_ns);
        self.finalize_coordinator_ns = self
            .finalize_coordinator_ns
            .saturating_add(sample.task_cpu_finalize_coordinator_ns);
        self.post_view_wrapper_residual_ns = self
            .post_view_wrapper_residual_ns
            .saturating_add(sample.task_cpu_post_view_wrapper_residual_ns);
        self.outer_residual_ns = self
            .outer_residual_ns
            .saturating_add(sample.task_cpu_outer_residual_ns);
        self.rdp_front_half_ns = self
            .rdp_front_half_ns
            .saturating_add(sample.task_cpu_rdp_front_half_ns);
        self.session_plan_ns = self.session_plan_ns.saturating_add(sample.session_plan_ns);
        self.session_finalize_ns = self
            .session_finalize_ns
            .saturating_add(sample.session_finalize_ns);
        self.session_execute_ns = self
            .session_execute_ns
            .saturating_add(sample.session_execute_ns);
        self.session_commit_ns = self
            .session_commit_ns
            .saturating_add(sample.session_commit_ns);
        self.task_batch_total_ns = self
            .task_batch_total_ns
            .saturating_add(sample.task_batch_total_ns);
        self.task_batch_setup_ns = self
            .task_batch_setup_ns
            .saturating_add(sample.task_batch_setup_ns);
        self.task_batch_plan_bind_ns = self
            .task_batch_plan_bind_ns
            .saturating_add(sample.task_batch_plan_bind_ns);
        self.task_batch_guest_reads_ns = self
            .task_batch_guest_reads_ns
            .saturating_add(sample.task_batch_guest_reads_ns);
        self.task_batch_staged_writes_ns = self
            .task_batch_staged_writes_ns
            .saturating_add(sample.task_batch_staged_writes_ns);
        self.task_batch_copyback_ns = self
            .task_batch_copyback_ns
            .saturating_add(sample.task_batch_copyback_ns);
        self.task_batch_publication_ns = self
            .task_batch_publication_ns
            .saturating_add(sample.task_batch_publication_ns);
        self.task_batch_tasks = self
            .task_batch_tasks
            .saturating_add(sample.task_batch_tasks);
    }

    fn execute_outer_ns(self) -> u64 {
        self.session_execute_ns
            .saturating_sub(self.renderer_work_ns)
    }

    fn post_execute_outer_ns(self) -> u64 {
        self.envelope_ns.saturating_sub(self.session_execute_ns)
    }

    fn pre_execute_accounted_ns(self) -> u64 {
        self.task_batch_setup_ns
            .saturating_add(self.task_batch_plan_bind_ns)
            .saturating_add(self.task_batch_guest_reads_ns)
            .saturating_add(self.session_plan_ns)
            .saturating_add(self.session_finalize_ns)
    }

    fn front_half_unattributed_ns(self) -> u64 {
        self.rdp_front_half_ns
            .saturating_sub(self.pre_execute_accounted_ns())
    }

    fn post_execute_accounted_ns(self) -> u64 {
        self.task_batch_staged_writes_ns
            .saturating_add(self.session_commit_ns)
            .saturating_add(self.task_batch_copyback_ns)
            .saturating_add(self.task_batch_publication_ns)
    }

    fn post_execute_unattributed_ns(self) -> u64 {
        self.post_execute_outer_ns()
            .saturating_sub(self.post_execute_accounted_ns())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct TaskCpuFrameFold {
    complete: Vec<TaskCpuFrameSpan>,
    incomplete_prefix: Option<TaskCpuFrameSpan>,
    incomplete_suffix: Option<TaskCpuFrameSpan>,
}

fn fold_task_cpu_drawn_frames(samples: &[PumpSample]) -> TaskCpuFrameFold {
    let mut folded = TaskCpuFrameFold::default();
    let mut current = TaskCpuFrameSpan::default();
    let mut saw_boundary = false;
    for sample in samples {
        current.push(sample);
        if sample.swapped {
            if saw_boundary {
                folded.complete.push(current);
            } else {
                folded.incomplete_prefix = Some(current);
                saw_boundary = true;
            }
            current = TaskCpuFrameSpan::default();
        }
    }
    if current.pumps > 0 {
        if saw_boundary {
            folded.incomplete_suffix = Some(current);
        } else {
            folded.incomplete_prefix = Some(current);
        }
    }
    folded
}

fn render_task_cpu_frame_report(samples: &[PumpSample], sequence: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if !samples.iter().any(|sample| sample.task_cpu_armed) {
        let _ = writeln!(
            out,
            "[task-cpu-frames] NOT ARMED (FN64_TASK_CPU_PHASE_CENSUS); zeros are not costs."
        );
        return out;
    }
    let folded = fold_task_cpu_drawn_frames(samples);
    let rdp_parent_observed = samples.iter().any(|sample| sample.gfx_lle_rdp_ns > 0);
    let prefix_pumps = folded.incomplete_prefix.map_or(0, |span| span.pumps);
    let suffix_pumps = folded.incomplete_suffix.map_or(0, |span| span.pumps);
    let _ = writeln!(
        out,
        "[task-cpu-frames] complete_drawn_frames={} incomplete_prefix_pumps={} \
         incomplete_suffix_pumps={} rdp_parent={} \
         (incomplete spans excluded from frame means)",
        folded.complete.len(),
        prefix_pumps,
        suffix_pumps,
        if rdp_parent_observed {
            "OBSERVED"
        } else {
            "NOT-OBSERVED(zeros are not costs)"
        },
    );
    for (label, span) in [
        ("prefix", folded.incomplete_prefix),
        ("suffix", folded.incomplete_suffix),
    ] {
        let Some(span) = span else { continue };
        let _ = writeln!(
            out,
            "[task-cpu-incomplete-{label}] pumps={} completion_ordinals=({},{}] \
             envelope_ms={:.3} renderer_work_ms={:.3} outer_residual_ms={:.3} \
             rdp_front_half_ms={:.3}",
            span.pumps,
            span.completion_before,
            span.completion_after,
            ms(span.envelope_ns),
            ms(span.renderer_work_ns),
            ms(span.outer_residual_ns),
            ms(span.rdp_front_half_ns),
        );
    }
    let complete_total =
        folded
            .complete
            .iter()
            .fold(TaskCpuFrameSpan::default(), |mut total, frame| {
                total.pumps = total.pumps.saturating_add(frame.pumps);
                total.envelope_ns = total.envelope_ns.saturating_add(frame.envelope_ns);
                total.member_ns = total.member_ns.saturating_add(frame.member_ns);
                total.all_cpu_member_ns = total
                    .all_cpu_member_ns
                    .saturating_add(frame.all_cpu_member_ns);
                total.compute_segment_ns = total
                    .compute_segment_ns
                    .saturating_add(frame.compute_segment_ns);
                total.renderer_work_ns = total
                    .renderer_work_ns
                    .saturating_add(frame.renderer_work_ns);
                total.member_accounted_ns = total
                    .member_accounted_ns
                    .saturating_add(frame.member_accounted_ns);
                total.execution_view_plan_residual_ns = total
                    .execution_view_plan_residual_ns
                    .saturating_add(frame.execution_view_plan_residual_ns);
                total.finalize_coordinator_ns = total
                    .finalize_coordinator_ns
                    .saturating_add(frame.finalize_coordinator_ns);
                total.post_view_wrapper_residual_ns = total
                    .post_view_wrapper_residual_ns
                    .saturating_add(frame.post_view_wrapper_residual_ns);
                total.outer_residual_ns = total
                    .outer_residual_ns
                    .saturating_add(frame.outer_residual_ns);
                total.rdp_front_half_ns = total
                    .rdp_front_half_ns
                    .saturating_add(frame.rdp_front_half_ns);
                total.session_plan_ns = total.session_plan_ns.saturating_add(frame.session_plan_ns);
                total.session_finalize_ns = total
                    .session_finalize_ns
                    .saturating_add(frame.session_finalize_ns);
                total.session_execute_ns = total
                    .session_execute_ns
                    .saturating_add(frame.session_execute_ns);
                total.session_commit_ns = total
                    .session_commit_ns
                    .saturating_add(frame.session_commit_ns);
                total.task_batch_total_ns = total
                    .task_batch_total_ns
                    .saturating_add(frame.task_batch_total_ns);
                total.task_batch_setup_ns = total
                    .task_batch_setup_ns
                    .saturating_add(frame.task_batch_setup_ns);
                total.task_batch_plan_bind_ns = total
                    .task_batch_plan_bind_ns
                    .saturating_add(frame.task_batch_plan_bind_ns);
                total.task_batch_guest_reads_ns = total
                    .task_batch_guest_reads_ns
                    .saturating_add(frame.task_batch_guest_reads_ns);
                total.task_batch_staged_writes_ns = total
                    .task_batch_staged_writes_ns
                    .saturating_add(frame.task_batch_staged_writes_ns);
                total.task_batch_copyback_ns = total
                    .task_batch_copyback_ns
                    .saturating_add(frame.task_batch_copyback_ns);
                total.task_batch_publication_ns = total
                    .task_batch_publication_ns
                    .saturating_add(frame.task_batch_publication_ns);
                total.task_batch_tasks = total
                    .task_batch_tasks
                    .saturating_add(frame.task_batch_tasks);
                total
            });
    let denominator = u64::try_from(folded.complete.len())
        .unwrap_or(u64::MAX)
        .max(1);
    let _ = writeln!(
        out,
        "[task-cpu-frames] complete means: envelope_ms={:.3} hot_member_ms={:.3} \
         all_cpu_member_ms={:.3} compute_segment_ms={:.3} renderer_work_ms={:.3} \
         member_accounted_ms={:.3} view_plan_residual_ms={:.3} \
         finalize_coordinator_ms={:.3} post_view_wrapper_residual_ms={:.3} \
         outer_residual_ms={:.3} rdp_front_half_ms={:.3}",
        ms(complete_total.envelope_ns / denominator),
        ms(complete_total.member_ns / denominator),
        ms(complete_total.all_cpu_member_ns / denominator),
        ms(complete_total.compute_segment_ns / denominator),
        ms(complete_total.renderer_work_ns / denominator),
        ms(complete_total.member_accounted_ns / denominator),
        ms(complete_total.execution_view_plan_residual_ns / denominator),
        ms(complete_total.finalize_coordinator_ns / denominator),
        ms(complete_total.post_view_wrapper_residual_ns / denominator),
        ms(complete_total.outer_residual_ns / denominator),
        ms(complete_total.rdp_front_half_ns / denominator),
    );
    if samples.iter().any(|sample| sample.abi_phase_armed) {
        let complete_completions = folded.complete.iter().fold(0u64, |total, frame| {
            total.saturating_add(
                frame
                    .completion_after
                    .saturating_sub(frame.completion_before),
            )
        });
        let _ = writeln!(
            out,
            "[task-cpu-frames] ABI phase means: execute_outer_ms={:.3} \
             post_execute_outer_ms={:.3} post_execute_accounted_ms={:.3} \
             post_execute_unattributed_ms={:.3} pre_execute_accounted_ms={:.3} \
             front_half_unattributed_ms={:.3} batch_tasks={} completions={}",
            ms(complete_total.execute_outer_ns() / denominator),
            ms(complete_total.post_execute_outer_ns() / denominator),
            ms(complete_total.post_execute_accounted_ns() / denominator),
            ms(complete_total.post_execute_unattributed_ns() / denominator),
            ms(complete_total.pre_execute_accounted_ns() / denominator),
            ms(complete_total.front_half_unattributed_ns() / denominator),
            complete_total.task_batch_tasks,
            complete_completions,
        );
        if complete_total.task_batch_tasks != complete_completions {
            let _ = writeln!(
                out,
                "[task-cpu-frames] ABI JOIN VIOLATION: task-batch tasks={} but renderer \
                 completions={}; phase attribution is not identity-closed.",
                complete_total.task_batch_tasks, complete_completions,
            );
        }
    } else {
        let _ = writeln!(
            out,
            "[task-cpu-frames] ABI phase join NOT ARMED \
             (FN64_TASK_BATCH_PHASE_CENSUS + FN64_SESSION_PHASE_CENSUS); zeros are not costs."
        );
    }
    for (index, frame) in folded.complete.iter().take(sequence).enumerate() {
        let _ = writeln!(
            out,
            "[task-cpu-frame] {index} pumps={} completion_ordinals=({},{}] envelope_ms={:.3} \
             hot_member_ms={:.3} all_cpu_member_ms={:.3} compute_segment_ms={:.3} \
             renderer_work_ms={:.3} member_accounted_ms={:.3} view_plan_residual_ms={:.3} \
             finalize_coordinator_ms={:.3} post_view_wrapper_residual_ms={:.3} \
            outer_residual_ms={:.3} rdp_front_half_ms={:.3}",
            frame.pumps,
            frame.completion_before,
            frame.completion_after,
            ms(frame.envelope_ns),
            ms(frame.member_ns),
            ms(frame.all_cpu_member_ns),
            ms(frame.compute_segment_ns),
            ms(frame.renderer_work_ns),
            ms(frame.member_accounted_ns),
            ms(frame.execution_view_plan_residual_ns),
            ms(frame.finalize_coordinator_ns),
            ms(frame.post_view_wrapper_residual_ns),
            ms(frame.outer_residual_ns),
            ms(frame.rdp_front_half_ns),
        );
        if samples.iter().any(|sample| sample.abi_phase_armed) {
            let _ = writeln!(
                out,
                "[task-abi-frame] {index} execute_outer_ms={:.3} post_execute_outer_ms={:.3} \
                 post_execute_accounted_ms={:.3} post_execute_unattributed_ms={:.3} \
                 pre_execute_accounted_ms={:.3} front_half_unattributed_ms={:.3}",
                ms(frame.execute_outer_ns()),
                ms(frame.post_execute_outer_ns()),
                ms(frame.post_execute_accounted_ns()),
                ms(frame.post_execute_unattributed_ns()),
                ms(frame.pre_execute_accounted_ns()),
                ms(frame.front_half_unattributed_ns()),
            );
        }
    }
    out
}

pub fn render_report(samples: &[PumpSample], renderer: &str, sequence: usize) -> String {
    let mut out = String::new();
    out.push_str("\n[pump-census] ================================================\n");
    // The renderer on the FIRST line: a graphics figure without its renderer
    // beside it is not a result, and this trap has cost two investigations.
    out.push_str(&format!("[pump-census] RENDERER: {renderer}\n"));
    if samples.is_empty() {
        out.push_str(
            "[pump-census] NO SAMPLES. Either the run ended inside the warmup window \
             (FN64_PUMP_CENSUS_WARMUP) or the census never armed.\n",
        );
        return out;
    }

    let budget_ns = (FIELD_BUDGET_MS * 1e6) as u64;
    let all: Vec<&PumpSample> = samples.iter().collect();
    let fast: Vec<&PumpSample> = samples.iter().filter(|s| s.wall_ns <= budget_ns).collect();
    let slow: Vec<&PumpSample> = samples.iter().filter(|s| s.wall_ns > budget_ns).collect();

    let pop_all = population("all", &all);
    let pop_fast = population("fast", &fast);
    let pop_slow = population("slow", &slow);

    out.push_str(&format!(
        "[pump-census] pumps={} over_budget={} ({:.1}%) against the {:.3}ms field budget\n",
        pop_all.pumps,
        pop_slow.pumps,
        100.0 * pop_slow.pumps as f64 / pop_all.pumps as f64,
        FIELD_BUDGET_MS
    ));
    for p in [&pop_all, &pop_fast, &pop_slow] {
        out.push_str(&format!(
            "[pump-census]   {:>4}: n={:<6} wall mean/p50/p95/max = {:.3}/{:.3}/{:.3}/{:.3} ms  \
             (total {:.1} ms)\n",
            p.name,
            p.pumps,
            p.wall_mean_ms,
            p.wall_p50_ms,
            p.wall_p95_ms,
            p.wall_max_ms,
            p.wall_total_ms
        ));
    }
    out.push_str(&render_task_cpu_frame_report(samples, sequence));

    // THE TAIL, and WHICH tail. Two denominators, both printed, because a
    // share is meaningless without the one it was taken against (rule 32) and
    // the first draft of this report used the wrong one:
    //
    // - `excess_ms`  = slow-pump wall MINUS the fast-population mean, summed.
    //   This is the quantity the per-phase rows decompose: every row below is
    //   "what this phase costs in a slow pump beyond what it costs in a fast
    //   one", so its denominator must be the same difference at the top level.
    //   The rows sum to it by construction, which is what makes the shares
    //   add to ~100% and lets a residual be read as unattributed.
    // - `over_budget_ms` = slow-pump wall above the 16.667 ms field budget.
    //   This is the quantity that actually MISSES DEADLINES. It is the smaller
    //   and more conservative figure whenever fast pumps finish early, and it
    //   is the one to quote when asking "how much must fall to hold 60 Hz".
    //
    // They are not interchangeable. Taking phase excesses against the
    // over-budget figure produced shares summing to 1200% in this
    // instrument's first real output -- an arithmetic tell that the
    // denominator was wrong, not that twelve phases each owned the tail.
    let excess_ms: f64 = slow
        .iter()
        .map(|s| ms(s.wall_ns) - pop_fast.wall_mean_ms)
        .sum::<f64>();
    let over_budget_ms: f64 = slow
        .iter()
        .map(|s| ms(s.wall_ns) - FIELD_BUDGET_MS)
        .sum::<f64>();
    let tail_ms = excess_ms;
    out.push_str(&format!(
        "[pump-census] TAIL, two denominators over {} slow pumps:\n\
         [pump-census]   excess over the fast-population mean ({:.3} ms) = {excess_ms:.1} ms \
         ({:.3} ms/slow pump)  <-- the rows below decompose THIS\n\
         [pump-census]   excess over the {:.3} ms field budget       = {over_budget_ms:.1} ms \
         ({:.3} ms/slow pump)  <-- the part that misses deadlines\n",
        pop_slow.pumps,
        pop_fast.wall_mean_ms,
        if pop_slow.pumps > 0 {
            excess_ms / pop_slow.pumps as f64
        } else {
            0.0
        },
        FIELD_BUDGET_MS,
        if pop_slow.pumps > 0 {
            over_budget_ms / pop_slow.pumps as f64
        } else {
            0.0
        },
    ));

    let t_all = totals_for(&all);
    let t_fast = totals_for(&fast);
    let t_slow = totals_for(&slow);

    // Gate status BEFORE any row, so a zero is never read as a cost.
    out.push_str("[pump-census] gates: ");
    for gate in [
        "FN64_PHASE_TIMING",
        "FN64_EXECUTOR_SPLIT",
        "FN64_RESUME_SPLIT",
    ] {
        out.push_str(&format!(
            "{gate}={} ",
            if gate_armed(&t_all, gate) {
                "ARMED"
            } else {
                "NOT-ARMED(zeros are not costs)"
            }
        ));
    }
    let dpc_armed = all.iter().any(|s| s.rsp_entries > 0 || s.rsp_steps_gfx > 0);
    out.push_str(&format!(
        "FN64_DPC_COPY_CENSUS={}\n",
        if dpc_armed {
            "ARMED"
        } else {
            "NOT-ARMED(zeros are not costs)"
        }
    ));

    // Closure, unconditionally, before the rows it validates.
    for population_totals in [(&t_fast, "fast"), (&t_slow, "slow")] {
        for line in closure_violations(population_totals.0) {
            out.push_str(&format!("[pump-census] [{}] {line}\n", population_totals.1));
        }
    }
    // The outer closure this instrument uniquely can check: attributed phases
    // against the independently-measured wall time of the pumps containing
    // them. `executor_ns` and `vi_present_ns` are the two roots -- but only
    // while presentation stays OUTSIDE the executor, which `counter_tree`
    // declares and `vi_present_in_executor_calls` exists to test rather than
    // assume. On a pump where a presentation ran inside `run_one_step` the
    // two roots OVERLAP, so adding them double-counts that presentation and
    // the closure goes negative. That is a measured fact about the pump, not
    // a broken instrument, so the two cases are reported separately: a
    // negative residual among the CLEAN pumps means the rows are wrong, while
    // overlapping pumps are excluded and counted.
    for (population, p, label) in [(&fast, &pop_fast, "fast"), (&slow, &pop_slow, "slow")] {
        let (clean, overlapped): (Vec<&PumpSample>, Vec<&PumpSample>) = population
            .iter()
            .partition(|s| s.vi_present_in_executor_calls == 0);
        let clean_wall: f64 = clean.iter().map(|s| ms(s.wall_ns)).sum();
        let clean_roots: f64 = clean
            .iter()
            .map(|s| ms(s.executor_ns) + ms(s.vi_present_ns))
            .sum();
        let residual = clean_wall - clean_roots;
        out.push_str(&format!(
            "[pump-census] [{label}] closure over the {} pumps whose presentation stayed \
             OUTSIDE the executor: roots(executor+vi_present)={clean_roots:.1}ms vs pump \
             wall={clean_wall:.1}ms -> unattributed residual {residual:.1}ms ({:.1}%){}\n",
            clean.len(),
            if clean_wall > 0.0 {
                100.0 * residual / clean_wall
            } else {
                0.0
            },
            if residual < -0.005 * clean_wall.max(1.0) {
                "  <-- NEGATIVE beyond tolerance: the split does NOT close, treat rows as broken"
            } else {
                ""
            }
        ));
        if !overlapped.is_empty() {
            let ov_wall: f64 = overlapped.iter().map(|s| ms(s.wall_ns)).sum();
            let ov_present: f64 = overlapped.iter().map(|s| ms(s.vi_present_ns)).sum();
            out.push_str(&format!(
                "[pump-census] [{label}] EXCLUDED from that closure: {} of {} pumps ran a \
                 presentation INSIDE the executor ({:.1}% of the population, {:.1}ms wall, \
                 {:.1}ms of vi_present double-counted inside executor_ns). Their \
                 `vi_present_ns` row is NOT additive with `executor_ns`.\n",
                overlapped.len(),
                p.pumps,
                100.0 * overlapped.len() as f64 / p.pumps.max(1) as f64,
                ov_wall,
                ov_present,
            ));
        }
    }

    // ---- the ranked attribution.
    out.push_str(
        "[pump-census] per-pump means, ms (fast | slow | slow-fast delta | share of TAIL):\n",
    );
    let mut ranked: Vec<(&'static str, f64, f64, f64, f64)> = Vec::new();
    let mut names: Vec<&'static str> = ROWS.iter().map(|r| r.name).collect();
    names.push("resume_net");
    for name in names {
        let f = if pop_fast.pumps > 0 {
            ms(lookup(&t_fast, name)) / pop_fast.pumps as f64
        } else {
            0.0
        };
        let s = if pop_slow.pumps > 0 {
            ms(lookup(&t_slow, name)) / pop_slow.pumps as f64
        } else {
            0.0
        };
        // Excess = what this phase costs in slow pumps beyond what it costs
        // in fast ones, summed over the slow pumps. The tail's composition.
        let excess_total = (s - f) * pop_slow.pumps as f64;
        let share = if tail_ms > 0.0 {
            100.0 * excess_total / tail_ms
        } else {
            0.0
        };
        ranked.push((name, f, s, s - f, share));
    }
    ranked.sort_by(|a, b| b.4.total_cmp(&a.4));
    for (name, f, s, d, share) in &ranked {
        out.push_str(&format!(
            "[pump-census]   {name:<24} {f:>8.3} | {s:>8.3} | {d:>+8.3} | {share:>6.1}%\n"
        ));
    }
    let join_max = |population: &[&PumpSample]| {
        population
            .iter()
            .map(|sample| sample.render_join_wait_max_ns)
            .max()
            .unwrap_or(0)
    };
    if gate_armed(&t_all, "FN64_PHASE_TIMING") {
        out.push_str(&format!(
            "[pump-census]   render_join_wait_max_ns  max-per-pump fast={:.3}ms | slow={:.3}ms\n",
            ms(join_max(&fast)),
            ms(join_max(&slow)),
        ));
        let worker_mean = |population: &[&PumpSample]| {
            let batches: u64 = population.iter().map(|sample| sample.render_batches).sum();
            (batches > 0).then(|| {
                ms(population
                    .iter()
                    .map(|sample| sample.render_batch_worker_ns)
                    .sum::<u64>())
                    / batches as f64
            })
        };
        let format_worker_mean = |population: &[&PumpSample]| {
            worker_mean(population)
                .map(|mean| format!("{mean:.3}ms"))
                .unwrap_or_else(|| "n/a (no worker batches)".to_string())
        };
        out.push_str(&format!(
            "[pump-census]   render_batch_worker_ns  mean-per-batch fast={} | slow={}\n",
            format_worker_mean(&fast),
            format_worker_mean(&slow),
        ));
    }

    // ---- counts, not inferred (rule 3). Are slow pumps doing MORE work or
    // the SAME work more slowly?
    out.push_str("[pump-census] per-pump counts (fast | slow | ratio):\n");
    let counts: &[(&str, fn(&PumpSample) -> u64)] = &[
        ("steps", |s| s.steps),
        ("executor_calls", |s| s.executor_calls),
        ("resume_hostcall_calls", |s| s.resume_hostcall_calls),
        ("gfx_tasks", |s| s.gfx_tasks),
        ("gfx_calls", |s| s.gfx_calls),
        ("gfx_lle_calls", |s| s.gfx_lle_calls),
        ("render_join_waits", |s| s.render_join_waits),
        ("render_join_later_graphics_waits", |s| {
            s.render_join_later_graphics_waits
        }),
        ("render_join_dmem_dependency_waits", |s| {
            s.render_join_dmem_dependency_waits
        }),
        (
            "render_join_later_graphics_and_dmem_dependency_waits",
            |s| s.render_join_later_graphics_and_dmem_dependency_waits,
        ),
        ("render_batches", |s| s.render_batches),
        ("audio_tasks", |s| s.audio_tasks),
        ("audio_lle_calls", |s| s.audio_lle_calls),
        ("vi_present_calls", |s| s.vi_present_calls),
        ("vi_present_IN_executor", |s| s.vi_present_in_executor_calls),
        ("vi_swaps", |s| u64::from(s.swapped)),
        ("rsp_entries", |s| s.rsp_entries),
        ("rsp_steps_gfx", |s| s.rsp_steps_gfx),
        ("rsp_steps_audio", |s| s.rsp_steps_audio),
        ("dpc_calls", |s| s.dpc_calls),
    ];
    for (name, get) in counts {
        let f = if pop_fast.pumps > 0 {
            sum_ns(&fast, *get) as f64 / pop_fast.pumps as f64
        } else {
            0.0
        };
        let s = if pop_slow.pumps > 0 {
            sum_ns(&slow, *get) as f64 / pop_slow.pumps as f64
        } else {
            0.0
        };
        out.push_str(&format!(
            "[pump-census]   {name:<24} {f:>10.2} | {s:>10.2} | {:>7}\n",
            if f > 0.0 {
                format!("{:.2}x", s / f)
            } else {
                "n/a".to_string()
            }
        ));
    }

    // ---- periodicity. A repeating period would NAME the trigger; its
    // absence is equally a finding, so both are printed.
    out.push_str(&periodicity_report(samples, budget_ns));

    if sequence > 0 {
        out.push_str("[pump-census] sequence schema: fn64.pump-sequence.v2\n");
        out.push_str(&format!(
            "[pump-census] sequence dump, first {} pumps: \
             idx,wall_ms,steps,swapped,gfx_tasks,audio_tasks,executor_ms,gfx_ms,gfx_lle_rsp_ms,\
             gfx_lle_rdp_ms,audio_lle_ms,vi_present_ms,resume_dispatch_ms,rsp_steps_gfx,\
             rsp_steps_audio,task_completion_before,task_completion_after,task_envelope_ms,\
             task_hot_member_ms,task_all_cpu_member_ms,task_compute_segment_ms,task_renderer_work_ms,\
             task_member_accounted_ms,task_view_plan_residual_ms,\
             task_finalize_coordinator_ms,task_post_view_wrapper_residual_ms,\
             task_outer_residual_ms,task_rdp_front_half_ms,session_plan_ms,\
             session_finalize_ms,session_execute_ms,session_commit_ms,task_batch_total_ms,\
             task_batch_setup_ms,task_batch_plan_bind_ms,task_batch_guest_reads_ms,\
             task_batch_staged_writes_ms,task_batch_copyback_ms,task_batch_publication_ms,\
             task_batch_tasks\n",
            sequence.min(samples.len())
        ));
        for (i, s) in samples.iter().take(sequence).enumerate() {
            out.push_str(&format!(
                "[pump-seq] {i},{:.4},{},{},{},{},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{},{},{},{},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{}\n",
                ms(s.wall_ns),
                s.steps,
                u8::from(s.swapped),
                s.gfx_tasks,
                s.audio_tasks,
                ms(s.executor_ns),
                ms(s.gfx_ns),
                ms(s.gfx_lle_rsp_ns),
                ms(s.gfx_lle_rdp_ns),
                ms(s.audio_lle_ns),
                ms(s.vi_present_ns),
                ms(s.resume_dispatch_ns),
                s.rsp_steps_gfx,
                s.rsp_steps_audio,
                s.task_cpu_completion_before,
                s.task_cpu_completion_after,
                ms(s.task_cpu_envelope_ns),
                ms(s.task_cpu_member_ns),
                ms(s.task_cpu_all_cpu_member_ns),
                ms(s.task_cpu_compute_segment_ns),
                ms(s.task_cpu_renderer_work_ns),
                ms(s.task_cpu_member_accounted_ns),
                ms(s.task_cpu_execution_view_plan_residual_ns),
                ms(s.task_cpu_finalize_coordinator_ns),
                ms(s.task_cpu_post_view_wrapper_residual_ns),
                ms(s.task_cpu_outer_residual_ns),
                ms(s.task_cpu_rdp_front_half_ns),
                ms(s.session_plan_ns),
                ms(s.session_finalize_ns),
                ms(s.session_execute_ns),
                ms(s.session_commit_ns),
                ms(s.task_batch_total_ns),
                ms(s.task_batch_setup_ns),
                ms(s.task_batch_plan_bind_ns),
                ms(s.task_batch_guest_reads_ns),
                ms(s.task_batch_staged_writes_ns),
                ms(s.task_batch_copyback_ns),
                ms(s.task_batch_publication_ns),
                s.task_batch_tasks,
            ));
        }
        if samples.iter().any(|s| {
            s.render_join_waits > 0
                || s.render_join_rdp_deadline_waits > 0
                || s.render_batches > 0
                || s.prior_interval.batches > 0
        }) {
            out.push_str(
                "[raw-dpc] Worker wall time is recorded at batch completion and can overlap guest execution.\n\
                 [raw-dpc] sequence: idx,non_vi_join_waits,non_vi_join_ns,max_non_vi_join_ns,\
                 later_graphics_waits,later_graphics_ns,dmem_dependency_waits,dmem_dependency_ns,\
                 later_graphics_and_dmem_waits,later_graphics_and_dmem_ns,completed_batches,worker_wall_ns,worker_cpu_ns,worker_cpu_missing_batches,\
                 prior_interval_batches,prior_interval_worker_wall_ns,prior_interval_worker_cpu_ns,prior_interval_worker_cpu_missing_batches,\
                 rdp_deadline_waits,rdp_deadline_ns\n",
            );
            for (i, s) in samples.iter().take(sequence).enumerate() {
                out.push_str(&format!(
                    "[raw-dpc-seq] {i},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
                    s.render_join_waits,
                    s.render_join_wait_ns,
                    s.render_join_wait_max_ns,
                    s.render_join_later_graphics_waits,
                    s.render_join_wait_later_graphics_ns,
                    s.render_join_dmem_dependency_waits,
                    s.render_join_wait_dmem_dependency_ns,
                    s.render_join_later_graphics_and_dmem_dependency_waits,
                    s.render_join_wait_later_graphics_and_dmem_dependency_ns,
                    s.render_batches,
                    s.render_batch_worker_ns,
                    s.render_batch_worker_cpu_ns,
                    s.render_batch_worker_cpu_missing,
                    s.prior_interval.batches,
                    s.prior_interval.wall_ns,
                    s.prior_interval.cpu_ns,
                    s.prior_interval.cpu_missing,
                    s.render_join_rdp_deadline_waits,
                    s.render_join_wait_rdp_deadline_ns,
                ));
            }
        }
    }
    out.push_str("[pump-census] ================================================\n");
    out
}

/// Is slowness periodic (a fixed cadence) or content-driven?
///
/// Two independent readings, because either alone is misleading. The gap
/// histogram between consecutive slow pumps names a period if one exists; the
/// conditional rates say whether a slow pump is PREDICTED by carrying a gfx
/// task, an audio task, or a VI swap. A high conditional rate with no dominant
/// gap means content-driven, and vice versa.
fn periodicity_report(samples: &[PumpSample], budget_ns: u64) -> String {
    let mut out = String::from("[pump-census] periodicity:\n");
    let slow_idx: Vec<usize> = samples
        .iter()
        .enumerate()
        .filter(|(_, s)| s.wall_ns > budget_ns)
        .map(|(i, _)| i)
        .collect();
    if slow_idx.len() < 2 {
        out.push_str("[pump-census]   fewer than two slow pumps; no period computable\n");
        return out;
    }
    let mut gaps: std::collections::BTreeMap<usize, usize> = Default::default();
    for w in slow_idx.windows(2) {
        *gaps.entry(w[1] - w[0]).or_default() += 1;
    }
    let total_gaps: usize = gaps.values().sum();
    let mut ranked: Vec<(usize, usize)> = gaps.into_iter().collect();
    ranked.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
    let shown: Vec<String> = ranked
        .iter()
        .take(6)
        .map(|(gap, count)| {
            format!(
                "{gap}:{count}({:.0}%)",
                100.0 * *count as f64 / total_gaps as f64
            )
        })
        .collect();
    out.push_str(&format!(
        "[pump-census]   slow-pump gap histogram (gap:count) = {}\n",
        shown.join(" ")
    ));

    // Conditional rates. `P(slow | condition)` against `P(slow)`: a condition
    // that does not move the rate is not the trigger, whatever its counter says.
    let base = slow_idx.len() as f64 / samples.len() as f64;
    out.push_str(&format!(
        "[pump-census]   P(slow) = {:.3} over n={}\n",
        base,
        samples.len()
    ));
    let conditions: &[(&str, fn(&PumpSample) -> bool)] = &[
        ("gfx_task>0", |s| s.gfx_tasks > 0),
        ("audio_task>0", |s| s.audio_tasks > 0),
        ("vi_swap", |s| s.swapped),
        ("gfx_lle_call>0", |s| s.gfx_lle_calls > 0),
        ("no gfx and no audio task", |s| {
            s.gfx_tasks == 0 && s.audio_tasks == 0
        }),
    ];
    for (label, pred) in conditions {
        let matching: Vec<&PumpSample> = samples.iter().filter(|s| pred(s)).collect();
        if matching.is_empty() {
            out.push_str(&format!(
                "[pump-census]   P(slow | {label}) = n/a (condition never held)\n"
            ));
            continue;
        }
        let slow_matching = matching.iter().filter(|s| s.wall_ns > budget_ns).count();
        out.push_str(&format!(
            "[pump-census]   P(slow | {label}) = {:.3}  (n={}, lift {:.2}x)\n",
            slow_matching as f64 / matching.len() as f64,
            matching.len(),
            if base > 0.0 {
                (slow_matching as f64 / matching.len() as f64) / base
            } else {
                0.0
            }
        ));
    }
    out
}

fn render_wall_report(
    samples: &[WallCadenceSample],
    swap_samples: &[(usize, u64)],
    sequence: usize,
) -> String {
    let mut out = String::new();
    if samples.is_empty() {
        out.push_str(
            "[wall-cadence] no completed pump-to-pump intervals (the final pump is intentionally pending)\n",
        );
        return out;
    }
    let reanchors = samples.iter().filter(|sample| sample.reanchored).count();
    let sum = |get: fn(&WallCadenceSample) -> u64| -> f64 { ms(samples.iter().map(get).sum()) };
    out.push_str(&format!(
        "[wall-cadence] intervals={} swap_intervals={} reanchors={} \
         interval_total_ms={:.3} pump_ms={:.3} present_ms={:.3} intended_wait_ms={:.3} \
         outside_residual_ms={:.3}\n",
        samples.len(),
        swap_samples.len(),
        reanchors,
        sum(|sample| sample.interval_ns),
        sum(|sample| sample.prior_pump_ns),
        sum(|sample| sample.prior_present_ns),
        sum(|sample| sample.intended_wait_ns),
        sum(|sample| sample.outside_residual_ns),
    ));
    if sequence > 0 {
        out.push_str(
            "[wall-cadence] sequence: idx,pump_start_ms,scheduled_deadline_ms,interval_ms,\
             start_debt_ms,wake_overshoot_ms,reanchored,prior_pump_ms,\
             prior_present_ms,intended_wait_ms,outside_residual_ms\n",
        );
        for sample in samples.iter().take(sequence) {
            out.push_str(&format!(
                "[wall-cadence-seq] {},{:.4},{:.4},{:.4},{:.4},{:.4},{},{:.4},{:.4},{:.4},{:.4}\n",
                sample.pump_index,
                ms(sample.pump_start_ns),
                ms(sample.scheduled_deadline_ns),
                ms(sample.interval_ns),
                ms(sample.start_debt_ns),
                ms(sample.wake_overshoot_ns),
                u8::from(sample.reanchored),
                ms(sample.prior_pump_ns),
                ms(sample.prior_present_ns),
                ms(sample.intended_wait_ns),
                ms(sample.outside_residual_ns),
            ));
        }
        for (pump_index, duration_ns) in swap_samples.iter().take(sequence) {
            out.push_str(&format!(
                "[wall-swap-seq] {pump_index},{:.4}\n",
                ms(*duration_ns)
            ));
        }
    }
    out
}

fn render_present_dependency_report(
    samples: &[(usize, PresentDependencyReceipt)],
    sequence: usize,
) -> String {
    if samples.is_empty() {
        return String::new();
    }
    let cacheable = samples
        .iter()
        .filter(|(_, receipt)| {
            matches!(
                receipt.dependency,
                PresentDependencyObservation::Cacheable(_)
            )
        })
        .count();
    let hits = samples
        .iter()
        .filter(|(_, receipt)| receipt.exact_hit)
        .count();
    let suppressed = samples
        .iter()
        .filter(|(_, receipt)| receipt.suppress_redraw)
        .count();
    let probe_ns = samples
        .iter()
        .map(|(_, receipt)| receipt.probe_ns)
        .sum::<u64>();
    let mut out = format!(
        "[present-dependency] receipts={} cacheable={} uncacheable={} exact_hits={} suppressed={} probe_ms={:.3}\n",
        samples.len(),
        cacheable,
        samples.len().saturating_sub(cacheable),
        hits,
        suppressed,
        ms(probe_ns),
    );
    for (pump_index, receipt) in samples.iter().take(sequence) {
        let mode = match receipt.mode {
            PresentCacheMode::Disabled => "Disabled",
            PresentCacheMode::Observe => "Observe",
            PresentCacheMode::Suppress => "Suppress",
        };
        let disposition = if receipt.suppress_redraw {
            "Suppress"
        } else {
            "Redraw"
        };
        let common = format!(
            "overscan={} zoom_fill={} generation={} invalidations={} probe_ns={}",
            receipt.policy.overscan(),
            u8::from(receipt.policy.zoom_fill()),
            receipt.generation,
            receipt.invalidations,
            receipt.probe_ns,
        );
        match receipt.dependency {
            PresentDependencyObservation::Cacheable(dependency) => out.push_str(&format!(
                "[present-dependency-seq] pump={pump_index} mode={mode} dependency=Cacheable \
                 {common} start={} src_stride={} dst_width={} dst_height={} blanked={} bytes={} \
                 fnv_digest={:016x} sha256={} exact_hit={} disposition={disposition}\n",
                dependency.start,
                dependency.src_stride,
                dependency.dst_width,
                dependency.dst_height,
                u8::from(dependency.blanked),
                dependency.bytes,
                dependency.fnv_digest,
                hex_sha256(dependency.sha256),
                u8::from(receipt.exact_hit),
            )),
            PresentDependencyObservation::Uncacheable(reason) => out.push_str(&format!(
                "[present-dependency-seq] pump={pump_index} mode={mode} \
                 dependency=Uncacheable {common} reason={} exact_hit=0 disposition={disposition}\n",
                reason.name(),
            )),
        }
    }
    out
}

fn hex_sha256(digest: [u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in digest {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field<'a>(line: &'a str, key: &str) -> &'a str {
        let prefix = format!("{key}=");
        line.split_whitespace()
            .find_map(|token| token.strip_prefix(prefix.as_str()))
            .unwrap_or_else(|| panic!("{key} missing from {line}"))
    }

    #[test]
    fn clock_anchor_places_origin_by_subtracting_the_instant_offset() {
        let open = ClockBracket {
            raw_before_ns: 10_000,
            since_origin_ns: 3_000,
            raw_after_ns: 10_040,
        };
        let close = ClockBracket {
            raw_before_ns: 90_010,
            since_origin_ns: 83_000,
            raw_after_ns: 90_030,
        };
        let line = render_clock_anchor(7, Some(open), Some(close));
        assert_eq!(line.matches('\n').count(), 1, "{line}");
        assert_eq!(field(&line, "pid"), "7");
        assert_eq!(field(&line, "clock"), "CLOCK_MONOTONIC_RAW");
        assert_eq!(field(&line, "origin_raw_lo_ns"), "7000");
        assert_eq!(field(&line, "origin_raw_hi_ns"), "7040");
        assert_eq!(field(&line, "bracket_ns"), "40");
        assert_eq!(field(&line, "origin_drift_ns"), "[-30,30]");
        assert_eq!(field(&line, "rate_check"), "consistent");
    }

    #[test]
    fn clock_anchor_refuses_a_single_offset_when_the_clocks_diverge() {
        let open = ClockBracket {
            raw_before_ns: 10_000,
            since_origin_ns: 0,
            raw_after_ns: 10_010,
        };
        let slept = ClockBracket {
            raw_before_ns: 2_010_000,
            since_origin_ns: 1_000_000,
            raw_after_ns: 2_010_010,
        };
        let line = render_clock_anchor(7, Some(open), Some(slept));
        assert_eq!(field(&line, "origin_drift_ns"), "[999990,1000010]");
        assert_eq!(field(&line, "rate_check"), "DIVERGED");
        let unclosed = render_clock_anchor(7, Some(open), None);
        assert_eq!(field(&unclosed, "rate_check"), "NOT_MEASURED");
    }

    #[test]
    fn clock_anchor_absorbs_tick_rounding_but_not_a_real_divergence() {
        let zero_width = |raw: u64| ClockBracket {
            raw_before_ns: raw,
            since_origin_ns: 0,
            raw_after_ns: raw,
        };
        let verdict = |close_raw: u64| {
            let line = render_clock_anchor(7, Some(zero_width(1_000)), Some(zero_width(close_raw)));
            field(&line, "rate_check").to_owned()
        };
        for close_raw in [998, 999, 1_000, 1_001, 1_002] {
            assert_eq!(verdict(close_raw), "consistent", "close_raw {close_raw}");
        }
        for close_raw in [997, 1_003] {
            assert_eq!(verdict(close_raw), "DIVERGED", "close_raw {close_raw}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_clock_anchor_brackets_instant_and_passes_its_rate_check() {
        let origin = Instant::now();
        let open = ClockBracket::read(origin).expect("Darwin reads the anchor");
        std::thread::sleep(Duration::from_millis(20));
        let close = ClockBracket::read(origin).expect("Darwin reads the anchor");
        assert!(open.raw_before_ns <= open.raw_after_ns);
        assert!(close.since_origin_ns >= open.since_origin_ns + 20_000_000);
        let line = render_clock_anchor(std::process::id(), Some(open), Some(close));
        assert_eq!(field(&line, "rate_check"), "consistent", "{line}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn armed_census_fixes_the_clock_anchor_with_the_wall_origin() {
        let mut census = PumpCensus::new();
        census.armed = true;
        let started = Instant::now();
        census.before_pump(started, started + Duration::from_millis(1));
        assert_eq!(census.wall_origin, Some(started));
        let anchor = census.clock_anchor.expect("first armed pump reads the anchor");
        census.before_pump(Instant::now(), Instant::now());
        assert_eq!(census.clock_anchor, Some(anchor), "the anchor is read once");
    }

    /// Forced interleaving: pump N publishes a frame, the window starts
    /// presenting it during pump N's interval, and the report reaches
    /// `fn64-emu` only during pump N+1, after its callback cursor moved past
    /// the present's start. The present is attributed to pump N, and pump
    /// N+1's callback row is unchanged by the stale timestamps.
    #[test]
    fn async_present_reported_in_the_next_pump_attributes_to_its_origin() {
        let mut census = PumpCensus::new();
        census.armed = true;
        let ms = Duration::from_millis;
        let mut started = Instant::now();
        let pump = |census: &mut PumpCensus, started: Instant, wall: Duration| {
            census.before_pump(started, started);
            let _ = census.after_pump(wall, 1, true, started, started, started + ms(16), false, None);
        };
        for _ in 0..warmup() {
            pump(&mut census, started, ms(1));
            started += ms(17);
        }
        let pump_n = started;
        pump(&mut census, pump_n, ms(4));
        let origin_n = census.present_origin();
        assert_eq!(origin_n, Some(0));
        census.callback_boundary(CallbackPhase::AwaitWake, "emu_wait");
        let pump_n1 = pump_n + ms(17);
        pump(&mut census, pump_n1, ms(4));
        census.callback_boundary(CallbackPhase::AwaitWake, "emu_wait");
        census.callback_boundary(CallbackPhase::Dispatch, "emu_wake");
        let cursor_before = census.callback_interval.as_ref().map(|i| i.cursor);
        // Started at pump N + 6 ms, reported during pump N+1's interval.
        census.record_window_present(origin_n, ms(9));
        assert_eq!(
            census.callback_interval.as_ref().map(|i| i.cursor),
            cursor_before,
            "an async present never moves fn64-emu's callback cursor"
        );
        let pump_n2 = pump_n1 + ms(17);
        pump(&mut census, pump_n2, ms(4));
        assert_eq!(census.wall_samples.len(), 2);
        let (n, n1) = (census.wall_samples[0], census.wall_samples[1]);
        assert_eq!((n.pump_index, n.prior_present_ns), (0, 9_000_000));
        assert_eq!((n1.pump_index, n1.prior_present_ns), (1, 0));
        assert_eq!(n.intended_wait_ns, 12_000_000);
        assert_eq!(n.outside_residual_ns, 1_000_000);
    }

    #[test]
    fn callback_cadence_excludes_the_planned_wait_without_a_present() {
        use CallbackPhase::*;
        let start = Instant::now();
        let at = |n| start + Duration::from_nanos(n);
        let mut clock = CallbackInterval::new(at(0), at(10));
        clock.boundary(at(2), AwaitWake, "returned");
        clock.boundary(at(12), Dispatch, "new_events");
        clock.boundary(at(12), Window, "resize");
        clock.boundary(at(13), Dispatch, "returned");
        clock.boundary(at(13), AboutToWait, "about_to_wait");
        let row = clock.finish(at(14));
        assert_eq!(row.before_last_present, [0; 7]);
        assert_eq!(row.after_deadline, [0, 1, 0, 1, 0, 2, 0]);
        assert_eq!(row.longest_gap, ("new_events", 10));
        assert_eq!(row.slowest_callback, ("pump_tail", 2));
    }

    #[test]
    fn executor_yield_census_reports_actual_gate_state_and_overflow() {
        let unarmed = render_executor_yield_census_snapshot(
            fn64_runtime::ExecutorYieldCensusSnapshot::Unarmed,
            None,
        );
        assert!(unarmed.contains("NOT ARMED"), "{unarmed}");
        assert!(
            unarmed.contains("fast|slow split NOT MEASURED"),
            "{unarmed}"
        );

        let report = fn64_runtime::ExecutorYieldCensusReport {
            threads: vec![fn64_runtime::ExecutorThreadYieldCensus {
                thread: 7,
                resumes: [1, 2, 3, 4, 5],
                yields: [1, 0, 2, 0, 0, 3, 0, 4, 0, 5, 0],
                returns: 1,
                resume_wall_ns: 20_000,
                max_resume_wall_ns: 8_000,
                checkpoint_charges: vec![fn64_runtime::ExecutorCheckpointChargeCensus {
                    instructions: 250,
                    count: 2,
                }],
                checkpoint_charge_overflow: 0,
                checkpoint_owner_next_resume_immediate: 1,
                checkpoint_owner_next_resume_interposed: 1,
                checkpoint_owner_next_resume_pending: 0,
                checkpoint_max_interposed_resumes: 3,
                checkpoint_owner_next_yields: [0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0],
                checkpoint_owner_next_returns: 0,
            }],
            overflow: fn64_runtime::ExecutorYieldCensusOverflow {
                row_limit_exceeded: true,
                resumes: [1, 0, 0, 0, 0],
                yields: [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                returns: 0,
                resume_wall_ns: 1_000,
                max_resume_wall_ns: 1_000,
            },
            total_resumes: 16,
            total_resume_wall_ns: 21_000,
            max_resume_wall_ns: 8_000,
        };
        let split = ExecutorYieldPumpSplit {
            previous: Default::default(),
            fast: ExecutorYieldPopulation {
                pumps: 2,
                totals: fn64_runtime::ExecutorYieldCensusTotals {
                    total_resumes: 4,
                    total_resume_wall_ns: 3_000_000,
                    resumes: [1, 2, 1, 0, 0],
                    yields: [1, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0],
                    ..Default::default()
                },
            },
            slow: ExecutorYieldPopulation {
                pumps: 1,
                totals: fn64_runtime::ExecutorYieldCensusTotals {
                    total_resumes: 5,
                    total_resume_wall_ns: 8_000_000,
                    resumes: [1, 3, 1, 0, 0],
                    yields: [1, 0, 2, 0, 0, 2, 0, 0, 0, 0, 0],
                    ..Default::default()
                },
            },
        };
        let armed = render_executor_yield_census_snapshot(
            fn64_runtime::ExecutorYieldCensusSnapshot::Armed(report),
            Some(&split),
        );
        assert!(armed.contains("per_thread_complete=false"), "{armed}");
        assert!(armed.contains("id=7 resumes=15"), "{armed}");
        assert!(armed.contains("yield_instruction_checkpoint=2"), "{armed}");
        assert!(armed.contains("checkpoint_charge_250=2"), "{armed}");
        assert!(armed.contains("checkpoint_owner_immediate=1"), "{armed}");
        assert!(armed.contains("checkpoint_owner_interposed=1"), "{armed}");
        assert!(
            armed.contains("checkpoint_next_yield_recv_block=2"),
            "{armed}"
        );
        assert!(armed.contains("INCOMPLETE PER-THREAD EVIDENCE"), "{armed}");
        assert!(
            armed.contains("per-pump means (fast | slow | slow-fast delta; fast_n=2 slow_n=1)"),
            "{armed}"
        );
        assert!(
            armed.contains("resume_continue") && armed.contains("1.000 |    3.000 |   +2.000"),
            "{armed}"
        );
        assert!(
            armed.contains("checkpoint_charge_* fields remain cumulative only"),
            "{armed}"
        );
        assert!(!armed.contains("NOT ARMED"), "{armed}");
    }

    #[test]
    fn executor_yield_split_renders_fast_slow_deltas_and_refuses_empty_population() {
        let split = ExecutorYieldPumpSplit {
            previous: Default::default(),
            fast: ExecutorYieldPopulation {
                pumps: 2,
                totals: fn64_runtime::ExecutorYieldCensusTotals {
                    total_resumes: 4,
                    total_resume_wall_ns: 3_000_000,
                    resumes: [1, 2, 1, 0, 0],
                    ..Default::default()
                },
            },
            slow: ExecutorYieldPopulation {
                pumps: 1,
                totals: fn64_runtime::ExecutorYieldCensusTotals {
                    total_resumes: 5,
                    total_resume_wall_ns: 8_000_000,
                    resumes: [1, 3, 1, 0, 0],
                    ..Default::default()
                },
            },
        };
        let rendered = render_executor_yield_split(Some(&split));
        assert!(
            rendered.contains("per-pump means (fast | slow | slow-fast delta; fast_n=2 slow_n=1)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("outer_resume_ms")
                && rendered.contains("1.500 |    8.000 |   +6.500"),
            "{rendered}"
        );
        assert!(
            rendered.contains("resume_continue")
                && rendered.contains("1.000 |    3.000 |   +2.000"),
            "{rendered}"
        );

        let empty = ExecutorYieldPumpSplit {
            slow: ExecutorYieldPopulation::default(),
            ..split
        };
        let not_computed = render_executor_yield_split(Some(&empty));
        assert!(
            not_computed.contains("NOT COMPUTED: no slow pumps observed"),
            "{not_computed}"
        );
        assert!(
            not_computed.contains("zeros are not costs"),
            "{not_computed}"
        );
        assert!(!not_computed.contains("outer_resume_ms"), "{not_computed}");
    }

    fn sample(wall_ms: f64) -> PumpSample {
        PumpSample {
            wall_ns: (wall_ms * 1e6) as u64,
            ..Default::default()
        }
    }

    fn dependency_receipt(mode: PresentCacheMode, hit: bool) -> PresentDependencyReceipt {
        PresentDependencyReceipt {
            mode,
            policy: crate::framebuffer::PresentPolicy::new(3, true),
            dependency: PresentDependencyObservation::Cacheable(
                crate::framebuffer::CacheablePresentDependency {
                    start: 16,
                    src_stride: 320,
                    dst_width: 319,
                    dst_height: 240,
                    blanked: false,
                    bytes: 153_600,
                    fnv_digest: 0x0123_4567_89ab_cdef,
                    sha256: [0xab; 32],
                },
            ),
            exact_hit: hit,
            suppress_redraw: mode == PresentCacheMode::Suppress && hit,
            generation: 7,
            invalidations: 2,
            probe_ns: 125_000,
        }
    }

    #[test]
    fn bounded_final_pump_keeps_its_present_dependency_receipt() {
        let mut census = PumpCensus::new();
        census.armed = true;
        census.seen = warmup();
        let started = Instant::now();
        census.before_pump(started, started);
        let _ = census.after_pump(
            Duration::from_millis(1),
            1,
            true,
            started,
            started,
            started + Duration::from_millis(16),
            false,
            Some(dependency_receipt(PresentCacheMode::Observe, true)),
        );
        assert_eq!(census.samples.len(), 1);
        assert_eq!(
            census.present_dependencies,
            vec![(0, dependency_receipt(PresentCacheMode::Observe, true))]
        );
        let report = render_present_dependency_report(&census.present_dependencies, 1);
        assert!(report.contains("pump=0 mode=Observe dependency=Cacheable"));
    }

    #[test]
    fn wall_cadence_lifecycle_preserves_final_swap_while_last_interval_is_pending() {
        let mut census = PumpCensus::new();
        census.armed = true;
        let mut started = Instant::now();
        for _ in 0..warmup() {
            census.before_pump(started, started);
            let _ = census.after_pump(
                Duration::from_millis(1),
                1,
                false,
                started,
                started,
                started + Duration::from_millis(16),
                false,
                None,
            );
            started += Duration::from_millis(17);
        }

        census.before_pump(started, started);
        let _ = census.after_pump(
            Duration::from_millis(10),
            1,
            true,
            started,
            started,
            started + Duration::from_millis(16),
            false,
            None,
        );
        let origin = census.present_origin();
        assert_eq!(origin, Some(0));
        census.record_window_present(origin, Duration::from_millis(1));
        let second = started + Duration::from_millis(17);
        census.before_pump(second, second);
        let _ = census.after_pump(
            Duration::from_millis(2),
            1,
            false,
            second,
            second,
            second + Duration::from_millis(16),
            false,
            None,
        );
        let third = started + Duration::from_millis(33);
        census.before_pump(third, third);
        let _ = census.after_pump(
            Duration::from_millis(3),
            1,
            true,
            third,
            third,
            third + Duration::from_millis(16),
            false,
            None,
        );

        assert_eq!(census.samples.len(), 3);
        assert_eq!(
            census.wall_samples.len(),
            2,
            "the final interval is pending"
        );
        assert_eq!(census.swap_wall_samples, vec![(2, 33_000_000)]);
        let first = census.wall_samples[0];
        assert_eq!(first.pump_index, 0);
        assert_eq!(first.interval_ns, 17_000_000);
        assert_eq!(first.prior_pump_ns, 10_000_000);
        assert_eq!(first.prior_present_ns, 1_000_000);
        assert_eq!(first.intended_wait_ns, 6_000_000, "window presents never delay the pump");
        assert_eq!(first.wake_overshoot_ns, 1_000_000);
        assert_eq!(first.outside_residual_ns, 1_000_000);

        let report = render_wall_report(&census.wall_samples, &census.swap_wall_samples, 3);
        assert_eq!(report.matches("[wall-cadence-seq] ").count(), 2, "{report}");
        assert!(report.contains("[wall-swap-seq] 2,33.0000"), "{report}");
    }

    /// Every row's declared parent must exist as a row (or be the derived
    /// `resume_net`). A parent naming a bucket that is never measured makes
    /// the closure check silently vacuous -- the failure mode rule 6a is about.
    #[test]
    fn every_declared_parent_is_a_row_this_census_measures() {
        for row in ROWS {
            let Some(parent) = row.parent else { continue };
            assert!(
                parent == "resume_net" || ROWS.iter().any(|r| r.name == parent),
                "{} declares parent {parent}, which this census never measures, so its \
                 closure check can never fail",
                row.name
            );
        }
    }

    /// The row table must agree with `fn64_abi`'s counter tree about who
    /// contains whom. A disagreement is a mislabelled bucket, and a
    /// mislabelled bucket reads as a finding.
    #[test]
    fn nesting_matches_the_abi_counter_tree() {
        for row in ROWS {
            let Some(node) = fn64_abi::counter_tree::TREE
                .iter()
                .find(|n| n.name == row.name)
            else {
                panic!("{} is not in fn64_abi's counter tree", row.name);
            };
            assert_eq!(
                node.parent, row.parent,
                "{} nests under {:?} in fn64-abi but under {:?} here",
                row.name, node.parent, row.parent
            );
            assert_eq!(
                node.gate, row.gate,
                "{} gate disagrees with fn64-abi",
                row.name
            );
        }
    }

    /// A subtree claiming more time than its parent must be REFUSED loudly,
    /// not printed. Injects the defect and checks the instrument catches it.
    #[test]
    fn a_child_exceeding_its_parent_is_reported_as_a_violation() {
        let clean = totals_for(&[]);
        assert!(
            closure_violations(&clean).is_empty(),
            "an empty run has no violations"
        );

        let broken: Vec<(&'static str, u64)> = vec![
            ("executor_ns", 1_000_000),
            ("exec_resume_ns", 3_000_000),
            ("exec_devtime_ns", 0),
        ];
        let violations = closure_violations(&broken);
        assert_eq!(
            violations.len(),
            1,
            "exactly the executor_ns parent is violated"
        );
        assert!(
            violations[0].contains("VIOLATION under executor_ns"),
            "{}",
            violations[0]
        );
        assert!(
            violations[0].contains("3.00"),
            "the arithmetic is attached: {}",
            violations[0]
        );
    }

    /// The fast/slow boundary is the 16.667 ms field budget, the same
    /// threshold the shell heartbeat's `over_budget` uses, so the two
    /// populations are comparable across the two instruments.
    #[test]
    fn the_population_boundary_is_one_field_budget() {
        let samples = vec![sample(16.0), sample(16.6), sample(16.7), sample(40.0)];
        let text = render_report(&samples, "test", 0);
        assert!(text.contains("pumps=4 over_budget=2 (50.0%)"), "{text}");
        // Both denominators, and they must differ: the fast mean is 16.3 ms,
        // so excess-over-fast is (16.7-16.3)+(40-16.3) = 24.1, while
        // excess-over-budget is (16.7-16.667)+(40-16.667) = 23.4. Quoting one
        // where the other was meant is the error this pair exists to prevent.
        assert!(
            text.contains("excess over the fast-population mean (16.300 ms) = 24.1 ms"),
            "{text}"
        );
        assert!(
            text.contains("excess over the 16.667 ms field budget       = 23.4 ms"),
            "{text}"
        );
    }

    /// A zero from an unarmed gate must never be rendered as "this phase is
    /// free". The report says NOT-ARMED instead.
    #[test]
    fn an_unarmed_gate_is_labelled_rather_than_read_as_zero_cost() {
        let text = render_report(&[sample(30.0)], "test", 0);
        assert!(
            text.contains("FN64_PHASE_TIMING=NOT-ARMED(zeros are not costs)"),
            "{text}"
        );
        assert!(
            text.contains("FN64_RESUME_SPLIT=NOT-ARMED(zeros are not costs)"),
            "{text}"
        );
    }

    /// The renderer is on the report's first content line. A graphics figure
    /// without its renderer beside it has cost this project two whole
    /// investigations.
    #[test]
    fn the_renderer_is_named_before_any_number() {
        let text = render_report(&[sample(8.0)], "rt64", 0);
        let renderer_at = text.find("RENDERER: rt64").expect("renderer line present");
        let first_number = text.find("pumps=").expect("counts present");
        assert!(renderer_at < first_number, "{text}");
    }

    /// A strictly periodic slow pump must show one dominant gap; content-driven
    /// slowness must not. The instrument has to distinguish them or it cannot
    /// answer the question it was built for.
    #[test]
    fn a_fixed_period_shows_one_dominant_gap() {
        let periodic: Vec<PumpSample> = (0..60)
            .map(|i| {
                if i % 4 == 0 {
                    sample(30.0)
                } else {
                    sample(8.0)
                }
            })
            .collect();
        let text = render_report(&periodic, "test", 0);
        assert!(
            text.contains("gap histogram (gap:count) = 4:14(100%)"),
            "{text}"
        );
    }

    /// A condition that does not move the slow rate must report lift ~1x. This
    /// is the check that stops a plausible counter being named as the trigger.
    #[test]
    fn a_condition_uncorrelated_with_slowness_reports_unit_lift() {
        // gfx_tasks alternates independently of wall time: every other pump
        // carries a task, and slowness is every other pump offset by one, so
        // exactly half of task-carrying pumps are slow -- the base rate.
        let samples: Vec<PumpSample> = (0..40)
            .map(|i| PumpSample {
                wall_ns: if i % 2 == 0 { 30_000_000 } else { 8_000_000 },
                gfx_tasks: u64::from(i % 4 < 2),
                ..Default::default()
            })
            .collect();
        let text = render_report(&samples, "test", 0);
        assert!(text.contains("P(slow | gfx_task>0) = 0.500"), "{text}");
        assert!(text.contains("lift 1.00x"), "{text}");
    }

    /// The bounded-run gate must stop exactly at its budget, and the warmup
    /// must be discarded rather than counted toward it.
    #[test]
    fn the_sequence_dump_emits_one_row_per_requested_pump() {
        let samples: Vec<PumpSample> = (0..10).map(|i| sample(i as f64)).collect();
        let text = render_report(&samples, "test", 3);
        assert_eq!(text.matches("[pump-seq] ").count(), 3, "{text}");
        for row in text
            .lines()
            .filter_map(|line| line.strip_prefix("[pump-seq] "))
        {
            assert_eq!(row.split(',').count(), 40, "{row}");
        }
    }

    #[test]
    fn raw_dpc_sequence_reports_observed_clocks_at_their_pump_index() {
        let idle = sample(1.0);
        let busy = PumpSample {
            render_join_waits: 6,
            render_join_wait_ns: 370,
            render_join_wait_max_ns: 160,
            render_join_later_graphics_waits: 1,
            render_join_wait_later_graphics_ns: 160,
            render_join_dmem_dependency_waits: 2,
            render_join_wait_dmem_dependency_ns: 80,
            render_join_later_graphics_and_dmem_dependency_waits: 3,
            render_join_wait_later_graphics_and_dmem_dependency_ns: 130,
            render_join_rdp_deadline_waits: 7,
            render_join_wait_rdp_deadline_ns: 210,
            render_batches: 4,
            render_batch_worker_ns: 900,
            render_batch_worker_cpu_ns: 320,
            render_batch_worker_cpu_missing: 1,
            prior_interval: WorkerTotals {
                batches: 2,
                wall_ns: 50,
                cpu_ns: 40,
                cpu_missing: 0,
            },
            ..idle
        };
        let samples = [idle, busy, idle, busy];
        let report = render_report(&samples, "test", 3);
        let rows: Vec<_> = report
            .lines()
            .filter_map(|line| line.strip_prefix("[raw-dpc-seq] "))
            .collect();
        assert_eq!(
            rows,
            [
                "0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0",
                "1,6,370,160,1,160,2,80,3,130,4,900,320,1,2,50,40,0,7,210",
                "2,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0",
            ]
        );
        assert!(!render_report(&[idle], "test", 1).contains("[raw-dpc"));
        assert!(!render_report(&samples, "test", 0).contains("[raw-dpc"));
        let between_only = PumpSample {
            prior_interval: WorkerTotals {
                batches: 1,
                ..WorkerTotals::default()
            },
            ..idle
        };
        assert!(render_report(&[idle, between_only], "test", 2).contains("[raw-dpc-seq] 1,"));
    }

    #[test]
    fn worker_window_counts_completions_inside_and_outside_pumps_exactly_once() {
        let at = |batches: u64| WorkerTotals {
            batches,
            wall_ns: batches * 10,
            cpu_ns: batches * 7,
            cpu_missing: batches / 4,
        };
        let mut window = WorkerWindow::default();
        // Warmup pump: 1 completes before it, 1 inside; both precede the window.
        assert_eq!(window.pump_entry(at(1)).batches, 1);
        window.pump_exit(at(2), false);
        // Sampled pump 0: 2 complete during warmup's tail, 1 inside.
        assert_eq!(window.pump_entry(at(4)).batches, 2);
        window.pump_exit(at(5), true);
        // Sampled pump 1: 3 complete between pumps, none inside.
        assert_eq!(window.pump_entry(at(8)).batches, 3);
        window.pump_exit(at(8), true);
        // Sampled pump 2: none between, 2 inside.
        assert_eq!(window.pump_entry(at(8)), WorkerTotals::default());
        window.pump_exit(at(10), true);
        // 2 complete after the last exit, before the report.
        let report = window.close(at(12)).expect("sampled pumps open the window");
        assert_eq!(report.sampled, 3);
        assert_eq!(report.pre_window, at(4));
        assert_eq!(report.in_pumps.batches, 3);
        assert_eq!(report.between_pumps.batches, 3);
        assert_eq!(report.trailing.batches, 2);
        assert_eq!(report.window.batches, 8);
        assert_eq!(report.window.wall_ns, 80);
        assert_eq!(report.window.cpu_ns, 56);
        assert_eq!(report.window.cpu_missing, 2);
        assert!(report.closes);
        let text = render_worker_window_report(Some(report));
        for line in [
            "[raw-dpc-window] pre_window,1,4,40,28,1",
            "[raw-dpc-window] in_pumps,3,3,30,21,0",
            "[raw-dpc-window] between_pumps,2,3,30,21,1",
            "[raw-dpc-window] trailing,1,2,20,14,1",
            "[raw-dpc-window] window,6,8,80,56,2",
            "[raw-dpc-window] closing_cumulative,1,12,120,84,3",
            "[raw-dpc] window closure: pre_window + window == closing_cumulative",
        ] {
            assert!(
                text.lines().any(|l| l == line),
                "missing {line:?} in\n{text}"
            );
        }
        assert_eq!(WorkerWindow::default().close(at(3)), None);
        // A closing read below the last exit is a counter regression, not idle.
        assert!(
            render_worker_window_report(window.close(WorkerTotals::default()))
                .contains("!= (VIOLATION)")
        );
        let mut idle = WorkerWindow::default();
        idle.pump_entry(WorkerTotals::default());
        idle.pump_exit(WorkerTotals::default(), true);
        assert!(render_worker_window_report(idle.close(WorkerTotals::default())).is_empty());
    }

    #[test]
    fn completion_ordinals_delta_independently_of_gfx_admissions() {
        let before = Totals {
            gfx_tasks: 40,
            phase: PhaseSnapshot {
                gfx_lle_rdp_ns: 100,
                ..Default::default()
            },
            task_cpu: Some(fn64_render_wgpu::TaskCpuPhaseRunningTotals {
                completed_tasks: 7,
                task_envelope_ns: 100,
                cpu_member_ns: 60,
                all_cpu_member_ns: 80,
                compute_segment_ns: 10,
                execution_view_gross_ns: 45,
                finalize_coordinator_ns: 10,
                ..Default::default()
            }),
            session: fn64_abi::SessionPhaseTotals {
                plan_ns: 10,
                finalize_ns: 20,
                execute_ns: 30,
                commit_ns: 40,
                submissions: 1,
            },
            task_batch: Some(fn64_abi::TaskBatchPhaseRunningTotals {
                tasks: 7,
                total_ns: 100,
                setup_ns: 5,
                ..Default::default()
            }),
            ..Default::default()
        };
        let after = Totals {
            gfx_tasks: 43,
            phase: PhaseSnapshot {
                gfx_lle_rdp_ns: 250,
                ..Default::default()
            },
            task_cpu: Some(fn64_render_wgpu::TaskCpuPhaseRunningTotals {
                completed_tasks: 8,
                task_envelope_ns: 220,
                attributed_members: 2,
                cpu_member_ns: 130,
                all_cpu_member_ns: 170,
                compute_segment_ns: 30,
                source_binding_load_ns: 10,
                prefix_capture_ns: 10,
                schedule_decode_row_prep_raster_ns: 20,
                candidate_seed_copy_ns: 10,
                execution_view_gross_ns: 100,
                finalize_coordinator_ns: 25,
                ..Default::default()
            }),
            session: fn64_abi::SessionPhaseTotals {
                plan_ns: 20,
                finalize_ns: 35,
                execute_ns: 150,
                commit_ns: 55,
                submissions: 2,
            },
            task_batch: Some(fn64_abi::TaskBatchPhaseRunningTotals {
                tasks: 8,
                total_ns: 250,
                setup_ns: 15,
                plan_bind_ns: 5,
                guest_reads_ns: 7,
                staged_writes_ns: 8,
                copyback_ns: 4,
                publication_ns: 6,
                ..Default::default()
            }),
            ..Default::default()
        };
        let sample = after.delta(&before, 1_000, 1, false);
        assert_eq!(sample.gfx_tasks, 3);
        assert_eq!(
            (
                sample.task_cpu_completion_before,
                sample.task_cpu_completion_after
            ),
            (7, 8)
        );
        assert_eq!(sample.task_cpu_envelope_ns, 120);
        assert_eq!(sample.task_cpu_member_ns, 70);
        assert_eq!(sample.task_cpu_all_cpu_member_ns, 90);
        assert_eq!(sample.task_cpu_compute_segment_ns, 20);
        assert_eq!(sample.task_cpu_renderer_work_ns, 110);
        assert_eq!(sample.task_cpu_member_accounted_ns, 50);
        assert_eq!(sample.task_cpu_execution_view_plan_residual_ns, 5);
        assert_eq!(sample.task_cpu_finalize_coordinator_ns, 15);
        assert_eq!(sample.task_cpu_post_view_wrapper_residual_ns, 0);
        assert_eq!(sample.task_cpu_outer_residual_ns, 10);
        assert_eq!(sample.task_cpu_rdp_front_half_ns, 150);
        assert!(sample.abi_phase_armed);
        assert_eq!(sample.session_execute_ns, 120);
        assert_eq!(sample.task_batch_total_ns, 150);
        assert_eq!(sample.task_batch_setup_ns, 10);
        assert_eq!(sample.task_batch_tasks, 1);
    }

    #[test]
    fn render_join_wait_delta_is_plumbed_into_the_phase_rows() {
        let before = Totals {
            phase: PhaseSnapshot {
                render_join_wait_ns: 100,
                render_join_waits: 2,
                render_join_wait_later_graphics_ns: 40,
                render_join_later_graphics_waits: 1,
                render_join_wait_dmem_dependency_ns: 60,
                render_join_dmem_dependency_waits: 1,
                render_join_wait_max_ns: 60,
                render_batch_worker_ns: 500,
                render_batch_worker_cpu_ns: 200,
                render_batch_worker_cpu_missing: 1,
                render_batches: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let after = Totals {
            phase: PhaseSnapshot {
                render_join_wait_ns: 350,
                render_join_waits: 5,
                render_join_wait_later_graphics_ns: 140,
                render_join_later_graphics_waits: 2,
                render_join_wait_dmem_dependency_ns: 110,
                render_join_dmem_dependency_waits: 2,
                render_join_wait_later_graphics_and_dmem_dependency_ns: 100,
                render_join_later_graphics_and_dmem_dependency_waits: 1,
                render_join_rdp_deadline_waits: 4,
                render_join_wait_rdp_deadline_ns: 90,
                render_join_wait_max_ns: 100,
                render_batch_worker_ns: 1_100,
                render_batch_worker_cpu_ns: 650,
                render_batch_worker_cpu_missing: 2,
                render_batches: 5,
                ..Default::default()
            },
            ..Default::default()
        };

        let sample = after.delta(&before, 1_000, 1, false);
        assert_eq!(sample.render_join_wait_ns, 250);
        assert_eq!(sample.render_join_waits, 3);
        assert_eq!(sample.render_join_wait_later_graphics_ns, 100);
        assert_eq!(sample.render_join_wait_dmem_dependency_ns, 50);
        assert_eq!(
            sample.render_join_wait_later_graphics_and_dmem_dependency_ns,
            100
        );
        assert_eq!(sample.render_join_wait_max_ns, 100);
        assert_eq!(sample.render_join_rdp_deadline_waits, 4);
        assert_eq!(sample.render_join_wait_rdp_deadline_ns, 90);
        assert_eq!(sample.render_batch_worker_ns, 600);
        assert_eq!(sample.render_batch_worker_cpu_ns, 450);
        assert_eq!(sample.render_batch_worker_cpu_missing, 1);
        assert_eq!(sample.render_batches, 2);
        let row = ROWS
            .iter()
            .find(|row| row.name == "render_join_wait_ns")
            .expect("render join wait row");
        assert_eq!(row.parent, Some("resume_hostcall_ns"));
        assert_eq!(row.gate, "FN64_PHASE_TIMING");
        assert_eq!((row.get)(&sample), 250);
        assert!(ROWS.iter().any(|row| {
            row.name == "render_join_wait_later_graphics_ns"
                && row.parent == Some("render_join_wait_ns")
        }));
        assert!(ROWS.iter().any(|row| row.name == "render_batch_worker_ns"));
    }

    #[test]
    fn abi_phase_split_closes_outer_and_outside_residuals() {
        let span = TaskCpuFrameSpan {
            envelope_ns: 180,
            renderer_work_ns: 100,
            rdp_front_half_ns: 70,
            session_plan_ns: 10,
            session_finalize_ns: 5,
            session_execute_ns: 130,
            session_commit_ns: 7,
            task_batch_setup_ns: 12,
            task_batch_plan_bind_ns: 3,
            task_batch_guest_reads_ns: 8,
            task_batch_staged_writes_ns: 9,
            task_batch_copyback_ns: 4,
            task_batch_publication_ns: 6,
            ..Default::default()
        };
        assert_eq!(span.execute_outer_ns(), 30);
        assert_eq!(span.post_execute_outer_ns(), 50);
        assert_eq!(span.execute_outer_ns() + span.post_execute_outer_ns(), 80);
        assert_eq!(span.post_execute_accounted_ns(), 26);
        assert_eq!(span.post_execute_unattributed_ns(), 24);
        assert_eq!(span.pre_execute_accounted_ns(), 38);
        assert_eq!(span.front_half_unattributed_ns(), 32);

        let saturated = TaskCpuFrameSpan {
            envelope_ns: 1,
            renderer_work_ns: 2,
            session_execute_ns: 3,
            ..Default::default()
        };
        assert_eq!(saturated.execute_outer_ns(), 1);
        assert_eq!(saturated.post_execute_outer_ns(), 0);
    }

    #[test]
    fn drawn_frame_fold_excludes_and_accounts_for_incomplete_spans() {
        let samples = vec![
            PumpSample {
                task_cpu_armed: true,
                task_cpu_completion_before: 4,
                task_cpu_completion_after: 5,
                task_cpu_member_ns: 10,
                ..Default::default()
            },
            PumpSample {
                swapped: true,
                task_cpu_armed: true,
                task_cpu_completion_before: 5,
                task_cpu_completion_after: 6,
                task_cpu_member_ns: 20,
                ..Default::default()
            },
            PumpSample {
                task_cpu_armed: true,
                task_cpu_completion_before: 6,
                task_cpu_completion_after: 7,
                task_cpu_member_ns: 30,
                ..Default::default()
            },
            PumpSample {
                swapped: true,
                task_cpu_armed: true,
                task_cpu_completion_before: 7,
                task_cpu_completion_after: 8,
                task_cpu_member_ns: 40,
                ..Default::default()
            },
            PumpSample {
                task_cpu_armed: true,
                task_cpu_completion_before: 8,
                task_cpu_completion_after: 9,
                task_cpu_member_ns: 50,
                ..Default::default()
            },
        ];
        let folded = fold_task_cpu_drawn_frames(&samples);
        assert_eq!(folded.incomplete_prefix.unwrap().pumps, 2);
        assert_eq!(folded.incomplete_prefix.unwrap().member_ns, 30);
        assert_eq!(folded.complete.len(), 1);
        assert_eq!(folded.complete[0].pumps, 2);
        assert_eq!(folded.complete[0].member_ns, 70);
        assert_eq!(
            (
                folded.complete[0].completion_before,
                folded.complete[0].completion_after
            ),
            (6, 8)
        );
        assert_eq!(folded.incomplete_suffix.unwrap().pumps, 1);
        assert_eq!(folded.incomplete_suffix.unwrap().member_ns, 50);
        let text = render_task_cpu_frame_report(&samples, 0);
        assert!(
            text.contains(
                "complete_drawn_frames=1 incomplete_prefix_pumps=2 incomplete_suffix_pumps=1"
            ),
            "{text}"
        );
        assert!(
            text.contains("[task-cpu-incomplete-prefix] pumps=2"),
            "{text}"
        );
        assert!(
            text.contains("[task-cpu-incomplete-suffix] pumps=1"),
            "{text}"
        );
    }

    /// The whole point of the instrument: it must attribute the tail to the
    /// phase that grew, and rank that phase first.
    #[test]
    fn the_phase_that_grows_in_slow_pumps_ranks_first_by_tail_share() {
        let mut samples = Vec::new();
        for _ in 0..50 {
            samples.push(PumpSample {
                wall_ns: 8_000_000,
                executor_ns: 7_000_000,
                gfx_ns: 1_000_000,
                ..Default::default()
            });
        }
        for _ in 0..50 {
            samples.push(PumpSample {
                wall_ns: 40_000_000,
                executor_ns: 39_000_000,
                // gfx grew by 30 ms per slow pump; nothing else did.
                gfx_ns: 31_000_000,
                ..Default::default()
            });
        }
        let text = render_report(&samples, "test", 0);
        let rows: Vec<&str> = text
            .lines()
            .skip_while(|l| !l.contains("per-pump means"))
            .skip(1)
            .take(3)
            .collect();
        assert!(
            rows[0].contains("executor_ns"),
            "executor_ns grew most in absolute ms: {rows:?}"
        );
        assert!(rows[1].contains("gfx_ns"), "gfx_ns is second: {rows:?}");
    }
}
