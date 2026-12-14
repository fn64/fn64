//! Per-emulated-second event-rate census for timing-fidelity checks.
//!
//! Existing gates ask whether a ROM boots and draws; none compares event
//! *rates* with hardware, so a path that is deterministic but runs at the
//! wrong cadence (#326: pad state refreshed ~1 Hz) passes every one of them.
//! This census buckets the events `docs/timing-invariants.toml` constrains
//! by emulated second of 93.75 MHz master cycles (`docs/DESIGN.md` "Clock
//! and event authority"), never by VI field, so a wrong VI rate cannot hide
//! itself. `fn64_runtime::timing_census` maps runtime types onto it.
//!
//! Each recording call takes the state lock once and does constant work, so
//! hook sites never nest calls.

use std::fmt::Write as _;
use std::sync::{Mutex, TryLockError};

pub const MASTER_CYCLES_PER_SECOND: u64 = 93_750_000;
/// Emulated seconds the census keeps. Later events are counted only in
/// `beyond_horizon`, so a deadline near `u64::MAX` cannot allocate rows.
pub const MAX_SECONDS: usize = 4 * 3600;
pub const SCHEMA: &str = "fn64.timing-census.v1";

macro_rules! timing_events {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        /// One counted occurrence. A report's column order is this order.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(usize)]
        pub enum TimingEvent { $($variant),+ }

        pub const TIMING_EVENT_NAMES: &[&str] = &[$($name),+];
    };
}

timing_events! {
    ViInterrupt => "vi_interrupt",
    MiRaisedSp => "mi_raised_sp",
    MiRaisedSi => "mi_raised_si",
    MiRaisedAi => "mi_raised_ai",
    MiRaisedVi => "mi_raised_vi",
    MiRaisedPi => "mi_raised_pi",
    MiRaisedDp => "mi_raised_dp",
    NotifyPiDma => "notify_pi_dma",
    NotifyAiDmaStarted => "notify_ai_dma_started",
    NotifyAiDmaComplete => "notify_ai_dma_complete",
    NotifySiDma => "notify_si_dma",
    NotifyPifControl => "notify_pif_control",
    NotifyViRetrace => "notify_vi_retrace",
    NotifyRcpTask => "notify_rcp_task",
    PiDmaStarted => "pi_dma_started",
    PiBusyCleared => "pi_busy_cleared",
    AiDmaStarted => "ai_dma_started",
    AiDmaComplete => "ai_dma_complete",
    AiFifoDrained => "ai_fifo_drained",
    SiDmaDramToPif => "si_dma_dram_to_pif",
    SiDmaPifToDram => "si_dma_pif_to_dram",
    SiDmaControllerHle => "si_dma_controller_hle",
    SiBusyCleared => "si_busy_cleared",
    PifWalk => "pif_walk",
    PifWalkControllerReads => "pif_walk_controller_reads",
    SiReadFresh => "si_read_fresh",
    SiReadStale => "si_read_stale",
    SpTaskAdmitted => "sp_task_admitted",
    RcpTaskStarted => "rcp_task_started",
    RcpTaskCompleteSp => "rcp_task_complete_sp",
    RcpTaskCompleteDp => "rcp_task_complete_dp",
    DpBeforeSp => "dp_before_sp",
    DpUnattributed => "dp_unattributed",
    Cp0CompareMatch => "cp0_compare_match",
    GuestInterruptRcp => "guest_interrupt_rcp",
    GuestInterruptTimer => "guest_interrupt_timer",
    OsTimerFired => "os_timer_fired",
    DeliverVi => "deliver_os_event_vi",
    DeliverViDropped => "deliver_os_event_vi_full",
    DeliverViManager => "deliver_vi_manager",
    DeliverViManagerDropped => "deliver_vi_manager_full",
    DeliverSi => "deliver_os_event_si",
    DeliverSiDropped => "deliver_os_event_si_full",
    DeliverPi => "deliver_os_event_pi",
    DeliverPiDropped => "deliver_os_event_pi_full",
    DeliverAi => "deliver_os_event_ai",
    DeliverAiDropped => "deliver_os_event_ai_full",
    DeliverSp => "deliver_os_event_sp",
    DeliverSpDropped => "deliver_os_event_sp_full",
    DeliverDp => "deliver_os_event_dp",
    DeliverDpDropped => "deliver_os_event_dp_full",
    DeliverTimer => "deliver_timer",
    DeliverTimerDropped => "deliver_timer_full",
    DeliverOther => "deliver_other",
    DeliverOtherDropped => "deliver_other_full",
    CheckpointYield => "checkpoint_yield",
    CheckpointEqualPriorityHandoff => "checkpoint_equal_priority_handoff",
}

