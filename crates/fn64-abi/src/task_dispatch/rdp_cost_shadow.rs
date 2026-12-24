//! Records the proposed work-based RDP cost beside the live one (#1142 step 0).
//!
//! **Nothing here can change guest timing.** The module is told what the
//! dispatch path has already decided. It returns nothing that path uses, takes
//! no device reservation and never touches RDRAM or the renderer.
//!
//! `FN64_RDP_COST_SHADOW=PATH` arms it. PATH must be a new file, readable by
//! its owner only. It gets one tab-separated row for each RDP task and, when
//! the session ends, a `#` summary. A run that crashes keeps its rows. Unset,
//! each call site costs one thread-local read, and no command word is copied.
//!
//! # What a row compares
//!
//! - `live_charge` is the delay the guest saw: today's estimate, raised to one
//!   cycle past the RSP and capped at one video field.
//! - `work` is the proposed cost ([`fn64_render::RdpWorkModel::PROPOSED`]),
//!   and `step1_charge` is that cost under today's floor and cap.
//! - `queue_wait` is how long the task would wait for earlier ones if each
//!   ran for its whole `work`, in order and without a cap.
//!
//! Hand-off times are the live run's. Under the proposed cost a game would
//! submit at other times, so waits and overruns here are exposure on today's
//! timeline and not a forecast. A replay under the new cost settles that.
//!
//! # Where the commands come from
//!
//! - `rsp`: an RSP task whose batch went to the render worker with a deadline.
//! - `rsp_sync`: an RSP task drawn before its dispatch returned. It has no
//!   deadline, floor or charge to compare.
//! - `cpu`: a list the CPU started through the DPC registers. Today its DP
//!   interrupt follows one cycle later, whatever it drew.
//!
//! A task the renderer runs from its display list (the HLE lane) produces no
//! RDP commands, so it has no row.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::sync::{
    atomic::{AtomicU32, Ordering::Relaxed},
    Mutex, OnceLock,
};
use std::time::Duration;

use fn64_render::{RawRdpScan, RdpWork, RdpWorkModel, RdpWorkWalker};

/// How a task's commands reached the RDP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Rsp,
    RspSync,
    Cpu,
}

impl Source {
    const ALL: [Self; 3] = [Self::Rsp, Self::RspSync, Self::Cpu];

    const fn label(self) -> &'static str {
        match self {
            Self::Rsp => "rsp",
            Self::RspSync => "rsp_sync",
            Self::Cpu => "cpu",
        }
    }
}

/// The deadline the live policy chose for a batch, and what it chose from.
/// All in CPU cycles after the hand-off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveDeadline {
    pub(crate) estimate: u64,
    /// One cycle past SP completion.
    pub(crate) floor: u64,
    /// The video field, or the floor if that is later.
    pub(crate) cap: u64,
    pub(crate) charge: u64,
    /// The video field, if the guest has set a video mode.
    pub(crate) field: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Task {
    source: Source,
    handed_off_at: u64,
    live: Option<LiveDeadline>,
    work: RdpWork,
    /// Price of `work` in CPU cycles.
    cycles: u64,
    queue_wait: u64,
}

impl Task {
    fn step1_charge(&self) -> Option<u64> {
        self.live
            .map(|live| self.cycles.clamp(live.floor, live.cap))
    }

    /// The RSP, not the drawing, would set this completion.
    fn rsp_bound(&self) -> bool {
        self.live.is_some_and(|live| self.cycles < live.floor)
    }
}

/// How the emulation thread collected a batch from the render worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Join {
    cause: crate::RenderBatchJoinCause,
    host_wait: Duration,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Totals {
    tasks: [u64; Source::ALL.len()],
    /// Tasks handed off with a video field to compare against.
    with_field: u64,
    live_over_field: u64,
    work_over_field: u64,
    live_rsp_bound: u64,
    work_rsp_bound: u64,
    would_queue: u64,
    longest_queue_wait: u64,
    live_charge: u64,
    step1_charge: u64,
    joins: u64,
    joins_before_deadline: u64,
    unjoined: u64,
    host_wait: Duration,
    longest_host_wait: Duration,
    work: RdpWork,
}

