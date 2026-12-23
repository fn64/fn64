//! The last device operations and interrupt edges of this thread's session,
//! for a diagnostic snapshot (`docs/UNMODELED-CENSUS.md#exception-forensics`).
//! It observes accepted device transitions and changes none. Not armed, the
//! hook is one thread-local test.

use crate::{DeviceTraceKind, EmulatedInstant, InterruptSource, PiDmaRequest, RcpTaskCompletion};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

/// Kept per [`OperationClass`], so frequent operations of one device do not
/// push out the last ones of another.
pub const OPERATIONS_KEPT: usize = 32;
pub const INTERRUPT_EDGES_KEPT: usize = 64;
const EARLY_COPIES_KEPT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationClass {
    Pi,
    Si,
    Ai,
    SpDma,
    RcpTask,
}

impl OperationClass {
    pub const ALL: [Self; 5] = [Self::Pi, Self::Si, Self::Ai, Self::SpDma, Self::RcpTask];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Si => "si",
            Self::Ai => "ai",
            Self::SpDma => "sp_dma",
            Self::RcpTask => "rcp_task",
        }
    }
}

/// One device operation from its start to its completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceOperation {
    pub class: OperationClass,
    /// The transition that started it, with its request.
    pub start: DeviceTraceKind,
    pub started: EmulatedInstant,
    /// When a DMA's bytes landed, if that was seen. A PI transfer's can land
    /// at its start, or earlier, when it had to wait for another one.
    pub bytes: Option<EmulatedInstant>,
    /// When the device stopped being busy with it; for an RCP task, when the
    /// RSP part ended.
    pub completed: Option<EmulatedInstant>,
    /// When an RCP task's RDP part ended.
    pub dp_completed: Option<EmulatedInstant>,
}

/// An MI interrupt level that rose or fell. VI edges are left out: they come
/// every field and would push out everything else once a guest hangs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptEdge {
    pub at: EmulatedInstant,
    pub source: InterruptSource,
    pub raised: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceHistory {
    operations: [VecDeque<DeviceOperation>; OperationClass::ALL.len()],
    /// Oldest first.
    pub interrupt_edges: VecDeque<InterruptEdge>,
    /// PI transfers whose bytes landed while they wait to start.
    copied_early: VecDeque<(EmulatedInstant, PiDmaRequest)>,
    /// How many that wait ahead of those lost their time to the bound.
    early_copies_dropped: u64,
    /// The next [`DeviceTraceKind::PiBytesCommitted`] repeats an early copy.
    repeats_early_copy: bool,
}

fn push_bounded<T>(ring: &mut VecDeque<T>, cap: usize, item: T) {
    if ring.len() == cap {
        ring.pop_front();
    }
    ring.push_back(item);
}

impl DeviceHistory {
    /// The last operations of `class`, oldest first.
    pub fn operations(&self, class: OperationClass) -> &VecDeque<DeviceOperation> {
        &self.operations[class as usize]
    }

    fn start(&mut self, class: OperationClass, at: EmulatedInstant, start: DeviceTraceKind) {
        let operation = DeviceOperation {
            class,
            start,
            started: at,
            bytes: None,
            completed: None,
            dp_completed: None,
        };
        push_bounded(&mut self.operations[class as usize], OPERATIONS_KEPT, operation);
    }

    /// Stamp `mark` of the operation of `class` the device has in hand: the
    /// last started, as none runs two at once. One the guest cancelled keeps
    /// its marks empty.
    fn finish(
        &mut self,
        class: OperationClass,
        at: EmulatedInstant,
        mark: fn(&mut DeviceOperation) -> &mut Option<EmulatedInstant>,
    ) {
        if let Some(operation) = self.operations[class as usize].back_mut() {
            mark(operation).get_or_insert(at);
        }
    }

    /// The RDP can still be at work for one task when the RSP starts another.
    fn finish_rdp(&mut self, at: EmulatedInstant) {
        let drew = self.operations[OperationClass::RcpTask as usize]
            .iter_mut()
            .rev()
            .find(|task| matches!(task.start, DeviceTraceKind::RcpTaskStarted { needs_dp: true }));
        if let Some(task) = drew {
            task.dp_completed.get_or_insert(at);
        }
    }

    fn edge(&mut self, at: EmulatedInstant, source: InterruptSource, raised: bool) {
        if source != InterruptSource::Vi {
            let edge = InterruptEdge { at, source, raised };
            push_bounded(&mut self.interrupt_edges, INTERRUPT_EDGES_KEPT, edge);
        }
    }

