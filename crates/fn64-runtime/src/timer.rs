//! `osSetTimer`/`osStopTimer` semantics: a countdown/interval timer that
//! posts a message to an `OSMesgQueue` when it fires, per the libultra
//! manual's Timer Manager section (public documentation) and the boot-rung
//! evidence in `docs/DESIGN.md` section 6's provenance table (rung 13,
//! `aki-recomp/games/NWXE/profile.toml`: `func_80032600`'s role-matched
//! `osSetTimer(OSTimer*, OSTime countdown, OSTime interval, OSMesgQueue*,
//! OSMesg)` shape -- list-node-zero-init header, OSTime pair, conditional
//! mq/msg fields, sentinel-headed insert-by-deadline list).
//!
//! Driven entirely by a virtual clock the executor advances (`Executor::
//! advance_time`/the VI-tick driver) -- never `std::time`/wall-clock, per
//! the task's explicit requirement and per `docs/DESIGN.md` section 4's
//! `sim_time: u64` field (93.75 MHz CPU master cycles, not wall clock or
//! `OSTime`): a differential trace compared against the reference runtime
//! must be reproducible independent of host scheduling jitter, which a
//! wall-clock timer could never guarantee.

use crate::mesgqueue::Mesg;
use crate::trace::ThreadId;
use crate::{Cycles, EmulatedInstant};

pub type TimerId = u32;

/// One registered timer. `interval == 0` means "one-shot": it fires once at
/// `deadline` and is not re-armed (matches libultra's documented
/// `osSetTimer` semantics: a zero `interval` argument makes the timer
/// non-repeating).
struct Timer {
    deadline: EmulatedInstant,
    interval: Cycles,
    queue_addr: crate::RdramAddr,
    msg: Mesg,
    /// The thread that armed this timer, purely for trace attribution
    /// (`TraceKind::QueueOp`'s `thread` field) -- not used for scheduling
    /// decisions, since the message goes to whatever thread(s) are blocked
    /// on `queue_addr`, not necessarily the arming thread.
    armed_by: ThreadId,
}

/// One pending timer in the exact order [`TimerWheel::advance`] will inspect
/// it. Equal-deadline entries retain their current stable FIFO order.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TimerEvidenceSnapshot {
    pub id: TimerId,
    pub deadline: u64,
    pub interval: u64,
    pub queue_addr: crate::RdramAddr,
    pub msg: Mesg,
    pub armed_by: ThreadId,
}

/// Complete pointer-free scheduling evidence for the timer wheel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimerWheelEvidenceSnapshot {
    pub next_id: TimerId,
    /// Deadline order, with stable insertion order among ties. This is the
    /// same ordering rule used by [`TimerWheel::advance`].
    pub firing_order: Vec<TimerEvidenceSnapshot>,
}

/// The timer wheel. Owned by the executor (see `executor.rs`), which is the
/// only thing that both advances virtual time and can act on a fired
/// timer's queue-post side effect -- matching §2's "VI/timer event delivery"
/// design: timer expiry is a host/executor-level scheduling input, never a
/// coroutine of its own.
#[derive(Default)]
pub struct TimerWheel {
    next_id: TimerId,
    timers: Vec<(TimerId, Timer)>,
}

/// A timer that just fired, returned by `TimerWheel::advance` for the
/// caller (the executor) to actually post to the named queue -- kept as
/// data rather than the wheel posting directly, so this module stays
/// free of any `MesgQueue`/executor dependency (mirrors `mesgqueue.rs`'s
/// existing split between "what changed" and "who acts on it").
pub struct FiredTimer {
    pub at: EmulatedInstant,
    pub queue_addr: crate::RdramAddr,
    pub msg: Mesg,
    pub armed_by: ThreadId,
}

impl TimerWheel {
    pub fn next_deadline(&self) -> Option<EmulatedInstant> {
        self.timers.iter().map(|(_, timer)| timer.deadline).min()
    }

    /// Project the future firing schedule without sorting or otherwise
    /// mutating the live wheel.
    pub fn evidence_snapshot(&self) -> TimerWheelEvidenceSnapshot {
        let mut firing_order: Vec<_> = self
            .timers
            .iter()
            .map(|&(id, ref timer)| TimerEvidenceSnapshot {
                id,
                deadline: timer.deadline.get(),
                interval: timer.interval.get(),
                queue_addr: timer.queue_addr,
                msg: timer.msg,
                armed_by: timer.armed_by,
            })
            .collect();
        // Stable sort is intentional: `advance` uses the same operation, so
        // equal-deadline timers retain their current FIFO order.
        firing_order.sort_by_key(|timer| timer.deadline);
        TimerWheelEvidenceSnapshot {
            next_id: self.next_id,
            firing_order,
        }
    }

