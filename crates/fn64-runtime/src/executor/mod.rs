//! The single executor: one host thread, priority-ordered run queue,
//! stackful-coroutine `OSThread`s, libultra-faithful blocking
//! `osSendMesg`/`osRecvMesg`, and the ONE host-side event injection point
//! for external (SI/PI/VI-style) completions.
//!
//! See `docs/DESIGN.md` section 2 for the full design rationale (option
//! (b): "single executor + stackful coroutines") -- this module is that
//! recommendation's load-bearing implementation. Every design choice below
//! traces back to a specific rung's evidence, cited inline.

mod authority;
mod save_state;

pub use save_state::{ExecutorQuietSnapshot, ExecutorState};
pub use authority::{GuestKernel, HostKernel, KernelAuthority, KernelAuthorityEvidenceSnapshot};

use std::collections::{HashMap, HashSet};

use corosensei::CoroutineResult;

use crate::device::Cycles;
use crate::executor_census::ExecutorYieldCensus;
use crate::mesgqueue::{
    Mesg, MesgQueue, MesgQueueActivity, MesgQueueEvidenceSnapshot, RecvResult, SendPlacement,
    SendResult,
};
use crate::peripherals::Peripherals;
use crate::rdram::RdramAddr;
use crate::rsp::{OsTaskHeader, TaskLog};
use crate::si::PifModel;
use crate::thread::{
    CheckpointPreemption, GameThread, Priority, Resume, RunToken, SavedRcpInterruptMask,
    ThreadRcpInterruptMaskEvidenceSnapshot, ThreadState, Yield,
};
use crate::timer::{TimerWheel, TimerWheelEvidenceSnapshot};
use crate::trace::{QueueOpKind, SwitchReason, TaskKind, ThreadId, TraceKind, TraceLog};
use crate::vi::ViState;

/// `OS_EVENT_VI`, per the public libultra manual (`ultra64.h`'s documented
/// event-code table) -- verified against real NWXE call-site evidence too
/// (`aki-recomp/games/NWXE/profile.toml`'s rung-11 `osCreateViManager`
/// writeup: `osSetEventMesg(7, mq, &retraceMsg)`).
pub const OS_EVENT_VI: u32 = 7;

/// The last instruction of a translated checkpoint can update one clock register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cp0TimingWrite {
    Count(u32),
    Compare(u32),
}

/// The executor: the ONE place in this crate that (a) issues `RunToken`s,
/// (b) owns every `GameThread`'s state transitions, (c) owns every
/// `MesgQueue`'s registration and is the only mutator of blocked lists via
/// `MesgQueue`'s already-narrow API, and (d) is the sole entry point
/// external host events go through (`post_external_message`, below).
///
/// Per `docs/DESIGN.md` section 2's option (b) rationale: because this
/// struct is only ever driven from one host thread (nothing in this crate
/// spawns a `std::thread`), "resume coroutine B" and "coroutine A's last
/// rdram write" have a trivial sequential happens-before relationship. The
/// rung-18 failure mode -- a second host thread's recompiled code touching
/// shared rdram with no lock the scheduler can see -- has no
/// precondition here: there is no second host thread, full stop.
/// OSMesgQueue struct field offsets (libultra `include/ultra64/message.h`,
/// `OSMesgQueue`: `validCount` @ 0x08, `first` @ 0x0C, `msgCount` @ 0x10).
/// Guest code reads these DIRECTLY out of the struct via the `MQ_GET_COUNT`/
/// `MQ_IS_FULL`/`MQ_IS_EMPTY` macros (e.g. `IrqMgr_SendMesgToClients`'s
/// per-client `MQ_IS_FULL(client->queue)` gate) -- fn64 keeps the
/// authoritative queue state in its own `MesgQueue`, so those struct fields
/// MUST be mirrored back into rdram after every mutation or guest reads see
/// stale zeros (a never-initialized queue reads `validCount=0, msgCount=0`,
/// making `MQ_IS_FULL` = `0 >= 0` = ALWAYS TRUE -- the bug that silently
/// dropped every retrace forward to the scheduler and froze OoT after 1 swap).
const MQ_VALIDCOUNT_OFF: u32 = 0x08;
const MQ_FIRST_OFF: u32 = 0x0C;
const MQ_MSGCOUNT_OFF: u32 = 0x10;
/// Largest `msgCount` accepted when adopting a guest-created queue: libultra
/// takes an `s32`, and anything above this is a corrupt struct, not a queue.
const MAX_ADOPTED_QUEUE_CAPACITY: i32 = 0x1_0000;

/// Pointer-free registration state for the guest RDRAM buffer.
///
/// The legacy length-less registration API cannot truthfully supply a bound,
/// so it remains distinguishable from both absence and a measured length.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RdramRegistrationEvidenceSnapshot {
    Absent,
    LegacyUnbounded,
    Present { len: u64 },
}

/// Scheduler-visible metadata for one guest thread. `started` is retained
/// because stopping and restarting a never-resumed thread must deliver
/// `Resume::Start`, while restarting an established coroutine must not.
/// Native coroutine stack/continuation bytes are intentionally absent.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ThreadEvidenceSnapshot {
    pub id: ThreadId,
    pub priority: Priority,
    pub state: ThreadState,
    pub started: bool,
    pub rcp_interrupt_mask: ThreadRcpInterruptMaskEvidenceSnapshot,
}

/// One actual change of the executor's logically selected thread, delivered
/// immediately before the destination coroutine resumes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LogicalThreadSwitch {
    pub from: Option<ThreadId>,
    pub to: ThreadId,
    pub saved_rcp_interrupt_mask: SavedRcpInterruptMask,
}

/// Versioned timing policy for work performed by fn64's HostKernel adapter.
///
/// This is adapter behavior, not an N64 hardware-latency table. Versioning the
/// profile keeps later measured routes from silently changing already-bound
/// evidence.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HostKernelAdapterProfile {
    N64RecompLibultraV1,
}

/// Closed classes of work the HostKernel adapter may schedule.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HostKernelServiceClass {
    /// Service the SI level raised by direct-PIF terminate-boot completion.
    DirectPifSi,
}

impl HostKernelAdapterProfile {
    /// Evidence-calibrated adapter policy duration for one service class.
    ///
    /// The v1 direct-PIF value is derived from the reference route's 680-cycle
    /// completion-to-ack interval minus 144 cycles to the HostKernel
    /// acceptance boundary in the production AOT lane. It is neither a
    /// universal SI latency nor a universal MI service latency; later
    /// interrupt routes require their own validation.
    pub const fn service_cycles(self, class: HostKernelServiceClass) -> Cycles {
        match (self, class) {
            (Self::N64RecompLibultraV1, HostKernelServiceClass::DirectPifSi) => Cycles::new(536),
        }
    }
}

/// Complete pointer-free identity of one active HostKernel work item.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HostKernelWorkEvidenceSnapshot {
    pub profile: HostKernelAdapterProfile,
    pub service_class: HostKernelServiceClass,
    pub occurrence: crate::InterruptOccurrence,
    pub interrupted_thread: ThreadId,
    pub accepted_at: crate::EmulatedInstant,
    pub deadline: crate::EmulatedInstant,
}

/// Move-only proof that the active HostKernel work is due for service.
///
/// Preparing does not unblock guest execution. The ABI must first consume its
/// device-side acknowledgement authority, then commit this token.
#[derive(Debug)]
pub struct PreparedHostKernelWork {
    work: HostKernelWorkEvidenceSnapshot,
}

impl PreparedHostKernelWork {
    pub const fn evidence(&self) -> HostKernelWorkEvidenceSnapshot {
        self.work
    }
}

/// Proof that one exact HostKernel work item completed and guest execution may
/// resume.
#[derive(Debug, PartialEq, Eq)]
pub struct ServicedHostKernelWork {
    work: HostKernelWorkEvidenceSnapshot,
}

impl ServicedHostKernelWork {
    pub const fn evidence(&self) -> HostKernelWorkEvidenceSnapshot {
        self.work
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PendingResumeEvidenceSnapshot {
    pub thread: ThreadId,
    pub resume: Resume,
}

/// Queue operation or completed queue result suspended by `osStopThread` until
/// `osStartThread` restores the thread.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StoppedWaitKindEvidenceSnapshot {
    Recv {
        queue_addr: RdramAddr,
    },
    Send {
        queue_addr: RdramAddr,
        msg: Mesg,
        placement: SendPlacement,
    },
    CompletedResume(Resume),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct StoppedWaitEvidenceSnapshot {
    pub thread: ThreadId,
    pub wait: StoppedWaitKindEvidenceSnapshot,
}

/// Receipt for the executor's terminal host process-exit transition.
///
/// `detached_coroutines` counts started guest stacks that were still
/// suspended and therefore could not be force-unwound across their generated
/// C / `extern "C"` frames. Their allocations are intentionally left for the
/// operating system to reclaim at process exit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ProcessExitSummary {
    pub threads: u32,
    pub detached_coroutines: u32,
}

/// Receipt for an in-process session teardown and full executor reset.
///
/// `reclaimed_coroutines` counts started, unfinished guest stacks whose native
/// `corosensei` stacks were reclaimed via `force_reset` without unwinding
/// across non-unwind foreign frames.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionTeardownSummary {
    pub threads: u32,
    pub reclaimed_coroutines: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutorQueueEvidenceSnapshot {
    pub address: RdramAddr,
    pub queue: MesgQueueEvidenceSnapshot,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EventRegistrationEvidenceSnapshot {
    pub event: u32,
    pub queue_addr: RdramAddr,
    pub msg: Mesg,
}

/// Whether a snapshot was observed between scheduling steps or while a
/// coroutine held the sole run token. `Active` identifies the owner honestly;
/// it does not pretend to encode that coroutine's native continuation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExecutorRunningEvidenceSnapshot {
    Quiescent,
    Active(ThreadId),
}

/// Owner-local, pointer-free projection of executor control state.
///
/// This fixed-cycle evidence schema omits only opaque native coroutine
/// continuations and diagnostic traces; suspended queue operations and
/// completed queue results held by stopped threads are projected in
/// `stopped_waits`. [`Executor::control_evidence_snapshot`] validates
/// cross-owner scheduler invariants before producing this value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutorControlEvidenceSnapshot {
    pub kernel_authority: KernelAuthorityEvidenceSnapshot,
    pub rdram: RdramRegistrationEvidenceSnapshot,
    /// Canonical ascending `ThreadId` order.
    pub threads: Vec<ThreadEvidenceSnapshot>,
    /// Exact scheduling order; unlike map-owned families, this is not sorted.
    pub run_queue: Vec<ThreadId>,
    /// Canonical ascending `ThreadId` order.
    pub pending_resumes: Vec<PendingResumeEvidenceSnapshot>,
    /// Canonical ascending `ThreadId` order.
    pub stopped_waits: Vec<StoppedWaitEvidenceSnapshot>,
    /// Canonical ascending `ThreadId` order. Blocked threads unlinked when
    /// `osCreateMesgQueue` re-initialized their queue remain waiting without
    /// belonging to any active queue.
    pub orphaned_waits: Vec<StoppedWaitEvidenceSnapshot>,
    /// Canonical ascending guest-address order.
    pub queues: Vec<ExecutorQueueEvidenceSnapshot>,
    pub timers: TimerWheelEvidenceSnapshot,
    /// Canonical ascending event-code order.
    pub event_table: Vec<EventRegistrationEvidenceSnapshot>,
    pub running: ExecutorRunningEvidenceSnapshot,
    /// The thread that keeps the CPU unless a higher priority is dispatched.
    pub continuing: Option<ThreadId>,
    /// The continuing thread checkpointed with every interrupt masked, so it
    /// keeps the CPU over higher priorities too.
    pub continuing_masked: bool,
    pub host_kernel_work: Option<HostKernelWorkEvidenceSnapshot>,
    pub sim_time: u64,
    pub os_time_bias: u64,
    pub cp0_count: u32,
    pub cp0_count_phase: u8,
    pub cp0_compare: u32,
    pub cp0_timer_pending: bool,
}

/// A corrupt executor relationship that would make control-state evidence
/// ambiguous. These are structural bugs, never legitimate guest outcomes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExecutorControlInvariantError {
    UncommittedTimeTarget(crate::EmulatedInstant),
    RunQueueUnknownThread(ThreadId),
    DuplicateRunQueueThread(ThreadId),
    RunQueueThreadNotRunnable(ThreadId, ThreadState),
    RunnableThreadMissingFromRunQueue(ThreadId),
    RunningUnknownThread(ThreadId),
    RunningThreadStateMismatch(ThreadId, ThreadState),
    RunningThreadNeverStarted(ThreadId),
    RunningThreadQueued(ThreadId),
    RunningThreadHasPendingResume(ThreadId),
    RunningStateWithoutOwner(ThreadId),
    MultipleRunningThreads(ThreadId, ThreadId),
    WaiterUnknownThread(ThreadId),
    DuplicateWaiterThread(ThreadId),
    ReceiverWaiterStateMismatch(ThreadId, ThreadState),
    SenderWaiterStateMismatch(ThreadId, ThreadState),
    BlockedThreadMissingWaiter(ThreadId),
    OrphanedWaitCompletedResume(ThreadId),
    OrphanedWaitNeverStarted(ThreadId),
    OrphanedWaitUnknownQueue(ThreadId, RdramAddr),
    SuspendedWaitThreadNotStopped(ThreadId),
    PendingResumeUnknownThread(ThreadId),
    PendingResumeThreadNotRunnable(ThreadId, ThreadState),
    PendingResumeThreadNotQueued(ThreadId),
    StartResumeForStartedThread(ThreadId),
    NeverStartedRunnableThreadMissingStart(ThreadId),
    LiveThreadHasRetiredRcpInterruptMask(ThreadId),
    DeadThreadHasLiveRcpInterruptMask(ThreadId),
    HostKernelWorkWhileGuestRunning(ThreadId),
    HostKernelWorkUnknownThread(ThreadId),
    HostKernelWorkDeadThread(ThreadId),
    ContinuingThreadNotQueued(ThreadId),
    ContinuingThreadNotFirstInBand(ThreadId),
}

#[derive(Clone, Copy)]
enum StoppedQueueWait {
    Recv(RdramAddr),
    Send(RdramAddr, Mesg, SendPlacement),
    CompletedResume(Resume),
}

impl StoppedQueueWait {
    fn evidence_snapshot(self) -> StoppedWaitKindEvidenceSnapshot {
        match self {
            Self::Recv(queue_addr) => StoppedWaitKindEvidenceSnapshot::Recv { queue_addr },
            Self::Send(queue_addr, msg, placement) => StoppedWaitKindEvidenceSnapshot::Send {
                queue_addr,
                msg,
                placement,
            },
            Self::CompletedResume(resume) => {
                StoppedWaitKindEvidenceSnapshot::CompletedResume(resume)
            }
        }
    }
}

/// Whether a host ABI entry point or host device fault has stopped this
/// executor's session.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum GuestCrashState {
    #[default]
    Running,
    Crashed { thread: ThreadId },
    HostFault,
}