const EVENTS: usize = TIMING_EVENT_NAMES.len();

/// A start-to-completion span in master cycles, attributed to the second
/// in which it completed. One open slot per kind: the hardware unit each
/// one times runs a single operation at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum TimingSpan {
    PiDma,
    SiDmaWrite,
    SiDmaRead,
    /// RSP task start to SP completion.
    RcpTask,
    /// Between consecutive VI interrupts: one field.
    ViField,
    /// For a graphics task (`M_GFXTASK`), from its SP completion to the next
    /// DP full-sync completion before another graphics task starts. Other
    /// tasks (audio) neither open nor cancel it. A DP while a graphics task
    /// still runs counts `dp_before_sp`; a DP with no graphics task open
    /// counts `dp_unattributed`.
    RdpTail,
}

pub const TIMING_SPAN_NAMES: &[&str] =
    &["pi_dma", "si_dma_write", "si_dma_read", "rcp_task", "vi_field", "rdp_tail"];
const SPANS: usize = TIMING_SPAN_NAMES.len();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpanStats {
    pub count: u64,
    pub sum_cycles: u64,
    pub min_cycles: u64,
    pub max_cycles: u64,
}

impl Default for SpanStats {
    fn default() -> Self {
        Self { count: 0, sum_cycles: 0, min_cycles: u64::MAX, max_cycles: 0 }
    }
}

