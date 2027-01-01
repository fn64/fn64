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

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::input_map::{
    MouseRoutingConfig, MouseRoutingTarget, BTN_CDOWN, BTN_CLEFT, BTN_CRIGHT, BTN_CUP, STICK_FULL,
};

pub const EMU_THREAD_NAME: &str = "fn64-emu";

/// Commands are rare (input-independent UI state, present reports, shutdown);
/// the bound only stops a wedged emulation thread from growing main's backlog.
const COMMAND_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Ready,
    FrameReady,
    /// The consumer asked the session to end, and it goes on instead.
    Stays,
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

pub use fn64_boot_harness::sync_pif_ports;

/// Fixed-point sub-pixel scale for deterministic integer mouse quantization.
pub const MOUSE_DELTA_SCALE: i32 = 16;

/// Nominal per-field mouse travel (in host pixels at `1.0` sensitivity) that
/// maps to full N64 stick deflection (`±STICK_FULL`).
const MOUSE_FULL_STICK_PX: i64 = 24;

#[derive(Debug)]
struct MouseLatchInner {
    dx_q: AtomicI32,
    dy_q: AtomicI32,
    target: AtomicU8,
    sensitivity_milli: AtomicU32,
    deadzone_q: AtomicU32,
    invert_flags: AtomicU8,
    accepts_live_input: AtomicBool,
}

impl Default for MouseLatchInner {
    fn default() -> Self {
        let cfg = MouseRoutingConfig::default();
        Self {
            dx_q: AtomicI32::new(0),
            dy_q: AtomicI32::new(0),
            target: AtomicU8::new(encode_mouse_target(cfg.target)),
            sensitivity_milli: AtomicU32::new((cfg.sensitivity * 1000.0).round() as u32),
            deadzone_q: AtomicU32::new((cfg.deadzone_px * MOUSE_DELTA_SCALE as f32).round() as u32),
            invert_flags: AtomicU8::new(encode_mouse_inverts(cfg.invert_x, cfg.invert_y)),
            accepts_live_input: AtomicBool::new(true),
        }
    }
}

fn encode_mouse_target(target: MouseRoutingTarget) -> u8 {
    match target {
        MouseRoutingTarget::Off => 0,
        MouseRoutingTarget::CButtons => 1,
        MouseRoutingTarget::AnalogStick => 2,
    }
}

fn decode_mouse_target(raw: u8) -> MouseRoutingTarget {
    match raw {
        1 => MouseRoutingTarget::CButtons,
        2 => MouseRoutingTarget::AnalogStick,
        _ => MouseRoutingTarget::Off,
    }
}

fn encode_mouse_inverts(invert_x: bool, invert_y: bool) -> u8 {
    u8::from(invert_x) | (u8::from(invert_y) << 1)
}

/// Lock-free mouse relative-delta accumulator and routing config shared across
/// the window -> `fn64-emu` input seam.
///
/// The window quantizes OS motion deltas into fixed-point integer units
/// (`1/16` px) only while mouse capture is active, and clears on any release;
/// `fn64-emu` drains once per VI field and maps them deterministically onto P1
/// C-buttons or the N64 analog stick.
#[derive(Clone, Debug, Default)]
pub struct MouseDeltaLatch(Arc<MouseLatchInner>);

impl MouseDeltaLatch {
    pub fn store_config(&self, cfg: MouseRoutingConfig) {
        let clean = cfg.sanitized();
        self.0
            .target
            .store(encode_mouse_target(clean.target), Ordering::Release);
        self.0.sensitivity_milli.store(
            (clean.sensitivity * 1000.0).round() as u32,
            Ordering::Relaxed,
        );
        self.0.deadzone_q.store(
            (clean.deadzone_px * MOUSE_DELTA_SCALE as f32).round() as u32,
            Ordering::Relaxed,
        );
        self.0.invert_flags.store(
            encode_mouse_inverts(clean.invert_x, clean.invert_y),
            Ordering::Relaxed,
        );
        if clean.target == MouseRoutingTarget::Off {
            self.clear();
        }
    }