#[derive(Default)]
pub struct Executor {
    /// Immutable boot-selected owner of interrupt-to-message delivery.
    kernel_authority: KernelAuthority,
    /// Base of the one process-wide rdram buffer, set once at boot via
    /// `set_rdram_base`. Held so queue mutations can mirror `validCount`/
    /// `first`/`msgCount` back into each `OSMesgQueue`'s real rdram struct
    /// (see `MQ_*_OFF` above) -- guest code reads those fields directly.
    /// `None` until set (tests that never boot a real rdram just skip the
    /// mirror, which is correct: there is no guest struct to keep in sync).
    rdram_base: Option<*mut u8>,
    /// Attributed publication hook for [`Self::mirror_queue_to_rdram`].
    ///
    /// The mirror writes the guest's `OSMesgQueue` through a raw pointer, so
    /// no view type attributes it. An `OSMesgQueue` may sit inside a watched
    /// executable range, where an undeclared write fails the next dispatch as
    /// an "unjournaled executable mutation". The host that owns the writer
    /// channels installs this; `fn64-runtime` does not depend on the
    /// recompiler crate in production, so the call cannot be made directly.
    ///
    /// This publishes rather than merely observing: the host must open its
    /// child writer transaction BEFORE the bytes become visible and commit it
    /// before returning, so a notification issued after a raw write cannot
    /// express it. Arguments are the physical RDRAM offset and the bytes in
    /// GUEST byte order. Returning `false` means the host declined (no live
    /// program, or out of range) and the caller must write the bytes itself.
    queue_mirror_publisher: Option<fn(u32, &[u8]) -> bool>,
    /// Byte length of the `rdram_base` allocation. Zero means "not yet
    /// registered"; the length-less legacy registration stores `usize::MAX`
    /// (no bounds enforcement). Default-derived as 0, which is fine: mirrors
    /// only run once a base is registered, and both registration paths set it.
    rdram_len: usize,
    /// `Box<GameThread>`, NOT a bare `GameThread` -- see `run_one_step`'s
    /// doc comment for the second block/wake defect this closes (the OoT
    /// Main-resume SIGBUS): a `GameThread`'s coroutine body can
    /// synchronously call back into `with_executor` and insert a NEW entry
    /// into this SAME map (spawning another thread) WHILE `run_one_step` is
    /// still holding a live `&mut GameThread` into it for the resume that's
    /// currently executing. A bare-`GameThread`-valued `HashMap` would move
    /// every existing value on a reallocating insert, invalidating that
    /// live reference (UB) -- boxing means a reallocation only ever moves
    /// `Box` HANDLES; each `GameThread` stays at a fixed heap address for
    /// its entire life, so a reference obtained by dereferencing its `Box`
    /// before the reentrant insert stays valid through and after it.
    threads: HashMap<ThreadId, Box<GameThread>>,
    /// The priority-ordered run queue: runnable thread ids. Re-sorted by
    /// priority (descending) whenever a thread becomes runnable, so
    /// `pick_next` is always "the highest-priority entry," matching
    /// libultra's documented thread-manager rule ("the highest priority
    /// runnable thread always runs" -- public libultra manual, Thread
    /// Manager section) cited in `docs/DESIGN.md` section 2.
    run_queue: Vec<ThreadId>,
    queues: HashMap<u32, MesgQueue>,
    stopped_waits: HashMap<ThreadId, StoppedQueueWait>,
    /// Blocked queue operations unlinked when `osCreateMesgQueue` replaced an
    /// active queue at the same address. Matching libultra's `osCreateMesgQueue`
    /// reset of `mtqueue`/`fullqueue`, these threads stay in `BlockedOnRecv` /
    /// `BlockedOnSend` and are not woken by future operations on the recreated
    /// queue, while retaining their wait for `osStopThread` / `osDestroyThread`.
    orphaned_waits: HashMap<ThreadId, StoppedQueueWait>,
    timers: TimerWheel,
    /// `osSetEventMesg`'s registration table (`docs/DESIGN.md` section 2:
    /// "a small EventTable... populated by osSetEventMesg_recomp"). Keyed
    /// by the libultra `OS_EVENT_*` code; value is the queue+message an
    /// external event posts, via the exact same `MesgQueue` API a guest
    /// `osSendMesg` would use -- see `post_external_message`, which is the
    /// ONE injection point both this table's automatic posts and any
    /// direct external post go through.
    event_table: HashMap<u32, (u32, Mesg)>,
    /// Currently-running thread, if any -- `None` only before the very
    /// first resume and after the whole run queue has gone idle.
    running: Option<ThreadId>,
    /// Most recently resumed logical thread. Unlike `running`, this survives
    /// a cooperative yield so A -> A is not misreported as a context switch.
    last_resumed_thread: Option<ThreadId>,
    /// What to resume a thread WITH the next time it's picked off the run
    /// queue (e.g. `Resume::Delivered(msg)` for a thread just woken by a
    /// message arrival). Populated by `wake_thread`/`handle_yield`,
    /// consumed by `run_one_step`. A thread absent from this map resumes
    /// with `Resume::Continue` (a plain scheduling-round resume, e.g. after
    /// `pause_self`).
    pending_resume: HashMap<ThreadId, Resume>,
    /// Monotonic CPU master-cycle clock. Advanced only by
    /// [`Self::advance_clock_to`], never by wall-clock reads or `osSetTime`.
    sim_time: crate::EmulatedInstant,
    /// A translated instruction checkpoint's requested clock position. The
    /// coroutine is already suspended when this is installed; the ABI
    /// orchestrator consumes it and walks every intervening device/timer
    /// deadline before any coroutine may resume.
    pending_time_target: Option<crate::EmulatedInstant>,
    // Survives consumption of the target while the ABI walks earlier deadlines
    // or waits for authoritative controller input.
    pending_cp0_write: Option<(crate::EmulatedInstant, Cp0TimingWrite)>,
    /// Where in the open checkpoint the guest wrote Compare, until the clock is
    /// there. Count reaching Compare before that is not a match.
    cp0_compare_write_at: Option<crate::EmulatedInstant>,
    /// Where in the open checkpoint the guest wrote Count on the block clock,
    /// until the clock reaches that cycle and installs the written value.
    cp0_count_write_at: Option<(crate::EmulatedInstant, u32)>,
    /// Wrapping offset applied to the half-rate master clock for libultra
    /// `OSTime`. This is the only state `osSetTime` changes.
    os_time_bias: u64,
    /// Always-on monotonic count of guest coroutine resumes. Unlike the
    /// optional diagnostic trace, release-boundary freshness can rely on this
    /// even when tracing is disabled or cleared.
    resume_epoch: u64,
    /// Explicitly-gated host diagnostic at this executor's sole coroutine
    /// resume/yield boundary. Its wall clock never participates in emulation.
    yield_census: ExecutorYieldCensus,
    /// Timing census only: the thread whose `InstructionCheckpoint` yield
    /// is pending resolution at the next resume. Set only while armed.
    census_checkpoint_yielder: Option<ThreadId>,
    /// The thread that held the CPU when it entered the scheduler without
    /// giving it up (a checkpoint, an accepted interrupt, a send or receive
    /// that did not block). It waits at the front of its priority band; see
    /// [`Self::requeue_continuing`].
    continuing: Option<ThreadId>,
    /// [`Self::continuing`] reached its checkpoint with interrupts masked:
    /// no interrupt could have switched threads, so it is dispatched next
    /// whatever became ready meanwhile. Meaningful only with `continuing`.
    continuing_interrupts_masked: bool,
    /// MIPS CP0 Count register. It advances by the same deterministic guest
    /// cycle delta as `sim_time`, but `osSetTime` does not rewrite it: the OS
    /// time base and the hardware free-running Count register are distinct
    /// state on real hardware.
    cp0_count: u32,
    /// Count increments once per two guest CPU cycles. Retaining the odd-cycle
    /// phase makes split checkpoint advances identical to one combined
    /// advance.
    cp0_count_phase: u8,
    /// CP0 Compare and its level-sensitive IP7 latch. Equality raises the
    /// latch; only a Compare write clears it.
    cp0_compare: u32,
    cp0_timer_pending: bool,
    /// At most one interrupt-service adapter operation may own the CPU.
    /// While present, no guest coroutine can acquire a `RunToken`.
    host_kernel_work: Option<HostKernelWorkEvidenceSnapshot>,
    /// Set once by [`Yield::GuestCrashed`]; never cleared on this executor.
    guest_crash: GuestCrashState,
    /// Cumulative OS_EVENT_VI ticks `advance_time` has fired since boot.
    /// A COUNT, never a rate: rates need wall-clock, which this crate does not
    /// have by design. `fn64-abi` pairs it with `Instant` (ROADMAP R5 probe 3).
    retrace_ticks_fired: u64,
    trace: TraceLog,
    /// VI/SI/RSP host-side hardware-model state -- see `peripherals.rs`'s
    /// module doc for why these are grouped separately from this struct's
    /// own scheduling/queue/timer state. `Executor`'s own VI/SI/RSP-named
    /// methods (below) are thin delegations to this field, so
    /// `fn64-abi`'s call sites are unaffected by this split.
    peripherals: Peripherals,
}

/// The single, explicit host-side injection point external completions
/// (SI/PI/VI-style) enter through. See module doc and `docs/DESIGN.md`
/// section 2's "VI/timer event delivery" / "SI/PI completion messages"
/// writeups: an external event "posts a message and returns to whatever
/// the CPU was doing" on real hardware -- it never itself executes as a
/// second runnable game thread. This enum is deliberately the ONLY
/// parameter shape `Executor::inject_event` accepts, so there is no second,
/// looser API (e.g. a raw `queue_addr, msg` pair with no named source) that
/// could bypass the intent of "structurally impossible to touch
/// queue/thread state from outside the executor" -- every legal injection
/// is a named, closed enum variant, reviewed as a whole here rather than
/// discoverable one ad hoc call site at a time.
#[derive(Copy, Clone, Debug)]
pub enum ExternalEvent {
    /// A libultra `OS_EVENT_*` code fired (SI/PI/VI/AI/etc.); looked up in
    /// the `EventTable` and posted through the same `MesgQueue` path a
    /// guest `osSendMesg` uses -- see `docs/DESIGN.md` section 2's
    /// "closing the asymmetry" paragraph: one code path, whether the
    /// sender is guest code or the host driver.
    OsEvent(u32),
    /// A direct post to a specific queue, for completions that aren't
    /// modeled as a libultra `OS_EVENT_*` code (e.g. a DMA controller with
    /// its own private completion queue). Still funneled through the same
    /// `deliver_or_block` logic as everything else.
    DirectPost { queue_addr: RdramAddr, msg: Mesg },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DeliverySource {
    OsEvent(u32),
    DirectPost,
    ViManager,
    Timer(ThreadId),
}

#[derive(Debug, PartialEq, Eq)]
enum DeliveryOutcome {
    Woke(ThreadId),
    Enqueued,
    Full,
}

fn census_delivery(queue_addr: RdramAddr, source: DeliverySource, outcome: &DeliveryOutcome) {
    if !fn64_diag::armed() {
        return;
    }
    const IDS: [[&str; 3]; 4] = [
        ["deliver.os_event.woke", "deliver.os_event.enqueued", "deliver.os_event.full"],
        ["deliver.direct.woke", "deliver.direct.enqueued", "deliver.direct.full"],
        ["deliver.vi_manager.woke", "deliver.vi_manager.enqueued", "deliver.vi_manager.full"],
        ["deliver.timer.woke", "deliver.timer.enqueued", "deliver.timer.full"],
    ];
    let column = match outcome {
        DeliveryOutcome::Woke(_) => 0,
        DeliveryOutcome::Enqueued => 1,
        DeliveryOutcome::Full => 2,
    };
    let queue = u64::from(queue_addr.offset());
    let (row, words) = match source {
        DeliverySource::OsEvent(code) => (0, [queue, u64::from(code)]),
        DeliverySource::DirectPost => (1, [queue, 0]),
        DeliverySource::ViManager => (2, [queue, 0]),
        DeliverySource::Timer(_) => (3, [queue, 0]),
    };
    let words: &[u64] = if row == 0 { &words } else { &words[..1] };
    fn64_diag::hit_words(fn64_diag::Kind::Message, IDS[row][column], words);
}

impl Executor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct an executor with one immutable interrupt-delivery owner.
    ///
    /// Guest-kernel callers must install a complete guest event/scheduler
    /// authority before running code; this constructor only makes the owner
    /// selection explicit and unreplaceable.
    pub fn new_with_kernel_authority(kernel_authority: KernelAuthority) -> Self {
        Self {
            kernel_authority,
            ..Self::default()
        }
    }

    pub fn kernel_authority_evidence_snapshot(&self) -> KernelAuthorityEvidenceSnapshot {
        self.kernel_authority.evidence_snapshot()
    }

    /// Select the [`KernelAuthority`] in place before guest boot while
    /// preserving pre-boot peripheral and trace configuration (such as
    /// attached controllers or trace sinks). Traps loudly if any executor
    /// control state or VI retrace event registration is already active so the
    /// single-owner RCP interrupt rule (`docs/DESIGN.md`) cannot change
    /// mid-session.
    pub fn set_kernel_authority_before_boot(&mut self, authority: KernelAuthority) {
        let mut expected = Self::new().control_evidence_snapshot();
        expected.kernel_authority = self.kernel_authority.evidence_snapshot();
        assert_eq!(
            self.control_evidence_snapshot(),
            expected,
            "configure_kernel_authority must be called before any guest thread, queue, event, timer, RDRAM registration, or time advance"
        );
        assert!(
            self.vi().retrace_target.is_none(),
            "configure_kernel_authority must be called before osViSetEvent registers a host VI retrace queue"
        );
        self.kernel_authority = authority;
    }

    /// Validate relationships distributed across the scheduler, queues, and
    /// pending-resume table. A failure means the executor has already entered
    /// a state its next scheduling operation cannot interpret unambiguously.
    pub fn validate_control_evidence_invariants(
        &self,
    ) -> Result<(), ExecutorControlInvariantError> {
        self.validate_teardown_invariants()?;
        let held = self
            .pending_cp0_write
            .map(|(at, _)| at)
            .or_else(|| self.cp0_count_write_at.map(|(at, _)| at));
        if let Some(target) = held.or(self.cp0_compare_write_at) {
            return Err(ExecutorControlInvariantError::UncommittedTimeTarget(target));
        }
        Ok(())
    }

    // The ABI can take a checkpoint target, stop at a missing SI poll,
    // then quit before the CP0 write completes. Shutdown discards that
    // write, but an unclaimed target or corrupt scheduler still blocks it.
    fn validate_teardown_invariants(&self) -> Result<(), ExecutorControlInvariantError> {
        if let Some(target) = self.pending_time_target {
            return Err(ExecutorControlInvariantError::UncommittedTimeTarget(target));
        }
        if let Some(work) = self.host_kernel_work {
            if let Some(running) = self.running {
                return Err(
                    ExecutorControlInvariantError::HostKernelWorkWhileGuestRunning(running),
                );
            }
            let Some(thread) = self.threads.get(&work.interrupted_thread) else {
                return Err(ExecutorControlInvariantError::HostKernelWorkUnknownThread(
                    work.interrupted_thread,
                ));
            };
            if thread.state() == ThreadState::Dead {
                return Err(ExecutorControlInvariantError::HostKernelWorkDeadThread(
                    work.interrupted_thread,
                ));
            }
        }
        if let Some(owner) = self.continuing {
            let Some(index) = self.run_queue.iter().position(|id| *id == owner) else {
                return Err(ExecutorControlInvariantError::ContinuingThreadNotQueued(owner));
            };
            let priority = self.thread_pri(owner);
            if self.run_queue[..index]
                .iter()
                .any(|id| self.threads.get(id).is_some_and(|t| t.priority == priority))
            {
                return Err(ExecutorControlInvariantError::ContinuingThreadNotFirstInBand(owner));
            }
        }
        let mut queued = HashSet::with_capacity(self.run_queue.len());
        for &id in &self.run_queue {
            let Some(thread) = self.threads.get(&id) else {
                return Err(ExecutorControlInvariantError::RunQueueUnknownThread(id));
            };
            if !queued.insert(id) {
                return Err(ExecutorControlInvariantError::DuplicateRunQueueThread(id));
            }
            if thread.state() != ThreadState::Runnable {
                return Err(ExecutorControlInvariantError::RunQueueThreadNotRunnable(
                    id,
                    thread.state(),
                ));
            }
        }

        let mut state_running = None;
        for (&id, thread) in &self.threads {
            match (thread.state(), thread.rcp_interrupt_mask_evidence()) {
                (ThreadState::Dead, ThreadRcpInterruptMaskEvidenceSnapshot::Live(_)) => {
                    return Err(
                        ExecutorControlInvariantError::DeadThreadHasLiveRcpInterruptMask(id),
                    );
                }
                (state, ThreadRcpInterruptMaskEvidenceSnapshot::Retired)
                    if state != ThreadState::Dead =>
                {
                    return Err(
                        ExecutorControlInvariantError::LiveThreadHasRetiredRcpInterruptMask(id),
                    );
                }
                _ => {}
            }
            match thread.state() {
                ThreadState::Runnable if !queued.contains(&id) => {
                    return Err(
                        ExecutorControlInvariantError::RunnableThreadMissingFromRunQueue(id),
                    );
                }
                ThreadState::Running => {
                    if let Some(first) = state_running.replace(id) {
                        return Err(ExecutorControlInvariantError::MultipleRunningThreads(
                            first, id,
                        ));
                    }
                }
                _ => {}
            }
        }

        match self.running {
            Some(id) => {
                let Some(thread) = self.threads.get(&id) else {
                    return Err(ExecutorControlInvariantError::RunningUnknownThread(id));
                };
                if thread.state() != ThreadState::Running {
                    return Err(ExecutorControlInvariantError::RunningThreadStateMismatch(
                        id,
                        thread.state(),
                    ));
                }
                if !thread.has_started() {
                    return Err(ExecutorControlInvariantError::RunningThreadNeverStarted(id));
                }
                if queued.contains(&id) {
                    return Err(ExecutorControlInvariantError::RunningThreadQueued(id));
                }
                if self.pending_resume.contains_key(&id) {
                    return Err(ExecutorControlInvariantError::RunningThreadHasPendingResume(id));
                }
                if state_running != Some(id) {
                    return Err(ExecutorControlInvariantError::RunningStateWithoutOwner(id));
                }
            }
            None => {
                if let Some(id) = state_running {
                    return Err(ExecutorControlInvariantError::RunningStateWithoutOwner(id));
                }
            }
        }

        let mut waiters = HashSet::new();
        for queue in self.queues.values() {
            let snapshot = queue.evidence_snapshot();
            for blocked in snapshot.blocked_receivers {
                let id = blocked.id;
                let Some(thread) = self.threads.get(&id) else {
                    return Err(ExecutorControlInvariantError::WaiterUnknownThread(id));
                };
                if !waiters.insert(id) {
                    return Err(ExecutorControlInvariantError::DuplicateWaiterThread(id));
                }
                if thread.state() != ThreadState::BlockedOnRecv {
                    return Err(ExecutorControlInvariantError::ReceiverWaiterStateMismatch(
                        id,
                        thread.state(),
                    ));
                }
            }
            for blocked in snapshot.blocked_senders {
                let id = blocked.id;
                let Some(thread) = self.threads.get(&id) else {
                    return Err(ExecutorControlInvariantError::WaiterUnknownThread(id));
                };
                if !waiters.insert(id) {
                    return Err(ExecutorControlInvariantError::DuplicateWaiterThread(id));
                }
                if thread.state() != ThreadState::BlockedOnSend {
                    return Err(ExecutorControlInvariantError::SenderWaiterStateMismatch(
                        id,
                        thread.state(),
                    ));
                }
            }
        }
        for (&id, &wait) in &self.orphaned_waits {
            let Some(thread) = self.threads.get(&id) else {
                return Err(ExecutorControlInvariantError::WaiterUnknownThread(id));
            };
            if !waiters.insert(id) {
                return Err(ExecutorControlInvariantError::DuplicateWaiterThread(id));
            }
            let queue_addr = match wait {
                StoppedQueueWait::Recv(queue_addr) => {
                    if thread.state() != ThreadState::BlockedOnRecv {
                        return Err(ExecutorControlInvariantError::ReceiverWaiterStateMismatch(
                            id,
                            thread.state(),
                        ));
                    }
                    queue_addr
                }
                StoppedQueueWait::Send(queue_addr, _, _) => {
                    if thread.state() != ThreadState::BlockedOnSend {
                        return Err(ExecutorControlInvariantError::SenderWaiterStateMismatch(
                            id,
                            thread.state(),
                        ));
                    }
                    queue_addr
                }
                StoppedQueueWait::CompletedResume(_) => {
                    return Err(ExecutorControlInvariantError::OrphanedWaitCompletedResume(
                        id,
                    ));
                }
            };
            if !thread.has_started() {
                return Err(ExecutorControlInvariantError::OrphanedWaitNeverStarted(id));
            }
            if !self.queues.contains_key(&queue_addr.offset()) {
                return Err(ExecutorControlInvariantError::OrphanedWaitUnknownQueue(
                    id, queue_addr,
                ));
            }
        }
        for (&id, thread) in &self.threads {
            if matches!(
                thread.state(),
                ThreadState::BlockedOnRecv | ThreadState::BlockedOnSend
            ) && !waiters.contains(&id)
            {
                return Err(ExecutorControlInvariantError::BlockedThreadMissingWaiter(
                    id,
                ));
            }
        }
        for &id in self.stopped_waits.keys() {
            if !self.threads.get(&id).is_some_and(|thread| {
                thread.state() == ThreadState::Stopped && thread.has_started()
            }) {
                return Err(ExecutorControlInvariantError::SuspendedWaitThreadNotStopped(id));
            }
        }

        for (&id, &resume) in &self.pending_resume {
            let Some(thread) = self.threads.get(&id) else {
                return Err(ExecutorControlInvariantError::PendingResumeUnknownThread(
                    id,
                ));
            };
            if thread.state() != ThreadState::Runnable {
                return Err(
                    ExecutorControlInvariantError::PendingResumeThreadNotRunnable(
                        id,
                        thread.state(),
                    ),
                );
            }
            if !queued.contains(&id) {
                return Err(ExecutorControlInvariantError::PendingResumeThreadNotQueued(
                    id,
                ));
            }
            if resume == Resume::Start && thread.has_started() {
                return Err(ExecutorControlInvariantError::StartResumeForStartedThread(
                    id,
                ));
            }
        }
        for (&id, thread) in &self.threads {
            if thread.state() == ThreadState::Runnable
                && !thread.has_started()
                && self.pending_resume.get(&id) != Some(&Resume::Start)
            {
                return Err(
                    ExecutorControlInvariantError::NeverStartedRunnableThreadMissingStart(id),
                );
            }
        }
        Ok(())
    }

