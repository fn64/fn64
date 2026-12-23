//! Desktop missed-field recorder. See docs/PERF-RECORDER.md.

mod progress;

use crate::pump_census::PumpSample;
use serde::Serialize;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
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
pub enum Engine {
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

#[derive(Clone, Copy, Default, Debug, Serialize)]
struct Row {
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
    wait: Option<crate::emulation_session::TimedWait>,
    picture_age_ns: Option<u64>,
    other_ns: u64,
    worker_busy_ns: u64,
    new_blocks: u64,
    translation_ns: u64,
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
    fn excess(&self) -> u64 {
        self.wall_ns.saturating_sub(self.budget_ns)
    }

    fn classify(&self) -> Option<Cause> {
        if self.wall_ns <= self.budget_ns {
            return None;
        }
        let dominates = |span: u64| span > self.wall_ns / 2;
        let first = self.translation_ns.saturating_add(self.pipeline_ns);
        let off_cpu = self.cpu_ns.map(|cpu| self.wall_ns.saturating_sub(cpu));
        // A blocking join is also off CPU. Only the unexplained remainder
        // is independent evidence that the thread was not running.
        Some(
            if self.guest_ns + self.sound_ns + self.drawing_wait_ns > self.wall_ns {
                Cause::Unknown
            } else if off_cpu.is_some_and(|off| dominates(off.saturating_sub(self.drawing_wait_ns)))
            {
                Cause::OffCpu
            } else if dominates(self.drawing_wait_ns) {
                Cause::DrawingWait
            } else if dominates(self.sound_ns) {
                Cause::Sound
            } else if dominates(first) {
                Cause::FirstVisit
            } else if dominates(self.guest_ns.saturating_sub(self.translation_ns)) {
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
pub struct Start {
    cpu: Option<Duration>,
    totals: fn64_abi::PumpTotals,
    pipeline_ns: u64,
    build_running: bool,
}

impl Start {
    pub fn now() -> Self {
        Self {
            cpu: fn64_abi::thread_cpu_time(),
            totals: fn64_abi::pump_totals(),
            pipeline_ns: fn64_render_wgpu::pipeline_totals().1,
            build_running: BUILD_RUNNING.load(Ordering::Relaxed),
        }
    }
}

pub struct Recorder {
    probe: Option<crate::cli::PerfProbe>,
    epoch: Instant,
    engine: Engine,
    recent: VecDeque<Row>,
    incidents: VecDeque<Row>,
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
    pub fn new(engine: Engine, probe: Option<crate::cli::PerfProbe>) -> Self {
        fn64_abi::record_pump_stages(probe.is_none());
        Self {
            probe,
            epoch: Instant::now(),
            engine,
            recent: VecDeque::with_capacity(HISTORY),
            incidents: VecDeque::with_capacity(RETAINED),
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

    pub fn begin(&mut self, started: Instant, deadline: Instant) -> Option<Start> {
        if let Some(mode) = self.probe {
            if mode == crate::cli::PerfProbe::ClockOnly {
                let _ = std::hint::black_box(fn64_abi::thread_cpu_time());
            }
            return None;
        }
        self.next_start(started, deadline);
        Some(Start::now())
    }

    fn next_start(&mut self, started: Instant, deadline: Instant) {
        let debt = Some(ns(started.saturating_duration_since(deadline)));
        for row in [
            self.recent.back_mut(),
            self.incidents.back_mut(),
            self.slowest.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            if row.pump == self.pumps && row.next_start_debt_ns.is_none() {
                row.next_start_debt_ns = debt;
            }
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

    pub fn finish(&mut self, start: Option<Start>, wall: Duration, budget: Duration) {
        let Some(start) = start else {
            if self.probe == Some(crate::cli::PerfProbe::ClockOnly) {
                let _ = std::hint::black_box(fn64_abi::thread_cpu_time());
            }
            return;
        };
        let cpu_ns = fn64_abi::thread_cpu_time()
            .zip(start.cpu)
            .and_then(|(end, begin)| end.checked_sub(begin))
            .map(ns);
        let totals = fn64_abi::pump_totals();
        let (sample, rsp) = PumpSample::for_recorder(start.totals, totals, ns(wall));
        let guest_ns = sample
            .executor_ns
            .saturating_sub(totals.nested_ns.saturating_sub(start.totals.nested_ns));
        let drawing_wait_ns = sample.render_join_wait_ns + sample.render_join_wait_rdp_deadline_ns;
        let (pipelines, pipeline_ns) = fn64_render_wgpu::pipeline_totals();
        let observed = fn64_abi::audio_stream_health();
        let health = observed.unwrap_or_default();
        let window = WINDOW_REPLACEMENTS.load(Ordering::Relaxed) - self.window_origin;
        let delta = |now: u64, last: u64| now.checked_sub(last).unwrap_or(now);
        let slots = health.underrun_sample_slots.get();
        let contention = health.contention_sample_slots.get();
        let end = Instant::now();
        self.completed_at = Some(end);
        let row = Row {
            end_ns: ns(end.duration_since(self.epoch)),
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
            translation_ns: totals
                .translation_ns
                .saturating_sub(start.totals.translation_ns),
            pipelines: pipelines.saturating_sub(self.last_pipelines),
            pipeline_ns: pipeline_ns.saturating_sub(start.pipeline_ns),
            queued_frames: fn64_abi::audio_frames_remaining(),
            gap_slots: observed.map(|_| delta(slots, self.last_audio.underrun_sample_slots.get())),
            contention_slots: observed
                .map(|_| delta(contention, self.last_audio.contention_sample_slots.get())),
            present_interval_ns: self.interval.take(),
            thermal: Thermal::read(),
            build_running: start.build_running || BUILD_RUNNING.load(Ordering::Relaxed),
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

    fn record(&mut self, mut row: Row) {
        row.target_field_hz = (row.budget_ns != 0).then(|| SECOND as f64 / row.budget_ns as f64);
        if let Some(cycle) = row.guest_cycle {
            self.progress.complete(row.end_ns, cycle);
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
            if self.retain_until.is_none_or(|end| end < row.end_ns) {
                let last = self.incidents.back().map_or(0, |r| r.pump);
                for i in 0..self.recent.len() {
                    let before = self.recent[i];
                    if before.pump > last && before.end_ns + CONTEXT >= row.end_ns {
                        self.retain(before);
                    }
                }
            }
            self.retain_until = Some(row.end_ns + CONTEXT);
        }
        if self.retain_until.is_some_and(|end| row.end_ns <= end) {
            self.retain(row);
        }
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back(row);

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
    ) -> io::Result<()> {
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
            recent: &'a VecDeque<Row>,
        }
        let summary = serde_json::json!({
            "schema": "fn64.performance.v1",
            "game": &identity.id()[..12],
            "engine_revision": revision,
            "engine": self.engine,
            "mac_model": model(),
            "settings": {
                "renderer": match renderer {
                    "wgpu" | "reference" | "reference-fallback" | "rt64" | "null" => Some(renderer),
                    _ => None,
                },
                "audio_enabled": audio_enabled,
                "render_scale": video.game_resolution().factor(),
                "msaa": video.effective_msaa(),
                "frame_rate": video.effective_frame_rate(),
                "vi_deblur": video.effective_vi_deblur(),
                "crt": video.effective_crt(),
            },
            "pumps": self.pumps,
            "late_by_cause": counts,
            "progress": self.progress,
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
            recent: &self.recent,
        };
        let mut output = std::io::BufWriter::new(std::fs::File::create_new(path)?);
        serde_json::to_writer(&mut output, &report)?;
        std::io::Write::flush(&mut output)
    }
}

fn valid_revision(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests;
