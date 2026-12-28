//! Multi-port (P1–P4) gamepad input via `gilrs`, N64 octagonal-gate stick
//! calibration, Rumble Pak force-feedback haptics, and gamepad-navigable UI
//! event generation.
//!
//! Provenance (allowed public hardware documentation):
//! - Public libultra manual (`osContGetReadData`) and public N64 controller
//!   optical-encoder documentation (`n64brew` Controller / Analog Stick docs)
//!   document the physical octagonal notch boundary: cardinal maxima near
//!   `±80` (`STICK_FULL`) and 45° diagonal notch maxima near `±68..70`
//!   (`d = 68 / 80 = 0.85`). Modern circular thumbsticks only reach
//!   `80 * cos(45°) ≈ 56.6` on diagonals; projecting the unit disk onto the
//!   true 8-vertex N64 octagon with straight edges joining `(±1, 0)`,
//!   `(0, ±1)`, and `(±d, ±d)` restores authentic diagonal travel without
//!   pinning cardinal axes across a wide wedge.

use std::cell::Cell;
use std::time::{Duration, Instant};

use fn64_ui::GamepadNavEvent;
use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Repeat, Replay, Ticks};
use gilrs::{Axis, Button, Event, EventType, GamepadId, Gilrs};

use crate::input_map::{
    InputConfig, N64Button, RightStickConfig, BTN_CDOWN, BTN_CLEFT, BTN_CRIGHT, BTN_CUP, BTN_START,
    STICK_FULL,
};

/// Default right-stick deflection past which a C-button registers.
const C_STICK_THRESHOLD: f32 = 0.5;

/// Duration of a manual host rumble test pulse triggered from the Accessories UI.
pub const RUMBLE_TEST_DURATION: Duration = Duration::from_millis(350);

pub(crate) mod calibration;
#[cfg(test)]
mod database;

/// Stateful per-port Schmitt-trigger tracker converting right-stick axes into
/// digital N64 C-buttons with configurable threshold, hysteresis, and axis
/// inversion (preserving clean diagonals without boundary chatter).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RightStickTracker {
    up: bool,
    down: bool,
    left: bool,
    right: bool,
}

impl RightStickTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn update(&mut self, raw_x: f32, raw_y: f32, config: RightStickConfig) -> u16 {
        if !raw_x.is_finite() || !raw_y.is_finite() {
            self.reset();
            return 0;
        }
        let cfg = config.sanitized();
        let on = cfg.threshold;
        let off = cfg.release_threshold();
        let cx = if cfg.invert_x { -raw_x } else { raw_x };
        let cy = if cfg.invert_y { -raw_y } else { raw_y };

        if cy > on {
            self.up = true;
        } else if cy < off {
            self.up = false;
        }
        if cy < -on {
            self.down = true;
        } else if cy > -off {
            self.down = false;
        }
        if cx < -on {
            self.left = true;
        } else if cx > -off {
            self.left = false;
        }
        if cx > on {
            self.right = true;
        } else if cx < off {
            self.right = false;
        }

        let mut buttons = 0u16;
        if self.up {
            buttons |= BTN_CUP;
        }
        if self.down {
            buttons |= BTN_CDOWN;
        }
        if self.left {
            buttons |= BTN_CLEFT;
        }
        if self.right {
            buttons |= BTN_CRIGHT;
        }
        buttons
    }
}

/// Honest host force-feedback capability on one controller port, strictly
/// separate from guest N64 Rumble Pak motor state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostHapticSupport {
    /// No physical gamepad is connected to this port (P1 may still be keyboard).
    NoGamepad,
    /// Physical gamepad reports force-feedback capability and has not failed.
    Supported,
    /// Physical gamepad is connected, but OS/driver reports no force feedback.
    Unsupported,
    /// Force-feedback upload or playback failed on this pad at runtime.
    Failed,
}

impl HostHapticSupport {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NoGamepad => "No haptic device",
            Self::Supported => "Host haptics ready",
            Self::Unsupported => "No host haptics",
            Self::Failed => "Host haptics failed",
        }
    }

    pub const fn can_test(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// Result of attempting a manual host-only rumble test pulse on a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RumbleTestOutcome {
    Started,
    NoGamepad,
    Unsupported,
    Failed,
}

impl RumbleTestOutcome {
    pub fn message(self, port_one_based: u8) -> String {
        match self {
            Self::Started => format!("Testing host rumble on Port {port_one_based}…"),
            Self::NoGamepad => format!("Port {port_one_based} has no physical gamepad connected."),
            Self::Unsupported => {
                format!("Port {port_one_based}'s controller does not report host rumble support.")
            }
            Self::Failed => {
                format!("Port {port_one_based}'s controller failed force-feedback playback.")
            }
        }
    }
}

/// Explicit per-port hardware status surfaced to the Accessories UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortHardwareReport {
    pub port: u8,
    pub gamepad_connected: bool,
    pub guest_connected: bool,
    pub device_name: Option<String>,
    /// True when guest N64 software currently has the Rumble Pak motor on.
    pub guest_motor_active: bool,
    /// Honest host physical haptic actuator capability.
    pub host_haptic_support: HostHapticSupport,
    /// True while a manual host rumble test pulse is actively running.
    pub test_rumble_active: bool,
}