    pub fn load_config(&self) -> MouseRoutingConfig {
        let target = decode_mouse_target(self.0.target.load(Ordering::Acquire));
        let sensitivity = self.0.sensitivity_milli.load(Ordering::Relaxed) as f32 / 1000.0;
        let deadzone_px =
            self.0.deadzone_q.load(Ordering::Relaxed) as f32 / MOUSE_DELTA_SCALE as f32;
        let flags = self.0.invert_flags.load(Ordering::Relaxed);
        MouseRoutingConfig {
            target,
            sensitivity,
            invert_x: (flags & 1) != 0,
            invert_y: (flags & 2) != 0,
            deadzone_px,
        }
        .sanitized()
    }

    /// Accumulate one raw OS relative motion delta into integer fixed-point units.
    pub fn push_raw_delta(&self, dx: f64, dy: f64) {
        let quantize = |v: f64| -> i32 {
            if !v.is_finite() {
                return 0;
            }
            let scaled = (v * f64::from(MOUSE_DELTA_SCALE)).round();
            scaled.clamp(-1_000_000.0, 1_000_000.0) as i32
        };
        let qx = quantize(dx);
        let qy = quantize(dy);
        if qx != 0 {
            let _ = self
                .0
                .dx_q
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_add(qx))
                });
        }
        if qy != 0 {
            let _ = self
                .0
                .dy_q
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_add(qy))
                });
        }
    }

    /// Drain the accumulated fixed-point delta at one deterministic guest field seam.
    pub fn take_quantized_delta(&self) -> (i32, i32) {
        let dx = self.0.dx_q.swap(0, Ordering::AcqRel);
        let dy = self.0.dy_q.swap(0, Ordering::AcqRel);
        (dx, dy)
    }

    /// Discard any queued mouse motion immediately (used on capture release).
    pub fn clear(&self) {
        self.0.dx_q.store(0, Ordering::Release);
        self.0.dy_q.store(0, Ordering::Release);
    }

    /// Advertise whether `fn64-emu` is currently consuming live mouse input
    /// (false during play-recording, controller replay, or netplay). Setting
    /// `false` clears any queued deltas immediately.
    pub fn set_accepts_live_input(&self, allowed: bool) {
        self.0.accepts_live_input.store(allowed, Ordering::Release);
        if !allowed {
            self.clear();
        }
    }

    pub fn accepts_live_input(&self) -> bool {
        self.0.accepts_live_input.load(Ordering::Acquire)
    }
}

/// Pure, bit-deterministic mapping from fixed-point integer mouse deltas
/// `(dx_q, dy_q)` (in `1/16` px units) to N64 `(buttons, stick_x, stick_y)`.
pub fn quantize_mouse_input(dx_q: i32, dy_q: i32, config: MouseRoutingConfig) -> (u16, i8, i8) {
    let cfg = config.sanitized();
    if cfg.target == MouseRoutingTarget::Off || (dx_q == 0 && dy_q == 0) {
        return (0, 0, 0);
    }
    let sens_milli = (cfg.sensitivity * 1000.0).round() as i64;
    let deadzone_q = (cfg.deadzone_px * MOUSE_DELTA_SCALE as f32).round() as i64;

    // Host mouse +Y is downward; N64 +Y (Stick Up / C-Up) is upward.
    let raw_x = if cfg.invert_x {
        -i64::from(dx_q)
    } else {
        i64::from(dx_q)
    };
    let raw_y = if cfg.invert_y {
        i64::from(dy_q)
    } else {
        -i64::from(dy_q)
    };

    match cfg.target {
        MouseRoutingTarget::Off => (0, 0, 0),
        MouseRoutingTarget::CButtons => {
            let scaled_x = raw_x.saturating_mul(sens_milli) / 1000;
            let scaled_y = raw_y.saturating_mul(sens_milli) / 1000;
            let mut buttons = 0u16;
            if scaled_x > deadzone_q {
                buttons |= BTN_CRIGHT;
            } else if scaled_x < -deadzone_q {
                buttons |= BTN_CLEFT;
            }
            if scaled_y > deadzone_q {
                buttons |= BTN_CUP;
            } else if scaled_y < -deadzone_q {
                buttons |= BTN_CDOWN;
            }
            (buttons, 0, 0)
        }
        MouseRoutingTarget::AnalogStick => {
            let full_q = MOUSE_FULL_STICK_PX * i64::from(MOUSE_DELTA_SCALE);
            let map_axis = |v: i64| -> i8 {
                let mag = v.abs();
                if mag <= deadzone_q {
                    return 0;
                }
                let effective = mag - deadzone_q;
                let numerator = effective
                    .saturating_mul(sens_milli)
                    .saturating_mul(i64::from(STICK_FULL));
                let denom = full_q * 1000;
                let rounded = (numerator + denom / 2) / denom;
                let clamped = rounded.min(i64::from(STICK_FULL)) as i8;
                if v < 0 {
                    -clamped
                } else {
                    clamped
                }
            };
            (0, map_axis(raw_x), map_axis(raw_y))
        }
    }
}