impl Totals {
    fn add(&mut self, task: &Task, join: Option<Join>) {
        self.tasks[task.source as usize] += 1;
        self.work = self.work.merge(task.work);
        self.would_queue += u64::from(task.queue_wait > 0);
        self.longest_queue_wait = self.longest_queue_wait.max(task.queue_wait);
        let Some(live) = task.live else { return };
        if let Some(field) = live.field {
            self.with_field += 1;
            self.live_over_field += u64::from(live.estimate > field);
            self.work_over_field += u64::from(task.cycles > field);
        }
        self.live_rsp_bound += u64::from(live.estimate < live.floor);
        self.work_rsp_bound += u64::from(task.rsp_bound());
        self.live_charge = self.live_charge.saturating_add(live.charge);
        self.step1_charge = self
            .step1_charge
            .saturating_add(task.step1_charge().expect("a deadline was just matched"));
        let Some(join) = join else {
            self.unjoined += 1;
            return;
        };
        self.joins += 1;
        self.joins_before_deadline +=
            u64::from(join.cause != crate::RenderBatchJoinCause::RdpDeadline);
        self.host_wait = self.host_wait.saturating_add(join.host_wait);
        self.longest_host_wait = self.longest_host_wait.max(join.host_wait);
    }

    fn summary(&self, session: u32) -> String {
        let mut text = String::new();
        let mut line = |name: &str, value: &dyn std::fmt::Display| {
            writeln!(text, "# session={session} {name}={value}").expect("writing to a String");
        };
        for source in Source::ALL {
            line(
                &format!("tasks_{}", source.label()),
                &self.tasks[source as usize],
            );
        }
        line("tasks_with_field", &self.with_field);
        line("live_estimate_over_field", &self.live_over_field);
        line("work_over_field", &self.work_over_field);
        line("live_rsp_bound", &self.live_rsp_bound);
        line("work_rsp_bound", &self.work_rsp_bound);
        line("would_queue", &self.would_queue);
        line("longest_queue_wait", &self.longest_queue_wait);
        line("live_charge", &self.live_charge);
        line("step1_charge", &self.step1_charge);
        line("joins", &self.joins);
        line("joins_before_deadline", &self.joins_before_deadline);
        line("unjoined", &self.unjoined);
        line("host_wait_ns", &self.host_wait.as_nanos());
        line("longest_host_wait_ns", &self.longest_host_wait.as_nanos());
        let terms = RdpWorkModel::PROPOSED.terms(&self.work);
        let whole = terms.half_clocks();
        for (name, half_clocks) in terms.named() {
            line(&format!("half_clocks_{name}"), &half_clocks);
            let percent = 100.0 * half_clocks as f64 / whole.max(1) as f64;
            line(&format!("percent_{name}"), &format_args!("{percent:.2}"));
        }
        line("unsized_commands", &self.work.unsized_commands);
        text
    }
}

/// Column names, in the order [`row`] writes them.
const COLUMNS: &str = "session\ttask\tsource\thanded_off_at\tfield\tlive_estimate\tfloor\t\
live_charge\twork\tstep1_charge\tqueue_wait\tjoin\thost_wait_ns\tcommand_words\ttriangles\t\
rectangles\trows\tone_cycle_pixels\ttwo_cycle_pixels\tcopy_pixels\tcopy_clocks\tfill_pixels\t\
fill_clocks\tz_compare_pixels\tz_update_pixels\timage_read_pixels\tforce_blend_pixels\t\
atomic_primitives\tloads\tload_bytes\tload_transfer_clocks\tsyncs\tfull_syncs\tunsized_commands";