impl SpanStats {
    fn add(&mut self, cycles: u64) {
        self.count += 1;
        self.sum_cycles = self.sum_cycles.saturating_add(cycles);
        self.min_cycles = self.min_cycles.min(cycles);
        self.max_cycles = self.max_cycles.max(cycles);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondRow {
    pub counts: [u64; EVENTS],
    pub spans: [SpanStats; SPANS],
    /// Stereo 16-bit frames whose AI buffers completed this second.
    pub ai_frames_completed: u64,
    /// The hardware duration of those buffers at their programmed rate.
    pub ai_programmed_cycles: u64,
    /// Bytes moved by PI DMAs that completed this second.
    pub pi_bytes: u64,
}

impl Default for SecondRow {
    fn default() -> Self {
        Self {
            counts: [0; EVENTS],
            spans: [SpanStats::default(); SPANS],
            ai_frames_completed: 0,
            ai_programmed_cycles: 0,
            pi_bytes: 0,
        }
    }
}

/// Census state. Every method is constant work on owned data.
#[derive(Default)]
pub struct Timing {
    rows: Vec<SecondRow>,
    open: [Option<(u64, u64)>; SPANS],
    latest: u64,
    beyond_horizon: u64,
    /// The most recently admitted task is a graphics task.
    admitted_graphics: bool,
    /// Whether the running RSP task is a graphics task, until its SP
    /// completes.
    running_graphics: Option<bool>,
    pif_walk_since_read: bool,
    ai_outstanding: u64,
    /// The instant of the last completion that left the AI FIFO empty. The
    /// fabric records a completion before promoting the queued buffer at
    /// the same instant, so a start at this instant cancels the drain.
    ai_drained_at: Option<u64>,
}

impl Timing {
    fn row(&mut self, at: u64) -> Option<&mut SecondRow> {
        let second = at / MASTER_CYCLES_PER_SECOND;
        if second >= MAX_SECONDS as u64 {
            self.beyond_horizon += 1;
            return None;
        }
        self.latest = self.latest.max(at);
        let second = second as usize;
        if self.rows.len() <= second {
            self.rows.resize_with(second + 1, SecondRow::default);
        }
        Some(&mut self.rows[second])
    }

    /// Events known to fall past the horizon without being visited.
    pub fn note_beyond_horizon(&mut self, count: u64) {
        self.beyond_horizon += count;
    }

    pub fn note(&mut self, at: u64, event: TimingEvent) {
        if let Some(row) = self.row(at) {
            row.counts[event as usize] += 1;
        }
    }

    pub fn span_start(&mut self, at: u64, span: TimingSpan, bytes: u64) {
        self.open[span as usize] = Some((at, bytes));
    }

    /// Close `span` if it is open; returns whether it was.
    pub fn span_end(&mut self, at: u64, span: TimingSpan) -> bool {
        let Some((started, bytes)) = self.open[span as usize].take() else {
            return false;
        };
        if let Some(row) = self.row(at) {
            row.spans[span as usize].add(at.saturating_sub(started));
            if span == TimingSpan::PiDma {
                row.pi_bytes = row.pi_bytes.saturating_add(bytes);
            }
        }
        true
    }

    pub fn span_cancel(&mut self, span: TimingSpan) {
        self.open[span as usize] = None;
    }

    /// A Joybus walk over PIF RAM ran `controller_reads` standard
    /// controller reads (command `0x01`).
    pub fn pif_walk(&mut self, at: u64, controller_reads: u64) {
        self.pif_walk_since_read = true;
        if let Some(row) = self.row(at) {
            row.counts[TimingEvent::PifWalk as usize] += 1;
            row.counts[TimingEvent::PifWalkControllerReads as usize] += controller_reads;
        }
    }

    /// A PIF read returned PIF RAM. It is fresh when a Joybus walk ran since
    /// the previous read (n64brew "PIF-NUS": every SI DMA read executes the
    /// stored handshakes before the transfer).
    pub fn si_read_returned(&mut self, at: u64) {
        let fresh = std::mem::take(&mut self.pif_walk_since_read);
        self.note(at, if fresh { TimingEvent::SiReadFresh } else { TimingEvent::SiReadStale });
    }

    pub fn ai_started(&mut self, at: u64) {
        self.ai_outstanding += 1;
        let promoted = self.ai_drained_at.take() == Some(at);
        if let Some(row) = self.row(at) {
            row.counts[TimingEvent::AiDmaStarted as usize] += 1;
            if promoted {
                let drained = &mut row.counts[TimingEvent::AiFifoDrained as usize];
                *drained = drained.saturating_sub(1);
            }
        }
    }

    pub fn ai_complete(&mut self, at: u64, len_bytes: u32, sample_rate_hz: u32) {
        self.ai_outstanding = self.ai_outstanding.saturating_sub(1);
        let drained = self.ai_outstanding == 0;
        self.ai_drained_at = drained.then_some(at);
        let Some(row) = self.row(at) else {
            return;
        };
        row.counts[TimingEvent::AiDmaComplete as usize] += 1;
        if drained {
            row.counts[TimingEvent::AiFifoDrained as usize] += 1;
        }
        let frames = u64::from(len_bytes / 4);
        row.ai_frames_completed += frames;
        if sample_rate_hz != 0 {
            row.ai_programmed_cycles += frames * MASTER_CYCLES_PER_SECOND / u64::from(sample_rate_hz);
        }
    }

    /// An OS task was admitted; `graphics` is `type == M_GFXTASK`.
    pub fn task_admitted(&mut self, at: u64, graphics: bool) {
        self.admitted_graphics = graphics;
        self.note(at, TimingEvent::SpTaskAdmitted);
    }

    pub fn rcp_task_started(&mut self, at: u64) {
        // An admission describes one task; a raw RSP kick without one is
        // not a graphics task.
        let graphics = std::mem::take(&mut self.admitted_graphics);
        if graphics {
            self.span_cancel(TimingSpan::RdpTail);
        }
        self.running_graphics = Some(graphics);
        self.span_start(at, TimingSpan::RcpTask, 0);
        self.note(at, TimingEvent::RcpTaskStarted);
    }

    pub fn sp_complete(&mut self, at: u64) {
        self.span_end(at, TimingSpan::RcpTask);
        if self.running_graphics.take() == Some(true) {
            self.span_start(at, TimingSpan::RdpTail, 0);
        }
        self.note(at, TimingEvent::RcpTaskCompleteSp);
    }

    pub fn dp_complete(&mut self, at: u64) {
        if !self.span_end(at, TimingSpan::RdpTail) {
            let running = self.running_graphics == Some(true);
            if running {
                // This task's DP has landed; its SP must not open a tail
                // for a later, unrelated full sync.
                self.running_graphics = Some(false);
            }
            self.note(at, if running { TimingEvent::DpBeforeSp } else { TimingEvent::DpUnattributed });
        }
        self.note(at, TimingEvent::RcpTaskCompleteDp);
    }

    pub fn vi_interrupt(&mut self, at: u64) {
        self.span_end(at, TimingSpan::ViField);
        self.span_start(at, TimingSpan::ViField, 0);
        self.note(at, TimingEvent::ViInterrupt);
    }

    pub fn rows(&self) -> &[SecondRow] {
        &self.rows
    }

    fn write_json(&self, out: &mut String) {
        let _ = write!(
            out,
            r#"{{"schema":"{SCHEMA}","master_cycles_per_second":{MASTER_CYCLES_PER_SECOND},"end_cycles":{},"beyond_horizon":{},"columns":["#,
            self.latest, self.beyond_horizon
        );
        write_list(out, TIMING_EVENT_NAMES.iter().map(|n| format!("\"{n}\"")));
        out.push_str(r#"],"span_fields":["count","sum_cycles","min_cycles","max_cycles"],"per_second":["#);
        write_list(
            out,
            self.rows.iter().map(|row| {
                let mut r = String::from(r#"{"counts":["#);
                write_list(&mut r, row.counts.iter().map(u64::to_string));
                r.push_str(r#"],"spans":{"#);
                write_list(
                    &mut r,
                    TIMING_SPAN_NAMES.iter().zip(row.spans.iter()).map(|(name, s)| {
                        let min = if s.count == 0 { 0 } else { s.min_cycles };
                        format!(r#""{name}":[{},{},{min},{}]"#, s.count, s.sum_cycles, s.max_cycles)
                    }),
                );
                let _ = write!(
                    r,
                    r#"}},"ai_frames_completed":{},"ai_programmed_cycles":{},"pi_bytes":{}}}"#,
                    row.ai_frames_completed, row.ai_programmed_cycles, row.pi_bytes
                );
                r
            }),
        );
        out.push_str("]}");
    }
}

fn write_list(out: &mut String, items: impl Iterator<Item = String>) {
    for (i, item) in items.enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&item);
    }
}

static STATE: Mutex<Option<Timing>> = Mutex::new(None);

/// Run `f` on the census when armed. `f` must not call back into this
/// module: the state lock is held.
#[inline]
pub fn with(f: impl FnOnce(&mut Timing)) {
    if crate::armed() {
        with_armed(f);
    }
}

fn with_armed(f: impl FnOnce(&mut Timing)) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(Timing::default));
}

#[inline]
pub fn note(at: u64, event: TimingEvent) {
    with(|t| t.note(at, event));
}

/// Drop everything counted, at session teardown, so a later session on the
/// same process starts its own clock epoch.
pub fn reset_for_session() {
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Copy of the rows counted so far; `None` when unarmed.
pub fn rows() -> Option<Vec<SecondRow>> {
    crate::armed().then(|| {
        let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        state.as_ref().map(|t| t.rows.clone()).unwrap_or_default()
    })
}

/// The `timing` section of [`crate::snapshot_json`]. `None` when the lock
/// is held (a panic hook interrupting an update) or the census never armed.
pub(crate) fn report_json() -> Option<String> {
    let state = match STATE.try_lock() {
        Ok(state) => state,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    let timing = state.as_ref()?;
    let mut out = String::new();
    timing.write_json(&mut out);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_by_emulated_second_and_classifies() {
        let mut t = Timing::default();
        t.vi_interrupt(10);
        t.vi_interrupt(MASTER_CYCLES_PER_SECOND + 1);
        t.si_read_returned(20);
        t.pif_walk(30, 1);
        t.si_read_returned(40);
        t.span_start(50, TimingSpan::PiDma, 64);
        t.span_end(150, TimingSpan::PiDma);
        t.ai_started(60);
        t.ai_complete(70, 4 * 32_000, 32_000);
        t.ai_started(70);
        t.ai_complete(80, 4, 32_000);
        t.ai_started(90);
        // A graphics task whose RDP drains after the SP: a 30-cycle tail.
        t.task_admitted(95, true);
        t.rcp_task_started(100);
        t.sp_complete(110);
        t.dp_complete(140);
        // A graphics task whose DP lands first; its SP must not open a
        // tail for the next, unrelated full sync.
        t.task_admitted(145, true);
        t.rcp_task_started(150);
        t.dp_complete(155);
        t.sp_complete(160);
        t.dp_complete(170);
        // A raw RSP kick right after a graphics task reuses no admission.
        t.task_admitted(172, true);
        t.rcp_task_started(174);
        t.sp_complete(176);
        t.dp_complete(178);
        t.rcp_task_started(180);
        t.sp_complete(190);
        t.dp_complete(195);
        // An audio task.
        t.task_admitted(197, false);
        t.rcp_task_started(200);
        t.sp_complete(210);
        t.dp_complete(220);
        let c = |r: usize, e: TimingEvent| t.rows()[r].counts[e as usize];
        assert_eq!(t.rows().len(), 2);
        assert_eq!(c(0, TimingEvent::ViInterrupt), 1);
        assert_eq!(c(1, TimingEvent::ViInterrupt), 1);
        assert_eq!(t.rows()[1].spans[TimingSpan::ViField as usize].sum_cycles, MASTER_CYCLES_PER_SECOND - 9);
        assert_eq!(c(0, TimingEvent::SiReadStale), 1);
        assert_eq!(c(0, TimingEvent::SiReadFresh), 1);
        assert_eq!(c(0, TimingEvent::AiFifoDrained), 1, "a same-instant promotion is not a drain");
        assert_eq!(t.rows()[0].spans[TimingSpan::PiDma as usize].sum_cycles, 100);
        assert_eq!(t.rows()[0].pi_bytes, 64);
        assert_eq!(
            t.rows()[0].ai_programmed_cycles,
            MASTER_CYCLES_PER_SECOND + MASTER_CYCLES_PER_SECOND / 32_000
        );
        assert_eq!(c(0, TimingEvent::DpBeforeSp), 1);
        assert_eq!(c(0, TimingEvent::DpUnattributed), 3, "after an early DP, a raw kick, and an audio task");
        assert_eq!(t.rows()[0].spans[TimingSpan::RdpTail as usize].sum_cycles, 32);
        t.note(u64::MAX - 3, TimingEvent::AiDmaStarted);
        assert_eq!(t.rows().len(), 2, "a far-future deadline allocates nothing");
        assert_eq!(t.beyond_horizon, 1);
        let mut json = String::new();
        t.write_json(&mut json);
        assert!(json.starts_with(r#"{"schema":"fn64.timing-census.v1""#), "{json}");
        assert!(json.contains(r#""rdp_tail":[2,32,2,30]"#), "{json}");
    }
}
