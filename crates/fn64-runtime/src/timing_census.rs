//! Runtime adapter for `fn64_diag::timing`: maps device, executor and
//! scheduler events onto the per-emulated-second timing census
//! (`docs/TIMING-FIDELITY.md`). Unarmed, each hook is one relaxed atomic
//! load; armed, each takes the census lock once and does constant work.

use fn64_diag::timing::{self, TimingSpan};
pub use fn64_diag::timing::{TimingEvent, MASTER_CYCLES_PER_SECOND};

use crate::EmulatedInstant;

#[inline]
pub fn armed() -> bool {
    fn64_diag::armed()
}

#[inline]
pub fn note(at: EmulatedInstant, event: TimingEvent) {
    timing::note(at.get(), event);
}

/// Several events at one instant, under one census lock.
#[inline]
pub fn note_lines<const N: usize>(at: EmulatedInstant, events: [Option<TimingEvent>; N]) {
    timing::with(|t| {
        for event in events.into_iter().flatten() {
            t.note(at.get(), event);
        }
    });
}

/// A Joybus walk over PIF RAM ran; `controller_reads` is how many standard
/// controller reads (command `0x01`) it executed.
#[inline]
pub fn note_pif_walk(at: EmulatedInstant, controller_reads: u64) {
    timing::with(|t| t.pif_walk(at.get(), controller_reads));
}

/// Count/Compare matches while Count advanced `increments` from a state
/// whose first match is `first_match` and `to_first` increments away. A
/// match recurs every 2^32 increments (2^33 master cycles); each is
/// bucketed at its own instant. Matches past the census horizon are
/// counted in bulk rather than visited.
#[inline]
pub fn note_compare_matches(first_match: EmulatedInstant, to_first: u64, increments: u64) {
    if increments < to_first || !armed() {
        return;
    }
    const HORIZON_WRAPS: u64 =
        ((timing::MAX_SECONDS as u64 * MASTER_CYCLES_PER_SECOND) >> 33) + 1;
    let later = (increments - to_first) >> 32;
    timing::with(|t| {
        for k in 0..=later.min(HORIZON_WRAPS) {
            t.note(first_match.get() + (k << 33), TimingEvent::Cp0CompareMatch);
        }
        t.note_beyond_horizon(later.saturating_sub(HORIZON_WRAPS));
    });
}

/// Where an executor message delivery came from, for [`note_delivery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryClass {
    /// `osSetEventMesg` event code (libultra `OS_EVENT_*`).
    OsEvent(u32),
    ViManager,
    Timer,
    Direct,
}

/// One executor message post; `dropped` when the queue was full, which
/// libultra's non-blocking interrupt-side send also discards.
#[inline]
pub fn note_delivery(at: EmulatedInstant, class: DeliveryClass, dropped: bool) {
    if !armed() {
        return;
    }
    use TimingEvent as E;
    let (ok, full) = match class {
        DeliveryClass::OsEvent(4) => (E::DeliverSp, E::DeliverSpDropped),
        DeliveryClass::OsEvent(5) => (E::DeliverSi, E::DeliverSiDropped),
        DeliveryClass::OsEvent(6) => (E::DeliverAi, E::DeliverAiDropped),
        DeliveryClass::OsEvent(7) => (E::DeliverVi, E::DeliverViDropped),
        DeliveryClass::OsEvent(8) => (E::DeliverPi, E::DeliverPiDropped),
        DeliveryClass::OsEvent(9) => (E::DeliverDp, E::DeliverDpDropped),
        DeliveryClass::ViManager => (E::DeliverViManager, E::DeliverViManagerDropped),
        DeliveryClass::Timer => (E::DeliverTimer, E::DeliverTimerDropped),
        DeliveryClass::OsEvent(_) | DeliveryClass::Direct => (E::DeliverOther, E::DeliverOtherDropped),
    };
    let at = at.get();
    timing::with(|t| {
        if class == DeliveryClass::Timer {
            t.note(at, E::OsTimerFired);
        }
        t.note(at, if dropped { full } else { ok });
    });
}