/// Pure classifier combining live port connection, guest Rumble Pak motor bit,
/// and physical host force-feedback support without conflating guest motor
/// state with host haptic capability.
pub fn evaluate_port_hardware_report(
    port_index: usize,
    gamepad_name: Option<String>,
    ff_supported: bool,
    ff_failed: bool,
    guest_motor_active: bool,
    test_rumble_active: bool,
) -> PortHardwareReport {
    let gamepad_connected = gamepad_name.is_some();
    let guest_connected = port_index == 0 || gamepad_connected;
    let host_haptic_support = if !gamepad_connected {
        HostHapticSupport::NoGamepad
    } else if ff_failed {
        HostHapticSupport::Failed
    } else if ff_supported {
        HostHapticSupport::Supported
    } else {
        HostHapticSupport::Unsupported
    };
    let device_name = gamepad_name.or_else(|| (port_index == 0).then(|| "Keyboard".to_owned()));
    PortHardwareReport {
        port: (port_index + 1) as u8,
        gamepad_connected,
        guest_connected,
        device_name,
        guest_motor_active,
        host_haptic_support,
        test_rumble_active: test_rumble_active && host_haptic_support.can_test(),
    }
}

pub fn evaluate_rumble_test(support: HostHapticSupport) -> RumbleTestOutcome {
    match support {
        HostHapticSupport::Supported => RumbleTestOutcome::Started,
        HostHapticSupport::NoGamepad => RumbleTestOutcome::NoGamepad,
        HostHapticSupport::Unsupported => RumbleTestOutcome::Unsupported,
        HostHapticSupport::Failed => RumbleTestOutcome::Failed,
    }
}

fn stick_buttons(cx: f32, cy: f32) -> u16 {
    let mut buttons = 0;
    if cy > C_STICK_THRESHOLD {
        buttons |= BTN_CUP;
    }
    if cy < -C_STICK_THRESHOLD {
        buttons |= BTN_CDOWN;
    }
    if cx < -C_STICK_THRESHOLD {
        buttons |= BTN_CLEFT;
    }
    if cx > C_STICK_THRESHOLD {
        buttons |= BTN_CRIGHT;
    }

    buttons
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Standard,
    N64,
    DigitalC,
}

impl Layout {
    fn detect(mapping: Option<&str>, has: impl Fn(Button) -> bool) -> Self {
        let n64 = mapping.is_some_and(|name| {
            name.split_ascii_whitespace()
                .any(|s| s.eq_ignore_ascii_case("N64"))
        });
        if !n64 {
            return Self::Standard;
        }
        if !has(Button::West) {
            return Self::N64;
        }
        if [
            Button::North,
            Button::East,
            Button::LeftThumb,
            Button::RightThumb,
        ]
        .into_iter()
        .all(has)
        {
            return Self::DigitalC;
        }
        Self::Standard
    }
}

fn mapped_buttons(
    layout: Layout,
    bindings: &std::collections::BTreeMap<N64Button, Button>,
    pressed: impl Fn(Button) -> bool,
) -> u16 {
    let mut bits = 0;
    for (&n64, &host) in bindings {
        // A two-face-button N64 mapping has no West. Respect a custom use of East.
        let button = if layout == Layout::N64
            && n64 == N64Button::B
            && host == Button::West
            && !bindings.values().any(|b| *b == Button::East)
        {
            Button::East
        } else {
            host
        };
        if pressed(button) {
            bits |= n64.bit();
        }
    }
    if layout == Layout::DigitalC {
        for (n64, host) in [
            (N64Button::CUp, Button::North),
            (N64Button::CDown, Button::East),
            (N64Button::CLeft, Button::LeftThumb),
            (N64Button::CRight, Button::RightThumb),
        ] {
            if pressed(host)
                && !bindings.contains_key(&n64)
                && !bindings.values().any(|b| *b == host)
            {
                bits |= n64.bit();
            }
        }
    }
    bits
}

/// Normalized 45° diagonal notch coordinate on the N64 octagonal gate:
/// `68 / 80 = 0.85`, so vertices sit at `(±1, 0)`, `(0, ±1)`, and `(±0.85, ±0.85)`
/// joined by straight edges (`0.85 * hi + 0.15 * lo = 0.85`).
const OCTAGON_DIAG_NOTCH: f32 = fn64_ui::input_visualizer::N64_OCTAGON_DIAGONAL_RATIO;

/// Hold duration for Start+Select chord to toggle the settings overlay without
/// touching a keyboard.
const OVERLAY_CHORD_HOLD: Duration = Duration::from_secs(1);

/// Left-stick deflection thresholds (with hysteresis) for menu D-pad nav.
const NAV_STICK_ON: f32 = 0.60;
const NAV_STICK_OFF: f32 = 0.35;

/// Deterministic 4-port gamepad slot table (unit-tested independently of OS
/// HID backends).
///
/// Tracks whether each slot has received real user input so a phantom/virtual
/// device that happened to enumerate first into slot 0 yields P1 to the first
/// real controller the player picks up and presses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSlots<Id: Copy + Eq> {
    slots: [Option<Id>; 4],
    slot_used: [bool; 4],
}

impl<Id: Copy + Eq> Default for PortSlots<Id> {
    fn default() -> Self {
        Self {
            slots: [None; 4],
            slot_used: [false; 4],
        }
    }
}

