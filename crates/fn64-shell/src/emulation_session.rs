//! The dedicated `fn64-emu` thread and the only channels between it and the
//! AppKit/winit main thread.
//!
//! Every `fn64-abi` owner (executor, host, render backend, raw-DPC session,
//! audio backend, controller-read source) is thread-local, and the
//! controller-replay override is `!Send`. Boot, the real-time VI pump and the
//! ABI teardown therefore run on ONE thread for the session's whole life, and
//! the main thread only sees values that crossed one of these channels:
//!
//! - main -> emu: a latest-value [`PadLatch`] and a bounded command channel;
//! - emu -> main: a one-shot ready value, a latest-wins [`FrameMailbox`], wake
//!   events, and finally the joined exit value.
//!
//! The session is a value its owner holds; nothing here is process-global.
//! Neither direction can block the emulation thread on the main thread: the
//! mailbox lock is held only for a pointer swap, wakes are fire-and-forget,
//! and commands are received with a deadline.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

pub const EMU_THREAD_NAME: &str = "fn64-emu";

/// Commands are rare (input-independent UI state, present reports, shutdown);
/// the bound only stops a wedged emulation thread from growing main's backlog.
const COMMAND_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Ready,
    FrameReady,
    Exited,
}

/// Fire-and-forget notification to the consumer; must never block.
pub type Waker = Arc<dyn Fn(SessionEvent) + Send + Sync>;

/// Latest controller state for all 4 N64 controller ports, overwritten by main
/// and sampled by the guest's controller polls. No queue: the game reads a
/// level, not edges.
#[derive(Clone, Debug)]
pub struct PadLatch(Arc<[AtomicU32; 4]>);

impl Default for PadLatch {
    fn default() -> Self {
        Self(Arc::new([
            AtomicU32::new(0),
            AtomicU32::new(0),
            AtomicU32::new(0),
            AtomicU32::new(0),
        ]))
    }
}

impl PadLatch {
    pub fn store(&self, state: (u16, i8, i8)) {
        self.store_port(0, state);
    }

    pub fn load(&self) -> (u16, i8, i8) {
        self.load_port(0)
    }

    pub fn store_port(&self, port: usize, (buttons, stick_x, stick_y): (u16, i8, i8)) {
        assert!(port < 4, "PadLatch::store_port: port {port} out of range 0..4");
        let packed = u32::from(buttons)
            | (u32::from(stick_x as u8) << 16)
            | (u32::from(stick_y as u8) << 24);
        self.0[port].store(packed, Ordering::Release);
    }

    pub fn load_port(&self, port: usize) -> (u16, i8, i8) {
        assert!(port < 4, "PadLatch::load_port: port {port} out of range 0..4");
        let packed = self.0[port].load(Ordering::Acquire);
        (
            packed as u16,
            (packed >> 16) as u8 as i8,
            (packed >> 24) as u8 as i8,
        )
    }
}

/// 4-bit lock-free Rumble Pak motor state mask (bit `port` = motor active on
/// port `port in 0..4`), published by `fn64-emu` and polled by the window
/// thread's gamepad haptics driver.
#[derive(Clone, Debug, Default)]
pub struct RumbleLatch(Arc<AtomicU8>);

impl RumbleLatch {
    pub fn store_mask(&self, mask: u8) {
        self.0.store(mask & 0x0F, Ordering::Release);
    }

    pub fn load_mask(&self) -> u8 {
        self.0.load(Ordering::Acquire) & 0x0F
    }
}

/// 4-bit lock-free controller port presence mask (bit `port` = port `port in
/// 0..4` has a controller attached; bit 0 is always set for keyboard/P1),
/// published by the window thread and applied to `PifModel` by `fn64-emu`.
#[derive(Clone, Debug)]
pub struct ControllerPortMask(Arc<AtomicU8>);

impl Default for ControllerPortMask {
    fn default() -> Self {
        Self(Arc::new(AtomicU8::new(0x01)))
    }
}

impl ControllerPortMask {
    pub fn store_mask(&self, mask: u8) {
        self.0.store((mask & 0x0F) | 0x01, Ordering::Release);
    }

    pub fn load_mask(&self) -> u8 {
        (self.0.load(Ordering::Acquire) & 0x0F) | 0x01
    }
}