    /// Install a timer whose duration arguments have already been converted
    /// from public `OSTime` ticks into the monotonic master-cycle domain by
    /// `fn64-abi`.
    pub fn set_timer(
        &mut self,
        now: EmulatedInstant,
        countdown: Cycles,
        interval: Cycles,
        queue_addr: crate::RdramAddr,
        msg: Mesg,
        armed_by: ThreadId,
    ) -> TimerId {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.timers.push((
            id,
            Timer {
                deadline: now
                    .checked_add(countdown)
                    .expect("timer deadline exceeds emulated time domain"),
                interval,
                queue_addr,
                msg,
                armed_by,
            },
        ));
        id
    }

    /// `osStopTimer(t)`. Returns whether `id` was still pending. A one-shot
    /// timer that already fired, or an id never registered, is left alone and
    /// reports `false`. The guest's compiled `osStopTimer` (the manual declares
    /// it `void`) returns -1 for a timer that is not linked and touches
    /// nothing.
    pub fn stop_timer(&mut self, id: TimerId) -> bool {
        let before = self.timers.len();
        self.timers.retain(|(tid, _)| *tid != id);
        self.timers.len() != before
    }

    /// Advance the virtual clock to `now`, firing (and, for repeating
    /// timers, re-arming) everything whose deadline has passed. Returns
    /// fired timers in deadline order, matching libultra's own
    /// insertion-sorted list (rung 13's "insert into a sentinel-headed
    /// linked list... comparing against a current-time global... to
    /// insertion-sort by deadline").
    pub fn advance(&mut self, now: EmulatedInstant) -> Vec<FiredTimer> {
        let mut fired = Vec::new();
        loop {
            // `min_by_key` retains the first Vec position among equal
            // deadlines. Repeating timers keep that position when re-armed,
            // preserving their original tie order rather than acquiring a
            // new insertion identity at every interval.
            let Some(index) = self
                .timers
                .iter()
                .enumerate()
                .filter(|(_, (_, timer))| timer.deadline <= now)
                .min_by_key(|(_, (_, timer))| timer.deadline)
                .map(|(index, _)| index)
            else {
                break;
            };
            let timer = &mut self.timers[index].1;
            let fired_at = timer.deadline;
            fired.push(FiredTimer {
                at: fired_at,
                queue_addr: timer.queue_addr,
                msg: timer.msg,
                armed_by: timer.armed_by,
            });
            if timer.interval.get() > 0 {
                timer.deadline = fired_at
                    .checked_add(timer.interval)
                    .expect("repeating timer deadline exceeds emulated time domain");
            } else {
                self.timers.remove(index);
            }
        }
        fired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RdramAddr;

    fn addr(n: u32) -> RdramAddr {
        RdramAddr::from_offset(n)
    }

    fn at(n: u64) -> EmulatedInstant {
        EmulatedInstant::new(n)
    }

    fn span(n: u64) -> Cycles {
        Cycles::new(n)
    }

    #[test]
    fn one_shot_timer_fires_once() {
        let mut wheel = TimerWheel::default();
        wheel.set_timer(at(0), span(10), span(0), addr(0x100), 7, 1);

        assert!(wheel.advance(at(5)).is_empty());
        let fired = wheel.advance(at(10));
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].msg, 7);