    /// Capture deterministic executor-control evidence. Hash-owned families
    /// are canonicalized; behaviorally meaningful FIFO/run order is retained.
    /// Traces, host pointers, and native coroutine continuations are excluded.
    pub fn control_evidence_snapshot(&self) -> ExecutorControlEvidenceSnapshot {
        self.validate_control_evidence_invariants()
            .unwrap_or_else(|error| {
                panic!("Executor control evidence invariant failed: {error:?}")
            });

        let rdram = match (self.rdram_base, self.rdram_len) {
            (None, _) => RdramRegistrationEvidenceSnapshot::Absent,
            (Some(_), usize::MAX) => RdramRegistrationEvidenceSnapshot::LegacyUnbounded,
            (Some(_), len) => RdramRegistrationEvidenceSnapshot::Present {
                len: u64::try_from(len).expect("RDRAM length does not fit evidence width"),
            },
        };
        let mut threads: Vec<_> = self
            .threads
            .values()
            .map(|thread| ThreadEvidenceSnapshot {
                id: thread.id,
                priority: thread.priority,
                state: thread.state(),
                started: thread.has_started(),
                rcp_interrupt_mask: thread.rcp_interrupt_mask_evidence(),
            })
            .collect();
        threads.sort_by_key(|thread| thread.id);

        let mut pending_resumes: Vec<_> = self
            .pending_resume
            .iter()
            .map(|(&thread, &resume)| PendingResumeEvidenceSnapshot { thread, resume })
            .collect();
        pending_resumes.sort_by_key(|pending| pending.thread);

        let mut stopped_waits: Vec<_> = self
            .stopped_waits
            .iter()
            .map(|(&thread, &wait)| StoppedWaitEvidenceSnapshot {
                thread,
                wait: wait.evidence_snapshot(),
            })
            .collect();
        stopped_waits.sort_by_key(|entry| entry.thread);

        let mut orphaned_waits: Vec<_> = self
            .orphaned_waits
            .iter()
            .map(|(&thread, &wait)| StoppedWaitEvidenceSnapshot {
                thread,
                wait: wait.evidence_snapshot(),
            })
            .collect();
        orphaned_waits.sort_by_key(|entry| entry.thread);

        let mut queues: Vec<_> = self
            .queues
            .iter()
            .map(|(&address, queue)| ExecutorQueueEvidenceSnapshot {
                address: RdramAddr::from_offset(address),
                queue: queue.evidence_snapshot(),
            })
            .collect();
        queues.sort_by_key(|queue| queue.address.offset());

        let mut event_table: Vec<_> = self
            .event_table
            .iter()
            .map(
                |(&event, &(queue_addr, msg))| EventRegistrationEvidenceSnapshot {
                    event,
                    queue_addr: RdramAddr::from_offset(queue_addr),
                    msg,
                },
            )
            .collect();
        event_table.sort_by_key(|registration| registration.event);

        ExecutorControlEvidenceSnapshot {
            kernel_authority: self.kernel_authority.evidence_snapshot(),
            rdram,
            threads,
            run_queue: self.run_queue.clone(),
            pending_resumes,
            stopped_waits,
            orphaned_waits,
            queues,
            timers: self.timers.evidence_snapshot(),
            event_table,
            running: self.running.map_or(
                ExecutorRunningEvidenceSnapshot::Quiescent,
                ExecutorRunningEvidenceSnapshot::Active,
            ),
            continuing: self.continuing,
            continuing_masked: self.continuing_masked(),
            host_kernel_work: self.host_kernel_work,
            sim_time: self.sim_time.get(),
            os_time_bias: self.os_time_bias,
            cp0_count: self.cp0_count,
            cp0_count_phase: self.cp0_count_phase,
            cp0_compare: self.cp0_compare,
            cp0_timer_pending: self.cp0_timer_pending,
        }
    }

    pub fn peripherals_evidence_snapshot(&self) -> crate::PeripheralsEvidenceSnapshot {
        self.peripherals.evidence_snapshot()
    }

    pub fn trace(&self) -> &[crate::trace::TraceEvent] {
        self.trace.events()
    }

    pub fn set_trace_enabled(&mut self, enabled: bool) {
        self.trace.set_enabled(enabled);
    }

    /// Arm incremental crash-safe trace flushing -- see
    /// `TraceLog::set_sink_file`'s doc comment for why this exists (a
    /// SIGSEGV mid-boot must not lose the whole session's trace).
    pub fn set_trace_sink_file(&mut self, path: &str) -> std::io::Result<()> {
        self.trace.set_sink_file(path)
    }

    pub fn sim_time(&self) -> u64 {
        self.sim_time.get()
    }

    /// Consume the target produced by the most recent translated instruction
    /// checkpoint. This transient ownership must not survive into another
    /// scheduling step.
    pub fn take_pending_time_target(&mut self) -> Option<crate::EmulatedInstant> {
        self.pending_time_target.take()
    }

    /// Admit the sole HostKernel adapter operation at the current emulated
    /// instant and derive its deadline from a versioned typed profile.
    fn accept_host_kernel_work(
        &mut self,
        profile: HostKernelAdapterProfile,
        service_class: HostKernelServiceClass,
        occurrence: crate::InterruptOccurrence,
        interrupted_thread: ThreadId,
    ) -> HostKernelWorkEvidenceSnapshot {
        assert_eq!(
            self.kernel_authority.evidence_snapshot(),
            KernelAuthorityEvidenceSnapshot::HostKernel,
            "guest-kernel executors cannot admit HostKernel adapter work"
        );
        assert!(
            self.host_kernel_work.is_none(),
            "HostKernel adapter work is already active: {:?}",
            self.host_kernel_work
        );
        assert!(
            self.running.is_none(),
            "HostKernel work cannot be admitted while guest thread {:?} owns the run token",
            self.running
        );
        assert!(
            self.pending_time_target.is_none(),
            "HostKernel work cannot be admitted before the translated time target is consumed"
        );
        let thread = self
            .threads
            .get(&interrupted_thread)
            .unwrap_or_else(|| panic!("HostKernel work names unknown thread {interrupted_thread}"));
        assert_ne!(
            thread.state(),
            ThreadState::Dead,
            "HostKernel work names dead thread {interrupted_thread}"
        );
        match service_class {
            HostKernelServiceClass::DirectPifSi => assert_eq!(
                occurrence.source,
                crate::InterruptSource::Si,
                "direct-PIF SI work requires an SI occurrence"
            ),
        }
        let accepted_at = self.sim_time;
        assert!(
            accepted_at >= occurrence.at,
            "HostKernel accepted occurrence {:?} before it happened at {}",
            occurrence,
            occurrence.at
        );
        let deadline = accepted_at
            .checked_add(profile.service_cycles(service_class))
            .expect("HostKernel work deadline exceeds emulated time domain");
        let work = HostKernelWorkEvidenceSnapshot {
            profile,
            service_class,
            occurrence,
            interrupted_thread,
            accepted_at,
            deadline,
        };
        self.host_kernel_work = Some(work);
        work
    }

    /// Exact deadline of the active HostKernel operation, if any.
    pub fn host_kernel_work_deadline(&self) -> Option<crate::EmulatedInstant> {
        self.host_kernel_work.map(|work| work.deadline)
    }

    /// Seal the active work only after its typed deadline is due.
    pub fn prepare_due_host_kernel_work(&self) -> Option<PreparedHostKernelWork> {
        self.host_kernel_work
            .filter(|work| work.deadline <= self.sim_time)
            .map(|work| PreparedHostKernelWork { work })
    }

    /// Commit work after the ABI has acknowledged its exact device occurrence.
    pub fn commit_host_kernel_work(
        &mut self,
        prepared: PreparedHostKernelWork,
    ) -> ServicedHostKernelWork {
        assert!(
            self.sim_time >= prepared.work.deadline,
            "HostKernel work committed before deadline {} at {}",
            prepared.work.deadline,
            self.sim_time
        );
        assert_eq!(
            self.host_kernel_work,
            Some(prepared.work),
            "HostKernel work receipt was replayed or does not name the active occurrence"
        );
        // Exact interleaving closed (validated by 20+ consecutive race runs):
        // due work is prepared while the slot remains active -> the ABI
        // acknowledges that occurrence's MI level -> this consuming commit
        // clears the slot -> only then may the next guest RunToken be issued.
        // A resume attempted between acknowledgement and commit still sees
        // the active slot and traps in `run_one_step_with_thread_switch`.
        self.host_kernel_work = None;
        ServicedHostKernelWork {
            work: prepared.work,
        }
    }

    /// Preflight the coroutine ownership required by a process reset before
    /// any other process-global owner is mutated.
    pub fn preflight_process_reset(&self) {
        assert!(
            self.running.is_none(),
            "process reset cannot clear HostKernel work while a guest owns the run token"
        );
    }

    /// Clear non-architectural adapter work at a process-reset boundary.
    /// Device/reset ownership must separately clear the paired occurrence.
    pub fn clear_host_kernel_work_for_process_reset(
        &mut self,
    ) -> Option<HostKernelWorkEvidenceSnapshot> {
        self.preflight_process_reset();
        self.host_kernel_work.take()
    }

    /// Current libultra `OSTime`: CP0 Count-rate ticks plus the adjustable OS
    /// time-base offset. Device deadlines never consume this adjusted value.
    pub fn os_time(&self) -> crate::OsTime {
        crate::OsTime::from_master_cycles(Cycles::new(self.sim_time.get()))
            .wrapping_add(self.os_time_bias)
    }

    pub fn resume_epoch(&self) -> u64 {
        self.resume_epoch
    }

    /// Bounded host-only resume/yield census. Unarmed is a distinct value;
    /// callers must not interpret absent instrumentation as zero work.
    pub fn yield_census_snapshot(&self) -> crate::ExecutorYieldCensusSnapshot {
        self.yield_census.snapshot()
    }

    /// Allocation-free aggregate read for host-side interval attribution.
    pub fn yield_census_totals(&self) -> Option<crate::ExecutorYieldCensusTotals> {
        self.yield_census.totals()
    }

    /// Whether the independently gated yield census exists for this executor.
    pub fn yield_census_armed(&self) -> bool {
        self.yield_census.armed()
    }

    #[cfg(test)]
    fn arm_yield_census_for_test(&mut self) {
        self.yield_census = ExecutorYieldCensus::armed_for_test();
    }

    /// Cumulative OS_EVENT_VI retrace ticks fired since boot (ROADMAP R5
    /// probe 3). Pair with host wall-clock to get a rate -- this crate cannot,
    /// and must not, do that itself.
    pub fn retrace_ticks_fired(&self) -> u64 {
        self.retrace_ticks_fired
    }

    /// Adjust libultra's system-time base without moving monotonic hardware
    /// time, CP0 Count, or any already-armed device/timer deadline.
    pub fn set_os_time(&mut self, time: crate::OsTime) {
        let unadjusted = crate::OsTime::from_master_cycles(Cycles::new(self.sim_time.get())).get();
        self.os_time_bias = time.get().wrapping_sub(unadjusted);
    }

    pub fn cp0_count(&self) -> u32 {
        self.cp0_count
    }

    /// Half-rate phase paired with [`Self::cp0_count`]. Zero means the next
    /// CPU cycle does not advance Count; one means it completes the pending
    /// two-cycle Count interval.
    pub fn cp0_count_phase(&self) -> u8 {
        self.cp0_count_phase
    }

    fn checkpoint_target(&self, instructions: u32, stall_cycles: u32) -> crate::EmulatedInstant {
        self.sim_time
            .checked_add(Cycles::new(u64::from(instructions) + u64::from(stall_cycles)))
            .expect("translated instruction checkpoint overflows virtual time")
    }

    /// Bind the terminating MTC0 to the same completion instant as its yield.
    pub fn defer_cp0_write(&mut self, write: Cp0TimingWrite, instructions: u32, stall_cycles: u32) {
        assert!(instructions > 0 && self.pending_cp0_write.is_none());
        self.pending_cp0_write = Some((self.checkpoint_target(instructions, stall_cycles), write));
    }

    pub fn set_cp0_count(&mut self, count: u32) {
        self.cp0_count = count;
        self.cp0_count_phase = 0;
        self.cp0_count_write_at = None;
    }

    /// [`Self::set_cp0_count`] `cycles` into the checkpoint that the coroutine
    /// is about to yield. Cycles before `cycles` still advance the old Count;
    /// at `cycles` the written value installs with phase 0, and remaining
    /// cycles of the checkpoint advance from there.
    pub fn set_cp0_count_within_checkpoint(&mut self, count: u32, cycles: u32) {
        if cycles == 0 {
            self.set_cp0_count(count);
            return;
        }
        let at = self
            .sim_time
            .checked_add(Cycles::new(cycles.into()))
            .expect("a CP0 Count write overflows virtual time");
        self.cp0_count_write_at = Some((at, count));
    }

    /// Restore the CPU clock state captured at an external architectural
    /// handoff. Unlike [`Self::write_cp0_compare`], this is not an emulated
    /// MTC0 and therefore retains the captured IP7 latch.
    pub fn restore_cp0_clock(&mut self, count: u32, compare: u32, timer_pending: bool) {
        self.cp0_count = count;
        self.cp0_count_phase = 0;
        self.cp0_count_write_at = None;
        self.cp0_compare = compare;
        self.cp0_compare_write_at = None;
        self.cp0_timer_pending = timer_pending;
    }

    pub fn cp0_compare(&self) -> u32 {
        self.cp0_compare
    }

    /// MTC0 Compare both replaces the threshold and acknowledges IP7.
    pub fn write_cp0_compare(&mut self, compare: u32) {
        self.cp0_compare = compare;
        self.cp0_compare_write_at = None;
        self.cp0_timer_pending = false;
    }