impl<Id: Copy + Eq> PortSlots<Id> {
    pub fn assign(&mut self, id: Id) -> Option<usize> {
        if let Some(existing) = self.port_of(id) {
            return Some(existing);
        }
        for (port, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(id);
                self.slot_used[port] = false;
                return Some(port);
            }
        }
        None
    }

    /// Record real button input on `id`. If `id` is in slot > 0 while slot 0
    /// has never seen input (e.g. a virtual/phantom HID device enumerated
    /// first), promote `id` into P1 (`slot 0`) by swapping the two slots.
    /// Returns the resulting port assignment and whether slot 0 was swapped.
    pub fn note_input(&mut self, id: Id) -> (Option<usize>, Option<usize>) {
        let port = match self.port_of(id) {
            Some(p) => p,
            None => match self.assign(id) {
                Some(p) => p,
                None => return (None, None),
            },
        };
        if port > 0 && !self.slot_used[0] {
            self.slots.swap(0, port);
            self.slot_used.swap(0, port);
            self.slot_used[0] = true;
            return (Some(0), Some(port));
        }
        self.slot_used[port] = true;
        (Some(port), None)
    }

    pub fn remove(&mut self, id: Id) -> Option<usize> {
        for (port, slot) in self.slots.iter_mut().enumerate() {
            if *slot == Some(id) {
                *slot = None;
                self.slot_used[port] = false;
                return Some(port);
            }
        }
        None
    }

    pub fn port_of(&self, id: Id) -> Option<usize> {
        self.slots.iter().position(|slot| *slot == Some(id))
    }

    pub fn get(&self, port: usize) -> Option<Id> {
        self.slots.get(port).copied().flatten()
    }

    /// Effective ID for P1 (`port 0`): slot 0 when populated, else the lone
    /// connected pad if only one pad is attached (e.g. after P1 disconnected
    /// leaving one controller in slot 1).
    pub fn effective_p1(&self) -> Option<Id> {
        if let Some(p0) = self.slots[0] {
            return Some(p0);
        }
        let mut iter = self.slots.iter().filter_map(|s| *s);
        let first = iter.next()?;
        if iter.next().is_none() {
            Some(first)
        } else {
            None
        }
    }

    /// 4-bit mask of occupied ports (bit 0 always reflects P1 keyboard/pad
    /// presence once ORed by caller).
    pub fn occupied_mask(&self) -> u8 {
        let mut mask = 0u8;
        for (port, slot) in self.slots.iter().enumerate() {
            if slot.is_some() {
                mask |= 1u8 << port;
            }
        }
        mask
    }
}

/// Pure hold-chord + edge-triggered stick-navigation tracker (unit-tested
/// headlessly without hardware gamepads).
#[derive(Debug, Default)]
struct UiNavTracker {
    chord_started: Option<Instant>,
    chord_fired: bool,
    stick_up: bool,
    stick_down: bool,
    stick_left: bool,
    stick_right: bool,
}

impl UiNavTracker {
    fn update_chord(&mut self, start_held: bool, select_held: bool, now: Instant) -> bool {
        if start_held && select_held {
            let started = *self.chord_started.get_or_insert(now);
            if !self.chord_fired && now.saturating_duration_since(started) >= OVERLAY_CHORD_HOLD {
                self.chord_fired = true;
                return true;
            }
        } else {
            self.chord_started = None;
            self.chord_fired = false;
        }
        false
    }

    fn update_stick(&mut self, sx: f32, sy: f32, out: &mut Vec<GamepadNavEvent>) {
        if sy > NAV_STICK_ON && !self.stick_up {
            self.stick_up = true;
            out.push(GamepadNavEvent::Up);
        } else if sy < NAV_STICK_OFF {
            self.stick_up = false;
        }
        if sy < -NAV_STICK_ON && !self.stick_down {
            self.stick_down = true;
            out.push(GamepadNavEvent::Down);
        } else if sy > -NAV_STICK_OFF {
            self.stick_down = false;
        }
        if sx < -NAV_STICK_ON && !self.stick_left {
            self.stick_left = true;
            out.push(GamepadNavEvent::Left);
        } else if sx > -NAV_STICK_OFF {
            self.stick_left = false;
        }
        if sx > NAV_STICK_ON && !self.stick_right {
            self.stick_right = true;
            out.push(GamepadNavEvent::Right);
        } else if sx < NAV_STICK_OFF {
            self.stick_right = false;
        }
    }
}

pub struct Gamepads {
    /// `None` when gilrs failed to initialize (headless CI, missing OS
    /// backend) -- the shell stays keyboard-only, loudly, not fatally.
    gilrs: Option<Gilrs>,
    pub(crate) sticks: calibration::Session,
    /// Connected gamepads assigned to N64 controller ports P1..P4 (`0..4`).
    ports: PortSlots<GamepadId>,
    /// Most recent button press drained by `poll`, for the overlay's
    /// press-to-bind capture. Cleared by `take_pressed`.
    last_pressed: Option<Button>,
    /// Queued UI navigation events produced by button presses during `poll`.
    pending_nav: Vec<GamepadNavEvent>,
    nav_tracker: UiNavTracker,
    /// When true, P1 game input stays neutral until South/East/Start/Select are
    /// released (prevents closing the overlay with a gamepad button from
    /// leaking that button press into the game).
    suppress_p1_until_nav_release: bool,
    /// Last applied 4-bit rumble mask + cached infinite-repeat FF effects per port.
    last_rumble_mask: u8,
    /// Last observed guest 4-bit Rumble Pak motor mask (separate from manual test pulses).
    guest_rumble_mask: u8,
    /// Active manual host rumble test pulse deadlines per port.
    test_rumble_until: [Option<Instant>; 4],
    /// Per-port right-stick Schmitt-trigger state for C-button hysteresis.
    right_sticks: [Cell<RightStickTracker>; 4],
    rumble_effects: [Option<Effect>; 4],
    rumble_failed: [bool; 4],
}

impl Gamepads {
    pub fn new() -> Self {
        let mut ports = PortSlots::default();
        let gilrs = match gilrs::GilrsBuilder::new()
            .with_default_filters(false)
            .set_update_state(false)
            .build()
        {
            Ok(g) => {
                let mut names = Vec::new();
                for (id, pad) in g.gamepads() {
                    if !pad.is_connected() {
                        continue;
                    }
                    if let Some(port) = ports.assign(id) {
                        names.push(format!("P{}={}", port + 1, pad.name()));
                    }
                }
                if names.is_empty() {
                    println!("[fn64-shell] gamepads: none connected (P1-P4 hotplug supported)");
                } else {
                    println!("[fn64-shell] gamepads: {}", names.join(", "));
                }
                Some(g)
            }
            Err(e) => {
                eprintln!("[fn64-shell] gamepad support unavailable ({e}) -- keyboard only");
                None
            }
        };
        Gamepads {
            gilrs,
            sticks: calibration::Session::default(),
            ports,
            last_pressed: None,
            pending_nav: Vec::new(),
            nav_tracker: UiNavTracker::default(),
            suppress_p1_until_nav_release: false,
            last_rumble_mask: 0,
            guest_rumble_mask: 0,
            test_rumble_until: [None; 4],
            right_sticks: std::array::from_fn(|_| Cell::new(RightStickTracker::default())),
            rumble_effects: [None, None, None, None],
            rumble_failed: [false; 4],
        }
    }

