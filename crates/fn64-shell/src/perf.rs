//! Desktop missed-field recorder. See docs/PERF-RECORDER.md.

mod progress;

use crate::netplay::ExecutionLane;
use crate::pump_census::PumpSample;
use serde::Serialize;
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, Instant};

const SECOND: u64 = 1_000_000_000;
const CONTEXT: u64 = 2 * SECOND;
const HISTORY: usize = 512;
const RETAINED: usize = 2048;

static WINDOW_REPLACEMENTS: AtomicU64 = AtomicU64::new(0);

pub fn note_window_replacement() {
    WINDOW_REPLACEMENTS.fetch_add(1, Ordering::Relaxed);
}

static BUILD_RUNNING: AtomicBool = AtomicBool::new(false);
static THERMAL: AtomicU8 = AtomicU8::new(0);

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn set_build_running(running: bool) {
    BUILD_RUNNING.store(running, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "snake_case")]
enum Thermal {
    #[default]
    Unknown,
    Nominal,
    Fair,
    Serious,
    Critical,
}

impl Thermal {
    fn read() -> Self {
        match THERMAL.load(Ordering::Relaxed) {
            1 => Self::Nominal,
            2 => Self::Fair,
            3 => Self::Serious,
            4 => Self::Critical,
            _ => Self::Unknown,
        }
    }
}

#[cfg(target_os = "macos")]
pub fn refresh_thermal() {
    use objc2::{class, msg_send, runtime::AnyObject};
    // SAFETY: Foundation's processInfo singleton is alive throughout this call.
    // NSProcessInfoThermalState is an NSInteger on supported macOS targets.
    let state: isize = unsafe {
        let info: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
        msg_send![info, thermalState]
    };
    THERMAL.store(
        if (0..=3).contains(&state) {
            state as u8 + 1
        } else {
            0
        },
        Ordering::Relaxed,
    );
}