    /// [`Self::write_cp0_compare`] `cycles` into the checkpoint that the
    /// coroutine is about to yield. Count gets there only when the checkpoint
    /// is charged, and passes the values in front of the write on its way. A
    /// Compare among those has to wait for Count to wrap.
    pub fn write_cp0_compare_within_checkpoint(&mut self, compare: u32, cycles: u32) {
        self.write_cp0_compare(compare);
        let at = self.sim_time.checked_add(Cycles::new(cycles.into()));
        self.cp0_compare_write_at = Some(at.expect("a CP0 Compare write overflows virtual time"));
    }

    pub fn cp0_timer_pending(&self) -> bool {
        self.cp0_timer_pending
    }

    /// Register the process-wide rdram base so queue mutations can mirror
    /// their `validCount`/`first`/`msgCount` back into the guest's real
    /// `OSMesgQueue` struct (see `MQ_*_OFF` and `rdram_base`'s field doc).
    ///
    /// # Safety
    /// `base` must point to the single live rdram buffer this executor's
    /// guest code runs against, valid for the executor's whole lifetime
    /// (the boot harness's one `rdram` Vec -- same buffer every shim already
    /// receives). Passing a dangling or wrong-sized base is UB, identical to
    /// the contract every `*_recomp` shim's `rdram` argument already carries.
    pub unsafe fn set_rdram_base(&mut self, base: *mut u8) {
        self.set_rdram_base_with_len(base, usize::MAX);
    }

    /// Like [`Self::set_rdram_base`], with the allocation's byte length so
    /// queue mirrors can bounds-check guest-supplied `OSMesgQueue*` addresses
    /// and fail loudly instead of writing out of bounds (a corrupt guest
    /// pointer used to SIGSEGV with no diagnosis).
    ///
    /// # Safety
    /// Same contract as [`Self::set_rdram_base`].
    pub unsafe fn set_rdram_base_with_len(&mut self, base: *mut u8, len: usize) {
        self.rdram_base = Some(base);
        self.rdram_len = len;
    }

    /// Install the attributed publication hook the `OSMesgQueue` mirror uses
    /// instead of its raw write. See [`Self::queue_mirror_publisher`].
    pub fn set_queue_mirror_publisher(&mut self, publish: fn(u32, &[u8]) -> bool) {
        self.queue_mirror_publisher = Some(publish);
    }

    /// Mirror a queue's live count/head into its rdram `OSMesgQueue` struct
    /// so guest `MQ_GET_COUNT`/`MQ_IS_FULL`/`MQ_IS_EMPTY` reads see truth.
    /// No-op if no rdram base is registered (unit tests) or the queue isn't
    /// known. `msgCount` (capacity) is written too, defending against a
    /// guest that reads it before libultra's real `osCreateMesgQueue` would
    /// have set it -- our `create_mesg_queue` shim replaces that function.
    fn mirror_queue_to_rdram(&self, mq_addr: RdramAddr) {
        let Some(base) = self.rdram_base else { return };
        let Some(queue) = self.queues.get(&mq_addr.offset()) else {
            return;
        };
        let valid = queue.valid_count() as i32;
        let first = queue.first_index() as i32;
        let msgcount = queue.capacity() as i32;
        // Same KSEG0-relative translation MEM_W uses: RdramAddr::offset() is
        // already the physical rdram byte offset, so write straight there in
        // native byte order (matching the recomp's `*(int32_t*)` MEM_W).
        let struct_start = self.queue_struct_start(mq_addr, "OSMesgQueue mirror");
        // Declare the write. This mirror bypasses `RdramViewMut`/`RdramPtr`
        // and writes the allocation through a raw pointer, so nothing else
        // attributes it -- and an OSMesgQueue can sit inside a watched
        // executable range, which is not a guest bug: the linker is free to
        // place queue objects anywhere in the image.
        //
        // Undeclared, it reads as memory changing under the recompiler and
        // fails the next dispatch as "unjournaled executable mutation". WM2000
        // has a queue at guest 0x8009b0b0, so mirroring its `validCount` of 1
        // wrote logical byte 0x0009b0b3 (native `01 00 00 00`, and storage
        // offset o is logical o^3) and killed the route at ~1.18M steps.
        //
        // `HostAbi` is the correct channel and the sibling raw mirror --
        // fn64-abi's scheduler running-thread mirror -- already declares
        // exactly this way.
        //
        // The three fields are CONTIGUOUS (0x08, 0x0c, 0x10), so this is one
        // 12-byte update, not three 4-byte ones. Publishing it as a single
        // span is both more truthful -- guest code never observes a partial
        // mirror, every call site rewrites all three -- and what lets the
        // publication commit as one child writer transaction. Three separate
        // declarations would each have to be committed before the next
        // ordering boundary, and the mirror runs while a host transaction is
        // already open.
        //
        // Bytes go out in GUEST order. Native `to_ne_bytes` at storage offset
        // `o` and guest-order `to_be_bytes` at logical `o` are the same bytes:
        // logical `a` lives at storage `a ^ 3`, and within one aligned word
        // that XOR is exactly the little-endian-host byte reversal.
        let mut bytes = [0u8; 12];
        bytes[0..4].copy_from_slice(&valid.to_be_bytes());
        bytes[4..8].copy_from_slice(&first.to_be_bytes());
        bytes[8..12].copy_from_slice(&msgcount.to_be_bytes());
        let start = u32::try_from(struct_start + MQ_VALIDCOUNT_OFF as usize)
            .expect("an in-bounds OSMesgQueue lies in the 32-bit RDRAM domain");
        debug_assert_eq!(MQ_FIRST_OFF, MQ_VALIDCOUNT_OFF + 4);
        debug_assert_eq!(MQ_MSGCOUNT_OFF, MQ_VALIDCOUNT_OFF + 8);

        // The publisher opens its child writer transaction BEFORE the bytes
        // become visible and commits it before returning, which is why it
        // writes rather than merely being told about a write that already
        // happened. It declines (`false`) when there is no journal to declare
        // to; then the raw write below is all that is needed.
        if let Some(publish) = self.queue_mirror_publisher {
            if publish(start, &bytes) {
                return;
            }
        }
        // SAFETY: `base` is the one registered process RDRAM allocation and
        // the bounds assert above proved this span lies inside it.
        unsafe {
            let write = |off: u32, val: i32| {
                let o = struct_start + off as usize;
                std::ptr::copy_nonoverlapping(val.to_ne_bytes().as_ptr(), base.add(o), 4);
            };
            write(MQ_VALIDCOUNT_OFF, valid);
            write(MQ_FIRST_OFF, first);
            write(MQ_MSGCOUNT_OFF, msgcount);
        }
    }

    // ---- OSThread lifecycle -------------------------------------------

    /// Compatibility constructor for a captured/bootstrap coroutine whose
    /// live MI mask was zero. This is not the generic `osCreateThread` path:
    /// that caller must use [`Self::create_thread_with_saved_rcp_interrupt_mask`]
    /// and explicitly supply its creation-time contract.
    pub fn create_thread(
        &mut self,
        id: ThreadId,
        priority: Priority,
        body: impl FnOnce(&corosensei::Yielder<Resume, Yield>, Resume) + 'static,
    ) {
        self.create_thread_with_saved_rcp_interrupt_mask(
            id,
            priority,
            SavedRcpInterruptMask::from_bits(0)
                .expect("zero is a valid captured bootstrap RCP interrupt mask"),
            body,
        );
    }

    /// Create a stopped coroutine with an explicit captured or creation-time
    /// RCP interrupt mask. The runtime deliberately has no all-enabled
    /// constant: the caller owning `osCreateThread` supplies that policy.
    pub fn create_thread_with_saved_rcp_interrupt_mask(
        &mut self,
        id: ThreadId,
        priority: Priority,
        rcp_interrupt_mask: SavedRcpInterruptMask,
        body: impl FnOnce(&corosensei::Yielder<Resume, Yield>, Resume) + 'static,
    ) {
        match self.guest_crash {
            GuestCrashState::Running => {}
            GuestCrashState::Crashed { thread } => {
                panic!(
                    "cannot create guest thread {id}: guest thread {thread} crashed this session; \
                     tear the session down first"
                );
            }
            GuestCrashState::HostFault => {
                panic!(
                    "cannot create guest thread {id}: a host device fault stopped this session; \
                     tear the session down first"
                );
            }
        }
        assert!(
            !self.threads.contains_key(&id),
            "osCreateThread: thread id {id} already exists"
        );
        self.threads.insert(
            id,
            Box::new(GameThread::new_with_saved_rcp_interrupt_mask(
                id,
                priority,
                rcp_interrupt_mask,
                body,
            )),
        );
    }

    /// The libultra `osStartThread` manual resumes a stopped thread; if the
    /// thread was stopped while waiting on a message queue, this coroutine
    /// model retries the suspended operation through `handle_yield` so it
    /// completes immediately when the queue can satisfy it or rejoins the
    /// priority-ordered wait queue otherwise. A thread stopped after wakeup
    /// (with a pending queue result) restores that exact `Resume` value.
    ///
    /// Returns whether the thread is now runnable; starting a live thread
    /// that is not stopped changes nothing.
    pub fn start_thread(&mut self, id: ThreadId) -> bool {
        let thread = self
            .threads
            .get_mut(&id)
            .unwrap_or_else(|| panic!("osStartThread: no such thread id {id}"));
        assert_ne!(
            thread.state(),
            ThreadState::Dead,
            "osStartThread: thread {id} was destroyed or returned"
        );
        // Public libultra `osStartThread` only schedules `OS_STATE_STOPPED`
        // threads; a live thread in any other state is left as it is. That
        // includes a waiting thread unlinked by `osCreateMesgQueue`, which
        // stays parked until explicitly stopped or destroyed, and a second
        // start of a thread that is already runnable or blocked.
        if self.orphaned_waits.contains_key(&id) || thread.state() != ThreadState::Stopped {
            return false;
        }
        if let Some(wait) = self.stopped_waits.remove(&id) {
            match wait {
                StoppedQueueWait::Recv(mq_addr) => {
                    self.handle_yield(
                        id,
                        Yield::BlockOnRecv {
                            mq_addr,
                            may_block: true,
                        },
                    );
                    return self.threads[&id].state() == ThreadState::Runnable;
                }
                StoppedQueueWait::Send(mq_addr, msg, placement) => {
                    self.handle_yield(
                        id,
                        Yield::BlockOnSend {
                            mq_addr,
                            msg,
                            may_block: true,
                            jam: placement == SendPlacement::Head,
                        },
                    );
                    return self.threads[&id].state() == ThreadState::Runnable;
                }
                StoppedQueueWait::CompletedResume(resume) => {
                    self.pending_resume.insert(id, resume);
                    thread.set_state(ThreadState::Runnable);
                    self.run_queue.push(id);
                    self.sort_run_queue();
                    return true;
                }
            }
        }
        if !thread.has_started() {
            self.pending_resume.insert(id, Resume::Start);
        }
        thread.set_state(ThreadState::Runnable);
        self.run_queue.push(id);
        self.sort_run_queue();
        true
    }

    /// `osSetThreadPri(t, pri)`. Re-sorts the run queue if the thread is
    /// currently runnable, so a priority change takes effect on the very
    /// next scheduling decision -- matching libultra's documented
    /// immediate-effect semantics (raising a blocked/runnable thread's
    /// priority above the running thread's preempts it at the next
    /// yield/scheduling point).
    pub fn set_thread_pri(&mut self, id: ThreadId, priority: Priority) {
        let thread = self
            .threads
            .get_mut(&id)
            .unwrap_or_else(|| panic!("osSetThreadPri: no such thread id {id}"));
        thread.priority = priority;
        self.sort_run_queue();
    }

    pub fn thread_pri(&self, id: ThreadId) -> Priority {
        self.threads
            .get(&id)
            .unwrap_or_else(|| panic!("osGetThreadPri: no such thread id {id}"))
            .priority
    }

    /// Inspect the active thread's saved RCP interrupt mask.
    pub fn running_thread_saved_rcp_interrupt_mask(&self) -> Option<SavedRcpInterruptMask> {
        let id = self.running?;
        Some(
            self.threads
                .get(&id)
                .expect("running thread disappeared")
                .saved_rcp_interrupt_mask(),
        )
    }

    /// Whether any logical OSThread has been registered in this process.
    pub fn has_registered_threads(&self) -> bool {
        !self.threads.is_empty()
    }

    /// Replace the active thread's saved RCP interrupt mask and return its
    /// prior value. Calls outside a coroutine resume are ownership errors.
    pub fn replace_running_thread_saved_rcp_interrupt_mask(
        &mut self,
        mask: SavedRcpInterruptMask,
    ) -> SavedRcpInterruptMask {
        let id = self
            .running
            .expect("RCP interrupt mask update requires a running thread");
        self.threads
            .get_mut(&id)
            .expect("running thread disappeared")
            .replace_saved_rcp_interrupt_mask(mask)
    }

    /// `osDestroyThread(t)` / a thread's coroutine body returning. Removes
    /// it from the run queue and any blocked list it might be on.
    pub fn destroy_thread(&mut self, id: ThreadId) {
        self.remove_thread_from_waiters(id);
        self.stopped_waits.remove(&id);
        self.orphaned_waits.remove(&id);
        if let Some(thread) = self.threads.get_mut(&id) {
            thread.set_state(ThreadState::Dead);
            thread.retire_saved_rcp_interrupt_mask();
        }
        self.run_queue.retain(|t| *t != id);
        if self.continuing == Some(id) {
            self.continuing = None;
        }
        self.pending_resume.remove(&id);
        if self.running == Some(id) {
            self.running = None;
        }
        if self.last_resumed_thread == Some(id) {
            self.last_resumed_thread = None;
        }
    }

    /// Make this executor safe to drop at the terminal host process boundary.
    ///
    /// This is not guest thread destruction and does not resume guest code.
    /// The caller must be between scheduling steps (`running == None`) and
    /// must never use the executor again. Started, unfinished coroutine
    /// objects are detached so their `Drop` implementation cannot force an
    /// unwind through generated C and non-unwind ABI frames.
    pub fn prepare_process_exit(&mut self) -> ProcessExitSummary {
        // A crashed session or an active unwind may have left a thread holding
        // the run token or mid-update; skipping the invariants prevents a
        // double-panic abort and still detaches every unfinished coroutine.
        if self.guest_crash == GuestCrashState::Running && !std::thread::panicking() {
            assert!(
                self.running.is_none(),
                "Executor::prepare_process_exit cannot run while guest thread {:?} owns the run token",
                self.running
            );
            self.validate_teardown_invariants()
                .unwrap_or_else(|error| {
                    panic!("Executor::prepare_process_exit found corrupt scheduler state: {error:?}")
                });
        }
        let threads = u32::try_from(self.threads.len())
            .expect("Executor::prepare_process_exit thread count exceeds u32");
        let detached_coroutines = self
            .threads
            .values_mut()
            .map(|thread| usize::from(thread.detach_for_process_exit()))
            .sum::<usize>();
        self.threads.clear();
        self.run_queue.clear();
        self.running = None;
        self.continuing = None;
        self.pending_resume.clear();
        self.stopped_waits.clear();
        self.orphaned_waits.clear();
        self.last_resumed_thread = None;
        self.host_kernel_work = None;
        self.pending_cp0_write = None;
        self.cp0_count_write_at = None;
        ProcessExitSummary {
            threads,
            detached_coroutines: u32::try_from(detached_coroutines)
                .expect("Executor::prepare_process_exit detached count exceeds u32"),
        }
    }

    /// Verify that this executor is between scheduling steps and satisfies all
    /// control invariants required before tearing down a session.
    pub fn preflight_session_teardown(&self) {
        if self.guest_crash == GuestCrashState::Running && !std::thread::panicking() {
            assert!(
                self.running.is_none(),
                "Executor::teardown_and_reset cannot run while guest thread {:?} owns the run token",
                self.running
            );
            self.validate_teardown_invariants()
                .unwrap_or_else(|error| {
                    panic!("Executor::teardown_and_reset found corrupt scheduler state: {error:?}")
                });
        }
    }

    /// Tear down all guest threads and reset this executor to a pristine
    /// [`Executor::new`] state for in-process session switching.
    ///
    /// Started, unfinished guest coroutines have their native 8 MiB stacks
    /// reclaimed via `corosensei::Coroutine::force_reset` without unwinding
    /// across non-unwind FFI frames, and every scheduler, queue, timer, event,
    /// peripheral, clock, CP0, trace, and diagnostic field is replaced with a
    /// fresh default instance.
    ///
    /// Must be called only from the host between scheduling steps
    /// (`running == None`).
    ///
    /// # Safety
    ///
    /// The caller must guarantee that:
    ///
    /// 1. No external pointer into any suspended `GameThread`'s native stack
    ///    (such as a saved `Yielder` pointer or stack-allocated guest context)
    ///    will be dereferenced after this call.
    /// 2. No suspended `GameThread`'s stack holds a value whose `Drop`
    ///    implementation is required for memory safety.
    pub unsafe fn teardown_and_reset(&mut self) -> SessionTeardownSummary {
        self.preflight_session_teardown();
        let threads = u32::try_from(self.threads.len())
            .expect("Executor::teardown_and_reset thread count exceeds u32");
        let reclaimed_coroutines = self
            .threads
            .values_mut()
            .map(|thread| {
                // SAFETY: upheld by this method's safety contract.
                usize::from(unsafe { thread.reclaim_for_session_teardown() })
            })
            .sum::<usize>();
        *self = Self::new();
        SessionTeardownSummary {
            threads,
            reclaimed_coroutines: u32::try_from(reclaimed_coroutines)
                .expect("Executor::teardown_and_reset reclaimed count exceeds u32"),
        }
    }