    /// Arm post-overlay-close input suppression until UI nav buttons release.
    pub fn suppress_p1_until_nav_release(&mut self) {
        self.suppress_p1_until_nav_release = true;
    }

    /// 4-bit connected port mask for `ControllerPortMask` (bit 0 is always set
    /// for keyboard/P1; bits 1..4 reflect connected P2–P4 controllers).
    pub fn connected_port_mask(&self) -> u8 {
        self.ports.occupied_mask() | 0x01
    }

    /// Drain pending gilrs events. Call once per event-loop tick, BEFORE
    /// reading state -- gilrs's cached gamepad state only advances when
    /// events are consumed.
    pub fn poll(&mut self) {
        let Some(gilrs) = self.gilrs.as_mut() else {
            return;
        };
        let player = self.ports.effective_p1().and_then(|id| {
            gilrs
                .connected_gamepad(id)
                .map(|pad| (id.into(), pad.uuid()))
        });
        self.sticks.select(player);
        while let Some(Event { id, event, .. }) = calibration::next_event(gilrs, &mut self.sticks) {
            match event {
                EventType::ButtonPressed(button, _) => {
                    let (_, swapped_from) = self.ports.note_input(id);
                    if let Some(old_slot) = swapped_from {
                        // Swap cached rumble state with the promoted slot.
                        if let Some(e) = self.rumble_effects[0].take() {
                            let _ = e.stop();
                        }
                        if let Some(e) = self.rumble_effects[old_slot].take() {
                            let _ = e.stop();
                        }
                        self.rumble_failed[0] = false;
                        self.rumble_failed[old_slot] = false;
                        self.test_rumble_until[0] = None;
                        self.test_rumble_until[old_slot] = None;
                        self.right_sticks[0].set(RightStickTracker::default());
                        self.right_sticks[old_slot].set(RightStickTracker::default());
                        self.last_rumble_mask &= !(1u8 | (1u8 << old_slot));
                    }
                    self.last_pressed = Some(button);
                    if let Some(nav) = button_to_ui_nav(button) {
                        self.pending_nav.push(nav);
                    }
                }
                EventType::Connected => {
                    let name = gilrs.gamepad(id).name().to_string();
                    match self.ports.assign(id) {
                        Some(port) => {
                            self.rumble_failed[port] = false;
                            println!("[fn64-shell] gamepad connected on P{}: {name}", port + 1);
                        }
                        None => {
                            println!(
                                "[fn64-shell] gamepad connected (all 4 ports occupied): {name}"
                            );
                        }
                    }
                }
                EventType::Disconnected => {
                    if let Some(port) = self.ports.remove(id) {
                        println!("[fn64-shell] gamepad disconnected from P{}", port + 1);
                        if let Some(effect) = self.rumble_effects[port].take() {
                            let _ = effect.stop();
                        }
                        self.rumble_failed[port] = false;
                        self.test_rumble_until[port] = None;
                        self.right_sticks[port].set(RightStickTracker::default());
                        self.last_rumble_mask &= !(1u8 << port);
                    } else {
                        println!("[fn64-shell] gamepad disconnected");
                    }
                }
                _ => {}
            }
        }
        let current = self.p1_pad().map(|pad| (pad.id().into(), pad.uuid()));
        self.sticks.select(current);
        if self.suppress_p1_until_nav_release {
            let nav_still_held = self.p1_pad().is_some_and(|pad| {
                pad.is_pressed(Button::South)
                    || pad.is_pressed(Button::East)
                    || pad.is_pressed(Button::Start)
                    || pad.is_pressed(Button::Select)
            });
            if !nav_still_held {
                self.suppress_p1_until_nav_release = false;
            }
        }
    }

    /// Drain edge-triggered gamepad navigation events for `fn64-ui` (including
    /// the 1.0 s Start+Select overlay toggle chord and left-stick navigation).
    pub fn poll_ui_nav(&mut self, now: Instant, overlay_open: bool) -> Vec<GamepadNavEvent> {
        let mut out = Vec::new();
        let (start_held, select_held, sx, sy) = match self.p1_pad() {
            Some(pad) => (
                pad.is_pressed(Button::Start),
                pad.is_pressed(Button::Select),
                pad.value(Axis::LeftStickX),
                pad.value(Axis::LeftStickY),
            ),
            None => (false, false, 0.0, 0.0),
        };
        if self
            .nav_tracker
            .update_chord(start_held, select_held, now)
        {
            out.push(GamepadNavEvent::ToggleOverlay);
        }
        if overlay_open {
            out.append(&mut self.pending_nav);
            if !matches!(
                self.sticks.status(),
                fn64_ui::StickCalibration::Measuring { .. }
            ) {
                self.nav_tracker.update_stick(sx, sy, &mut out);
            }
        } else {
            self.pending_nav.clear();
            let _ = self.nav_tracker.update_stick(0.0, 0.0, &mut Vec::new());
        }
        out
    }

    /// Synchronize the guest's 4-bit Rumble Pak motor mask (ORed with any
    /// active manual host rumble test pulses) onto connected pads'
    /// force-feedback actuators. Caches one infinite-repeat `Effect` per port
    /// and reuses `play()`/`stop()` across rapid motor pulses so FF upload
    /// slots are never thrashed and sustained motors never expire.
    pub fn sync_rumble(&mut self, guest_mask: u8) {
        self.sync_rumble_at(guest_mask, Instant::now());
    }