/// Apply changed controller port presence bits to `set_port`, capped to
/// `port_count.clamp(1, 4)`. Only ports whose presence bit changed are updated
/// so hot-plugging P2–P4 never clears an active Rumble Pak motor on another
/// port (since `PifModel::set_port_state` de-energizes the modified port).
pub fn sync_pif_ports(
    prev_applied_mask: u8,
    desired_mask: u8,
    port_count: usize,
    mut set_port: impl FnMut(usize, fn64_runtime::PortState),
) -> u8 {
    let cap = port_count.clamp(1, 4);
    let cap_bits = ((1u8 << cap) - 1) & 0x0F;
    let effective = (desired_mask | 0x01) & cap_bits;
    if effective == prev_applied_mask {
        return prev_applied_mask;
    }
    for port in 0..4 {
        let bit = 1u8 << port;
        let was_present = (prev_applied_mask & bit) != 0;
        let now_present = (effective & bit) != 0;
        if was_present != now_present {
            let state = if now_present {
                fn64_runtime::PortState::StandardControllerRumblePak
            } else {
                fn64_runtime::PortState::Absent
            };
            set_port(port, state);
        }
    }
    effective
}

/// Single-slot latest-wins handoff.
pub struct FrameMailbox<T> {
    slot: Mutex<Option<T>>,
    published: AtomicU64,
    superseded: AtomicU64,
}

impl<T> Default for FrameMailbox<T> {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
            published: AtomicU64::new(0),
            superseded: AtomicU64::new(0),
        }
    }
}

impl<T> FrameMailbox<T> {
    /// Replace any unconsumed value. Returns whether one was replaced. The
    /// replaced value drops after the lock is released.
    pub fn publish(&self, frame: T) -> bool {
        let replaced = self
            .slot
            .lock()
            .expect("frame mailbox poisoned")
            .replace(frame);
        self.published.fetch_add(1, Ordering::Relaxed);
        let was_full = replaced.is_some();
        if was_full {
            self.superseded.fetch_add(1, Ordering::Relaxed);
        }
        drop(replaced);
        was_full
    }

    /// Like [`Self::publish`], but an unconsumed value is first folded into
    /// the new one under the lock (`merge(old, new)`), for frames that only
    /// make sense relative to a predecessor the consumer never saw.
    pub fn publish_merging(&self, frame: T, merge: impl FnOnce(T, T) -> T) -> bool {
        let mut slot = self.slot.lock().expect("frame mailbox poisoned");
        let replaced = slot.take();
        let was_full = replaced.is_some();
        *slot = Some(match replaced {
            Some(old) => merge(old, frame),
            None => frame,
        });
        drop(slot);
        self.published.fetch_add(1, Ordering::Relaxed);
        if was_full {
            self.superseded.fetch_add(1, Ordering::Relaxed);
        }
        was_full
    }

    pub fn take(&self) -> Option<T> {
        self.slot.lock().expect("frame mailbox poisoned").take()
    }

    pub fn published(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }

    pub fn superseded(&self) -> u64 {
        self.superseded.load(Ordering::Relaxed)
    }
}

/// What a command receive produced.
#[derive(Debug, PartialEq, Eq)]
pub enum CommandPoll<C> {
    Command(C),
    /// `try_recv` found nothing / `recv_until` reached its deadline.
    Idle,
    /// The consumer dropped its session handle.
    Disconnected,
}

#[derive(Clone, Copy, Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WakeReason {
    Timeout,
    Command,
    Disconnected,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct TimedWait {
    pub intended_wait_ns: u64,
    pub wake_reason: WakeReason,
    pub timeout_return_late_ns: Option<u64>,
}

impl TimedWait {
    fn sample(
        start: Instant,
        deadline: Instant,
        end: Instant,
        result: &CommandPoll<impl Sized>,
    ) -> Option<Self> {
        if start >= deadline {
            return None;
        }
        let wake_reason = match result {
            CommandPoll::Idle => WakeReason::Timeout,
            CommandPoll::Command(_) => WakeReason::Command,
            CommandPoll::Disconnected => WakeReason::Disconnected,
        };
        Some(Self {
            intended_wait_ns: (deadline - start).as_nanos() as u64,
            wake_reason,
            timeout_return_late_ns: (wake_reason == WakeReason::Timeout)
                .then(|| end.saturating_duration_since(deadline).as_nanos() as u64),
        })
    }
}

/// The emulation thread's half of the session.
pub struct EmulationEndpoint<R, F, C> {
    commands: Receiver<C>,
    ready: Option<SyncSender<R>>,
    frames: Arc<FrameMailbox<F>>,
    pad: PadLatch,
    port_mask: ControllerPortMask,
    rumble: RumbleLatch,
    waker: Waker,
}

impl<R, F, C> EmulationEndpoint<R, F, C> {
    /// Hand boot results to the consumer. Exactly once.
    pub fn announce_ready(&mut self, ready: R) {
        let sender = self
            .ready
            .take()
            .expect("emulation session announced ready twice");
        // A consumer that already dropped its handle sees `Disconnected` on
        // the next command poll; the value itself has nobody to inform.
        let _ = sender.send(ready);
        (self.waker)(SessionEvent::Ready);
    }