    /// The libultra `osStopThread` manual removes a thread from its queue
    /// until it is explicitly restarted. A blocked coroutine retains the
    /// message operation that its eventual resume must complete.
    pub fn stop_thread(&mut self, id: ThreadId) {
        let state = self
            .threads
            .get(&id)
            .unwrap_or_else(|| panic!("osStopThread: no such thread id {id}"))
            .state();
        match state {
            ThreadState::Stopped => return,
            ThreadState::Dead => panic!("osStopThread: thread {id} is dead"),
            ThreadState::BlockedOnRecv | ThreadState::BlockedOnSend => {
                let wait = self.detach_queue_wait(id, state);
                assert!(
                    self.stopped_waits.insert(id, wait).is_none(),
                    "osStopThread: blocked thread {id} already has a suspended wait"
                );
            }
            ThreadState::Runnable | ThreadState::Running => {}
        }
        self.threads
            .get_mut(&id)
            .expect("osStopThread: target disappeared while detaching its wait")
            .set_state(ThreadState::Stopped);
        self.run_queue.retain(|t| *t != id);
        if self.continuing == Some(id) {
            self.continuing = None;
        }
        // Interleaving closed here: A is woken with a queue result
        // (`Delivered`, `SendUnblocked`, or `WouldBlock`), B stops A before A
        // resumes, then B restarts A. Removing the pending resume keeps the
        // invariant that `pending_resume` holds only runnable threads, while
        // preserving the completed queue result in `stopped_waits` ensures A's
        // coroutine receives its expected queue Resume (never `Continue`,
        // which panics `osRecvMesg_recomp`/`osSendMesg_recomp`/`osJamMesg_recomp`)
        // and does not lose an already-dequeued message.
        if let Some(resume) = self.pending_resume.remove(&id) {
            if matches!(
                resume,
                Resume::Delivered(_) | Resume::SendUnblocked | Resume::WouldBlock
            ) {
                assert!(
                    self.stopped_waits
                        .insert(id, StoppedQueueWait::CompletedResume(resume))
                        .is_none(),
                    "osStopThread: runnable thread {id} already has a suspended wait"
                );
            }
        }
        if self.running == Some(id) {
            self.running = None;
        }
    }

    fn detach_queue_wait(&mut self, id: ThreadId, state: ThreadState) -> StoppedQueueWait {
        // Stop after A parks and before another thread or a device uses the
        // queue. The queue must stop owning the wait before A can be restarted.
        let mut suspended = self.orphaned_waits.remove(&id).map(|wait| {
            match (wait, state) {
                (StoppedQueueWait::Recv(_), ThreadState::BlockedOnRecv)
                | (StoppedQueueWait::Send(_, _, _), ThreadState::BlockedOnSend) => wait,
                _ => panic!("osStopThread: mismatched orphaned waiter for blocked thread {id}"),
            }
        });
        for (&address, queue) in &mut self.queues {
            let sender = (state == ThreadState::BlockedOnSend && queue.has_blocked_senders())
                .then(|| {
                    queue
                        .evidence_snapshot()
                        .blocked_senders
                        .into_iter()
                        .find(|s| s.id == id)
                })
                .flatten();
            let roles = queue.remove_waiter(id);
            let address = RdramAddr::from_offset(address);
            let wait = match (roles.receivers, roles.senders, state, sender) {
                (0, 0, _, _) => continue,
                (1, 0, ThreadState::BlockedOnRecv, _) => StoppedQueueWait::Recv(address),
                (0, 1, ThreadState::BlockedOnSend, Some(sender)) => {
                    StoppedQueueWait::Send(address, sender.msg, sender.placement)
                }
                _ => panic!("osStopThread: mismatched waiters for blocked thread {id}"),
            };
            assert!(
                suspended.replace(wait).is_none(),
                "osStopThread: blocked thread {id} is on multiple queues"
            );
        }
        suspended.unwrap_or_else(|| panic!("osStopThread: blocked thread {id} has no waiter"))
    }

    fn remove_thread_from_waiters(&mut self, id: ThreadId) {
        // Interleaving closed here: thread A is parked on a queue, thread B
        // stops or destroys A, then a device/timer post reaches that queue.
        // Removing A from every queue-owned role before changing its state
        // prevents the later post from popping the stale id and making A
        // runnable again. One sweep covers recv and send waiters across every
        // queue, including any inconsistent duplicate that must not survive.
        for queue in self.queues.values_mut() {
            queue.remove_waiter(id);
        }
    }

    /// Census only: the resume after `yielder`'s checkpoint went to `next`.
    /// A handoff is an equal-priority thread taking the CPU while `yielder`
    /// is still runnable, observed after every intervening event committed.
    fn note_checkpoint_handoff(&self, yielder: ThreadId, next: ThreadId) {
        use crate::timing_census::{note, TimingEvent};
        let Some(y) = self.threads.get(&yielder) else {
            return;
        };
        let handoff = next != yielder
            && y.state() == ThreadState::Runnable
            && self.threads[&next].priority == y.priority;
        if handoff {
            note(self.sim_time, TimingEvent::CheckpointEqualPriorityHandoff);
        }
    }

    fn sort_run_queue(&mut self) {
        let threads = &self.threads;
        let continuing = self.continuing;
        // Descending priority, the continuing thread first in its band; the
        // stable sort keeps the rest in the order they became runnable, as
        // libultra's `__osEnqueueThread` inserts a thread behind every
        // thread of equal priority.
        self.run_queue.sort_by_key(|id| {
            (std::cmp::Reverse(threads[id].priority), Some(*id) != continuing)
        });
    }

    /// Re-queue a thread made runnable by a yield. The running thread entered
    /// the scheduler without giving up the CPU (a checkpoint, an accepted
    /// interrupt, a send or receive that did not block), so it keeps it:
    /// libultra never time-slices, and a thread runs until it blocks, yields,
    /// or a higher priority becomes ready (Programming Manual 6.2, 7.5). If a
    /// higher priority is dispatched first, [`Self::demote_preempted`] moves
    /// it behind its equal-priority peers, where libultra's preemption path
    /// enqueues it. Any other thread (a stopped waiter restarted by
    /// `osStartThread`) joins the back of its band.
    fn requeue_continuing(&mut self, id: ThreadId) {
        self.run_queue.push(id);
        self.continuing_interrupts_masked = false;
        if self.running == Some(id) {
            self.continuing = Some(id);
        }
        self.sort_run_queue();
    }

    /// Re-queue a thread suspended at an instruction checkpoint. With every
    /// interrupt masked it keeps the CPU even over a higher priority made
    /// ready by the time this checkpoint charged: the interrupt that would
    /// dispatch that thread is not taken until the guest unmasks it. The
    /// bootstrap context is excluded; it is never an `OSThread` a dispatch
    /// returns to, so its masked spin must not hold off the threads it
    /// started.
    fn requeue_checkpointed(&mut self, id: ThreadId, preemption: CheckpointPreemption) {
        self.requeue_continuing(id);
        self.continuing_interrupts_masked = self.continuing == Some(id)
            && match preemption {
                CheckpointPreemption::Interruptible => false,
                CheckpointPreemption::Masked => {
                    self.thread_pri(id) != crate::BOOTSTRAP_THREAD_PRIORITY
                }
                CheckpointPreemption::Held => true,
            };
    }

    /// Whether the running thread loses the CPU at the instruction it is
    /// about to run, given whether an interrupt could be taken there. The
    /// bootstrap context gives way to any thread, as at a checkpoint.
    pub fn switch_due(&self, interruptible: bool) -> bool {
        let (Some(running), Some(next)) = (self.running, self.run_queue.first()) else {
            return false;
        };
        let priority = self.thread_pri(running);
        self.threads[next].priority > priority
            && (interruptible || priority == crate::BOOTSTRAP_THREAD_PRIORITY)
    }

    /// Whether a runnable thread outranks the `OSThread` holding the CPU (the
    /// running thread, or between steps the one continuing). It is dispatched
    /// at that thread's next checkpoint where an interrupt could switch
    /// threads, so the CPU lane ends a slice early when the guest opens one.
    /// The bootstrap context yields at every checkpoint and holds no switch.
    pub fn running_thread_outranked(&self) -> bool {
        let Some(holder) = self.running.or(self.continuing) else {
            return false;
        };
        let Some(&next) = self.run_queue.first() else {
            return false;
        };
        let priority = self.thread_pri(holder);
        priority != crate::BOOTSTRAP_THREAD_PRIORITY && self.threads[&next].priority > priority
    }

    fn continuing_masked(&self) -> bool {
        self.continuing.is_some() && self.continuing_interrupts_masked
    }

    /// Settle [`Self::continuing`] as `next` is dispatched: a continuing
    /// thread passed over was preempted by a higher priority, so it
    /// re-enters its priority band at the back.
    fn demote_preempted(&mut self, next: ThreadId) {
        let Some(preempted) = self.continuing.take() else {
            return;
        };
        self.continuing_interrupts_masked = false;
        if preempted == next {
            return;
        }
        debug_assert!(
            self.thread_pri(next) > self.thread_pri(preempted),
            "only a higher priority passes over the continuing thread"
        );
        if let Some(index) = self.run_queue.iter().position(|id| *id == preempted) {
            self.run_queue.remove(index);
            self.run_queue.push(preempted);
            self.sort_run_queue();
        }
    }

    // ---- OSMesgQueue registration ---------------------------------------

    /// `osCreateMesgQueue(mq, msg, count)`. Always produces a genuinely
    /// empty `MesgQueue` (rung 12: `MesgQueue::new` is the only
    /// constructor and always starts with empty blocked lists -- see
    /// `mesgqueue.rs`'s module doc). Re-creating at an already-used address
    /// (the reference runtime's exact rung-12 failure surface: an
    /// un-reset queue struct at a reused address) always replaces the
    /// entry wholesale via this one path, never a partial field write.
    pub fn create_mesg_queue(&mut self, mq_addr: RdramAddr, capacity: usize) {
        if let Some(previous) = self
            .queues
            .insert(mq_addr.offset(), MesgQueue::new(capacity.max(1)))
        {
            // Public libultra `osCreateMesgQueue` resets `mtqueue` and
            // `fullqueue` to `&__osThreadTail`, unlinking any threads already
            // parked on `mq`. They stay waiting without belonging to the new
            // queue and will not be woken by future sends/recvs on `mq`.
            let snapshot = previous.evidence_snapshot();
            for blocked in snapshot.blocked_receivers {
                assert!(
                    self.orphaned_waits
                        .insert(blocked.id, StoppedQueueWait::Recv(mq_addr))
                        .is_none(),
                    "osCreateMesgQueue: thread {} already has an orphaned wait",
                    blocked.id
                );
            }
            for blocked in snapshot.blocked_senders {
                assert!(
                    self.orphaned_waits
                        .insert(
                            blocked.id,
                            StoppedQueueWait::Send(mq_addr, blocked.msg, blocked.placement),
                        )
                        .is_none(),
                    "osCreateMesgQueue: thread {} already has an orphaned wait",
                    blocked.id
                );
            }
        }
        // Initialize the guest's rdram struct (validCount=0, first=0,
        // msgCount=capacity) so a guest reading MQ_IS_FULL/MQ_GET_COUNT
        // before ever sending sees a correct empty-with-capacity queue,
        // not the stale zeros a never-mirrored struct would show.
        self.mirror_queue_to_rdram(mq_addr);
    }

    fn queue_mut(&mut self, mq_addr: RdramAddr) -> &mut MesgQueue {
        if !self.queues.contains_key(&mq_addr.offset()) {
            let adopted = self.adopt_untracked_queue(mq_addr);
            self.queues.insert(mq_addr.offset(), adopted);
            self.mirror_queue_to_rdram(mq_addr);
        }
        self.queues
            .get_mut(&mq_addr.offset())
            .expect("queue registered above")
    }

    /// Storage offset of the `OSMesgQueue` struct at `mq_addr`, proven
    /// word-aligned and wholly inside the registered RDRAM through `msgCount`.
    /// The counters are aligned native words; an unaligned or out-of-range
    /// pointer is a corrupt queue, not a queue.
    fn queue_struct_start(&self, mq_addr: RdramAddr, what: &str) -> usize {
        let start = mq_addr.offset() as usize;
        assert!(
            start % 4 == 0,
            "{what} at rdram offset {start:#x} is not word-aligned -- guest code handed \
             the executor a corrupt OSMesgQueue pointer",
        );
        assert!(
            start + MQ_MSGCOUNT_OFF as usize + 4 <= self.rdram_len,
            "{what} at rdram offset {start:#x} runs past the {:#x}-byte RDRAM allocation \
             -- guest code handed the executor a corrupt OSMesgQueue pointer",
            self.rdram_len,
        );
        start
    }

    /// The host-side queue for an `OSMesgQueue` the executor never saw
    /// created. libultra keeps a queue's capacity in the struct itself
    /// (`msgCount` @ 0x10), so it is read from guest memory rather than
    /// assumed: a struct only ever `bzero`'d reads 0 and stays zero-capacity
    /// (every NOBLOCK send full, every NOBLOCK recv empty -- OoT's
    /// `gAudioCtx.asyncLoadUnkMediumQueue` relies on that), and a struct built
    /// by a guest-run `osCreateMesgQueue` copy reads its real capacity. Without
    /// a registered RDRAM there is no struct to read (unit tests), so the queue
    /// is zero-capacity.
    fn adopt_untracked_queue(&self, mq_addr: RdramAddr) -> MesgQueue {
        let Some(base) = self.rdram_base else {
            return MesgQueue::zero_capacity();
        };
        let struct_start = self.queue_struct_start(mq_addr, "untracked OSMesgQueue");
        // SAFETY: `base` is the one registered process RDRAM allocation and the
        // bounds assert above proved both words lie inside it. Guest words are
        // stored in native order at their aligned offset (see the mirror).
        let read = |off: u32| unsafe {
            let mut word = [0u8; 4];
            let o = struct_start + off as usize;
            std::ptr::copy_nonoverlapping(base.add(o), word.as_mut_ptr(), 4);
            i32::from_ne_bytes(word)
        };
        let msg_count = read(MQ_MSGCOUNT_OFF);
        let valid_count = read(MQ_VALIDCOUNT_OFF);
        let first = read(MQ_FIRST_OFF);
        assert!(
            (0..=MAX_ADOPTED_QUEUE_CAPACITY).contains(&msg_count),
            "untracked OSMesgQueue at rdram offset {:#x} has msgCount {msg_count}; \
             a guest queue holds 0..={MAX_ADOPTED_QUEUE_CAPACITY} messages",
            mq_addr.offset(),
        );
        // The messages of a non-empty guest queue live in its guest `msg[]`
        // ring, which the host does not model; adopting the count alone would
        // lose them.
        assert_eq!(
            valid_count,
            0,
            "untracked OSMesgQueue at rdram offset {:#x} already holds {valid_count} \
             guest-queued message(s); a queue filled by guest-run libultra cannot be \
             handed to the host kernel",
            mq_addr.offset(),
        );
        if msg_count == 0 {
            return MesgQueue::zero_capacity();
        }
        // A drained guest queue keeps its ring head where the last receive
        // left it; the host continues from there rather than rewinding it.
        assert!(
            (0..msg_count).contains(&first),
            "untracked OSMesgQueue at rdram offset {:#x} has first {first} outside its \
             {msg_count}-message ring",
            mq_addr.offset(),
        );
        MesgQueue::empty_at(msg_count as usize, first as usize)
    }

    // ---- osSetEventMesg / external event injection ----------------------

    /// `osSetEventMesg(event, mq, msg)`.
    pub fn set_event_mesg(&mut self, event: u32, mq_addr: RdramAddr, msg: Mesg) {
        assert!(
            matches!(self.kernel_authority, KernelAuthority::HostKernel(_)),
            "osSetEventMesg: host event registration (event={event}) is disallowed while GuestKernel owns RCP interrupt delivery"
        );
        fn64_diag::hit_words(
            fn64_diag::Kind::Message,
            "register.os_event",
            &[u64::from(event), u64::from(mq_addr.offset())],
        );
        self.event_table.insert(event, (mq_addr.offset(), msg));
    }

    /// Whether a guest `osSetEventMesg(code, ..)` registration exists yet --
    /// used by host-driven event sources (VI retrace, SI DMA completion) to
    /// decide whether to actually post via `inject_event` or silently skip,
    /// matching real hardware where the interrupt fires either way but only
    /// has an observable effect once software has hooked it. See
    /// `advance_time`'s VI-retrace handling and `fn64-abi`'s
    /// `__osSiRawStartDma_recomp` for the two current callers.
    pub fn event_table_contains(&self, event: u32) -> bool {
        self.event_table.contains_key(&event)
    }