    fn copied_before_start(&mut self, at: EmulatedInstant, request: PiDmaRequest) {
        if self.copied_early.len() == EARLY_COPIES_KEPT {
            self.early_copies_dropped += 1;
        }
        push_bounded(&mut self.copied_early, EARLY_COPIES_KEPT, (at, request));
    }

    /// The transfer just started had its bytes copied before. They start in
    /// the order of their copies. The time stays unknown when that copy was
    /// not seen or its time was dropped.
    fn started_after_copy(&mut self, request: &PiDmaRequest) {
        self.repeats_early_copy = true;
        if self.early_copies_dropped > 0 {
            self.early_copies_dropped -= 1;
        } else if let Some((at, _)) = self.copied_early.pop_front_if(|(_, copied)| copied == request) {
            self.finish(OperationClass::Pi, at, |op| &mut op.bytes);
        }
    }

    fn forget_early_copies(&mut self) {
        self.copied_early.clear();
        self.early_copies_dropped = 0;
    }

    fn note(&mut self, at: EmulatedInstant, kind: DeviceTraceKind) {
        use DeviceTraceKind as K;
        use OperationClass as C;
        match kind {
            K::PiDmaStarted(_) => self.start(C::Pi, at, kind),
            K::PiBytesCommitted(_) if std::mem::take(&mut self.repeats_early_copy) => {}
            K::PiBytesCommitted(_) => self.finish(C::Pi, at, |op| &mut op.bytes),
            K::PiBusyCleared => self.finish(C::Pi, at, |op| &mut op.completed),
            K::SiDmaStarted(_) | K::PifControlStarted(_) => self.start(C::Si, at, kind),
            K::SiBytesCommitted(_) | K::PifControlComplete(_) => {
                self.finish(C::Si, at, |op| &mut op.bytes);
            }
            K::SiBusyCleared => self.finish(C::Si, at, |op| &mut op.completed),
            K::AiDmaStarted(_) => self.start(C::Ai, at, kind),
            K::AiDmaComplete(_) => self.finish(C::Ai, at, |op| &mut op.completed),
            K::SpDmaStarted(_) => self.start(C::SpDma, at, kind),
            K::SpDmaBytesCommitted(_) => {
                self.finish(C::SpDma, at, |op| &mut op.bytes);
                self.finish(C::SpDma, at, |op| &mut op.completed);
            }
            K::RcpTaskStarted { .. } => self.start(C::RcpTask, at, kind),
            K::RcpTaskComplete(RcpTaskCompletion::Sp) => {
                self.finish(C::RcpTask, at, |op| &mut op.completed);
            }
            K::RcpTaskComplete(RcpTaskCompletion::Dp) => {
                self.finish_rdp(at);
            }
            K::MiInterruptRaised(source) => self.edge(at, source, true),
            K::MiInterruptCleared(source) => self.edge(at, source, false),
            K::SpDmaQueued(_)
            | K::SpDmaBusyCleared
            | K::SpTaskAdmitted { .. }
            | K::ViInterrupt
            | K::NotificationReady(_) => {}
        }
    }
}

thread_local! {
    static KEEPING: Cell<bool> = const { Cell::new(false) };
    static HISTORY: RefCell<Option<Box<DeviceHistory>>> = const { RefCell::new(None) };
}

/// Start with an empty history, or stop keeping one.
pub fn keep(keep: bool) {
    KEEPING.with(|keeping| keeping.set(keep));
    HISTORY.with(|history| *history.borrow_mut() = keep.then(Box::default));
}

/// The history so far, `None` when none is kept.
pub fn snapshot() -> Option<DeviceHistory> {
    HISTORY.with(|history| history.borrow().as_deref().cloned())
}

/// Called from `DeviceFabric::record`, the seam every device event passes.
#[inline]
pub(crate) fn note(at: EmulatedInstant, kind: &DeviceTraceKind) {
    with_history(|history| history.note(at, *kind));
}

/// A PI transfer's bytes landed at `at`, before the PI could start it.
pub(crate) fn note_early_pi_copy(at: EmulatedInstant, request: PiDmaRequest) {
    with_history(|history| history.copied_before_start(at, request));
}

/// The transfers that were waiting to start never will.
pub fn forget_early_pi_copies() {
    with_history(DeviceHistory::forget_early_copies);
}

/// The PI transfer just started is one of those, about to be recorded as
/// committed again.
pub(crate) fn note_start_after_early_pi_copy(request: &PiDmaRequest) {
    with_history(|history| history.started_after_copy(request));
}