/// Merge base P1 controller state with quantized mouse output cleanly without
/// integer wraparound.
pub fn merge_pad_and_mouse(pad: (u16, i8, i8), mouse: (u16, i8, i8)) -> (u16, i8, i8) {
    let buttons = pad.0 | mouse.0;
    let limit = i16::from(STICK_FULL);
    let sx = (i16::from(pad.1) + i16::from(mouse.1)).clamp(-limit, limit) as i8;
    let sy = (i16::from(pad.2) + i16::from(mouse.2)).clamp(-limit, limit) as i8;
    (buttons, sx, sy)
}

/// Why local hold-to-fast-forward is blocked in the current session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum FastForwardBlockReason {
    #[default]
    Eligible = 0,
    Netplay = 1,
    Recording = 2,
    Diagnostics = 3,
}

impl FastForwardBlockReason {
    fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::Netplay,
            2 => Self::Recording,
            3 => Self::Diagnostics,
            _ => Self::Eligible,
        }
    }

    pub const fn is_eligible(self) -> bool {
        matches!(self, Self::Eligible)
    }

    pub const fn reason_text(self) -> Option<&'static str> {
        match self {
            Self::Eligible => None,
            Self::Netplay => {
                Some("Fast-forward is unavailable during online netplay or multiplayer rooms.")
            }
            Self::Recording => Some("Fast-forward is unavailable while recording gameplay."),
            Self::Diagnostics => {
                Some("Fast-forward is unavailable during deterministic capture or replay.")
            }
        }
    }
}

#[derive(Debug, Default)]
struct FastForwardLatchInner {
    requested: AtomicBool,
    active: AtomicBool,
    block_reason: AtomicU8,
}

/// Lock-free hold-to-fast-forward state shared between the window thread and
/// `fn64-emu`. Ineligible sessions (netplay, recording, deterministic
/// diagnostics) reject fast-forward unconditionally.
#[derive(Clone, Debug, Default)]
pub struct FastForwardLatch(Arc<FastForwardLatchInner>);

impl FastForwardLatch {
    pub fn set_block_reason(&self, reason: FastForwardBlockReason) {
        self.0.block_reason.store(reason as u8, Ordering::Release);
        if !reason.is_eligible() {
            self.0.active.store(false, Ordering::Release);
        }
    }

    pub fn block_reason(&self) -> FastForwardBlockReason {
        FastForwardBlockReason::from_raw(self.0.block_reason.load(Ordering::Acquire))
    }

    pub fn set_requested(&self, requested: bool) {
        self.0.requested.store(requested, Ordering::Release);
    }

    pub fn is_requested(&self) -> bool {
        self.0.requested.load(Ordering::Acquire)
    }

    pub fn is_requested_and_eligible(&self) -> bool {
        self.is_requested() && self.block_reason().is_eligible()
    }

