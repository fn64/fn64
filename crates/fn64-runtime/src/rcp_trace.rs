//! Opt-in RCP observations on the emulation thread. Records are outside the
//! machine and never consume device tokens or differential trace sequence IDs.

use crate::device::{DeviceTraceKind, DpcRetirementCompletion};
use crate::trace::TraceKind;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpEdge {
    Kick,
    PcWrite,
    BusyBegin,
    BusyLatency,
    BusySignals,
    BusyFinish,
    Commit,
    Schedule,
    Complete,
    BeforeWrite,
    AfterWrite,
}

#[derive(Clone, Copy, Debug)]
pub enum Event {
    Device {
        kind: DeviceTraceKind,
        pending: u32,
        mask: u32,
    },
    Executor(TraceKind),
    Delivery {
        queue: u32,
        class: crate::timing_census::DeliveryClass,
        full: bool,
    },
    Mask {
        pending: u32,
        mask: u32,
    },
    Pad {
        buttons: u16,
        stick_x: i8,
        stick_y: i8,
    },
    Swap {
        next: u32,
    },
    Latch {
        current: Option<crate::RdramAddr>,
        changed: bool,
    },
    ViOrigin {
        origin: Option<u32>,
        retrace: bool,
    },
    Branch {
        pc: u32,
        taken: bool,
        resume: u32,
        cycle: u64,
    },
    Break {
        before: u32,
        cycle: u64,
    },
    SignalWrite {
        command: u32,
        cycle: u64,
    },
    Sp {
        edge: SpEdge,
        token: Option<u64>,
        pc: u32,
        status: u32,
        command: Option<u32>,
    },
    StatusRead {
        register: u32,
        value: u32,
    },
    Deadline {
        token: u64,
        at: u64,
    },
    Segment {
        resume: bool,
        audio: bool,
        pc: u32,
        imem_generation: u64,
        origin: u64,
    },
    SegmentEnd {
        pc: u32,
        suspended: bool,
        status: u32,
        cycles: u64,
    },
    SignalRead {
        status: u32,
        cycle: u64,
    },
    Dma {
        to_rdram: bool,
        dram: u32,
        sp: u32,
        descriptor: u32,
        cycle: u64,
    },
    DpcEnd {
        end: u32,
        cycle: u64,
    },
    Fetch {
        start: u32,
        end: u32,
        step: u64,
    },
    Batch {
        token: u64,
        deadline: u64,
        estimate: u64,
        floor: u64,
        cap: u64,
        latency: u64,
        completion: DpcRetirementCompletion,
    },
    Pull {
        token: u64,
        old: u64,
        new: u64,
    },
    Retire {
        token: u64,
        deadline: u64,
    },
    Write {
        source: &'static str,
        offset: u32,
        len: u32,
    },
    Interrupt {
        pc: u32,
        cause: u32,
        status: u32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Record {
    pub ordinal: u64,
    pub master: u64,
    pub dispatch_pc: Option<u32>,
    pub event: Event,
}

#[derive(Default)]
pub struct History {
    pub dropped: u64,
    pub records: VecDeque<Record>,
    pub branches_dropped: u64,
    pub branches: VecDeque<Record>,
}

struct Observer {
    limit: usize,
    watch: std::ops::Range<u32>,
    history: History,
    next: u64,
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static MASTER: Cell<u64> = const { Cell::new(0) };
    static PC: Cell<Option<u32>> = const { Cell::new(None) };
    static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
}

/// Start a bounded history. An empty watch range disables write attribution.
pub fn start(limit: usize, watch: std::ops::Range<u32>, master: u64) {
    assert!(limit > 0);
    OBSERVER.with_borrow_mut(|slot| {
        assert!(slot.is_none(), "RCP observation already active");
        *slot = Some(Observer {
            limit,
            watch,
            history: History::default(),
            next: 0,
        });
    });
    MASTER.set(master);
    PC.set(None);
    ACTIVE.set(true);
}

/// Also used by the probe panic hook, which may interrupt the observer itself.
pub fn finish() -> Option<History> {
    ACTIVE.set(false);
    OBSERVER.with(|slot| slot.try_borrow_mut().ok()?.take().map(|o| o.history))
}

#[inline]
pub fn active() -> bool {
    ACTIVE.get()
}

#[inline]
pub(crate) fn clock(master: u64) {
    if active() {
        MASTER.set(master);
    }
}

#[inline]
pub fn dispatch(pc: u32) {
    if active() {
        PC.set(Some(pc));
    }
}

#[inline]
pub fn record(event: Event) {
    if active() {
        append(event);
    }
}

#[inline(never)]
fn append(event: Event) {
    OBSERVER.with_borrow_mut(|slot| {
        let Some(o) = slot else { return };
        if let Event::Write { offset, len, .. } = event {
            if o.watch.is_empty()
                || len == 0
                || offset >= o.watch.end
                || offset.saturating_add(len) <= o.watch.start
            {
                return;
            }
        }
        // A runaway RSP loop must not evict the DMA and task that preceded it.
        let (records, dropped) = if matches!(event, Event::Branch { .. }) {
            (&mut o.history.branches, &mut o.history.branches_dropped)
        } else {
            (&mut o.history.records, &mut o.history.dropped)
        };
        if records.len() == o.limit {
            records.pop_front();
            *dropped += 1;
        }
        records.push_back(Record {
            ordinal: o.next,
            master: MASTER.get(),
            dispatch_pc: PC.get(),
            event,
        });
        o.next += 1;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_history_is_local_bounded_and_filters_by_intersection() {
        let write = |offset| {
            record(Event::Write {
                source: "test",
                offset,
                len: 4,
            })
        };
        assert!(!active());
        write(8);
        assert!(finish().is_none());
        start(2, 8..12, 42);
        write(4);
        write(5);
        clock(43);
        dispatch(32);
        write(8);
        write(11);
        write(12);
        std::thread::spawn(|| assert!(!active())).join().unwrap();
        let history = finish().unwrap();
        assert!(!active());
        assert_eq!(history.dropped, 1);
        assert_eq!(history.records.len(), 2);
        assert_eq!(history.records[0].master, 43);
        assert_eq!(history.records[0].dispatch_pc, Some(32));
        assert!(matches!(
            history.records[1].event,
            Event::Write { offset: 11, .. }
        ));
    }
}