#[inline]
fn with_history(act: impl FnOnce(&mut DeviceHistory)) {
    if KEEPING.with(Cell::get) {
        HISTORY.with(|history| {
            if let Some(history) = history.borrow_mut().as_deref_mut() {
                act(history);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rom::PiDeviceAddress;
    use crate::trace::DmaDirection;
    use crate::{PiDmaRequest, RdramAddr};

    fn at(cycle: u64) -> EmulatedInstant {
        EmulatedInstant::new(cycle)
    }

    fn pi(len: u32) -> DeviceTraceKind {
        DeviceTraceKind::PiDmaStarted(PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x1000),
            device: PiDeviceAddress::RomOffset(0x40),
            len,
        })
    }

    #[test]
    fn an_operation_keeps_its_start_and_completion() {
        let mut history = DeviceHistory::default();
        history.note(at(10), pi(8));
        history.note(at(15), DeviceTraceKind::RcpTaskStarted { needs_dp: true });
        history.note(at(30), DeviceTraceKind::PiBusyCleared);
        history.note(at(30), DeviceTraceKind::MiInterruptRaised(InterruptSource::Pi));
        history.note(at(31), DeviceTraceKind::MiInterruptRaised(InterruptSource::Vi));
        history.note(at(40), DeviceTraceKind::MiInterruptCleared(InterruptSource::Pi));
        history.note(at(41), pi(16));
        history.note(at(45), DeviceTraceKind::RcpTaskComplete(RcpTaskCompletion::Sp));
        history.note(at(46), DeviceTraceKind::RcpTaskStarted { needs_dp: false });
        history.note(at(50), DeviceTraceKind::RcpTaskComplete(RcpTaskCompletion::Dp));
        let pis = history.operations(OperationClass::Pi);
        let seen: Vec<_> = pis.iter().map(|op| (op.start, op.started, op.completed)).collect();
        assert_eq!(seen, [(pi(8), at(10), Some(at(30))), (pi(16), at(41), None)]);
        let tasks = history.operations(OperationClass::RcpTask);
        let ends: Vec<_> = tasks.iter().map(|task| (task.completed, task.dp_completed)).collect();
        assert_eq!(ends, [(Some(at(45)), Some(at(50))), (None, None)]);
        let edges: Vec<_> = history
            .interrupt_edges
            .iter()
            .map(|edge| (edge.at, edge.source, edge.raised))
            .collect();
        assert_eq!(
            edges,
            [(at(30), InterruptSource::Pi, true), (at(40), InterruptSource::Pi, false)]
        );
    }

    #[test]
    fn each_device_keeps_its_own_last_operations() {
        let mut history = DeviceHistory::default();
        history.note(at(1), DeviceTraceKind::RcpTaskStarted { needs_dp: false });
        for cycle in 2..102 {
            history.note(at(cycle), pi(cycle as u32));
            history.note(at(cycle), DeviceTraceKind::PiBusyCleared);
        }
        let pis = history.operations(OperationClass::Pi);
        assert_eq!(pis.len(), OPERATIONS_KEPT);
        assert_eq!(pis[0].started, at(70));
        assert_eq!(pis[31].completed, Some(at(101)));
        assert_eq!(history.operations(OperationClass::RcpTask).len(), 1);
    }

    #[test]
    fn an_early_copy_keeps_its_own_time_or_none() {
        let committed = |history: &mut DeviceHistory, request| {
            history.note(at(20), DeviceTraceKind::PiDmaStarted(request));
            history.started_after_copy(&request);
            history.note(at(20), DeviceTraceKind::PiBytesCommitted(request));
            history.note(at(30), DeviceTraceKind::PiBusyCleared);
            history.operations(OperationClass::Pi).back().map(|op| (op.started, op.bytes, op.completed))
        };
        let DeviceTraceKind::PiDmaStarted(request) = pi(8) else { unreachable!() };
        let mut history = DeviceHistory::default();
        history.copied_before_start(at(7), request);
        assert_eq!(committed(&mut history, request), Some((at(20), Some(at(7)), Some(at(30)))));
        // Its copy was not seen, so no time is claimed for it.
        assert_eq!(committed(&mut history, request), Some((at(20), None, Some(at(30)))));
        // The one after it lands its bytes while it runs.
        history.note(at(40), pi(8));
        history.note(at(44), DeviceTraceKind::PiBytesCommitted(request));
        assert_eq!(history.operations(OperationClass::Pi).back().unwrap().bytes, Some(at(44)));
        // Dropped times count only for the transfers that were waiting then.
        for _ in 0..=EARLY_COPIES_KEPT {
            history.copied_before_start(at(50), request);
        }
        history.forget_early_copies();
        history.copied_before_start(at(51), request);
        assert_eq!(committed(&mut history, request).unwrap().1, Some(at(51)));
    }
}