    pub fn set_active(&self, active: bool) {
        let allowed = active && self.block_reason().is_eligible();
        self.0.active.store(allowed, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.0.active.load(Ordering::Acquire)
    }
}

/// Encoded active P1 accessory + live P1 Controller Pak backup restore bridge
/// shared between the window thread and `fn64-emu`.
#[derive(Debug, Default)]
struct AccessoryBridgeInner {
    /// `0` = Rumble Pak, `1` = Controller Pak, `2` = None.
    active_p1_accessory: AtomicU8,
    pak_mounted: AtomicBool,
    restore_request: Mutex<Option<String>>,
    restore_result: Mutex<Option<Result<String, String>>>,
}

#[derive(Clone, Debug, Default)]
pub struct AccessoryBridge(Arc<AccessoryBridgeInner>);

impl AccessoryBridge {
    pub fn set_active_p1(&self, code: u8, pak_mounted: bool) {
        self.0.active_p1_accessory.store(code, Ordering::Release);
        self.0.pak_mounted.store(pak_mounted, Ordering::Release);
    }

    pub fn active_p1_code(&self) -> u8 {
        self.0.active_p1_accessory.load(Ordering::Acquire)
    }

    pub fn is_pak_mounted(&self) -> bool {
        self.0.pak_mounted.load(Ordering::Acquire)
    }

    pub fn request_pak_restore(&self, file_name: String) {
        *self
            .0
            .restore_request
            .lock()
            .expect("accessory restore request poisoned") = Some(file_name);
    }

    pub fn take_pak_restore_request(&self) -> Option<String> {
        self.0
            .restore_request
            .lock()
            .expect("accessory restore request poisoned")
            .take()
    }

    pub fn publish_pak_restore_result(&self, result: Result<String, String>) {
        *self
            .0
            .restore_result
            .lock()
            .expect("accessory restore result poisoned") = Some(result);
    }

    pub fn take_pak_restore_result(&self) -> Option<Result<String, String>> {
        self.0
            .restore_result
            .lock()
            .expect("accessory restore result poisoned")
            .take()
    }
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
    mouse: MouseDeltaLatch,
    port_mask: ControllerPortMask,
    rumble: RumbleLatch,
    fast_forward: FastForwardLatch,
    accessories: AccessoryBridge,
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

    pub fn stay(&self) {
        (self.waker)(SessionEvent::Stays);
    }

    pub fn pad(&self) -> PadLatch {
        self.pad.clone()
    }

    pub fn mouse(&self) -> MouseDeltaLatch {
        self.mouse.clone()
    }

    pub fn port_mask(&self) -> ControllerPortMask {
        self.port_mask.clone()
    }

    pub fn rumble(&self) -> RumbleLatch {
        self.rumble.clone()
    }

    pub fn fast_forward(&self) -> FastForwardLatch {
        self.fast_forward.clone()
    }

    pub fn accessories(&self) -> AccessoryBridge {
        self.accessories.clone()
    }

    pub fn try_command(&self) -> CommandPoll<C> {
        match self.commands.try_recv() {
            Ok(command) => CommandPoll::Command(command),
            Err(TryRecvError::Empty) => CommandPoll::Idle,
            Err(TryRecvError::Disconnected) => CommandPoll::Disconnected,
        }
    }

    /// Block until `deadline` or a command arrives using plain OS wait
    /// primitives (zero spin-wait CPU burn). Suitable for idle polling,
    /// shutdown drains, and stalled netplay deadlines.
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