    /// Publish without waiting for the consumer.
    ///
    /// Interleaving closed: wakes are coalesced to one per empty-to-full
    /// transition, so a stalled consumer accumulates at most one pending wake
    /// instead of an unbounded event queue. A frame is never stranded: every
    /// full slot was filled by a publish that sent a wake, and the consumer
    /// takes on every wake, so either that take sees the newest frame or the
    /// slot was empty again when the newer publish arrived and it woke anew.
    pub fn publish_frame(&self, frame: F) -> bool {
        let replaced = self.frames.publish(frame);
        if !replaced {
            (self.waker)(SessionEvent::FrameReady);
        }
        replaced
    }

    /// [`Self::publish_frame`] with [`FrameMailbox::publish_merging`].
    pub fn publish_frame_merging(&self, frame: F, merge: impl FnOnce(F, F) -> F) -> bool {
        let replaced = self.frames.publish_merging(frame, merge);
        if !replaced {
            (self.waker)(SessionEvent::FrameReady);
        }
        replaced
    }

    pub fn pad(&self) -> PadLatch {
        self.pad.clone()
    }

    pub fn port_mask(&self) -> ControllerPortMask {
        self.port_mask.clone()
    }

    pub fn rumble(&self) -> RumbleLatch {
        self.rumble.clone()
    }

    pub fn try_command(&self) -> CommandPoll<C> {
        match self.commands.try_recv() {
            Ok(command) => CommandPoll::Command(command),
            Err(TryRecvError::Empty) => CommandPoll::Idle,
            Err(TryRecvError::Disconnected) => CommandPoll::Disconnected,
        }
    }

    pub fn command_until(&self, deadline: Instant) -> CommandPoll<C> {
        self.command_for(deadline.saturating_duration_since(Instant::now()))
    }

    fn command_for(&self, wait: std::time::Duration) -> CommandPoll<C> {
        match self.commands.recv_timeout(wait) {
            Ok(command) => CommandPoll::Command(command),
            Err(RecvTimeoutError::Timeout) => CommandPoll::Idle,
            Err(RecvTimeoutError::Disconnected) => CommandPoll::Disconnected,
        }
    }

    pub fn wait_command(&self) -> CommandPoll<C> {
        match self.commands.recv() {
            Ok(command) => CommandPoll::Command(command),
            Err(_) => CommandPoll::Disconnected,
        }
    }

    /// Feed commands to `handle` until it reports the drain satisfied,
    /// `deadline` passes, or the consumer disconnects. Never waits past
    /// `deadline`, so a stalled or occluded consumer cannot hold up exit.
    pub fn drain_until(
        &self,
        deadline: Instant,
        already_satisfied: bool,
        mut handle: impl FnMut(C) -> bool,
    ) -> DrainEnd {
        if already_satisfied {
            return DrainEnd::Satisfied;
        }
        loop {
            match self.command_until(deadline) {
                CommandPoll::Command(command) => {
                    if handle(command) {
                        return DrainEnd::Satisfied;
                    }
                }
                CommandPoll::Idle => return DrainEnd::Deadline,
                CommandPoll::Disconnected => return DrainEnd::Disconnected,
            }
        }
    }
}

/// How [`EmulationEndpoint::drain_until`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainEnd {
    Satisfied,
    Deadline,
    Disconnected,
}

/// The terminal steps a thread that booted thread-local ABI owners owes
/// before its TLS drops, in order: stop delivery a realtime thread may still
/// be draining, then seal the runtime.
pub trait TerminalTeardown {
    type Stopped;
    type Sealed;
    fn stop(&mut self) -> Self::Stopped;
    fn seal(&mut self) -> Self::Sealed;
    /// After a teardown that `Drop` had to perform (the arming scope unwound
    /// or never sealed).
    fn sealed_on_drop(&mut self, _sealed: Self::Sealed) {}
}

/// Performs a [`TerminalTeardown`] exactly once on the thread that armed it:
/// explicitly on the normal path, or from `Drop` when the arming scope
/// unwinds. A local drops while the thread body unwinds, strictly before the
/// thread's TLS destructors run, so a panicking pump or a failing report can
/// never leave the ABI unsealed when TLS teardown begins.
pub struct TeardownGuard<T: TerminalTeardown> {
    teardown: T,
    stopped: bool,
    sealed: bool,
}

impl<T: TerminalTeardown> TeardownGuard<T> {
    pub fn arm(teardown: T) -> Self {
        Self {
            teardown,
            stopped: false,
            sealed: false,
        }
    }

    pub fn stop(&mut self) -> T::Stopped {
        assert!(!self.stopped, "terminal teardown stopped twice");
        self.stopped = true;
        self.teardown.stop()
    }

    /// Stops first if the caller did not.
    pub fn seal(&mut self) -> T::Sealed {
        assert!(!self.sealed, "terminal teardown sealed twice");
        if !self.stopped {
            drop(self.stop());
        }
        self.sealed = true;
        self.teardown.seal()
    }
}