    pub fn sync_rumble_at(&mut self, guest_mask: u8, now: Instant) {
        self.guest_rumble_mask = guest_mask & 0x0F;
        let mut test_mask = 0u8;
        for (port, deadline) in self.test_rumble_until.iter_mut().enumerate() {
            if let Some(until) = *deadline {
                if now < until {
                    test_mask |= 1u8 << port;
                } else {
                    *deadline = None;
                }
            }
        }
        let mask = (self.guest_rumble_mask | test_mask) & 0x0F;
        if mask == self.last_rumble_mask {
            return;
        }
        let Some(gilrs) = self.gilrs.as_mut() else {
            self.last_rumble_mask = mask;
            return;
        };
        for port in 0..4 {
            let bit = 1u8 << port;
            let want = (mask & bit) != 0;
            let had = (self.last_rumble_mask & bit) != 0;
            if want == had {
                continue;
            }
            if want {
                let id = if port == 0 {
                    self.ports.effective_p1()
                } else {
                    self.ports.get(port)
                };
                let Some(id) = id else {
                    continue;
                };
                if !gilrs.gamepad(id).is_ff_supported() {
                    continue;
                }
                if self.rumble_effects[port].is_none() && !self.rumble_failed[port] {
                    let built = EffectBuilder::new()
                        .add_effect(BaseEffect {
                            kind: BaseEffectType::Strong { magnitude: 45_000 },
                            scheduling: Replay {
                                play_for: Ticks::from_ms(1_000),
                                with_delay: Ticks::from_ms(0),
                                ..Default::default()
                            },
                            ..Default::default()
                        })
                        .add_effect(BaseEffect {
                            kind: BaseEffectType::Weak { magnitude: 30_000 },
                            scheduling: Replay {
                                play_for: Ticks::from_ms(1_000),
                                with_delay: Ticks::from_ms(0),
                                ..Default::default()
                            },
                            ..Default::default()
                        })
                        .repeat(Repeat::Infinitely)
                        .gamepads(&[id])
                        .finish(gilrs);
                    match built {
                        Ok(effect) => self.rumble_effects[port] = Some(effect),
                        Err(err) => {
                            self.rumble_failed[port] = true;
                            eprintln!(
                                "[fn64-shell] P{} rumble effect upload failed ({err}) -- disabling haptics on this pad",
                                port + 1
                            );
                        }
                    }
                }
                if let Some(effect) = self.rumble_effects[port].as_ref() {
                    if let Err(err) = effect.play() {
                        if !self.rumble_failed[port] {
                            self.rumble_failed[port] = true;
                            eprintln!("[fn64-shell] P{} rumble play failed: {err}", port + 1);
                        }
                    }
                }
            } else if let Some(effect) = self.rumble_effects[port].as_ref() {
                if let Err(err) = effect.stop() {
                    if !self.rumble_failed[port] {
                        self.rumble_failed[port] = true;
                        eprintln!("[fn64-shell] P{} rumble stop failed: {err}", port + 1);
                    }
                }
            }
        }
        self.last_rumble_mask = mask;
    }

    /// Trigger a short host-only rumble test pulse on 0-based port `port in 0..4`.
    /// Never modifies guest N64 Rumble Pak state.
    pub fn trigger_rumble_test(&mut self, port: usize, now: Instant) -> RumbleTestOutcome {
        if port >= 4 {
            return RumbleTestOutcome::NoGamepad;
        }
        let report = self.port_hardware_report(port, now);
        let outcome = evaluate_rumble_test(report.host_haptic_support);
        if outcome == RumbleTestOutcome::Started {
            self.test_rumble_until[port] = Some(now + RUMBLE_TEST_DURATION);
            self.sync_rumble_at(self.guest_rumble_mask, now);
            if self.rumble_failed[port] {
                self.test_rumble_until[port] = None;
                return RumbleTestOutcome::Failed;
            }
        }
        outcome
    }

    /// Build honest hardware/haptic status reports for all four controller ports.
    pub fn port_hardware_reports(&self, now: Instant) -> [PortHardwareReport; 4] {
        std::array::from_fn(|port| self.port_hardware_report(port, now))
    }

    fn port_hardware_report(&self, port: usize, now: Instant) -> PortHardwareReport {
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        let (name, ff_supported) = match pad {
            Some(pad) => (Some(pad.name().to_string()), pad.is_ff_supported()),
            None => (None, false),
        };
        let guest_motor_active = (self.guest_rumble_mask & (1u8 << port)) != 0;
        let test_rumble_active = self.test_rumble_until[port].is_some_and(|until| now < until);
        evaluate_port_hardware_report(
            port,
            name,
            ff_supported,
            self.rumble_failed[port],
            guest_motor_active,
            test_rumble_active,
        )
    }

    /// The most recent button press since the last call (capture mode).
    pub fn take_pressed(&mut self) -> Option<Button> {
        self.last_pressed.take()
    }

    /// Raw left-stick position in [-1, 1] per axis, for the overlay's live
    /// scope. Reads the same effective P1 pad that drives P1 gameplay.
    pub fn raw_stick(&self) -> (f32, f32) {
        let Some(pad) = self.p1_pad() else {
            return (0.0, 0.0);
        };
        (pad.value(Axis::LeftStickX), pad.value(Axis::LeftStickY))
    }

    /// Resolve P1 (`port = 0`) against `config`.
    pub fn resolve(&self, config: &InputConfig) -> (u16, i8, i8) {
        self.resolve_port(0, config)
    }