    /// Return the exact queue/message target registered for an OS event.
    /// Synchronous manager calls use this read-only view to validate that
    /// the queue they are about to block on is the event target that can
    /// wake them; accepting only the event code would permit a completion
    /// to post to a different queue and strand the caller forever.
    pub fn event_registration(&self, event: u32) -> Option<(RdramAddr, Mesg)> {
        self.event_table
            .get(&event)
            .map(|&(queue_offset, msg)| (RdramAddr::from_offset(queue_offset), msg))
    }

    /// THE single, explicit host-side injection point. Every SI/PI/VI/AI
    /// completion, and every fired timer (see `advance_time`), funnels
    /// through this same function -- see `ExternalEvent`'s doc comment and
    /// `docs/DESIGN.md` section 2's "closing the asymmetry" paragraph.
    /// Nothing outside `Executor` can reach `MesgQueue`'s blocked lists or
    /// `run_queue` at all (both are private fields; `MesgQueue` itself has
    /// no public raw-field-write path per rung 12's module doc), so this
    /// function is not merely "the recommended way in" -- it is
    /// structurally the ONLY way in, which is the rung-18 "bypass write"
    /// class made unrepresentable: there is no second function signature
    /// anywhere in this crate that a future caller could reach for instead.
    pub fn inject_event(&mut self, event: ExternalEvent) {
        let (queue_addr, msg, source) = match event {
            ExternalEvent::OsEvent(code) => {
                let (addr, msg) = *self.event_table.get(&code).unwrap_or_else(|| {
                    panic!("inject_event: OS_EVENT code {code} has no osSetEventMesg registration")
                });
                (
                    RdramAddr::from_offset(addr),
                    msg,
                    DeliverySource::OsEvent(code),
                )
            }
            ExternalEvent::DirectPost { queue_addr, msg } => {
                (queue_addr, msg, DeliverySource::DirectPost)
            }
        };
        self.deliver_or_enqueue(queue_addr, msg, source);
    }

    /// Post a synchronous CPU exception event when the guest registered one.
    /// Libultra permits fault/break events to be unregistered; in that case
    /// the faulted thread still stops, but there is no queue notification.
    /// Peripheral completion paths keep using [`Self::inject_event`] so a
    /// missing required registration remains loud there.
    pub fn inject_optional_os_event(&mut self, code: u32) -> bool {
        let Some(&(addr, msg)) = self.event_table.get(&code) else {
            return false;
        };
        self.deliver_or_enqueue(
            RdramAddr::from_offset(addr),
            msg,
            DeliverySource::OsEvent(code),
        );
        true
    }

    /// Advance only the monotonic emulated clock and time-driven core state.
    /// Device and OS-event delivery are deliberately separate: the ABI time
    /// authority first moves this clock, then commits device events, then
    /// calls [`Self::commit_due_time_events`] for OS timers. A translated
    /// The ABI consumes a translated instruction checkpoint's target before
    /// calling this operation while its coroutine remains suspended, closing
    /// the path-dependent timer-before-device ordering that existed when the
    /// checkpoint called `advance_time` directly.
    pub fn advance_clock_to(&mut self, now: u64) {
        assert!(
            self.pending_time_target.is_none(),
            "Executor::advance_clock_to cannot bypass an uncommitted translated time target"
        );
        let now = crate::EmulatedInstant::new(now);
        if let Some((at, value)) = self.cp0_count_write_at {
            if now >= at {
                self.cp0_count_write_at = None;
                if at > self.sim_time {
                    self.advance_cp0_count_segment(at);
                }
                self.set_cp0_count(value);
                if now > self.sim_time {
                    self.advance_cp0_count_segment(now);
                }
            } else {
                self.advance_cp0_count_segment(now);
            }
        } else {
            self.advance_cp0_count_segment(now);
        }
        // Advance through the last cycle with the old registers. An IP7 match
        // on that cycle survives a Count write and is cleared by a Compare write.
        if let Some((at, write)) = self.pending_cp0_write {
            assert!(now <= at, "clock advanced past a pending CP0 write");
            if now == at {
                self.pending_cp0_write = None;
                match write {
                    Cp0TimingWrite::Count(value) => self.set_cp0_count(value),
                    Cp0TimingWrite::Compare(value) => self.write_cp0_compare(value),
                }
            }
        }
        self.peripherals
            .advance_transfer_paks_to(Cycles::new(now.get()));
        self.sim_time = now;
    }

    fn advance_cp0_count_segment(&mut self, now: crate::EmulatedInstant) {
        let elapsed = now
            .checked_duration_since(self.sim_time)
            .unwrap_or_else(|| {
                panic!(
                    "Executor::advance_clock_to: virtual time cannot move backward from {} to {now}",
                    self.sim_time.get()
                )
            })
            .get();
        let total_cycles = u64::from(self.cp0_count_phase)
            .checked_add(elapsed)
            .expect("CP0 Count phase overflow");
        let increments = total_cycles / 2;
        // From the state before this advance, the Count phase included.
        let to_first_match = self.cp0_increments_to_compare_match();
        let prior_phase = self.cp0_count_phase;
        self.cp0_count_phase = (total_cycles & 1) as u8;
        if increments != 0 {
            if increments >= to_first_match {
                self.cp0_timer_pending = true;
                if crate::timing_census::armed() {
                    // The first match lies within this advance, so it is
                    // at most `now` and cannot overflow.
                    let first = self.sim_time.get() + (2 * to_first_match - u64::from(prior_phase));
                    crate::timing_census::note_compare_matches(
                        crate::EmulatedInstant::new(first),
                        to_first_match,
                        increments,
                    );
                }
            }
            self.cp0_count = self.cp0_count.wrapping_add(increments as u32);
        }
        self.cp0_compare_write_at = self.cp0_compare_write_at.filter(|at| *at > now);
        self.sim_time = now;
    }

    /// Count increments until Count equals Compare; a full wrap when they
    /// are already equal, since the match is an edge, and when Count gets there
    /// before the instruction that wrote Compare.
    fn cp0_increments_to_compare_match(&self) -> u64 {
        const WRAP: u64 = 1 << 32;
        let distance = match self.cp0_compare.wrapping_sub(self.cp0_count) {
            0 => WRAP,
            distance => u64::from(distance),
        };
        match self.cp0_compare_write_at {
            Some(at) if self.cp0_count_increments_by(at) >= distance => distance + WRAP,
            _ => distance,
        }
    }

    fn cp0_count_increments_by(&self, at: crate::EmulatedInstant) -> u64 {
        let cycles = at.get().saturating_sub(self.sim_time.get());
        (u64::from(self.cp0_count_phase) + cycles) / 2
    }

    /// The earliest instant at which [`Self::advance_clock_to`] would latch
    /// the Compare interrupt from the current Count state, including any
    /// in-slice Count write queued by [`Self::set_cp0_count_within_checkpoint`].
    pub fn cp0_compare_match_instant(&self) -> crate::EmulatedInstant {
        const WRAP: u64 = 1 << 32;
        let cycles = 2 * self.cp0_increments_to_compare_match() - u64::from(self.cp0_count_phase);
        let before_write = self
            .sim_time
            .checked_add(Cycles::new(cycles))
            .expect("CP0 Compare match instant overflows virtual time");
        if let Some((at, value)) = self.cp0_count_write_at {
            if before_write <= at {
                return before_write;
            }
            let distance = match self.cp0_compare.wrapping_sub(value) {
                0 => WRAP,
                distance => u64::from(distance),
            };
            let increments = match self.cp0_compare_write_at {
                Some(cmp_at) if cmp_at > at && (cmp_at.get() - at.get()) / 2 >= distance => {
                    distance + WRAP
                }
                _ => distance,
            };
            return at
                .checked_add(Cycles::new(2 * increments))
                .expect("CP0 Compare match instant overflows virtual time");
        }
        before_write
    }

    /// The last instant up to which `thread`, spinning an idle loop that
    /// touches no state, may be charged in one checkpoint and still be
    /// indistinguishable from one checkpoint per iteration, as far as the
    /// executor's own state goes: no OS timer, HostKernel completion, or
    /// Compare match before it. The device fabric's deadlines are the ABI's
    /// to add. `None` when the next checkpoint could hand the CPU to another
    /// thread (a higher-priority runnable; a checkpoint never rotates equal
    /// priorities, see [`Self::requeue_continuing`]), when
    /// the compatibility retrace ticker -- which has no deadline query -- is
    /// armed, or when `thread` runs at an idle-drain priority and
    /// `host_skips_idle`: the host drain already skips that spin straight to the
    /// next device event, and a batch would end on an iteration boundary instead
    /// of on that event.
    pub fn idle_spin_horizon(
        &self,
        thread: ThreadId,
        host_skips_idle: bool,
    ) -> Option<crate::EmulatedInstant> {
        let horizon = self.event_horizon()?;
        let priority = self.thread_pri(thread);
        if host_skips_idle
            && crate::is_idle_drain_priority(priority, self.has_started_guest_thread())
        {
            return None;
        }
        if self
            .run_queue
            .iter()
            .any(|other| *other != thread && self.threads[other].priority > priority)
        {
            return None;
        }
        Some(horizon)
    }