impl<T: TerminalTeardown> Drop for TeardownGuard<T> {
    fn drop(&mut self) {
        if self.sealed {
            return;
        }
        if !self.stopped {
            self.stopped = true;
            drop(self.teardown.stop());
        }
        self.sealed = true;
        let sealed = self.teardown.seal();
        self.teardown.sealed_on_drop(sealed);
    }
}

/// The consumer's (main thread's) half of the session.
pub struct EmulationSession<R, F, C, X> {
    commands: SyncSender<C>,
    ready: Receiver<R>,
    frames: Arc<FrameMailbox<F>>,
    pad: PadLatch,
    port_mask: ControllerPortMask,
    rumble: RumbleLatch,
    thread: JoinHandle<X>,
}

impl<R, F, C, X> EmulationSession<R, F, C, X>
where
    R: Send + 'static,
    F: Send + 'static,
    C: Send + 'static,
    X: Send + 'static,
{
    /// Start `body` on the dedicated emulation thread. `waker` receives
    /// [`SessionEvent::Exited`] after `body` returns or unwinds, before the
    /// thread's TLS destructors run; [`Self::join`] waits for those too.
    pub fn spawn(
        waker: Waker,
        body: impl FnOnce(EmulationEndpoint<R, F, C>) -> X + Send + 'static,
    ) -> std::io::Result<Self> {
        let (command_tx, command_rx) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let frames = Arc::new(FrameMailbox::default());
        let pad = PadLatch::default();
        let port_mask = ControllerPortMask::default();
        let rumble = RumbleLatch::default();
        let endpoint = EmulationEndpoint {
            commands: command_rx,
            ready: Some(ready_tx),
            frames: Arc::clone(&frames),
            pad: pad.clone(),
            port_mask: port_mask.clone(),
            rumble: rumble.clone(),
            waker: Arc::clone(&waker),
        };
        let thread = std::thread::Builder::new()
            .name(EMU_THREAD_NAME.to_owned())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                set_emulation_thread_qos_user_initiated();
                struct ExitWake(Waker);
                impl Drop for ExitWake {
                    fn drop(&mut self) {
                        (self.0)(SessionEvent::Exited);
                    }
                }
                let _exit_wake = ExitWake(waker);
                body(endpoint)
            })?;
        Ok(Self {
            commands: command_tx,
            ready: ready_rx,
            frames,
            pad,
            port_mask,
            rumble,
            thread,
        })
    }

    /// Block until boot announces ready; `None` when the thread ended first
    /// (join it to learn why).
    pub fn wait_ready(&self) -> Option<R> {
        self.ready.recv().ok()
    }

    /// Returns the command back when the emulation thread has already ended.
    pub fn send(&self, command: C) -> Result<(), C> {
        self.commands.send(command).map_err(|error| error.0)
    }

    pub fn take_frame(&self) -> Option<F> {
        self.frames.take()
    }

    pub fn frames(&self) -> &FrameMailbox<F> {
        &self.frames
    }

    pub fn pad(&self) -> &PadLatch {
        &self.pad
    }

    pub fn port_mask(&self) -> &ControllerPortMask {
        &self.port_mask
    }

    pub fn rumble_mask(&self) -> u8 {
        self.rumble.load_mask()
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub fn join(self) -> std::thread::Result<X> {
        drop(self.commands);
        self.thread.join()
    }
}

/// When the emulation loop next wants to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schedule {
    /// Work is runnable now (e.g. pre-VI boot steps).
    Now,
    /// Sleep until this wall deadline unless a command arrives first.
    At(Instant),
    /// Nothing to do until a command arrives (not started, or paused).
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Exit,
}

/// The emulation side of a paced session. [`run_paced`] owns the loop shape;
/// implementors own what a pump and a command mean.
pub trait PacedEmulator<R, F, C> {
    fn schedule(&mut self) -> Schedule;
    fn pump(&mut self, endpoint: &EmulationEndpoint<R, F, C>) -> Flow;
    fn command(&mut self, endpoint: &EmulationEndpoint<R, F, C>, command: C) -> Flow;
    /// The consumer dropped its handle without a shutdown command.
    fn disconnected(&mut self) {}
    fn before_wait(&mut self) {}
    fn after_wait(&mut self) {}
    fn timed_wait(&mut self, _sample: TimedWait) {}
}