    /// Resolve controller port `port in 0..4` against `config`:
    /// `(buttons, stick_x, stick_y)` in `set_controller_state` units.
    /// Neutral when no pad is assigned to `port`.
    pub fn resolve_port(&self, port: usize, config: &InputConfig) -> (u16, i8, i8) {
        if port == 0 && self.suppress_p1_until_nav_release {
            return (0, 0, 0);
        }
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        let Some(pad) = pad else {
            return (0, 0, 0);
        };

        let suppress_start = port == 0 && pad.is_pressed(Button::Select);
        let layout = Layout::detect(pad.map_name(), |b| pad.button_code(b).is_some());
        let effective_map = config.effective_gamepad_map_for_port(port);
        let mut buttons = mapped_buttons(layout, &effective_map, |b| pad.is_pressed(b));
        if suppress_start {
            buttons &= !BTN_START;
        }

        // Right stick -> C-buttons with configurable threshold, hysteresis, and
        // axis invert. Additive with any C bindings in the map.
        let cx = pad.value(Axis::RightStickX);
        let cy = pad.value(Axis::RightStickY);
        let mut tracker = self.right_sticks[port].get();
        buttons |= tracker.update(cx, cy, config.effective_right_stick());
        self.right_sticks[port].set(tracker);

        let (sx, sy) = map_n64_stick(
            pad.value(Axis::LeftStickX),
            pad.value(Axis::LeftStickY),
            config.effective_deadzone(),
            config.effective_stick_sensitivity(),
            config.effective_octagonal_gate(),
        );
        (buttons, sx, sy)
    }

    /// True when the P1 pad has `button` currently held -- used by the overlay
    /// to preview bindings consistently with P1 gameplay.
    pub fn is_pressed(&self, button: Button) -> bool {
        self.p1_pad().is_some_and(|p| p.is_pressed(button))
    }

    /// Human name of the P1 pad, for the overlay header.
    pub fn active_name(&self) -> Option<String> {
        self.p1_pad().map(|p| p.name().to_string())
    }

    fn pad_for_port(&self, port: usize) -> Option<gilrs::Gamepad<'_>> {
        let gilrs = self.gilrs.as_ref()?;
        let id = self.ports.get(port)?;
        gilrs.connected_gamepad(id)
    }

    fn p1_pad(&self) -> Option<gilrs::Gamepad<'_>> {
        let gilrs = self.gilrs.as_ref()?;
        let id = self.ports.effective_p1()?;
        gilrs.connected_gamepad(id)
    }
}

impl Drop for Gamepads {
    fn drop(&mut self) {
        for effect in &mut self.rumble_effects {
            if let Some(effect) = effect.take() {
                let _ = effect.stop();
            }
        }
    }
}

fn button_to_ui_nav(button: Button) -> Option<GamepadNavEvent> {
    match button {
        Button::DPadUp => Some(GamepadNavEvent::Up),
        Button::DPadDown => Some(GamepadNavEvent::Down),
        Button::DPadLeft => Some(GamepadNavEvent::Left),
        Button::DPadRight => Some(GamepadNavEvent::Right),
        Button::South => Some(GamepadNavEvent::Activate),
        Button::East => Some(GamepadNavEvent::Back),
        Button::LeftTrigger => Some(GamepadNavEvent::PrevTab),
        Button::RightTrigger => Some(GamepadNavEvent::NextTab),
        _ => None,
    }
}

/// Radial deadzone + sensitivity curve + optional N64 octagonal-gate projection.
///
/// Maps circular modern stick inputs `(x, y)` in `[-1, 1]^2` onto N64
/// `OSContPad` stick coordinates (`±STICK_FULL` at cardinals, `±68` at 45°
/// diagonals, connected by straight octagonal edges when `octagonal_gate` is
/// true).
pub fn map_n64_stick(
    x: f32,
    y: f32,
    deadzone: f32,
    sensitivity: f32,
    octagonal_gate: bool,
) -> (i8, i8) {
    if !x.is_finite() || !y.is_finite() {
        return (0, 0);
    }
    let dz = deadzone.clamp(0.0, 0.9);
    let mag = (x * x + y * y).sqrt();
    if mag <= dz || mag == 0.0 {
        return (0, 0);
    }
    let norm_mag = ((mag - dz) / (1.0 - dz)).clamp(0.0, 1.0);
    let sens = if sensitivity.is_finite() {
        sensitivity.clamp(0.5, 2.0)
    } else {
        1.0
    };
    let curved = norm_mag.powf(1.0 / sens);
    let ux = x / mag;
    let uy = y / mag;

    let (mx, my) = if octagonal_gate {
        // Exact 8-vertex octagon joining cardinal vertices (1, 0) and diagonal
        // notch vertices (d, d) where d = OCTAGON_DIAG_NOTCH (0.85 = 68/80):
        // along the first-octant edge, d*hi + (1 - d)*lo = d.
        let ax = ux.abs();
        let ay = uy.abs();
        let hi = ax.max(ay);
        let lo = ax.min(ay);
        let d = OCTAGON_DIAG_NOTCH;
        let r_oct = d / (d * hi + (1.0 - d) * lo);
        let r = curved * r_oct;
        (ux * r, uy * r)
    } else {
        (ux * curved, uy * curved)
    };

    let full = STICK_FULL as f32;
    let to_n64 = |v: f32| (v * full).round().clamp(-full, full) as i8;
    (to_n64(mx), to_n64(my))
}