        // Does not fire again even much later.
        assert!(wheel.advance(at(1000)).is_empty());
    }

    #[test]
    fn next_deadline_projects_the_earliest_timer_without_mutating_order() {
        let mut wheel = TimerWheel::default();
        wheel.set_timer(at(5), span(20), span(0), addr(0x100), 1, 1);
        wheel.set_timer(at(5), span(7), span(0), addr(0x200), 2, 1);
        assert_eq!(wheel.next_deadline(), Some(at(12)));
        assert_eq!(wheel.advance(at(12))[0].msg, 2);
        assert_eq!(wheel.next_deadline(), Some(at(25)));
    }

    #[test]
    fn interval_timer_reposts_repeatedly() {
        let mut wheel = TimerWheel::default();
        wheel.set_timer(at(0), span(10), span(10), addr(0x200), 1, 1);

        assert_eq!(wheel.advance(at(10)).len(), 1);
        assert_eq!(wheel.advance(at(15)).len(), 0);
        assert_eq!(wheel.advance(at(20)).len(), 1);
        assert_eq!(wheel.advance(at(30)).len(), 1);
    }

    #[test]
    fn repeating_timer_catches_up_from_prior_deadline_and_preserves_phase() {
        let mut wheel = TimerWheel::default();
        wheel.set_timer(at(0), span(10), span(10), addr(0x200), 1, 1);

        let fired = wheel.advance(at(35));
        assert_eq!(
            fired.iter().map(|timer| timer.at.get()).collect::<Vec<_>>(),
            vec![10, 20, 30]
        );
        assert_eq!(wheel.next_deadline(), Some(at(40)));
    }

    #[test]
    fn overdue_repeating_timers_interleave_by_deadline_then_insertion_order() {
        let mut wheel = TimerWheel::default();
        wheel.set_timer(at(0), span(10), span(10), addr(1), 1, 1);
        wheel.set_timer(at(0), span(10), span(15), addr(2), 2, 1);

        let fired = wheel.advance(at(35));
        assert_eq!(
            fired
                .iter()
                .map(|timer| (timer.at.get(), timer.msg))
                .collect::<Vec<_>>(),
            vec![(10, 1), (10, 2), (20, 1), (25, 2), (30, 1)]
        );
    }

    #[test]
    fn stop_timer_prevents_future_fires() {
        let mut wheel = TimerWheel::default();
        let id = wheel.set_timer(at(0), span(10), span(10), addr(0x300), 1, 1);
        assert_eq!(wheel.advance(at(10)).len(), 1);
        assert!(
            wheel.stop_timer(id),
            "a repeating timer stays pending after firing"
        );
        assert!(wheel.advance(at(20)).is_empty());
        assert!(
            !wheel.stop_timer(id),
            "a stopped timer is no longer pending"
        );
    }

    #[test]
    fn stop_timer_reports_an_elapsed_one_shot_as_not_pending() {
        let mut wheel = TimerWheel::default();
        let id = wheel.set_timer(at(0), span(10), span(0), addr(0x300), 1, 1);
        assert_eq!(wheel.advance(at(10)).len(), 1);
        assert!(!wheel.stop_timer(id));
    }

    #[test]
    fn timers_fire_in_deadline_order() {
        let mut wheel = TimerWheel::default();
        wheel.set_timer(at(0), span(20), span(0), addr(0x1), 20, 1);
        wheel.set_timer(at(0), span(5), span(0), addr(0x2), 5, 1);
        wheel.set_timer(at(0), span(10), span(0), addr(0x3), 10, 1);

        let fired = wheel.advance(at(20));
        let order: Vec<_> = fired.iter().map(|f| f.msg).collect();
        assert_eq!(order, vec![5, 10, 20]);
    }

    #[test]
    fn evidence_snapshot_preserves_stable_tie_order_without_mutating_wheel() {
        let mut wheel = TimerWheel::default();
        wheel.set_timer(at(0), span(20), span(0), addr(0x20), 0x20, 2);
        wheel.set_timer(at(0), span(10), span(0), addr(0x11), 0x11, 1);
        wheel.set_timer(at(0), span(10), span(0), addr(0x12), 0x12, 1);

        let before = wheel.evidence_snapshot();
        assert_eq!(before.next_id, 3);
        assert_eq!(
            before
                .firing_order
                .iter()
                .map(|timer| timer.msg)
                .collect::<Vec<_>>(),
            vec![0x11, 0x12, 0x20]
        );
        assert_eq!(wheel.evidence_snapshot(), before);

        let fired = wheel.advance(at(20));
        assert_eq!(
            fired.iter().map(|timer| timer.msg).collect::<Vec<_>>(),
            vec![0x11, 0x12, 0x20]
        );
    }

    #[test]
    fn evidence_snapshot_distinguishes_equal_deadline_insertion_order() {
        let mut first = TimerWheel::default();
        first.set_timer(at(0), span(10), span(0), addr(1), 1, 1);
        first.set_timer(at(0), span(10), span(0), addr(2), 2, 1);

        let mut reversed = TimerWheel::default();
        reversed.set_timer(at(0), span(10), span(0), addr(2), 2, 1);
        reversed.set_timer(at(0), span(10), span(0), addr(1), 1, 1);

        assert_ne!(first.evidence_snapshot(), reversed.evidence_snapshot());
    }
}