#[cfg(target_os = "macos")]
fn model() -> Option<String> {
    let mut buf = [0u8; 128];
    let mut len = buf.len();
    // SAFETY: read-only sysctl with a writable buffer of the supplied length.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.model".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let name = std::ffi::CStr::from_bytes_with_nul(buf.get(..len)?)
        .ok()?
        .to_str()
        .ok()?;
    name.bytes()
        .all(|c| c.is_ascii_alphanumeric() || c == b',')
        .then(|| name.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn model() -> Option<String> {
    None
}

fn ns(t: Duration) -> u64 {
    t.as_nanos().try_into().unwrap_or(u64::MAX)
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "snake_case")]
enum Engine {
    Native,
    #[default]
    Dynamic,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialOrd, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(usize)]
enum Cause {
    OffCpu,
    DrawingWait,
    Sound,
    FirstVisit,
    Guest,
    Other,
    Unknown,
}

const CAUSES: [Cause; 7] = [
    Cause::OffCpu,
    Cause::DrawingWait,
    Cause::Sound,
    Cause::FirstVisit,
    Cause::Guest,
    Cause::Other,
    Cause::Unknown,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum GapCause {
    Underrun,
    Contention,
    Mixed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StartCause {
    BetweenPumps,
}

#[derive(Clone, Copy, Default, Debug, Serialize)]
struct Row {
    segment: u64,
    deadline_ns: Option<u64>,
    deadline_cycle: Option<u64>,
    next_start_cause: Option<StartCause>,
    guest_cycle: Option<u64>,
    gap_cause: Option<GapCause>,
    dropped_slots: Option<u64>,
    correction_ppm: Option<u32>,
    inserted_ns: Option<u64>,
    removed_ns: Option<u64>,
    mailbox_replacements: u64,
    window_replacements: u64,
    pump: u64,
    end_ns: u64,
    engine: Engine,
    wall_ns: u64,
    budget_ns: u64,
    target_field_hz: Option<f64>,
    cpu_ns: Option<u64>,
    guest_ns: u64,
    sound_ns: u64,
    drawing_wait_ns: u64,
    executor_join_ns: u64,
    deadline_join_ns: u64,
    rsp: crate::pump_census::Segments,
    next_start_debt_ns: Option<u64>,
    next_start_gap_ns: Option<u64>,
    carried_lag_ns: Option<u64>,
    wait: Option<crate::emulation_session::TimedWait>,
    picture_age_ns: Option<u64>,
    other_ns: u64,
    worker_busy_ns: u64,
    new_blocks: u64,
    translation_ns: u64,
    native_image_ns: u64,
    rsp_image_ns: u64,
    pipelines: u64,
    pipeline_ns: u64,
    queued_frames: Option<u32>,
    gap_slots: Option<u64>,
    contention_slots: Option<u64>,
    present_interval_ns: Option<u64>,
    thermal: Thermal,
    build_running: bool,
    late_cause: Option<Cause>,
}

impl Row {
    fn progress_at(&self) -> u64 {
        self.end_ns.max(self.deadline_ns.unwrap_or_default())
    }

    fn excess(&self) -> u64 {
        self.wall_ns.saturating_sub(self.budget_ns)
    }

    fn classify(&self) -> Option<Cause> {
        if self.wall_ns <= self.budget_ns {
            return None;
        }
        let dominates = |span: u64| span > self.wall_ns / 2;
        let code = self.translation_ns.saturating_add(self.native_image_ns);
        let first = code.saturating_add(self.pipeline_ns);
        let off_cpu = self.cpu_ns.map(|cpu| self.wall_ns.saturating_sub(cpu));
        // Joins and pipeline compilation may block. Only the unexplained remainder
        // is independent evidence that the thread was not running.
        Some(
            if self.guest_ns + self.sound_ns + self.drawing_wait_ns > self.wall_ns {
                Cause::Unknown
            } else if dominates(self.drawing_wait_ns) {
                Cause::DrawingWait
            } else if off_cpu.is_none() {
                Cause::Unknown
            } else if off_cpu.is_some_and(|off| {
                dominates(
                    off.saturating_sub(self.drawing_wait_ns)
                        .saturating_sub(self.pipeline_ns),
                )
            }) {
                Cause::OffCpu
            } else if dominates(first) {
                Cause::FirstVisit
            } else if dominates(self.sound_ns) {
                Cause::Sound
            } else if dominates(
                self.guest_ns
                    .saturating_sub(code.saturating_sub(self.rsp_image_ns)),
            ) {
                Cause::Guest
            } else if dominates(self.other_ns.saturating_sub(self.pipeline_ns)) {
                Cause::Other
            } else {
                Cause::Unknown
            },
        )
    }
}

#[derive(Default, Clone, Copy, Serialize)]
struct Second {
    start_ns: u64,
    end_ns: u64,
    pumps: u64,
    late: u64,
    excess_ns: u64,
    gap_slots: Option<u64>,
}

#[derive(Clone, Copy)]
pub struct Snapshot {
    at: Instant,
    cpu: Option<Duration>,
    totals: fn64_abi::PumpTotals,
    pipeline_ns: u64,
    pipelines: u64,
    build_running: bool,
}

impl Snapshot {
    pub fn at(at: Instant) -> Self {
        let cpu = fn64_abi::thread_cpu_time();
        let (pipelines, pipeline_ns) = fn64_render_wgpu::pipeline_totals();
        Self {
            at,
            cpu,
            totals: fn64_abi::pump_totals(),
            pipelines,
            pipeline_ns,
            build_running: BUILD_RUNNING.load(Ordering::Relaxed),
        }
    }
}

pub struct Recorder {
    probe: Option<crate::cli::PerfProbe>,
    epoch: Instant,
    lane: ExecutionLane,
    engine: Engine,
    recent: VecDeque<Row>,
    incidents: VecDeque<Row>,
    slowest_second_rows: VecDeque<Row>,
    between_pumps: u64,
    between_pumps_ns: u64,
    retain_until: Option<u64>,
    overwritten: u64,
    pumps: u64,
    late: [u64; CAUSES.len()],
    progress: progress::Progress,
    pub mailbox_replacements: u64,
    last_mailbox: u64,
    window_origin: u64,
    last_window: u64,
    submissions: u64,
    max_picture_age_ns: Option<u64>,
    audio_observed: bool,
    dropped_slots: u64,
    inserted_ns: u64,
    removed_ns: u64,
    last_audio: fn64_audio::AudioStreamHealth,
    gap_pumps: u64,
    gap_slots: u64,
    last_worker: u64,
    last_pipelines: u64,
    last_present: Option<Instant>,
    interval: Option<u64>,
    picture_age: Option<u64>,
    completed_at: Option<Instant>,
    wait: Option<crate::emulation_session::TimedWait>,
    worst: Second,
    slowest: Option<Row>,
}

impl Recorder {
    pub fn new(lane: ExecutionLane, probe: Option<crate::cli::PerfProbe>) -> Self {
        fn64_abi::record_pump_stages(probe.is_none());
        Self {
            probe,
            epoch: Instant::now(),
            lane,
            engine: match lane {
                ExecutionLane::Dynamic => Engine::Dynamic,
                _ => Engine::Native,
            },
            recent: VecDeque::with_capacity(HISTORY),
            incidents: VecDeque::with_capacity(RETAINED),
            slowest_second_rows: VecDeque::with_capacity(HISTORY),
            between_pumps: 0,
            between_pumps_ns: 0,
            retain_until: None,
            overwritten: 0,
            pumps: 0,
            late: [0; CAUSES.len()],
            progress: progress::Progress::new(),
            mailbox_replacements: 0,
            last_mailbox: 0,
            window_origin: WINDOW_REPLACEMENTS.load(Ordering::Relaxed),
            last_window: 0,
            submissions: 0,
            max_picture_age_ns: None,
            audio_observed: false,
            last_audio: Default::default(),
            dropped_slots: 0,
            inserted_ns: 0,
            removed_ns: 0,
            gap_pumps: 0,
            gap_slots: 0,
            last_worker: fn64_abi::pump_totals().worker_ns,
            last_pipelines: fn64_render_wgpu::pipeline_totals().0,
            last_present: None,
            interval: None,
            picture_age: None,
            completed_at: None,
            wait: None,
            worst: Second::default(),
            slowest: None,
        }
    }

    pub fn timed_wait(&mut self, wait: crate::emulation_session::TimedWait) {
        self.wait = Some(wait);
    }

    pub fn begin(&mut self, started: Instant, deadline: Instant) -> Option<Snapshot> {
        if let Some(mode) = self.probe {
            if mode == crate::cli::PerfProbe::ClockOnly {
                let _ = std::hint::black_box(fn64_abi::thread_cpu_time());
            }
            return None;
        }
        self.next_start(started, deadline);
        Some(Snapshot::at(started))
    }

    #[cfg(all(test, fn64_runtime_rom))]
    pub fn load_count(&self) -> u64 {
        self.progress.loads
    }

    #[cfg(any(not(fn64_game_linked), test))]
    pub fn loaded(&mut self) {
        self.progress.loaded();
        self.wait = None;
    }

    fn next_start(&mut self, started: Instant, deadline: Instant) {
        let Some(previous) = self.recent.back() else {
            return;
        };
        if previous.next_start_debt_ns.is_some() || previous.segment != self.progress.loads {
            return;
        }
        let previous_end = previous.end_ns;
        let debt = ns(started.saturating_duration_since(deadline));
        // Work past the deadline is debt, but only time after both the
        // deadline and the previous finish can be lost between pumps.
        let gap = ns(started.saturating_duration_since(
            deadline.max(self.epoch + Duration::from_nanos(previous_end)),
        ));
        self.between_pumps_ns += gap;
        let late = gap > previous.budget_ns;
        for row in [
            self.recent.back_mut(),
            self.incidents.back_mut(),
            self.slowest_second_rows.back_mut(),
            self.slowest.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            if row.pump == self.pumps && row.next_start_debt_ns.is_none() {
                row.next_start_debt_ns = Some(debt);
                row.next_start_gap_ns = Some(gap);
                row.carried_lag_ns = Some(debt - gap);
                row.next_start_cause = late.then_some(StartCause::BetweenPumps);
            }
        }
        if late {
            self.between_pumps += 1;
            self.incident(
                previous_end,
                ns(started.saturating_duration_since(self.epoch)),
            );
        }
    }

    pub fn completed_at(&self) -> Option<Instant> {
        self.completed_at
    }

    pub fn submitted(&mut self, at: Instant, picture: Option<Instant>) {
        self.picture_age = picture.map(|p| ns(at.saturating_duration_since(p)));
        self.submissions += 1;
        self.max_picture_age_ns = self.max_picture_age_ns.max(self.picture_age);
        if let Some(previous) = self.last_present.replace(at) {
            self.interval = Some(ns(at.saturating_duration_since(previous)));
        }
    }

    pub fn complete(
        &mut self,
        start: Option<Snapshot>,
        wall: Duration,
        budget: Duration,
        deadline: Option<(Instant, fn64_runtime::EmulatedInstant)>,
    ) {
        let Some(start) = start else {
            if self.probe == Some(crate::cli::PerfProbe::ClockOnly) {
                let _ = std::hint::black_box(fn64_abi::thread_cpu_time());
            }
            return;
        };
        self.finish(start, Snapshot::at(start.at + wall), budget, deadline);
    }

    fn finish(
        &mut self,
        start: Snapshot,
        finish: Snapshot,
        budget: Duration,
        deadline: Option<(Instant, fn64_runtime::EmulatedInstant)>,
    ) {
        let wall = finish.at.duration_since(start.at);
        let cpu_ns = finish
            .cpu
            .zip(start.cpu)
            .and_then(|(end, begin)| end.checked_sub(begin))
            .map(ns);
        let totals = finish.totals;
        let (sample, rsp) = PumpSample::for_recorder(start.totals, totals, ns(wall));
        let guest_ns = sample
            .executor_ns
            .saturating_sub(totals.nested_ns.saturating_sub(start.totals.nested_ns));
        let drawing_wait_ns = sample.render_join_wait_ns + sample.render_join_wait_rdp_deadline_ns;
        let pipelines = finish.pipelines;
        let observed = fn64_abi::audio_stream_health();
        let health = observed.unwrap_or_default();
        let window = WINDOW_REPLACEMENTS.load(Ordering::Relaxed) - self.window_origin;
        let delta = |now: u64, last: u64| now.checked_sub(last).unwrap_or(now);
        let slots = health.underrun_sample_slots.get();
        let contention = health.contention_sample_slots.get();
        let end = finish.at;
        self.completed_at = Some(end);
        let row = Row {
            end_ns: ns(end.duration_since(self.epoch)),
            deadline_ns: deadline.map(|(at, _)| ns(at.saturating_duration_since(self.epoch))),
            deadline_cycle: deadline.map(|(_, edge)| edge.get()),
            guest_cycle: Some(fn64_abi::emulated_now().get()),
            correction_ppm: health.last_correction_ppm,
            inserted_ns: observed.map(|_| delta(health.inserted_ns, self.last_audio.inserted_ns)),
            removed_ns: observed.map(|_| delta(health.removed_ns, self.last_audio.removed_ns)),
            dropped_slots: observed.map(|h| {
                delta(
                    h.dropped_sample_slots.get(),
                    self.last_audio.dropped_sample_slots.get(),
                )
            }),
            mailbox_replacements: self.mailbox_replacements - self.last_mailbox,
            window_replacements: window - self.last_window,
            rsp,
            executor_join_ns: sample.render_join_wait_ns,
            deadline_join_ns: sample.render_join_wait_rdp_deadline_ns,
            wait: self.wait.take(),
            picture_age_ns: self.picture_age.take(),
            engine: self.engine,
            budget_ns: ns(budget),
            wall_ns: sample.wall_ns,
            cpu_ns,
            guest_ns,
            sound_ns: sample.audio_lle_ns,
            drawing_wait_ns,
            other_ns: sample
                .wall_ns
                .saturating_sub(guest_ns + drawing_wait_ns + sample.audio_lle_ns),
            worker_busy_ns: totals.worker_ns.saturating_sub(self.last_worker),
            new_blocks: totals.new_blocks.saturating_sub(start.totals.new_blocks),
            rsp_image_ns: totals
                .rsp_image_ns
                .saturating_sub(start.totals.rsp_image_ns),
            native_image_ns: totals
                .native_image_ns
                .saturating_sub(start.totals.native_image_ns),
            translation_ns: totals
                .translation_ns
                .saturating_sub(start.totals.translation_ns),
            pipelines: pipelines.saturating_sub(self.last_pipelines),
            pipeline_ns: finish.pipeline_ns.saturating_sub(start.pipeline_ns),
            queued_frames: fn64_abi::audio_frames_remaining(),
            gap_slots: observed.map(|_| delta(slots, self.last_audio.underrun_sample_slots.get())),
            contention_slots: observed
                .map(|_| delta(contention, self.last_audio.contention_sample_slots.get())),
            present_interval_ns: self.interval.take(),
            thermal: Thermal::read(),
            build_running: start.build_running || finish.build_running,
            ..Row::default()
        };
        self.last_mailbox = self.mailbox_replacements;
        self.last_window = window;
        if let Some(health) = observed {
            self.last_audio = health;
        }
        self.last_worker = totals.worker_ns;
        self.last_pipelines = pipelines;
        self.record(row);
    }

    fn retain(&mut self, row: Row) {
        if self.incidents.len() == RETAINED {
            self.incidents.pop_front();
            self.overwritten += 1;
        }
        self.incidents.push_back(row);
    }

    fn incident(&mut self, from: u64, through: u64) {
        if self.retain_until.is_none_or(|end| end <= from) {
            let last = self.incidents.back().map_or(0, |r| r.pump);
            for i in 0..self.recent.len() {
                let before = self.recent[i];
                if before.pump > last && before.end_ns + CONTEXT >= from {
                    self.retain(before);
                }
            }
        }
        self.retain_until = Some(self.retain_until.unwrap_or_default().max(through + CONTEXT));
    }

    fn record(&mut self, mut row: Row) {
        row.target_field_hz = (row.budget_ns != 0).then(|| SECOND as f64 / row.budget_ns as f64);
        row.segment = self.progress.loads;
        let old_slowest = self.progress.slowest_end();
        if let Some(cycle) = row.deadline_cycle.or(row.guest_cycle) {
            let gap = self.recent.back().map(|r| row.end_ns - r.end_ns);
            self.progress.complete(row.progress_at(), cycle, gap);
        }
        self.audio_observed |= row.gap_slots.is_some();
        self.dropped_slots += row.dropped_slots.unwrap_or_default();
        self.inserted_ns += row.inserted_ns.unwrap_or_default();
        self.removed_ns += row.removed_ns.unwrap_or_default();
        self.pumps += 1;
        row.pump = self.pumps;
        row.late_cause = row.classify();
        let gaps = row.gap_slots.unwrap_or_default();
        row.gap_cause = match (gaps, row.contention_slots.unwrap_or_default()) {
            (0, _) => None,
            (_, 0) => Some(GapCause::Underrun),
            (n, c) if n == c => Some(GapCause::Contention),
            (n, c) if n > c => Some(GapCause::Mixed),
            _ => Some(GapCause::Unknown),
        };
        if let Some(cause) = row.late_cause {
            self.late[cause as usize] += 1;
        }
        self.gap_pumps += u64::from(gaps > 0);
        self.gap_slots += gaps;
        if self.slowest.is_none_or(|s| s.wall_ns < row.wall_ns) {
            self.slowest = Some(row);
        }

        if row.late_cause.is_some()
            || gaps > 0
            || row.dropped_slots.is_some_and(|slots| slots > 0)
            || row.mailbox_replacements > 0
            || row.window_replacements > 0
        {
            self.incident(row.end_ns, row.end_ns);
        }
        if self.retain_until.is_some_and(|end| row.end_ns <= end) {
            self.retain(row);
        }
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back(row);
        if self.progress.slowest_end() != old_slowest {
            self.slowest_second_rows.clear();
            if let Some(end) = self.progress.slowest_end() {
                // Include the two samples bracketing the interpolated limits.
                for sample in self
                    .recent
                    .iter()
                    .rev()
                    .take_while(|r| r.segment == row.segment)
                {
                    self.slowest_second_rows.push_front(*sample);
                    if sample.progress_at() <= end - SECOND {
                        break;
                    }
                }
            }
        }

        let mut window = Second {
            start_ns: row.end_ns.saturating_sub(SECOND),
            end_ns: row.end_ns,
            ..Second::default()
        };
        for r in self
            .recent
            .iter()
            .rev()
            .take_while(|r| row.end_ns - r.end_ns < SECOND)
        {
            window.pumps += 1;
            window.late += u64::from(r.late_cause.is_some());
            window.excess_ns += r.excess();
            if let Some(slots) = r.gap_slots {
                *window.gap_slots.get_or_insert(0) += slots;
            }
        }
        if (window.excess_ns, window.gap_slots, window.pumps)
            > (self.worst.excess_ns, self.worst.gap_slots, self.worst.pumps)
        {
            self.worst = window;
        }
    }

    /// Explicit export only. Serialize a closed selection of fields, never
    /// the launch arguments, paths, identity or video configuration as a whole.
    pub fn save(
        &self,
        path: &Path,
        identity: &crate::game_identity::GameIdentity,
        renderer: &'static str,
        audio_enabled: bool,
        video: &crate::video_config::VideoConfig,
    ) -> io::Result<PathBuf> {
        let revision = option_env!("FN64_AOT_CACHE_REVISION")
            .filter(|s| valid_revision(s))
            .or_else(|| option_env!("FN64_BUILD_SHA").filter(|s| valid_revision(s)));
        let counts: std::collections::BTreeMap<_, _> = CAUSES
            .iter()
            .map(|&cause| (cause, self.late[cause as usize]))
            .collect();
        #[derive(Serialize)]
        struct Report<'a> {
            #[serde(flatten)]
            summary: serde_json::Value,
            incidents: &'a VecDeque<Row>,
            slowest_second_rows: &'a VecDeque<Row>,
            recent: &'a VecDeque<Row>,
        }
        let summary = serde_json::json!({
            "schema": "fn64.performance.v1",
            "game": &identity.id()[..12],
            "engine_revision": revision,
            "engine": self.engine,
            "execution_lane": self.lane.name(),
            "mac_model": model(),
            "settings": {
                "renderer": match renderer {
                    "wgpu" | "reference" | "reference-fallback" | "rt64" | "null" => Some(renderer),
                    _ => None,
                },
                "audio_enabled": audio_enabled,
                "render_scale": video.effective_scale_factor(),
                "msaa": video.effective_msaa(),
                "frame_rate": video.effective_frame_rate(),
                "vi_deblur": video.effective_vi_deblur(),
                "crt": video.effective_crt(),
                "remaster_lighting": video.effective_remaster_lighting(),
            },
            "pumps": self.pumps,
            "late_by_cause": counts,
            "progress": self.progress,
            "between_pumps": self.between_pumps,
            "between_pumps_ns": self.between_pumps_ns,
            "gap_pumps": self.audio_observed.then_some(self.gap_pumps),
            "gap_slots": self.audio_observed.then_some(self.gap_slots),
            "dropped_slots": self.audio_observed.then_some(self.dropped_slots),
            "inserted_ns": self.audio_observed.then_some(self.inserted_ns),
            "removed_ns": self.audio_observed.then_some(self.removed_ns),
            "playback_speed": "unknown",
            "submissions": self.submissions,
            "max_picture_age_ns": self.max_picture_age_ns,
            "mailbox_replacements": self.mailbox_replacements,
            "window_replacements": WINDOW_REPLACEMENTS.load(Ordering::Relaxed) - self.window_origin,
            "display_time": "unknown",
            "worst_second": (self.pumps > 0).then_some(self.worst),
            "slowest_pump": self.slowest,
            "overwritten_incident_rows": self.overwritten,
        });
        let report = Report {
            summary,
            incidents: &self.incidents,
            slowest_second_rows: &self.slowest_second_rows,
            recent: &self.recent,
        };
        let bytes = serde_json::to_vec(&report)?;
        let (saved, mut file) = new_report(path)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        Ok(saved)
    }
}

fn new_report(path: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    let mut candidate = path.to_owned();
    for index in 1u64.. {
        match std::fs::File::create_new(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let mut name = path.file_stem().ok_or(err)?.to_owned();
                name.push(format!("-{index}"));
                if let Some(extension) = path.extension() {
                    name.push(".");
                    name.push(extension);
                }
                candidate.set_file_name(name);
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

fn valid_revision(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests;