/// Classify one accepted device transition. Called from
/// `DeviceFabric::record`, the single seam every device event passes.
#[inline]
pub fn note_device_event(at: EmulatedInstant, kind: &crate::DeviceTraceKind) {
    if armed() {
        timing::with(|t| classify(t, at.get(), kind));
    }
}

/// PI DMAs timed for throughput: cartridge-ROM transfers of at least 1 KiB,
/// where the domain-1 per-page latency no longer dominates.
const PI_TIMED_MIN_BYTES: u32 = 1024;

fn classify(t: &mut timing::Timing, at: u64, kind: &crate::DeviceTraceKind) {
    use crate::rom::PiDeviceAddress;
    use crate::{
        DeviceNotification as N, DeviceTraceKind as K, InterruptSource as I, RcpTaskCompletion,
        SiDmaKind,
    };
    use TimingEvent as E;
    let event = match *kind {
        K::ViInterrupt => return t.vi_interrupt(at),
        K::MiInterruptRaised(source) => match source {
            I::Sp => E::MiRaisedSp,
            I::Si => E::MiRaisedSi,
            I::Ai => E::MiRaisedAi,
            I::Vi => E::MiRaisedVi,
            I::Pi => E::MiRaisedPi,
            I::Dp => E::MiRaisedDp,
        },
        K::NotificationReady(notification) => match notification {
            N::PiDmaComplete(_) => E::NotifyPiDma,
            N::AiDmaStarted(_) => E::NotifyAiDmaStarted,
            N::AiDmaComplete(_) => E::NotifyAiDmaComplete,
            N::SiDmaComplete(_) => E::NotifySiDma,
            N::PifControlComplete { .. } => E::NotifyPifControl,
            N::ViRetrace { .. } => E::NotifyViRetrace,
            N::RcpTaskComplete(_) => E::NotifyRcpTask,
        },
        K::PiDmaStarted(request) => {
            let rom = matches!(request.device, PiDeviceAddress::RomOffset(_));
            if rom && request.len >= PI_TIMED_MIN_BYTES {
                t.span_start(at, TimingSpan::PiDma, u64::from(request.len));
            } else {
                t.span_cancel(TimingSpan::PiDma);
            }
            E::PiDmaStarted
        }
        K::PiBusyCleared => {
            t.span_end(at, TimingSpan::PiDma);
            E::PiBusyCleared
        }
        K::AiDmaStarted(_) => return t.ai_started(at),
        K::AiDmaComplete(request) => {
            return t.ai_complete(at, request.len, request.sample_rate_hz)
        }
        K::SiDmaStarted(request) => match request.kind {
            SiDmaKind::DramToPif => {
                t.span_start(at, TimingSpan::SiDmaWrite, 64);
                E::SiDmaDramToPif
            }
            SiDmaKind::PifToDram => {
                t.span_start(at, TimingSpan::SiDmaRead, 64);
                E::SiDmaPifToDram
            }
            SiDmaKind::ControllerQuery | SiDmaKind::ControllerRead => {
                t.span_start(at, TimingSpan::SiDmaRead, 64);
                E::SiDmaControllerHle
            }
        },
        K::SiBytesCommitted(request) => {
            if request.kind == SiDmaKind::DramToPif {
                t.span_end(at, TimingSpan::SiDmaWrite);
            } else {
                t.span_end(at, TimingSpan::SiDmaRead);
                t.si_read_returned(at);
            }
            return;
        }
        K::SiBusyCleared => E::SiBusyCleared,
        K::SpTaskAdmitted { header, .. } => {
            return t.task_admitted(at, header.task_type == crate::rsp::M_GFXTASK)
        }
        K::RcpTaskStarted { .. } => return t.rcp_task_started(at),
        K::RcpTaskComplete(RcpTaskCompletion::Sp) => return t.sp_complete(at),
        K::RcpTaskComplete(RcpTaskCompletion::Dp) => return t.dp_complete(at),
        _ => return,
    };
    t.note(at, event);
}

/// Session teardown: the next session starts its own clock epoch.
pub fn reset_for_session() {
    timing::reset_for_session();
}