/// Drive `emulator` until it or its consumer ends the session. Commands are
/// drained before every pump and while waiting for a deadline; the loop never
/// waits on anything but its own command channel.
pub fn run_paced<R, F, C>(
    emulator: &mut impl PacedEmulator<R, F, C>,
    endpoint: &EmulationEndpoint<R, F, C>,
) {
    loop {
        loop {
            match endpoint.try_command() {
                CommandPoll::Command(command) => {
                    if emulator.command(endpoint, command) == Flow::Exit {
                        return;
                    }
                }
                CommandPoll::Idle => break,
                CommandPoll::Disconnected => {
                    emulator.disconnected();
                    return;
                }
            }
        }
        let polled = match emulator.schedule() {
            Schedule::Now => None,
            Schedule::At(deadline) if Instant::now() >= deadline => None,
            Schedule::At(deadline) => {
                emulator.before_wait();
                let start = Instant::now();
                let polled = endpoint.command_for(deadline.saturating_duration_since(start));
                if let Some(sample) = TimedWait::sample(start, deadline, Instant::now(), &polled) {
                    emulator.timed_wait(sample);
                }
                emulator.after_wait();
                Some(polled)
            }
            Schedule::Idle => {
                emulator.before_wait();
                let polled = endpoint.wait_command();
                emulator.after_wait();
                Some(polled)
            }
        };
        match polled {
            Some(CommandPoll::Command(command)) => {
                if emulator.command(endpoint, command) == Flow::Exit {
                    return;
                }
                continue;
            }
            Some(CommandPoll::Disconnected) => {
                emulator.disconnected();
                return;
            }
            Some(CommandPoll::Idle) => {
                if matches!(emulator.schedule(), Schedule::Idle) {
                    continue;
                }
            }
            None => {}
        }
        if emulator.pump(endpoint) == Flow::Exit {
            return;
        }
    }
}