    /// The earliest instant the executor's own state changes by itself: an OS
    /// timer, a HostKernel completion or the Compare match. `None` while the
    /// compatibility retrace ticker is armed, which cannot name its next tick.
    pub fn event_horizon(&self) -> Option<crate::EmulatedInstant> {
        if self.peripherals.retrace_armed() {
            return None;
        }
        [
            self.timers.next_deadline(),
            self.host_kernel_work_deadline(),
            Some(self.cp0_compare_match_instant()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Commit OS timers and compatibility-only executor retraces at the
    /// already-installed emulated instant. Integrated device notifications
    /// must be delivered before this method is called at a shared deadline.
    pub fn commit_due_time_events(&mut self) {
        let now = self.sim_time;
        let fired = self.timers.advance(now);
        for timer in fired {
            self.deliver_or_enqueue(
                timer.queue_addr,
                timer.msg,
                DeliverySource::Timer(timer.armed_by),
            );
        }
        // The retrace tick's OWN advance (RetraceSchedule::advance, whether
        // OS_EVENT_VI fired N times this call) is `Peripherals`' job; actual
        // message DELIVERY stays here, since only `Executor` can reach
        // `event_table`/`deliver_or_enqueue` (see `peripherals.rs`'s module
        // doc for why the event table itself is not a peripheral).
        if let Some(tick) = self.peripherals.advance_retrace(now.get()) {
            // Cumulative count of OS_EVENT_VI ticks the schedule has fired.
            // Counted here (not in Peripherals) because this is the seam that
            // knows a tick was really produced. Deliberately a COUNT and not a
            // rate: a rate needs wall-clock, and this crate is wall-clock-free
            // by design (DESIGN.md §1) -- fn64-abi correlates it against
            // Instant to answer R5 probe 3.
            for _ in 0..tick.event_vi_ticks {
                self.deliver_vi_retrace();
            }
        }
    }

    /// Test/compatibility convenience that commits the complete executor-only
    /// time model. Production integrated scheduling uses the split methods so
    /// device delivery structurally precedes OS timers on an equal cycle.
    /// Fires any due timers, posting each one's message through the exact
    /// same `deliver_or_enqueue` path `inject_event` uses -- per
    /// `docs/DESIGN.md` section 2, timer expiry is a host-side scheduling
    /// input, never a coroutine of its own. Also drives the VI retrace
    /// ticker (if armed via `arm_retrace`) -- a real VI interrupt "posts a
    /// message and returns to whatever the CPU was doing" (`docs/DESIGN.md`
    /// section 2's exact framing), which for `OS_EVENT_VI` means routing
    /// through the SAME `event_table`-registration path a guest
    /// `osSetEventMesg` call already populates (the `osCreateViManager`
    /// call site's `osSetEventMesg(7, mq, &retraceMsg)`, per
    /// `games/NWXE/profile.toml`'s rung-11 evidence cited in `vi.rs`) --
    /// never a second, VI-specific delivery path.
    pub fn advance_time(&mut self, now: u64) {
        self.advance_clock_to(now);
        self.commit_due_time_events();
    }

    /// Apply one VI retrace. The integrated `DeviceFabric` caller invokes
    /// this only after MI has latched; the standalone executor ticker has no
    /// MI owner. Pending VI state becomes
    /// current before either notification path can wake a guest thread.
    /// Returns whether manager-owned framebuffer, special-feature bits,
    /// black, fade, or repeat-line state changed at this V-blank; mode and
    /// scale changes are omitted. The integrated device path presents every
    /// field because field registers and retrace-seeded noise can change even
    /// when this high-level state does not. Callers must not use this partial
    /// manager delta as presentation admission authority.
    pub fn deliver_vi_retrace(&mut self) -> bool {
        let framebuffer_changed = self.peripherals.vi_latch_retrace();
        self.retrace_ticks_fired = self.retrace_ticks_fired.saturating_add(1);
        // An unregistered OS event is normal during early boot: the hardware
        // source still fires even though no queue is listening yet.
        if self.event_table.contains_key(&OS_EVENT_VI) {
            self.inject_event(ExternalEvent::OsEvent(OS_EVENT_VI));
        }
        // `osViSetEvent` owns a second VI-manager target independent of the
        // general OS_EVENT_VI table, and both fire on the same interrupt.
        if let Some((mq_offset, msg)) = self.peripherals.vi_manager_target_for_retrace() {
            self.deliver_or_enqueue(
                RdramAddr::from_offset(mq_offset),
                msg,
                DeliverySource::ViManager,
            );
        }
        framebuffer_changed
    }

    /// Arm the periodic VI retrace ticker at `interval` virtual-time units
    /// per field. See `vi.rs`'s `RetraceSchedule` doc -- not a hardware-
    /// accurate NTSC/PAL timing value, a host-chosen approximation.
    pub fn arm_retrace(&mut self, interval: u64) {
        self.peripherals.arm_retrace(interval);
    }

    // ---- VI (video interface) -------------------------------------------
    //
    // Thin delegations to `Peripherals` -- see `peripherals.rs`'s module doc.
    // No behavior lives here; every method's real implementation is on
    // `Peripherals`, unchanged from when it was this same method's own body.

    pub fn vi(&self) -> &ViState {
        self.peripherals.vi()
    }

    pub fn vi_set_mode(&mut self, mode_ptr: u32) {
        self.peripherals.vi_set_mode(mode_ptr);
    }

    pub fn vi_set_special_features(&mut self, features: u32) {
        self.peripherals.vi_set_special_features(features);
    }

    pub fn vi_set_y_scale(&mut self, scale: f32) {
        self.peripherals.vi_set_y_scale(scale);
    }

    pub fn vi_set_x_scale(&mut self, scale: f32) {
        self.peripherals.vi_set_x_scale(scale);
    }

    /// `osViSetEvent(mq, msg, retraceCount)` -- see `ViState::set_event`'s
    /// doc comment for why this is a separate delivery path from
    /// `osSetEventMesg`/`OS_EVENT_VI`.
    pub fn vi_set_event(&mut self, mq_addr: RdramAddr, msg: Mesg, retrace_count: u32) {
        assert!(
            matches!(self.kernel_authority, KernelAuthority::HostKernel(_)),
            "osViSetEvent: host VI retrace registration is disallowed while GuestKernel owns RCP interrupt delivery"
        );
        self.peripherals.vi_set_event(mq_addr, msg, retrace_count);
        fn64_diag::hit_words(
            fn64_diag::Kind::Message,
            "register.vi_manager",
            &[u64::from(mq_addr.offset()), u64::from(retrace_count)],
        );
    }

    pub fn vi_set_black(&mut self, active: bool) {
        self.peripherals.vi_set_black(active);
    }

    pub fn vi_set_fade(&mut self, active: bool, factor: u16) {
        self.peripherals.vi_set_fade(active, factor);
    }

    pub fn vi_set_repeat_line(&mut self, active: bool) {
        self.peripherals.vi_set_repeat_line(active);
    }

    /// `osViSwapBuffer(frameBufPtr)`. Returns the newly-current framebuffer
    /// address so the caller (the `fn64-abi` shim) can hand it straight to
    /// the harness's framebuffer-capture hook without a second lookup. Trace
    /// recording stays here (needs `sim_time`, an `Executor`-owned field --
    /// see `peripherals.rs`'s module doc).
    pub fn vi_swap_buffer(&mut self, frame_buf: RdramAddr) -> RdramAddr {
        self.peripherals.vi_swap_buffer(frame_buf);
        let sim_time = self.sim_time.get();
        self.trace.record(
            sim_time,
            TraceKind::TaskSubmit {
                task_kind: TaskKind::Graphics,
                ucode: frame_buf.offset(),
            },
        );
        frame_buf
    }

    // ---- SI/PIF (controller probe) ---------------------------------------

    pub fn pif(&self) -> &PifModel {
        self.peripherals.pif()
    }

    /// Feed a controller's live button/stick state for `port` -- the host side
    /// of the input seam. A subsequent `osContGetReadData` for that port
    /// reflects it. See `si::PifModel::set_input` / `peripherals.rs`.
    pub fn set_controller_input(&mut self, port: usize, input: crate::si::ContInput) {
        self.peripherals.set_controller_input(port, input);
    }

    pub fn set_controller_port_state(&mut self, port: usize, state: crate::si::PortState) {
        self.peripherals.set_controller_port_state(port, state);
        self.peripherals
            .advance_transfer_paks_to(Cycles::new(self.sim_time.get()));
    }

    pub fn attach_controller_pak(&mut self, port: usize, pak: crate::pfs::ControllerPak) {
        self.peripherals.attach_controller_pak(port, pak);
    }

    pub fn remove_accessory(&mut self, port: usize, insert: crate::si::SwapAccessory) {
        self.peripherals
            .remove_accessory(port, insert, self.sim_time);
    }

    pub fn insert_accessory(&mut self, port: usize) {
        self.peripherals.insert_accessory(port);
    }

    pub fn identify_controller(&mut self, port: usize) -> [u8; 3] {
        self.peripherals.identify_controller(port)
    }

    pub fn init_motor(&mut self, port: usize) -> Result<(), crate::si::RumbleError> {
        self.peripherals.init_motor(port)
    }

    pub fn retained_controller_pak(&self, port: usize) -> Option<&crate::pfs::ControllerPak> {
        self.peripherals.retained_controller_pak(port)
    }

    pub fn set_rumble_unlocked(&mut self, port: usize, unlocked: bool) {
        self.peripherals.set_rumble_unlocked(port, unlocked);
    }

    pub fn set_rumble(&mut self, port: usize, active: bool) -> Result<(), crate::si::RumbleError> {
        self.peripherals.set_rumble(port, active)
    }

    pub fn controller_pak(&self, port: usize) -> Option<&crate::pfs::ControllerPak> {
        self.peripherals.controller_pak(port)
    }

    pub fn controller_pak_mut(&mut self, port: usize) -> Option<&mut crate::pfs::ControllerPak> {
        self.peripherals.controller_pak_mut(port)
    }

    pub fn retained_controller_pak_mut(
        &mut self,
        port: usize,
    ) -> Option<&mut crate::pfs::ControllerPak> {
        self.peripherals.retained_controller_pak_mut(port)
    }

    pub fn transfer_pak(&self, port: usize) -> Option<&crate::transfer_pak::TransferPak> {
        self.peripherals.transfer_pak(port)
    }

    pub fn transfer_pak_mut(
        &mut self,
        port: usize,
    ) -> Option<&mut crate::transfer_pak::TransferPak> {
        self.peripherals.transfer_pak_mut(port)
    }

    pub fn insert_transfer_pak_cartridge(
        &mut self,
        port: usize,
        rom: Vec<u8>,
        ram: Option<Vec<u8>>,
    ) -> Result<(), crate::transfer_pak::TransferPakError> {
        self.peripherals
            .advance_transfer_paks_to(Cycles::new(self.sim_time.get()));
        self.peripherals
            .insert_transfer_pak_cartridge(port, rom, ram)
    }

    pub fn insert_transfer_pak_cartridge_with_battery(
        &mut self,
        port: usize,
        rom: Vec<u8>,
        ram: Option<Vec<u8>>,
        restore: Option<crate::transfer_pak::Mbc3BatteryRestore>,
    ) -> Result<(), crate::transfer_pak::TransferPakError> {
        self.peripherals
            .advance_transfer_paks_to(Cycles::new(self.sim_time.get()));
        self.peripherals
            .insert_transfer_pak_cartridge_with_battery(port, rom, ram, restore)
    }

    pub fn checkpoint_transfer_pak_battery(
        &mut self,
        port: usize,
        checkpoint: crate::transfer_pak::HostUnixNanos,
    ) -> Result<
        Option<crate::transfer_pak::Mbc3BatteryMetadata>,
        crate::transfer_pak::TransferPakError,
    > {
        self.peripherals.checkpoint_transfer_pak_battery(
            port,
            Cycles::new(self.sim_time.get()),
            checkpoint,
        )
    }

    pub fn advance_transfer_paks_to(&mut self, now: Cycles) {
        self.peripherals.advance_transfer_paks_to(now);
    }

    pub fn voice_unit_mut(&mut self, port: usize) -> Option<&mut crate::voice::VoiceUnit> {
        self.peripherals.voice_unit_mut(port)
    }

    pub fn voice_unit(&self, port: usize) -> Option<&crate::voice::VoiceUnit> {
        self.peripherals.voice_unit(port)
    }

    // ---- RSP task submission -----------------------------------------------

    pub fn task_log(&self) -> &TaskLog {
        self.peripherals.task_log()
    }

    /// Retain the complete header admitted by `osSpTaskLoad`. Admission is
    /// deliberately distinct from the later task kickoff trace.
    pub fn admit_task(&mut self, header: OsTaskHeader) {
        self.peripherals.admit_task(header);
    }

    /// Record the `osSpTaskStartGo` boundary after the loaded-task token has
    /// been consumed. A load that is replaced before kickoff cannot emit this
    /// event or satisfy an execution-qualified release closure path.
    pub fn start_task(&mut self, header: OsTaskHeader) {
        let sim_time = self.sim_time.get();
        let ucode = header.ucode;
        if let Some(kind) = header.kind() {
            self.trace.record(
                sim_time,
                TraceKind::TaskSubmit {
                    task_kind: kind,
                    ucode,
                },
            );
        }
    }

    /// Count an RSP run `osSpTaskStartGo_recomp` actually executes. Kept apart
    /// from [`Self::start_task`]'s trace, which a diagnostic skip still emits.
    pub fn count_shim_start(&mut self, header: OsTaskHeader) {
        self.peripherals.record_shim_task_start(&header);
    }

    /// Count an RSP run a guest started by clearing SP HALT through raw MMIO.
    /// `header` is the `OSTask` decoded from DMEM `0xfc0` at the kick. No
    /// `TaskSubmit` trace is emitted: that event marks a shim-admitted task.
    pub fn start_raw_kick(
        &mut self,
        header: OsTaskHeader,
        admission: crate::rsp::RawKickAdmission,
    ) {
        self.peripherals.record_raw_kick(&header, admission);
    }

    /// `osSetTimer(t, countdown, interval, mq, msg)`.
    #[allow(clippy::too_many_arguments)]
    pub fn set_timer(
        &mut self,
        countdown: u64,
        interval: u64,
        mq_addr: RdramAddr,
        msg: Mesg,
        armed_by: ThreadId,
    ) -> crate::timer::TimerId {
        self.timers.set_timer(
            self.sim_time,
            Cycles::new(countdown),
            Cycles::new(interval),
            mq_addr,
            msg,
            armed_by,
        )
    }

    pub fn next_timer_deadline(&self) -> Option<u64> {
        self.timers.next_deadline().map(crate::EmulatedInstant::get)
    }

    /// `osStopTimer(t)`: whether `id` was still pending.
    pub fn stop_timer(&mut self, id: crate::timer::TimerId) -> bool {
        self.timers.stop_timer(id)
    }

    /// Shared delivery logic for both a guest `osSendMesg` and an external
    /// post (`inject_event`/`advance_time`): try a non-blocking send; if a
    /// receiver is already blocked, wake exactly one in libultra waiter order
    /// (highest priority first, FIFO among ties) and hand it the message directly rather
    /// than routing it back through the ring buffer, matching the
    /// documented `osRecvMesg`/`osSendMesg` handoff shape. If the queue is
    /// full and nothing can be done, the message is dropped -- this is the
    /// real `osSendMesg(..., OS_MESG_NOBLOCK)` semantics for a full queue,
    /// and it's what an external, non-blockable source (a VI retrace, a
    /// completed DMA) must fall back to since there's no guest coroutine
    /// context to block. Only timers attribute a traced send to the arming thread.
    fn deliver_or_enqueue(&mut self, queue_addr: RdramAddr, msg: Mesg, source: DeliverySource) {
        let queue = self.queue_mut(queue_addr);
        let outcome = if queue.has_blocked_receivers() {
            let waiter = queue
                .wake_one_receiver()
                .expect("has_blocked_receivers() was true");
            self.record_queue_op(queue_addr, QueueOpKind::Wake, waiter);
            self.wake_thread(waiter, Resume::Delivered(msg));
            DeliveryOutcome::Woke(waiter)
        } else {
            match queue.try_send(msg) {
                SendResult::Delivered => {
                    let thread = match source {
                        DeliverySource::Timer(armed_by) => armed_by,
                        _ => 0,
                    };
                    self.record_queue_op(queue_addr, QueueOpKind::Send, thread);
                    DeliveryOutcome::Enqueued
                }
                SendResult::WouldBlock => DeliveryOutcome::Full,
            }
        };
        census_delivery(queue_addr, source, &outcome);
        let class = match source {
            DeliverySource::OsEvent(code) => crate::timing_census::DeliveryClass::OsEvent(code),
            DeliverySource::ViManager => crate::timing_census::DeliveryClass::ViManager,
            DeliverySource::Timer(_) => crate::timing_census::DeliveryClass::Timer,
            DeliverySource::DirectPost => crate::timing_census::DeliveryClass::Direct,
        };
        let full = outcome == DeliveryOutcome::Full;
        crate::timing_census::note_delivery(self.sim_time, class, full);
        crate::rcp_trace::record(crate::rcp_trace::Event::Delivery {
            queue: queue_addr.offset(),
            class,
            full,
        });
        self.mirror_queue_to_rdram(queue_addr);
        if crate::debug_send_diagnostics().enabled() {
            eprintln!(
                "[DEBUG deliver_or_enqueue] cycle={} source={source:?} queue_offset={:#x} msg={msg:#x} outcome={outcome:?}",
                self.sim_time(), queue_addr.offset()
            );
        }
    }

    /// Move a blocked (or newly-woken-by-timer/external-event) thread back
    /// onto the run queue.
    fn wake_thread(&mut self, id: ThreadId, resume_with: Resume) {
        let thread = self
            .threads
            .get_mut(&id)
            .unwrap_or_else(|| panic!("queue waiter references unknown thread id {id}"));
        assert!(
            matches!(
                thread.state(),
                ThreadState::BlockedOnRecv | ThreadState::BlockedOnSend
            ),
            "queue waiter references thread {id} in non-blocked state {:?}",
            thread.state()
        );
        thread.set_state(ThreadState::Runnable);
        self.run_queue.push(id);
        self.sort_run_queue();
        self.pending_resume.insert(id, resume_with);
    }

    // ---- osSendMesg / osRecvMesg, the guest-facing blocking API ---------

    /// `osSendMesg(mq, msg, flag)`'s core logic, called from the
    /// currently-running thread's yield point (see `run_one_step`). Returns
    /// `SendOutcome::Blocked` if the caller must yield
    /// (`Yield::BlockOnSend`) -- the caller (this module's own
    /// `run_one_step`, standing in for the `fn64-abi` shim's dispatch) is
    /// responsible for registering on the blocked list and actually
    /// suspending; see module doc and `docs/DESIGN.md` section 2's
    /// "Send/recv as coroutine yield points, not thread ops" -- those two
    /// steps happen back-to-back with nothing else running in between,
    /// because this whole function executes on the single executor thread.
    fn try_deliver_send(
        &mut self,
        sender: ThreadId,
        mq_addr: RdramAddr,
        msg: Mesg,
        placement: SendPlacement,
    ) -> SendOutcome {
        if crate::debug_send_diagnostics().enabled() {
            eprintln!(
                "[DEBUG try_deliver_send] sender={sender} mq_addr_offset={:#x} msg={msg:#x} \
                 placement={placement:?}",
                mq_addr.offset()
            );
        }
        let queue = self.queue_mut(mq_addr);
        if queue.has_blocked_receivers() {
            // Direct hand-off to a waiting receiver: identical for send and
            // jam (there is nothing queued, so head vs tail is moot).
            let waiter = queue
                .wake_one_receiver()
                .expect("has_blocked_receivers() was true");
            self.record_queue_op(mq_addr, QueueOpKind::Send, sender);
            self.record_queue_op(mq_addr, QueueOpKind::Wake, waiter);
            self.wake_thread(waiter, Resume::Delivered(msg));
            self.mirror_queue_to_rdram(mq_addr);
            return SendOutcome::Delivered;
        }
        // Front-insert for jam (osJamMesg), tail-insert for send.
        let insert = match placement {
            SendPlacement::Head => queue.try_jam(msg),
            SendPlacement::Tail => queue.try_send(msg),
        };
        let outcome = match insert {
            SendResult::Delivered => {
                self.record_queue_op(mq_addr, QueueOpKind::Send, sender);
                SendOutcome::Delivered
            }
            SendResult::WouldBlock => SendOutcome::Blocked,
        };
        self.mirror_queue_to_rdram(mq_addr);
        outcome
    }

    fn try_deliver_recv(&mut self, receiver: ThreadId, mq_addr: RdramAddr) -> RecvOutcome {
        let queue = self.queue_mut(mq_addr);
        let recv_result = queue.try_recv();
        let has_blocked_senders = queue.has_blocked_senders();
        let outcome = match recv_result {
            RecvResult::Delivered(msg) => {
                self.record_queue_op(mq_addr, QueueOpKind::Recv, receiver);
                if has_blocked_senders {
                    let waiter = self
                        .queue_mut(mq_addr)
                        .wake_one_sender()
                        .expect("has_blocked_senders() was true");
                    self.record_queue_op(mq_addr, QueueOpKind::Wake, waiter);
                    self.wake_thread(waiter, Resume::SendUnblocked);
                }
                RecvOutcome::Delivered(msg)
            }
            RecvResult::WouldBlock => RecvOutcome::Blocked,
        };
        self.mirror_queue_to_rdram(mq_addr);
        outcome
    }

    fn record_queue_op(&mut self, queue_addr: RdramAddr, op: QueueOpKind, thread: ThreadId) {
        let sim_time = self.sim_time.get();
        self.trace.record(
            sim_time,
            TraceKind::QueueOp {
                queue: queue_addr,
                op,
                thread,
            },
        );
    }

    // ---- The run loop ----------------------------------------------------

    fn pick_next(&self) -> Option<ThreadId> {
        if self.guest_crash != GuestCrashState::Running {
            return None;
        }
        if self.continuing_masked() {
            return self.continuing;
        }
        self.run_queue.first().copied()
    }

    /// Mark the session as stopped by a recoverable host/device fault so no
    /// further guest thread can run and teardown skips live-session invariants.
    pub fn mark_host_fault(&mut self) {
        if self.guest_crash == GuestCrashState::Running {
            self.guest_crash = GuestCrashState::HostFault;
        }
        self.run_queue.clear();
        self.running = None;
        self.continuing = None;
        self.pending_resume.clear();
        self.pending_time_target = None;
        self.pending_cp0_write = None;
        self.cp0_compare_write_at = None;
        self.cp0_count_write_at = None;
        self.host_kernel_work = None;
    }

    /// The thread whose host ABI call panicked, once the session has crashed.
    pub const fn guest_crash(&self) -> GuestCrashState {
        self.guest_crash
    }

    /// Read-only preview of which `ThreadId` the next `run_one_step` call
    /// will resume (or `None` if nothing is runnable), with no mutation.
    /// Needed by `fn64-abi`'s coroutine-context plumbing: the per-thread
    /// `ACTIVE_YIELDER`/`ACTIVE_THREAD_ID`/`ACTIVE_RDRAM` thread-locals (see
    /// that crate's module doc) must be re-armed to the ABOUT-TO-BE-RESUMED
    /// thread's own saved values immediately before every single resume --
    /// not just once at thread creation -- since every `GameThread`
    /// coroutine shares that same native OS thread's thread-locals. This
    /// lets the caller look up "whose context do I need to install" BEFORE
    /// calling `run_one_step`, without duplicating this crate's scheduling
    /// policy (still `pick_next`'s exclusive job) outside `Executor`.
    pub fn peek_next_thread(&self) -> Option<ThreadId> {
        self.pick_next()
    }

    /// Priority of the thread the next [`run_one_step`](Self::run_one_step)
    /// will resume. Host drivers use this to recognize the libultra idle
    /// thread as quiescence instead of burning an arbitrary scheduling-step
    /// budget repeatedly resuming its voluntary-yield loop.
    pub fn peek_next_priority(&self) -> Option<Priority> {
        let id = self.pick_next()?;
        Some(
            self.threads
                .get(&id)
                .expect("run queue had stale id")
                .priority,
        )
    }

    /// Whether any `OSThread` at or above `OS_PRIORITY_IDLE` has been started
    /// on this executor.
    ///
    /// Idle-quiescence drains use this to distinguish active pre-scheduler
    /// `boot()` work (running alone at [`crate::BOOTSTRAP_THREAD_PRIORITY`])
    /// from a post-`osStartThread` bootstrap spin resurfacing after every
    /// higher-priority thread has blocked.
    pub fn has_started_guest_thread(&self) -> bool {
        self.threads.values().any(|thread| {
            thread.priority >= crate::OS_PRIORITY_IDLE
                && (thread.has_started() || thread.state() != ThreadState::Stopped)
        })
    }

    /// Run exactly one scheduling step: pick the highest-priority runnable
    /// thread and resume it until it yields or finishes, handling the
    /// yield's semantics (pause_self / blocking send / blocking recv)
    /// before returning. This is the ONLY place `RunToken::issue()` is
    /// called and the ONLY place any `GameThread::resume` is called from --
    /// see `thread.rs`'s `RunToken` doc comment for why that makes two
    /// concurrent resumes a compile-time impossibility, not a runtime
    /// discipline.
    ///
    /// Returns `false` if nothing was runnable (the caller -- the host
    /// driver -- should call `advance_time` to make progress, e.g. firing
    /// the next timer or waiting for the next external event).
    pub fn run_one_step(&mut self) -> bool {
        self.run_one_step_with_thread_switch(|_| {})
    }

    /// Run one scheduling step and report an actual logical thread change
    /// immediately before the destination coroutine resumes. A checkpoint
    /// yield followed by the same thread produces no callback.
    pub fn run_one_step_with_thread_switch(
        &mut self,
        on_switch: impl FnOnce(LogicalThreadSwitch),
    ) -> bool {
        assert!(
            self.pending_time_target.is_none()
                && self.pending_cp0_write.is_none()
                && self.cp0_compare_write_at.is_none()
                && self.cp0_count_write_at.is_none(),
            "a translated time target must be committed before another coroutine resumes"
        );
        assert!(
            self.host_kernel_work.is_none(),
            "guest execution cannot resume while HostKernel work is active: {:?}",
            self.host_kernel_work
        );
        let Some(id) = self.pick_next() else {
            return false;
        };
        if let Some(yielder) = self.census_checkpoint_yielder.take() {
            self.note_checkpoint_handoff(yielder, id);
        }
        self.demote_preempted(id);
        self.run_queue.retain(|t| *t != id);

        let resume_with = self.pending_resume.remove(&id).unwrap_or(Resume::Continue);
        let from = self.last_resumed_thread;
        self.running = Some(id);
        {
            let thread = self.threads.get_mut(&id).expect("run queue had stale id");
            thread.set_state(ThreadState::Running);
        }

        if from != Some(id) {
            let saved_rcp_interrupt_mask = self
                .threads
                .get(&id)
                .expect("selected thread disappeared")
                .saved_rcp_interrupt_mask();
            on_switch(LogicalThreadSwitch {
                from,
                to: id,
                saved_rcp_interrupt_mask,
            });
        }
        self.last_resumed_thread = Some(id);

        let sim_time = self.sim_time.get();
        let reason = match &resume_with {
            Resume::Start => SwitchReason::Scheduled,
            Resume::Continue => SwitchReason::Scheduled,
            Resume::Delivered(_) => SwitchReason::Woken,
            Resume::SendUnblocked => SwitchReason::Woken,
            Resume::WouldBlock => SwitchReason::Scheduled,
        };
        self.trace.record(
            sim_time,
            TraceKind::ThreadSwitch {
                from,
                to: id,
                reason,
            },
        );

        // `self.threads` is keyed to `Box<GameThread>` (not a bare
        // `GameThread`) specifically so this next line is sound -- see
        // `threads`' field doc comment for the second block/wake defect
        // this closes (the OoT Main-resume SIGBUS,
        // `fn64-diff`'s first-divergence report): `thread.resume(..)` runs
        // the coroutine body, which may synchronously call BACK into
        // `with_executor` (e.g. the thread's own body calling
        // `osCreateThread_recomp` to spawn another thread -- an ordinary,
        // supported nested call, no second `RunToken` involved -- see
        // `fn64-abi`'s `ReentrantCell` doc). That nested call can insert a
        // NEW entry into this SAME map (`create_thread`'s
        // `self.threads.insert`), and a `HashMap` insert that grows the
        // table reallocates its bucket array. If the map stored `GameThread`
        // BY VALUE, that reallocation would MOVE every existing value --
        // including the very `GameThread`/`Coroutine` whose `resume()` is
        // executing above us on the call stack right now, out from under
        // the `&mut GameThread` this line borrows -- a dangling reference
        // in use for the rest of the resume (real UB, and the actual
        // failure was delayed rather than immediate: the corrupted
        // `Coroutine`'s internal resume-target state only got read again,
        // and crashed with PC landing in unmapped memory, on that SAME
        // thread's NEXT resume, arbitrarily later -- exactly the OoT
        // Main-resume SIGBUS's shape). Boxing means the map's bucket array
        // reallocating only ever moves `Box<GameThread>` HANDLES (pointers)
        // -- the `GameThread` each one points to stays at a fixed heap
        // address for its entire life, so a `&mut GameThread` obtained by
        // dereferencing a `Box` before a reentrant insert remains valid
        // through and after that insert.
        self.resume_epoch = self
            .resume_epoch
            .checked_add(1)
            .expect("executor resume epoch overflow");
        let census_started = self.yield_census.armed().then(std::time::Instant::now);
        let thread = self.threads.get_mut(&id).expect("run queue had stale id");
        let result = thread.resume(RunToken::issue(), resume_with);
        if let Some(started) = census_started {
            self.yield_census
                .record(id, resume_with, &result, started.elapsed());
        }

        match result {
            CoroutineResult::Return(()) => {
                self.destroy_thread(id);
            }
            CoroutineResult::Yield(yielded) => {
                self.handle_yield(id, yielded);
            }
        }
        true
    }

    fn handle_yield(&mut self, id: ThreadId, yielded: Yield) {
        match yielded {
            Yield::GuestCrashed => {
                // The crashed coroutine is never resumed, and no other thread
                // may run: guest-visible state may be half-updated. Pending
                // work that would resume guest code is dropped with it.
                self.guest_crash = GuestCrashState::Crashed { thread: id };
                if let Some(thread) = self.threads.get_mut(&id) {
                    thread.set_state(ThreadState::Stopped);
                }
                self.run_queue.clear();
                self.continuing = None;
                self.pending_resume.clear();
                self.pending_time_target = None;
                self.pending_cp0_write = None;
                self.cp0_compare_write_at = None;
                self.cp0_count_write_at = None;
                self.host_kernel_work = None;
                if self.running == Some(id) {
                    self.running = None;
                }
            }
            Yield::PauseSelf => {
                // Rung 14: a voluntary yield with no blocking condition.
                // Immediately runnable again next round -- this is the
                // exact semantics that fixes an idle spin loop: it gives up
                // the CPU every iteration instead of never yielding.
                if let Some(thread) = self.threads.get_mut(&id) {
                    thread.set_state(ThreadState::Runnable);
                }
                self.run_queue.push(id);
                self.sort_run_queue();
                if self.running == Some(id) {
                    self.running = None;
                }
            }
            Yield::StopSelf => {
                // Generated-C pause_self has no guest loop-back continuation.
                // Parking here closes the interleaving where an assert-hang
                // resumed at the following host statement and corrupted state.
                self.stop_thread(id);
            }
            Yield::InstructionCheckpoint {
                instructions,
                stall_cycles,
                preemption,
            } => {
                assert!(
                    instructions > 0 || stall_cycles > 0,
                    "translated instruction checkpoint must make guest progress"
                );
                let now = self.checkpoint_target(instructions, stall_cycles);
                if let Some((at, _)) = self.pending_cp0_write {
                    assert_eq!(at, now, "checkpoint moved after a CP0 timing write");
                }
                // Interleaving closed here: checkpoint yield -> intermediate
                // device deadline -> equal-cycle timer -> later resume. The
                // suspended coroutine cannot install the final target first;
                // doing so would force every intermediate timer to fire at
                // the chunk endpoint. The ABI consumes this target and walks
                // each deadline while no coroutine can resume.
                self.pending_time_target = Some(now);
                if let Some(thread) = self.threads.get_mut(&id) {
                    thread.set_state(ThreadState::Runnable);
                }
                self.requeue_checkpointed(id, preemption);
                if crate::timing_census::armed() {
                    crate::timing_census::note(now, crate::timing_census::TimingEvent::CheckpointYield);
                    self.census_checkpoint_yielder = Some(id);
                }
                if self.running == Some(id) {
                    self.running = None;
                }
            }
            Yield::HostInterruptAccepted {
                occurrence,
                profile,
                service_class,
            } => {
                if let Some(thread) = self.threads.get_mut(&id) {
                    thread.set_state(ThreadState::Runnable);
                }
                self.requeue_continuing(id);
                if self.running == Some(id) {
                    self.running = None;
                }
                self.accept_host_kernel_work(profile, service_class, occurrence, id);
            }
            Yield::BlockOnRecv { mq_addr, may_block } => {
                match self.try_deliver_recv(id, mq_addr) {
                    RecvOutcome::Delivered(msg) => {
                        // Immediately re-runnable with the result -- either
                        // a message was already there the instant we
                        // suspended, or (may_block: false) this IS the
                        // whole point: a non-blocking recv attempt that
                        // succeeded.
                        self.pending_resume.insert(id, Resume::Delivered(msg));
                        if let Some(thread) = self.threads.get_mut(&id) {
                            thread.set_state(ThreadState::Runnable);
                        }
                        self.requeue_continuing(id);
                    }
                    RecvOutcome::Blocked if may_block => {
                        if let Some(thread) = self.threads.get_mut(&id) {
                            thread.set_state(ThreadState::BlockedOnRecv);
                        }
                        self.record_queue_op(mq_addr, QueueOpKind::Block, id);
                        // libultra inserts waiters by descending priority;
                        // stable equal priorities preserve arrival order.
                        let priority = self.thread_pri(id);
                        self.queue_mut(mq_addr).block_receiver(id, priority);
                    }
                    RecvOutcome::Blocked => {
                        // OS_MESG_NOBLOCK on an empty queue: never parked,
                        // immediately re-runnable next round with the
                        // "nothing available" outcome -- this is the ONE
                        // path that made this yield unconditional in the
                        // first place (see fn64-abi's module doc): the ABI
                        // layer cannot check this itself without
                        // re-entering the executor from inside the
                        // coroutine body it's already running on.
                        self.pending_resume.insert(id, Resume::WouldBlock);
                        if let Some(thread) = self.threads.get_mut(&id) {
                            thread.set_state(ThreadState::Runnable);
                        }
                        self.requeue_continuing(id);
                    }
                }
                if self.running == Some(id) {
                    self.running = None;
                }
            }
            Yield::BlockOnSend {
                mq_addr,
                msg,
                may_block,
                jam,
            } => {
                // Symmetric with BlockOnRecv above: check first, since the
                // queue may have gained space (or a receiver may already be
                // waiting) by the time the coroutine actually suspended --
                // only truly park it if delivery genuinely cannot happen
                // yet AND the caller allows blocking.
                let placement = if jam {
                    SendPlacement::Head
                } else {
                    SendPlacement::Tail
                };
                match self.try_deliver_send(id, mq_addr, msg, placement) {
                    SendOutcome::Delivered => {
                        self.pending_resume.insert(id, Resume::SendUnblocked);
                        if let Some(thread) = self.threads.get_mut(&id) {
                            thread.set_state(ThreadState::Runnable);
                        }
                        self.requeue_continuing(id);
                    }
                    SendOutcome::Blocked if may_block => {
                        if let Some(thread) = self.threads.get_mut(&id) {
                            thread.set_state(ThreadState::BlockedOnSend);
                        }
                        self.record_queue_op(mq_addr, QueueOpKind::Block, id);
                        // Capture priority at the park boundary, matching the
                        // ordering rule used for blocked receivers above.
                        let priority = self.thread_pri(id);
                        self.queue_mut(mq_addr)
                            .block_sender(id, priority, msg, placement);
                    }
                    SendOutcome::Blocked => {
                        // OS_MESG_NOBLOCK on a full queue: dropped, never
                        // parked, immediately re-runnable with WouldBlock.
                        self.pending_resume.insert(id, Resume::WouldBlock);
                        if let Some(thread) = self.threads.get_mut(&id) {
                            thread.set_state(ThreadState::Runnable);
                        }
                        self.requeue_continuing(id);
                    }
                }
                if self.running == Some(id) {
                    self.running = None;
                }
            }
        }
    }

    /// Guest-facing `osSendMesg(mq, msg, flag)` entry point, called by the
    /// `fn64-abi` shim for the currently-running thread. `blocking`
    /// corresponds to `flag == OS_MESG_BLOCK`. Returns whether it was
    /// delivered immediately, would need to block (caller must arrange to
    /// yield with `Yield::BlockOnSend` -- see `fn64-abi`'s shim, which owns
    /// the actual coroutine suspend call since only the coroutine body
    /// itself can call `Yielder::suspend`), or was dropped
    /// (`OS_MESG_NOBLOCK` on a full queue).
    pub fn send_mesg(
        &mut self,
        sender: ThreadId,
        mq_addr: RdramAddr,
        msg: Mesg,
        blocking: bool,
    ) -> SendMesgOutcome {
        match self.try_deliver_send(sender, mq_addr, msg, SendPlacement::Tail) {
            SendOutcome::Delivered => SendMesgOutcome::Delivered,
            SendOutcome::Blocked if blocking => SendMesgOutcome::MustYield,
            SendOutcome::Blocked => SendMesgOutcome::DroppedWouldBlock,
        }
    }

    /// Guest-facing `osRecvMesg(mq, msg, flag)` entry point.
    pub fn recv_mesg(
        &mut self,
        receiver: ThreadId,
        mq_addr: RdramAddr,
        blocking: bool,
    ) -> RecvMesgOutcome {
        match self.try_deliver_recv(receiver, mq_addr) {
            RecvOutcome::Delivered(msg) => RecvMesgOutcome::Delivered(msg),
            RecvOutcome::Blocked if blocking => RecvMesgOutcome::MustYield,
            RecvOutcome::Blocked => RecvMesgOutcome::WouldBlock,
        }
    }

    /// `osGetThreadId`/introspection convenience for tests and the ABI
    /// layer: which thread, if any, is presently the one holding the
    /// (conceptual) `RunToken`.
    pub fn current_thread(&self) -> Option<ThreadId> {
        self.running
    }

    pub fn is_thread_dead(&self, id: ThreadId) -> bool {
        self.threads.get(&id).map(|t| t.is_dead()).unwrap_or(true)
    }

    /// Whether `id` is occupied by any thread, alive or dead. The ABI layer
    /// uses this to detect guest OSId collisions before `create_thread`'s
    /// loud duplicate-id trap fires: libultra's OSId is an informational tag
    /// with no uniqueness contract (thread identity on hardware is the
    /// OSThread struct), so a retail boot may legitimately reuse a number.
    pub fn thread_exists(&self, id: ThreadId) -> bool {
        self.threads.contains_key(&id)
    }

    pub fn queue_capacity(&self, mq_addr: RdramAddr) -> usize {
        self.queues
            .get(&mq_addr.offset())
            .map(|q| q.capacity())
            .unwrap_or(0)
    }

    pub fn queue_valid_count(&self, mq_addr: RdramAddr) -> Option<usize> {
        self.queues
            .get(&mq_addr.offset())
            .map(MesgQueue::valid_count)
    }

    /// Complete queue-use preflight for synchronous APIs whose public contract
    /// requires an unshared queue. In particular, an empty queue with an older
    /// blocked receiver is not private: that receiver would steal the next
    /// completion post and strand the synchronous caller.
    ///
    /// A queue the host never saw created is adopted here exactly as on its
    /// first send or receive, when its guest struct holds a capacity; `None`
    /// means no `osCreateMesgQueue` ever ran on it, host or guest.
    pub fn queue_activity(&mut self, mq_addr: RdramAddr) -> Option<MesgQueueActivity> {
        if !self.queues.contains_key(&mq_addr.offset()) {
            let adopted = self.adopt_untracked_queue(mq_addr);
            if adopted.capacity() == 0 {
                return None;
            }
            self.queues.insert(mq_addr.offset(), adopted);
            self.mirror_queue_to_rdram(mq_addr);
        }
        self.queues.get(&mq_addr.offset()).map(MesgQueue::activity)
    }

    /// Run until the run queue is empty (every thread finished, blocked, or
    /// none were ever runnable). Test/harness convenience -- a real host
    /// driver instead interleaves `run_one_step` with its own frame pacing
    /// and calls `advance_time`/`inject_event` between steps.
    pub fn run_to_idle(&mut self) {
        while self.run_one_step() {}
    }
}

/// Internal outcome of attempting to deliver a send without blocking.
enum SendOutcome {
    Delivered,
    Blocked,
}

/// Internal outcome of attempting to deliver a recv without blocking.
enum RecvOutcome {
    Delivered(Mesg),
    Blocked,
}

/// `osSendMesg`'s observable outcome from the guest/ABI caller's point of
/// view -- see `docs/DESIGN.md` section 2's "Send/recv as coroutine yield
/// points, not thread ops": `MustYield` is the signal the `fn64-abi` shim
/// uses to actually call `Yielder::suspend(Yield::BlockOnSend(..))` on the
/// coroutine's own stack (only the coroutine body can do that -- the
/// executor cannot suspend a coroutine it isn't currently resuming).
#[derive(Debug, PartialEq, Eq)]
pub enum SendMesgOutcome {
    Delivered,
    /// `OS_MESG_BLOCK` on a full queue with no waiting receiver: caller
    /// must yield with `Yield::BlockOnSend`.
    MustYield,
    /// `OS_MESG_NOBLOCK` on a full queue: message dropped, no yield.
    DroppedWouldBlock,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RecvMesgOutcome {
    Delivered(Mesg),
    /// `OS_MESG_BLOCK` on an empty queue: caller must yield with
    /// `Yield::BlockOnRecv`.
    MustYield,
    /// `OS_MESG_NOBLOCK` on an empty queue: no message, no yield.
    WouldBlock,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod retrace_tests;