    /// Frame-paced wait until `deadline` or a command arrives.
    ///
    /// macOS `mpsc::recv_timeout` routinely oversleeps 2-7 ms under OS timer
    /// coalescing, consuming up to 40% of a 60 Hz frame budget before the next
    /// field pump begins. Step down coarse sleeps before a short yield/spin
    /// finish so commands still wake immediately while active frame deadlines
    /// land within sub-millisecond accuracy. Callers waiting on stalled-netplay
    /// or non-paced polls must use [`Schedule::PollAt`] / [`Self::command_until`]
    /// so short `<= 2 ms` poll deadlines never spin-burn CPU.
    pub fn command_until_paced(&self, deadline: Instant) -> CommandPoll<C> {
        const SPIN_FINISH_MARGIN: std::time::Duration = std::time::Duration::from_millis(2);
        const SHORT_YIELD_THRESHOLD: std::time::Duration = std::time::Duration::from_micros(250);
        const LONG_WAIT_MARGIN: std::time::Duration = std::time::Duration::from_millis(8);
        const LONG_WAIT_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(16);
        loop {
            let now = Instant::now();
            if now >= deadline {
                return self.try_command();
            }
            let remaining = deadline - now;
            if remaining > SPIN_FINISH_MARGIN {
                let coarse = if remaining > LONG_WAIT_THRESHOLD {
                    remaining - LONG_WAIT_MARGIN
                } else {
                    (remaining - SPIN_FINISH_MARGIN).min(remaining / 2)
                };
                match self.commands.recv_timeout(coarse) {
                    Ok(command) => return CommandPoll::Command(command),
                    Err(RecvTimeoutError::Disconnected) => return CommandPoll::Disconnected,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            } else {
                match self.try_command() {
                    CommandPoll::Idle => {
                        if remaining > SHORT_YIELD_THRESHOLD {
                            std::thread::yield_now();
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                    other => return other,
                }
            }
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
    mouse: MouseDeltaLatch,
    port_mask: ControllerPortMask,
    rumble: RumbleLatch,
    fast_forward: FastForwardLatch,
    accessories: AccessoryBridge,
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
        let mouse = MouseDeltaLatch::default();
        let port_mask = ControllerPortMask::default();
        let rumble = RumbleLatch::default();
        let fast_forward = FastForwardLatch::default();
        let accessories = AccessoryBridge::default();
        let endpoint = EmulationEndpoint {
            commands: command_rx,
            ready: Some(ready_tx),
            frames: Arc::clone(&frames),
            pad: pad.clone(),
            mouse: mouse.clone(),
            port_mask: port_mask.clone(),
            rumble: rumble.clone(),
            fast_forward: fast_forward.clone(),
            accessories: accessories.clone(),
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
            mouse,
            port_mask,
            rumble,
            fast_forward,
            accessories,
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

    pub fn mouse(&self) -> &MouseDeltaLatch {
        &self.mouse
    }

    pub fn port_mask(&self) -> &ControllerPortMask {
        &self.port_mask
    }

    pub fn rumble_mask(&self) -> u8 {
        self.rumble.load_mask()
    }

    pub fn fast_forward(&self) -> &FastForwardLatch {
        &self.fast_forward
    }

    pub fn accessories(&self) -> &AccessoryBridge {
        &self.accessories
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
    /// Frame-paced wall deadline (uses tight spin/yield finish to prevent OS
    /// timer-coalescing overshoot on active 60 Hz field pacing).
    At(Instant),
    /// Blocking poll deadline (uses plain `recv_timeout` without spin-wait;
    /// used for stalled netplay or idle network polling so `<= 2 ms` poll
    /// intervals never burn CPU).
    PollAt(Instant),
    /// Nothing to do until a command arrives (not started, or paused).
    Idle,
}

impl Schedule {
    /// Select blocking [`Schedule::PollAt`] for stalled/idle network poll
    /// deadlines and paced [`Schedule::At`] only when an active frame deadline
    /// is the earliest wake event.
    pub fn for_poll_or_frame(
        netplay_stalled: bool,
        network_deadline: Option<Instant>,
        frame_deadline: Option<Instant>,
    ) -> Self {
        if netplay_stalled {
            return network_deadline.map_or(Self::Idle, Self::PollAt);
        }
        match (frame_deadline, network_deadline) {
            (None, None) => Self::Idle,
            (None, Some(network)) => Self::PollAt(network),
            (Some(frame), Some(network)) if network < frame => Self::PollAt(network),
            (Some(frame), _) => Self::At(frame),
        }
    }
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
            Schedule::At(deadline) | Schedule::PollAt(deadline) if Instant::now() >= deadline => {
                None
            }
            Schedule::At(deadline) => {
                emulator.before_wait();
                let start = Instant::now();
                let polled = endpoint.command_until_paced(deadline);
                if let Some(sample) = TimedWait::sample(start, deadline, Instant::now(), &polled) {
                    emulator.timed_wait(sample);
                }
                emulator.after_wait();
                Some(polled)
            }
            Schedule::PollAt(deadline) => {
                emulator.before_wait();
                let start = Instant::now();
                let polled = endpoint.command_until(deadline);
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

    #[test]
    fn f3_mouse_quantization_is_deterministic_across_split_deltas_and_respects_targets() {
        let latch = MouseDeltaLatch::default();
        let stick_cfg = MouseRoutingConfig {
            target: MouseRoutingTarget::AnalogStick,
            sensitivity: 1.0,
            invert_x: false,
            invert_y: false,
            deadzone_px: 0.0,
        };
        latch.store_config(stick_cfg);

        // One 24px right + 12px up move in a single event vs four 6px / 3px micro-events
        // produces the exact same quantized delta and N64 stick output.
        latch.push_raw_delta(24.0, -12.0);
        let single = latch.take_quantized_delta();
        for _ in 0..4 {
            latch.push_raw_delta(6.0, -3.0);
        }
        let split = latch.take_quantized_delta();
        assert_eq!(single, split);
        assert_eq!(
            quantize_mouse_input(single.0, single.1, stick_cfg),
            (0, STICK_FULL, STICK_FULL / 2)
        );
        // Draining again with no motion returns neutral.
        assert_eq!(latch.take_quantized_delta(), (0, 0));

        // C-button routing respects deadzone, sensitivity, and axis invert.
        let c_cfg = MouseRoutingConfig {
            target: MouseRoutingTarget::CButtons,
            sensitivity: 1.0,
            invert_x: true,
            invert_y: false,
            deadzone_px: 2.0,
        };
        assert_eq!(
            quantize_mouse_input(2 * MOUSE_DELTA_SCALE, 0, c_cfg),
            (0, 0, 0),
            "motion within deadzone produces no C-button"
        );
        assert_eq!(
            quantize_mouse_input(5 * MOUSE_DELTA_SCALE, -5 * MOUSE_DELTA_SCALE, c_cfg),
            (BTN_CLEFT | BTN_CUP, 0, 0)
        );

        // Clearing on capture release drops pending motion immediately.
        latch.push_raw_delta(50.0, 50.0);
        latch.clear();
        assert_eq!(latch.take_quantized_delta(), (0, 0));

        // Disabling live input (recording/replay/netplay bypass) clears deltas and advertises false.
        latch.push_raw_delta(16.0, -8.0);
        assert!(latch.accepts_live_input());
        latch.set_accepts_live_input(false);
        assert!(!latch.accepts_live_input());
        assert_eq!(latch.take_quantized_delta(), (0, 0));

        // Merging saturates within N64 +/-STICK_FULL bounds.
        assert_eq!(
            merge_pad_and_mouse((0x8000, 60, -60), (BTN_CUP, 50, -50)),
            (0x8000 | BTN_CUP, STICK_FULL, -STICK_FULL)
        );
    }

    #[test]
    fn f7_fast_forward_latch_blocks_netplay_recording_and_diagnostics() {
        let ff = FastForwardLatch::default();
        assert!(ff.block_reason().is_eligible());

        ff.set_requested(true);
        assert!(ff.is_requested_and_eligible());
        ff.set_active(true);
        assert!(ff.is_active());

        // Switching into a blocked mode clears active immediately and refuses activation.
        for reason in [
            FastForwardBlockReason::Netplay,
            FastForwardBlockReason::Recording,
            FastForwardBlockReason::Diagnostics,
        ] {
            ff.set_block_reason(reason);
            assert!(!ff.is_active());
            assert!(!ff.is_requested_and_eligible());
            ff.set_active(true);
            assert!(!ff.is_active());
            assert!(reason.reason_text().is_some());
        }
    }

    #[test]
    fn stalled_netplay_poll_schedule_uses_blocking_poll_at_and_command_until_does_not_spin() {
        let now = Instant::now();
        let net_2ms = now + Duration::from_millis(2);
        let frame_16ms = now + Duration::from_millis(16);

        // Stalled netplay always selects blocking PollAt, never frame-paced At.
        assert_eq!(
            Schedule::for_poll_or_frame(true, Some(net_2ms), Some(frame_16ms)),
            Schedule::PollAt(net_2ms)
        );
        assert_eq!(
            Schedule::for_poll_or_frame(true, Some(net_2ms), None),
            Schedule::PollAt(net_2ms)
        );
        // Idle network poll with no VI armed also uses PollAt.
        assert_eq!(
            Schedule::for_poll_or_frame(false, Some(net_2ms), None),
            Schedule::PollAt(net_2ms)
        );
        // Earlier network poll deadline before next VI uses PollAt; active VI
        // deadline as earliest event uses paced At.
        assert_eq!(
            Schedule::for_poll_or_frame(false, Some(net_2ms), Some(frame_16ms)),
            Schedule::PollAt(net_2ms)
        );
        assert_eq!(
            Schedule::for_poll_or_frame(false, Some(frame_16ms + Duration::from_millis(2)), Some(frame_16ms)),
            Schedule::At(frame_16ms)
        );
        assert_eq!(
            Schedule::for_poll_or_frame(false, None, Some(frame_16ms)),
            Schedule::At(frame_16ms)
        );

        // Exercise `Schedule::PollAt` through `run_paced` on a <= 2 ms stalled
        // netplay poll deadline and verify both timeout wakeup and immediate
        // command wakeup work cleanly via blocking `command_until`.
        struct StalledPollEmu {
            polls: usize,
            waits: Vec<TimedWait>,
            got_cmd: bool,
        }
        impl PacedEmulator<(), (), u32> for StalledPollEmu {
            fn schedule(&mut self) -> Schedule {
                if self.polls == 0 {
                    Schedule::PollAt(Instant::now() + Duration::from_millis(2))
                } else {
                    Schedule::PollAt(Instant::now() + Duration::from_secs(5))
                }
            }
            fn pump(&mut self, _endpoint: &EmulationEndpoint<(), (), u32>) -> Flow {
                self.polls += 1;
                Flow::Continue
            }
            fn command(&mut self, _endpoint: &EmulationEndpoint<(), (), u32>, cmd: u32) -> Flow {
                assert_eq!(cmd, 42);
                self.got_cmd = true;
                Flow::Exit
            }
            fn timed_wait(&mut self, sample: TimedWait) {
                self.waits.push(sample);
            }
        }

        let wakes = Arc::new(Wakes::default());
        let session = EmulationSession::<(), (), u32, StalledPollEmu>::spawn(
            wakes.waker(),
            |mut endpoint| {
                endpoint.announce_ready(());
                let mut emu = StalledPollEmu {
                    polls: 0,
                    waits: Vec::new(),
                    got_cmd: false,
                };
                run_paced(&mut emu, &endpoint);
                emu
            },
        )
        .unwrap();
        session.wait_ready().unwrap();
        // Wait briefly for the first 2 ms stalled poll timeout to fire, then send exit command.
        std::thread::sleep(Duration::from_millis(25));
        session.send(42).unwrap();
        let emu = session.join().unwrap();
        assert!(emu.got_cmd);
        assert!(emu.polls >= 1, "stalled PollAt deadline must wake and pump");
        assert!(
            emu.waits
                .iter()
                .any(|w| w.wake_reason == WakeReason::Timeout),
            "first 2 ms PollAt wait should record a timeout wake"
        );
    }
}