fn row(session: u32, ordinal: u64, task: &Task, join: Option<Join>) -> String {
    let optional =
        |value: Option<u64>| value.map_or_else(|| "-".to_owned(), |value| value.to_string());
    let live = task.live;
    let work = task.work;
    let mut text = format!(
        "{session}\t{ordinal}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        task.source.label(),
        task.handed_off_at,
        optional(live.and_then(|live| live.field)),
        optional(live.map(|live| live.estimate)),
        optional(live.map(|live| live.floor)),
        optional(live.map(|live| live.charge)),
        task.cycles,
        optional(task.step1_charge()),
        task.queue_wait,
        join.map_or_else(|| "-".to_owned(), |join| format!("{:?}", join.cause)),
        join.map_or_else(
            || "-".to_owned(),
            |join| join.host_wait.as_nanos().to_string()
        ),
    );
    for count in [
        work.command_words,
        work.triangles,
        work.rectangles,
        work.rows,
        work.one_cycle_pixels,
        work.two_cycle_pixels,
        work.copy_pixels,
        work.copy_clocks,
        work.fill_pixels,
        work.fill_clocks,
        work.z_compare_pixels,
        work.z_update_pixels,
        work.image_read_pixels,
        work.force_blend_pixels,
        work.atomic_primitives,
        work.loads,
        work.load_bytes,
        work.load_transfer_clocks,
        work.syncs,
        work.full_syncs,
        work.unsized_commands,
    ] {
        write!(text, "\t{count}").expect("writing to a String");
    }
    text.push('\n');
    text
}

enum Sink {
    /// The one file every session of this process writes to.
    File(&'static Mutex<File>),
    #[cfg(test)]
    Memory(std::rc::Rc<RefCell<String>>),
}

impl Sink {
    fn write(&self, text: &str) {
        match self {
            Self::File(file) => file
                .lock()
                .expect("FN64_RDP_COST_SHADOW file lock poisoned")
                .write_all(text.as_bytes())
                .unwrap_or_else(|error| panic!("writing FN64_RDP_COST_SHADOW: {error}")),
            #[cfg(test)]
            Self::Memory(kept) => kept.borrow_mut().push_str(text),
        }
    }
}

/// The file FN64_RDP_COST_SHADOW names, or `None` when it is unset.
fn requested_file() -> Option<&'static Mutex<File>> {
    static FILE: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    FILE.get_or_init(|| {
        let path = crate::diag_env::diag_env("FN64_RDP_COST_SHADOW")?;
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(&path)
            .unwrap_or_else(|error| panic!("FN64_RDP_COST_SHADOW needs a new file: {error}"));
        writeln!(file, "{COLUMNS}")
            .unwrap_or_else(|error| panic!("writing FN64_RDP_COST_SHADOW: {error}"));
        Some(Mutex::new(file))
    })
    .as_ref()
}

struct Shadow {
    sink: Sink,
    /// Numbered once the session has a row to write.
    session: Option<u32>,
    walker: RdpWorkWalker,
    /// When the RDP would be free if every task ran for its whole `work`.
    free_at: u64,
    /// The batch on the render worker. Dispatch allows one at a time.
    on_worker: Option<Task>,
    written: u64,
    totals: Totals,
}

impl Shadow {
    fn new(sink: Sink) -> Self {
        Self {
            sink,
            session: None,
            walker: RdpWorkWalker::default(),
            free_at: 0,
            on_worker: None,
            written: 0,
            totals: Totals::default(),
        }
    }

    fn price(
        &mut self,
        source: Source,
        work: RdpWork,
        now: u64,
        live: Option<LiveDeadline>,
    ) -> Task {
        let cycles = RdpWorkModel::PROPOSED.terms(&work).cpu_cycles().get();
        let queue_wait = self.free_at.saturating_sub(now);
        let drawn_at = now.saturating_add(queue_wait).saturating_add(cycles);
        let after_rsp = live.map_or(0, |live| now.saturating_add(live.floor));
        self.free_at = drawn_at.max(after_rsp);
        Task {
            source,
            handed_off_at: now,
            live,
            work,
            cycles,
            queue_wait,
        }
    }

    fn write_task(&mut self, task: &Task, join: Option<Join>) {
        static SESSIONS: AtomicU32 = AtomicU32::new(0);
        let session = *self
            .session
            .get_or_insert_with(|| SESSIONS.fetch_add(1, Relaxed));
        self.totals.add(task, join);
        self.sink.write(&row(session, self.written, task, join));
        self.written += 1;
    }

    fn end_session(&mut self) {
        if let Some(task) = self.on_worker.take() {
            self.write_task(&task, None);
        }
        if let Some(session) = self.session.take() {
            self.sink.write(&self.totals.summary(session));
        }
        self.walker = RdpWorkWalker::default();
        self.free_at = 0;
        self.written = 0;
        self.totals = Totals::default();
    }
}