/// Matches `fn64-rdp`: stay off E-cores without competing with CoreAudio's
/// realtime callbacks.
#[cfg(target_os = "macos")]
fn set_emulation_thread_qos_user_initiated() {
    // SAFETY: affects only the calling thread's scheduling class and retains
    // no pointer.
    let status = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
    };
    assert_eq!(
        status, 0,
        "pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED) failed for {EMU_THREAD_NAME}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::{Barrier, Condvar};
    use std::time::Duration;

    #[test]
    fn perf_timeout_excludes_commands_and_zero_waits() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(4);
        let end = deadline + Duration::from_millis(2);
        let timeout = CommandPoll::<()>::Idle;
        assert!(TimedWait::sample(deadline, deadline, end, &timeout).is_none());
        let sample = TimedWait::sample(start, deadline, end, &timeout).unwrap();
        assert_eq!(sample.intended_wait_ns, 4_000_000);
        assert_eq!(sample.timeout_return_late_ns, Some(2_000_000));
        let command = TimedWait::sample(start, deadline, end, &CommandPoll::Command(())).unwrap();
        assert_eq!(command.wake_reason, WakeReason::Command);
        assert_eq!(command.timeout_return_late_ns, None);
    }

    #[derive(Default)]
    struct Wakes {
        events: Mutex<Vec<SessionEvent>>,
        changed: Condvar,
    }

    impl Wakes {
        fn waker(self: &Arc<Self>) -> Waker {
            let wakes = Arc::clone(self);
            Arc::new(move |event| {
                wakes.events.lock().unwrap().push(event);
                wakes.changed.notify_all();
            })
        }

        fn count(&self, event: SessionEvent) -> usize {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter(|seen| **seen == event)
                .count()
        }

        fn wait_for(&self, event: SessionEvent) {
            let events = self.events.lock().unwrap();
            let _held = self
                .changed
                .wait_timeout_while(events, Duration::from_secs(10), |events| {
                    !events.contains(&event)
                })
                .unwrap();
        }
    }

    #[test]
    fn pad_latch_round_trips_signed_sticks() {
        let latch = PadLatch::default();
        assert_eq!(latch.load(), (0, 0, 0));
        for state in [(0xffff, -128, 127), (0x8001, -1, 1), (0x0010, 80, -80)] {
            latch.store(state);
            assert_eq!(latch.load(), state);
        }
    }

    #[test]
    fn mailbox_keeps_only_the_latest_frame() {
        let mailbox = FrameMailbox::default();
        assert!(!mailbox.publish(1));
        assert!(mailbox.publish(2));
        assert!(mailbox.publish(3));
        assert_eq!(mailbox.take(), Some(3));
        assert_eq!(mailbox.take(), None);
        assert_eq!((mailbox.published(), mailbox.superseded()), (3, 2));
    }

    #[test]
    fn merging_publish_folds_an_unconsumed_predecessor() {
        let mailbox = FrameMailbox::default();
        let keep_stage = |old: (u32, Option<&'static str>), new: (u32, Option<&'static str>)| {
            (new.0, new.1.or(old.1))
        };
        assert!(!mailbox.publish_merging((1, Some("staged")), keep_stage));
        assert!(mailbox.publish_merging((2, None), keep_stage));
        assert_eq!(mailbox.take(), Some((2, Some("staged"))));
        assert!(!mailbox.publish_merging((3, None), keep_stage));
        assert_eq!(mailbox.take(), Some((3, None)));
    }

    enum Cmd {
        Start,
        Shutdown,
    }

    /// A paced fake emulator: pumps every `period` once started, publishing the
    /// pump index, until `pumps` have run.
    struct Ticker {
        started: bool,
        next: Instant,
        period: Duration,
        pumped: u64,
        pumps: u64,
        teardown: Arc<Mutex<Vec<&'static str>>>,
    }

    impl<R> PacedEmulator<R, u64, Cmd> for Ticker {
        fn schedule(&mut self) -> Schedule {
            if self.started {
                Schedule::At(self.next)
            } else {
                Schedule::Idle
            }
        }

        fn pump(&mut self, endpoint: &EmulationEndpoint<R, u64, Cmd>) -> Flow {
            self.pumped += 1;
            self.next += self.period;
            endpoint.publish_frame(self.pumped);
            if self.pumped == self.pumps {
                Flow::Exit
            } else {
                Flow::Continue
            }
        }

        fn command(&mut self, _: &EmulationEndpoint<R, u64, Cmd>, command: Cmd) -> Flow {
            match command {
                Cmd::Start => {
                    self.started = true;
                    self.next = Instant::now();
                    Flow::Continue
                }
                Cmd::Shutdown => {
                    self.teardown.lock().unwrap().push("shutdown-command");
                    Flow::Exit
                }
            }
        }
    }

    /// Forced interleaving: the consumer is parked on a barrier (standing in for
    /// an AppKit live-resize/menu-tracking stall) for the emulator's entire
    /// paced run. Every pump completes and overwrites the mailbox without the
    /// consumer taking anything; once released, the consumer receives exactly
    /// the newest frame and at most one wake was queued during the stall.
    #[test]
    fn emulation_pumps_through_a_stalled_consumer() {
        const PUMPS: u64 = 12;
        let wakes = Arc::new(Wakes::default());
        let stall = Arc::new(Barrier::new(2));
        let emu_stall = Arc::clone(&stall);
        let session = EmulationSession::<(), u64, Cmd, u64>::spawn(wakes.waker(), move |mut endpoint| {
            endpoint.announce_ready(());
            let mut ticker = Ticker {
                started: false,
                next: Instant::now(),
                period: Duration::from_millis(2),
                pumped: 0,
                pumps: PUMPS,
                teardown: Arc::default(),
            };
            run_paced(&mut ticker, &endpoint);
            // The consumer is still parked here: release it only after the
            // whole paced run finished without its participation.
            emu_stall.wait();
            ticker.pumped
        })
        .unwrap();
        session.wait_ready().expect("emulator announced ready");
        session.send(Cmd::Start).map_err(|_| ()).unwrap();
        // Stall: no take, no event handling, until the emulator has finished.
        stall.wait();
        assert_eq!(session.frames().published(), PUMPS);
        assert_eq!(session.frames().superseded(), PUMPS - 1);
        assert_eq!(wakes.count(SessionEvent::FrameReady), 1, "wakes coalesce while stalled");
        assert_eq!(session.take_frame(), Some(PUMPS), "latest frame wins");
        assert_eq!(session.take_frame(), None);
        assert_eq!(session.join().unwrap(), PUMPS);
        assert_eq!(wakes.count(SessionEvent::Exited), 1);
    }

    thread_local! {
        static EMU_OWNED: RefCell<Option<TlsProbe>> = const { RefCell::new(None) };
    }

    struct TlsProbe(Arc<Mutex<Vec<&'static str>>>);

    impl Drop for TlsProbe {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("tls-dropped");
        }
    }

    /// Forced interleaving: shutdown arrives while the emulator is blocked
    /// waiting for commands. Teardown must observe the thread-local owner still
    /// alive (it runs on `fn64-emu`, before TLS destructors), and join must
    /// return the exit value only after those destructors ran.
    #[test]
    fn shutdown_tears_down_on_the_emulation_thread_before_its_tls_drops() {
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let wakes = Arc::new(Wakes::default());
        let emu_log = Arc::clone(&log);
        let session = EmulationSession::<std::thread::ThreadId, u64, Cmd, &'static str>::spawn(
            wakes.waker(),
            move |mut endpoint| {
                EMU_OWNED.with(|slot| *slot.borrow_mut() = Some(TlsProbe(Arc::clone(&emu_log))));
                endpoint.announce_ready(std::thread::current().id());
                let mut ticker = Ticker {
                    started: false,
                    next: Instant::now(),
                    period: Duration::from_millis(1),
                    pumped: 0,
                    pumps: u64::MAX,
                    teardown: Arc::clone(&emu_log),
                };
                run_paced(&mut ticker, &endpoint);
                let alive = EMU_OWNED.with(|slot| slot.borrow().is_some());
                assert!(alive, "teardown ran after the emulation thread's TLS dropped");
                assert_eq!(std::thread::current().name(), Some(EMU_THREAD_NAME));
                emu_log.lock().unwrap().push("abi-teardown");
                "clean"
            },
        )
        .unwrap();
        let emu_thread = session.wait_ready().unwrap();
        assert_ne!(emu_thread, std::thread::current().id());
        session.send(Cmd::Shutdown).map_err(|_| ()).unwrap();
        wakes.wait_for(SessionEvent::Exited);
        assert_eq!(session.join().expect("emulation thread joined"), "clean");
        assert_eq!(
            *log.lock().unwrap(),
            ["shutdown-command", "abi-teardown", "tls-dropped"]
        );
    }

    #[test]
    fn dropping_the_consumer_handle_ends_the_loop() {
        let wakes = Arc::new(Wakes::default());
        let (done_tx, done_rx) = mpsc::channel();
        let session = EmulationSession::<(), u64, Cmd, ()>::spawn(wakes.waker(), move |mut endpoint| {
            endpoint.announce_ready(());
            let mut ticker = Ticker {
                started: false,
                next: Instant::now(),
                period: Duration::from_millis(1),
                pumped: 0,
                pumps: u64::MAX,
                teardown: Arc::default(),
            };
            run_paced(&mut ticker, &endpoint);
            done_tx.send(()).unwrap();
        })
        .unwrap();
        session.wait_ready().unwrap();
        session.join().unwrap();
        done_rx.try_recv().expect("loop returned on disconnect");
    }

    struct LoggedTeardown(Arc<Mutex<Vec<&'static str>>>);

    impl TerminalTeardown for LoggedTeardown {
        type Stopped = ();
        type Sealed = ();

        fn stop(&mut self) {
            assert_eq!(std::thread::current().name(), Some(EMU_THREAD_NAME));
            assert!(EMU_OWNED.with(|slot| slot.borrow().is_some()), "stopped after TLS dropped");
            self.0.lock().unwrap().push("stop");
        }

        fn seal(&mut self) {
            assert!(EMU_OWNED.with(|slot| slot.borrow().is_some()), "sealed after TLS dropped");
            self.0.lock().unwrap().push("seal");
        }

        fn sealed_on_drop(&mut self, (): ()) {
            self.0.lock().unwrap().push("sealed-on-drop");
        }
    }

    struct PanickingPump;

    impl<R> PacedEmulator<R, u64, Cmd> for PanickingPump {
        fn schedule(&mut self) -> Schedule {
            Schedule::Now
        }

        fn pump(&mut self, _: &EmulationEndpoint<R, u64, Cmd>) -> Flow {
            panic!("forced pump panic");
        }

        fn command(&mut self, _: &EmulationEndpoint<R, u64, Cmd>, _: Cmd) -> Flow {
            Flow::Continue
        }
    }

    /// Forced interleaving: the pump panics inside `run_paced` with the ABI
    /// still live. The armed guard must stop and seal on `fn64-emu` while its
    /// thread-local owners are still alive, before TLS destructors run, and
    /// the consumer must join the panic rather than hang or abort.
    #[test]
    fn a_pump_panic_still_tears_down_on_the_emulation_thread_before_tls() {
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let wakes = Arc::new(Wakes::default());
        let emu_log = Arc::clone(&log);
        let session =
            EmulationSession::<(), u64, Cmd, ()>::spawn(wakes.waker(), move |mut endpoint| {
                EMU_OWNED.with(|slot| *slot.borrow_mut() = Some(TlsProbe(Arc::clone(&emu_log))));
                let _abi = TeardownGuard::arm(LoggedTeardown(Arc::clone(&emu_log)));
                endpoint.announce_ready(());
                run_paced(&mut PanickingPump, &endpoint);
                unreachable!("the pump panics");
            })
            .unwrap();
        session.wait_ready().unwrap();
        // `join` drops the command sender; joining before the pump ran would
        // end `run_paced` on a disconnect instead of the panic under test.
        wakes.wait_for(SessionEvent::Exited);
        let panic = session.join().expect_err("the pump panic reaches the joiner");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"forced pump panic"));
        assert_eq!(wakes.count(SessionEvent::Exited), 1);
        assert_eq!(
            *log.lock().unwrap(),
            ["stop", "seal", "sealed-on-drop", "tls-dropped"]
        );
    }

    #[test]
    fn explicit_teardown_runs_once_and_drop_adds_nothing() {
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let worker_log = Arc::clone(&log);
        std::thread::Builder::new()
            .name(EMU_THREAD_NAME.to_owned())
            .spawn(move || {
                EMU_OWNED.with(|slot| *slot.borrow_mut() = Some(TlsProbe(Arc::clone(&worker_log))));
                let mut abi = TeardownGuard::arm(LoggedTeardown(Arc::clone(&worker_log)));
                abi.stop();
                abi.seal();
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(*log.lock().unwrap(), ["stop", "seal", "tls-dropped"]);
    }

    /// Forced interleaving: the consumer is parked (an occluded or stalled
    /// window) and never answers. The drain returns at its deadline; when the
    /// consumer does answer, the drain ends at the satisfying command.
    #[test]
    fn exit_drain_is_bounded_by_its_deadline_when_the_consumer_stalls() {
        const BUDGET: Duration = Duration::from_millis(50);
        let wakes = Arc::new(Wakes::default());
        let release = Arc::new(Barrier::new(2));
        let emu_release = Arc::clone(&release);
        let session = EmulationSession::<(), u64, u64, (DrainEnd, Duration, DrainEnd)>::spawn(
            wakes.waker(),
            move |mut endpoint| {
                endpoint.announce_ready(());
                let started = Instant::now();
                let stalled = endpoint.drain_until(started + BUDGET, false, |_| true);
                let waited = started.elapsed();
                emu_release.wait();
                let answered = endpoint.drain_until(
                    Instant::now() + Duration::from_secs(10),
                    false,
                    |report| report == 2,
                );
                (stalled, waited, answered)
            },
        )
        .unwrap();
        session.wait_ready().unwrap();
        release.wait();
        session.send(1).unwrap();
        session.send(2).unwrap();
        let (stalled, waited, answered) = session.join().unwrap();
        assert_eq!(stalled, DrainEnd::Deadline);
        assert!(waited >= BUDGET && waited < Duration::from_secs(5), "{waited:?}");
        assert_eq!(answered, DrainEnd::Satisfied);
    }

    #[test]
    fn a_panicking_emulator_still_wakes_and_joins_with_its_panic() {
        let wakes = Arc::new(Wakes::default());
        let session = EmulationSession::<(), u64, Cmd, ()>::spawn(wakes.waker(), |_| {
            panic!("boot failed");
        })
        .unwrap();
        assert!(session.wait_ready().is_none());
        assert!(session.join().is_err());
        assert_eq!(wakes.count(SessionEvent::Exited), 1);
    }

    #[test]
    fn pad_latch_and_rumble_latch_isolate_all_four_ports() {
        let pad = PadLatch::default();
        pad.store_port(0, (0x8000, 80, -80));
        pad.store_port(1, (0x4000, -68, 68));
        pad.store_port(2, (0x1000, 12, -34));
        pad.store_port(3, (0x0010, -1, 1));
        assert_eq!(pad.load(), (0x8000, 80, -80));
        assert_eq!(pad.load_port(1), (0x4000, -68, 68));
        assert_eq!(pad.load_port(2), (0x1000, 12, -34));
        assert_eq!(pad.load_port(3), (0x0010, -1, 1));

        let rumble = RumbleLatch::default();
        assert_eq!(rumble.load_mask(), 0);
        rumble.store_mask(0b1111_0101);
        assert_eq!(rumble.load_mask(), 0b0101);
    }

    #[test]
    fn sync_pif_ports_attaches_rumble_pak_hotplugs_p2_to_p4_and_preserves_other_ports_rumble() {
        use fn64_runtime::{PifModel, PortState};

        let mut pif = PifModel::new();
        assert_eq!(pif.port_state(0), PortState::StandardControllerNoPak);
        assert_eq!(pif.port_state(1), PortState::Absent);

        // Initial sync: P1 becomes StandardControllerRumblePak so Rumble Pak works immediately.
        let mut applied = sync_pif_ports(0, 0b0001, 4, |p, s| pif.set_port_state(p, s));
        assert_eq!(applied, 0b0001);
        assert_eq!(pif.port_state(0), PortState::StandardControllerRumblePak);
        assert_eq!(pif.port_state(1), PortState::Absent);
        pif.set_rumble(0, true).expect("P1 has Rumble Pak");
        assert!(pif.rumble_active(0));

        // Hot-plug P2 + P4 (capped to 3 ports -> only P2 attaches, P4 stays Absent).
        applied = sync_pif_ports(applied, 0b1011, 3, |p, s| pif.set_port_state(p, s));
        assert_eq!(applied, 0b0011);
        assert_eq!(pif.port_state(1), PortState::StandardControllerRumblePak);
        assert_eq!(pif.port_state(3), PortState::Absent);
        // P1's active rumble must survive P2 hot-plug untouched!
        assert!(pif.rumble_active(0));
        pif.set_rumble(1, true).expect("P2 has Rumble Pak");
        assert!(pif.rumble_active(1));

        // Unplug P2: P2 returns to Absent and its rumble de-energizes; P1 stays active.
        applied = sync_pif_ports(applied, 0b0001, 3, |p, s| pif.set_port_state(p, s));
        assert_eq!(applied, 0b0001);
        assert_eq!(pif.port_state(1), PortState::Absent);
        assert!(!pif.rumble_active(1));
        assert!(pif.rumble_active(0));
    }
}