/// Radial deadzone + linear circular rescale (legacy compatibility helper).
pub fn apply_deadzone(x: f32, y: f32, deadzone: f32) -> (i8, i8) {
    map_n64_stick(x, y, deadzone, 1.0, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "physical controller check, read P1 levels with --nocapture"]
    fn button_check() {
        let mut pads = Gamepads::new();
        let config = InputConfig::default();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(180) {
            pads.poll();
            let _ = pads.poll_ui_nav(Instant::now(), false);
            let (bits, x, y) = pads.resolve(&config);
            let connected = pads.p1_pad().is_some();
            let mask = pads.connected_port_mask();
            println!("P1 {connected} {mask} {bits} {x} {y}");
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    #[test]
    fn digital_c_buttons_follow_only_an_n64_mapping() {
        use crate::input_map::{BTN_A, BTN_B, BTN_Z};
        let line = "030000007e0500001920000001000000,NSO N64 Controller,a:b1,x:b0,y:b2,b:b7,leftstick:b3,rightstick:b8,dpdown:h0.4,dpleft:h0.8,dpright:h0.2,dpup:h0.1,guide:b12,leftshoulder:b4,lefttrigger:b6,leftx:a0,lefty:a1,rightshoulder:b5,righttrigger:b10,start:b9,platform:Mac OS X,";
        let layout = Layout::detect(line.split(',').nth(1), |_| true);
        let mut map = InputConfig::default().gamepad;
        for (entry, host, bit) in [
            ("y:b2", Button::North, BTN_CUP),
            ("b:b7", Button::East, BTN_CDOWN),
            ("leftstick:b3", Button::LeftThumb, BTN_CLEFT),
            ("rightstick:b8", Button::RightThumb, BTN_CRIGHT),
            ("a:b1", Button::South, BTN_A),
            ("x:b0", Button::West, BTN_B),
            ("lefttrigger:b6", Button::LeftTrigger2, BTN_Z),
        ] {
            assert!(line.split(',').any(|pair| pair == entry));
            assert_eq!(mapped_buttons(layout, &map, |b| b == host), bit);
            if bit & 15 != 0 {
                for other in [None, Some("Standard Controller"), Some("XN64")] {
                    assert_eq!(
                        mapped_buttons(Layout::detect(other, |_| true), &map, |b| b == host),
                        0
                    );
                }
            }
        }
        map.insert(N64Button::CLeft, Button::North);
        assert_eq!(
            mapped_buttons(layout, &map, |b| b == Button::North),
            BTN_CLEFT
        );
        assert_eq!(mapped_buttons(layout, &map, |b| b == Button::LeftThumb), 0);
    }

    #[test]
    fn stock_east_only_substitutes_for_an_unavailable_west() {
        use crate::input_map::BTN_B;
        let mut map = InputConfig::default().gamepad;
        let layout = Layout::detect(Some("NSO N64 Controller"), |b| b != Button::West);
        assert_eq!(mapped_buttons(layout, &map, |b| b == Button::East), BTN_B);
        map.insert(N64Button::CUp, Button::East);
        assert_eq!(mapped_buttons(layout, &map, |b| b == Button::East), BTN_CUP);
        map.insert(N64Button::B, Button::North);
        assert_eq!(mapped_buttons(layout, &map, |b| b == Button::North), BTN_B);
    }

    #[test]
    fn deadzone_zeroes_small_input_and_keeps_full_deflection() {
        assert_eq!(apply_deadzone(0.1, 0.05, 0.15), (0, 0));
        assert_eq!(apply_deadzone(1.0, 0.0, 0.15), (STICK_FULL, 0));
        assert_eq!(apply_deadzone(0.0, -1.0, 0.15), (0, -STICK_FULL));
        let (sx, _) = apply_deadzone(0.2, 0.0, 0.15);
        assert!((1..=8).contains(&sx), "edge-of-zone x was {sx}");
    }

    #[test]
    fn zero_deadzone_is_identity_scaling() {
        assert_eq!(apply_deadzone(0.5, 0.0, 0.0), (40, 0));
    }

    #[test]
    fn octagonal_gate_follows_true_straight_octagonal_edges_at_0_22_30_45_deg() {
        // Cardinals hit +/-80.
        assert_eq!(map_n64_stick(1.0, 0.0, 0.15, 1.0, true), (80, 0));
        assert_eq!(map_n64_stick(0.0, -1.0, 0.15, 1.0, true), (0, -80));

        // 45-degree unit-circle full deflection hits (68, 68).
        let d = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(map_n64_stick(d, d, 0.15, 1.0, true), (68, 68));
        assert_eq!(map_n64_stick(-d, -d, 0.15, 1.0, true), (-68, -68));

        // 22.5 degrees lies on the straight edge from (80, 0) to (68, 68),
        // giving ~(74.6, 30.9) -> (75, 31), NOT pinned at x=80.
        let a22 = 22.5_f32.to_radians();
        assert_eq!(map_n64_stick(a22.cos(), a22.sin(), 0.15, 1.0, true), (75, 31));

        // 30 degrees lies on the same straight edge, giving ~(72.6, 41.9) -> (73, 42).
        let a30 = 30.0_f32.to_radians();
        assert_eq!(map_n64_stick(a30.cos(), a30.sin(), 0.15, 1.0, true), (73, 42));

        // Monotonic along a 45-degree ray from deadzone edge to full travel.
        let mut prev = 0i8;
        for step in 2..=10 {
            let f = step as f32 / 10.0;
            let (sx, sy) = map_n64_stick(d * f, d * f, 0.15, 1.0, true);
            assert_eq!(sx, sy);
            assert!(sx >= prev, "non-monotonic diagonal at {f}: {sx} < {prev}");
            prev = sx;
        }
        assert_eq!(prev, 68);
    }

    #[test]
    fn port_slots_hotplug_preserves_other_players_and_promotes_active_pad_past_phantom_slot0() {
        let mut slots = PortSlots::<u32>::default();
        assert_eq!(slots.assign(10), Some(0)); // e.g. phantom/idle device
        assert_eq!(slots.assign(20), Some(1)); // real controller player picks up
        assert_eq!(slots.assign(30), Some(2));
        assert_eq!(slots.assign(40), Some(3));
        assert_eq!(slots.assign(50), None); // all 4 ports full

        // Pressing on pad 20 while slot 0 was never used swaps pad 20 into P1.
        assert_eq!(slots.note_input(20), (Some(0), Some(1)));
        assert_eq!(slots.get(0), Some(20));
        assert_eq!(slots.get(1), Some(10));

        // Once P1 has been used, P3 pressing stays on P3.
        assert_eq!(slots.note_input(30), (Some(2), None));
        assert_eq!(slots.get(0), Some(20));
        assert_eq!(slots.get(2), Some(30));

        // Disconnect P2: P1, P3, P4 stay on their ports.
        assert_eq!(slots.remove(10), Some(1));
        assert_eq!(slots.get(0), Some(20));
        assert_eq!(slots.get(1), None);
        assert_eq!(slots.get(2), Some(30));
        assert_eq!(slots.get(3), Some(40));

        // New pad takes the freed P2 slot.
        assert_eq!(slots.assign(50), Some(1));
        assert_eq!(slots.get(1), Some(50));
    }

    #[test]
    fn ui_nav_chord_requires_one_second_hold_and_fires_once() {
        let mut tracker = UiNavTracker::default();
        let t0 = Instant::now();
        assert!(!tracker.update_chord(true, true, t0));
        assert!(!tracker.update_chord(true, true, t0 + Duration::from_millis(900)));
        assert!(tracker.update_chord(true, true, t0 + Duration::from_secs(1)));
        assert!(!tracker.update_chord(true, true, t0 + Duration::from_secs(2)));
        // Releasing resets the chord so it can fire again later.
        assert!(!tracker.update_chord(false, true, t0 + Duration::from_secs(3)));
        assert!(!tracker.update_chord(true, true, t0 + Duration::from_secs(4)));
        assert!(tracker.update_chord(true, true, t0 + Duration::from_secs(5)));
    }

    #[test]
    fn f3_right_stick_hysteresis_diagonals_and_axis_invert_prevent_chatter() {
        let mut tracker = RightStickTracker::default();
        let cfg = RightStickConfig {
            threshold: 0.60,
            hysteresis: 0.20, // release below 0.40
            invert_x: false,
            invert_y: false,
        };

        // Below activation threshold -> stays neutral.
        assert_eq!(tracker.update(0.55, 0.55, cfg), 0);

        // Diagonal past threshold asserts both C-Right and C-Up cleanly.
        assert_eq!(tracker.update(0.70, 0.70, cfg), BTN_CRIGHT | BTN_CUP);

        // Wobble inside the hysteresis band (0.45 is between 0.40 and 0.60):
        // both directions remain latched without chatter.
        assert_eq!(tracker.update(0.45, 0.45, cfg), BTN_CRIGHT | BTN_CUP);

        // Drop X below release threshold (0.35 < 0.40) while Y stays in band ->
        // C-Right releases cleanly, C-Up stays held.
        assert_eq!(tracker.update(0.35, 0.45, cfg), BTN_CUP);

        // Drop Y below release threshold -> returns to neutral.
        assert_eq!(tracker.update(0.0, 0.35, cfg), 0);

        // Axis inversion flips X and Y independently.
        let inverted = RightStickConfig {
            threshold: 0.50,
            hysteresis: 0.10,
            invert_x: true,
            invert_y: true,
        };
        assert_eq!(tracker.update(0.80, 0.80, inverted), BTN_CLEFT | BTN_CDOWN);
        assert_eq!(tracker.update(-0.80, -0.80, inverted), BTN_CRIGHT | BTN_CUP);

        // Non-finite input resets cleanly to neutral.
        assert_eq!(tracker.update(f32::NAN, 0.80, inverted), 0);
    }

    #[test]
    fn f10_port_hardware_report_honestly_distinguishes_guest_motor_from_host_haptics() {
        // P1 keyboard-only with guest rumble motor ON: guest motor is active,
        // host haptics honestly report NoGamepad and test refuses.
        let p1_kb = evaluate_port_hardware_report(0, None, false, false, true, false);
        assert!(p1_kb.guest_connected);
        assert!(!p1_kb.gamepad_connected);
        assert_eq!(p1_kb.device_name.as_deref(), Some("Keyboard"));
        assert!(p1_kb.guest_motor_active);
        assert_eq!(p1_kb.host_haptic_support, HostHapticSupport::NoGamepad);
        assert!(!p1_kb.test_rumble_active);
        assert_eq!(
            evaluate_rumble_test(p1_kb.host_haptic_support),
            RumbleTestOutcome::NoGamepad
        );

        // P2 gamepad connected without host FF support while guest motor is ON.
        let p2_no_ff =
            evaluate_port_hardware_report(1, Some("USB Pad".into()), false, false, true, true);
        assert!(p2_no_ff.guest_connected);
        assert!(p2_no_ff.gamepad_connected);
        assert!(p2_no_ff.guest_motor_active);
        assert_eq!(p2_no_ff.host_haptic_support, HostHapticSupport::Unsupported);
        assert!(!p2_no_ff.test_rumble_active);
        assert_eq!(
            evaluate_rumble_test(p2_no_ff.host_haptic_support),
            RumbleTestOutcome::Unsupported
        );

        // P3 gamepad with host FF support, guest motor OFF, manual test ON.
        let p3_ff =
            evaluate_port_hardware_report(2, Some("Rumble Pad".into()), true, false, false, true);
        assert!(!p3_ff.guest_motor_active);
        assert_eq!(p3_ff.host_haptic_support, HostHapticSupport::Supported);
        assert!(p3_ff.test_rumble_active);
        assert_eq!(
            evaluate_rumble_test(p3_ff.host_haptic_support),
            RumbleTestOutcome::Started
        );

        // P4 gamepad whose FF upload failed: reports Failed honestly even if FF flag was true.
        let p4_failed =
            evaluate_port_hardware_report(3, Some("Broken FF Pad".into()), true, true, true, false);
        assert!(p4_failed.guest_motor_active);
        assert_eq!(p4_failed.host_haptic_support, HostHapticSupport::Failed);
        assert_eq!(
            evaluate_rumble_test(p4_failed.host_haptic_support),
            RumbleTestOutcome::Failed
        );
    }
}