enum Arming {
    /// The environment has not been read on this thread yet.
    Unread,
    Off,
    On(Box<Shadow>),
}

thread_local! {
    static SHADOW: RefCell<Arming> = const { RefCell::new(Arming::Unread) };
}

/// Run `body` on this thread's shadow, or return `None` when it is off.
fn with_shadow<R>(body: impl FnOnce(&mut Shadow) -> R) -> Option<R> {
    SHADOW.with_borrow_mut(|arming| {
        if matches!(arming, Arming::Unread) {
            *arming = requested_file().map_or(Arming::Off, |file| {
                Arming::On(Box::new(Shadow::new(Sink::File(file))))
            });
        }
        match arming {
            Arming::On(shadow) => Some(body(shadow)),
            Arming::Off | Arming::Unread => None,
        }
    })
}

pub(crate) fn armed() -> bool {
    with_shadow(|_| ()).is_some()
}

/// The work of one RDP task while its commands are being dispatched.
pub(crate) struct TaskWork(RdpWork);

impl TaskWork {
    /// `None` when the shadow is off, so callers copy no commands for it.
    pub(crate) fn begin() -> Option<Self> {
        armed().then(|| Self(RdpWork::default()))
    }

    /// Count the next commands the RDP gets. They must be whole: a cut command
    /// is parked before dispatch and arrives here once, with its last bytes.
    pub(crate) fn count(&mut self, words: &[u32]) {
        let scan = with_shadow(|shadow| shadow.walker.walk(words))
            .expect("the RDP cost shadow cannot turn off inside a task")
            .unwrap_or_else(|error| panic!("RDP cost shadow: {error}"));
        match scan {
            RawRdpScan::Complete(work) => self.0 = self.0.merge(work),
            RawRdpScan::Incomplete { command_start, .. } => panic!(
                "RDP cost shadow: a dispatched stream ends inside the command at byte {command_start:#x}"
            ),
        }
    }

    /// The render worker has this task until [`joined`].
    pub(crate) fn hand_off(self, now: u64, live: LiveDeadline) {
        with_shadow(|shadow| {
            let task = shadow.price(Source::Rsp, self.0, now, Some(live));
            let earlier = shadow.on_worker.replace(task);
            assert!(
                earlier.is_none(),
                "RDP cost shadow: two batches on the worker"
            );
        });
    }

    /// This task was drawn during its own dispatch and has no deadline.
    pub(crate) fn finish(self, source: Source, now: u64) {
        // A run latched under FREEZE reaches the RDP later, from the CPU.
        if self.0.command_words == 0 {
            return;
        }
        with_shadow(|shadow| {
            let task = shadow.price(source, self.0, now, None);
            shadow.write_task(&task, None);
        });
    }
}

/// The emulation thread has the worker's batch back after `host_wait`.
pub(crate) fn joined(cause: crate::RenderBatchJoinCause, host_wait: Duration) {
    with_shadow(|shadow| {
        let task = shadow
            .on_worker
            .take()
            .expect("RDP cost shadow: a join without a batch on the worker");
        shadow.write_task(&task, Some(Join { cause, host_wait }));
    });
}

/// A loaded save state replaced the RDP's drawing state and the clock. Draws
/// before the game sets its modes again are reported as unsized.
#[cfg(feature = "recomp-rs")]
pub(crate) fn save_state_loaded() {
    with_shadow(|shadow| {
        shadow.walker = RdpWorkWalker::default();
        shadow.free_at = 0;
    });
}

/// Write the summary and forget this session.
pub(crate) fn end_session() {
    SHADOW.with_borrow_mut(|arming| {
        if let Arming::On(shadow) = arming {
            shadow.end_session();
        }
    });
}

/// Arm this thread's shadow in memory and return what it writes.
#[cfg(test)]
pub(crate) fn arm_in_memory() -> std::rc::Rc<RefCell<String>> {
    let kept = std::rc::Rc::new(RefCell::new(String::new()));
    let sink = Sink::Memory(std::rc::Rc::clone(&kept));
    SHADOW.set(Arming::On(Box::new(Shadow::new(sink))));
    kept
}

#[cfg(test)]
pub(crate) mod tests;
