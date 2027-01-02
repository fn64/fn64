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
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use fn64_ui::couch::{ControllerFamily, RemapListeningState};
use fn64_ui::GamepadNavEvent;
use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Repeat, Replay, Ticks};
use gilrs::{Axis, Button, Event, EventType, GamepadId, Gilrs};
use winit::keyboard::KeyCode;

use crate::input_map::{
    InputConfig, N64Button, RightStickConfig, BTN_CDOWN, BTN_CLEFT, BTN_CRIGHT, BTN_CUP, BTN_START,
};
use crate::input_presets::preset_for_family;

/// Default right-stick deflection past which a C-button registers.
const C_STICK_THRESHOLD: f32 = 0.5;

/// Duration of a manual host rumble test pulse triggered from the Accessories UI.
pub const RUMBLE_TEST_DURATION: Duration = Duration::from_millis(350);

/// Timeout window for interactive button remap capture (lets every gamepad
/// button — including East/B — be rebound without accidentally cancelling).
pub const REMAP_CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Nominal host force-feedback actuator magnitudes at 100% intensity.
pub const RUMBLE_STRONG_BASE: u16 = 45_000;
pub const RUMBLE_WEAK_BASE: u16 = 30_000;

/// Host haptic rumble policy: master enable switch + `0.0..=1.0` intensity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RumblePolicy {
    pub enabled: bool,
    pub intensity: f32,
}

impl Default for RumblePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 1.0,
        }
    }
}

impl RumblePolicy {
    pub fn from_config(config: &InputConfig) -> Self {
        Self {
            enabled: config.effective_rumble_enabled(),
            intensity: config.effective_rumble_intensity(),
        }
        .sanitized()
    }

    pub fn sanitized(self) -> Self {
        let intensity = if self.intensity.is_finite() {
            self.intensity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self {
            enabled: self.enabled,
            intensity,
        }
    }

    /// Scaled `(strong, weak)` force-feedback magnitudes, or `(0, 0)` when muted.
    pub fn scaled_magnitudes(self) -> (u16, u16) {
        let clean = self.sanitized();
        if !clean.enabled || clean.intensity <= 0.0 {
            return (0, 0);
        }
        let strong = (f32::from(RUMBLE_STRONG_BASE) * clean.intensity)
            .round()
            .clamp(0.0, f32::from(u16::MAX)) as u16;
        let weak = (f32::from(RUMBLE_WEAK_BASE) * clean.intensity)
            .round()
            .clamp(0.0, f32::from(u16::MAX)) as u16;
        (strong, weak)
    }
}

/// Pure resolved host force-feedback dispatch plan computed from guest motor
/// state, manual test pulses, and [`RumblePolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RumbleDispatchPlan {
    pub active_mask: u8,
    pub strong_magnitude: u16,
    pub weak_magnitude: u16,
}

/// Combine guest Rumble Pak motor bits (`0..4`), manual host test bits
/// (`0..4`), and [`RumblePolicy`] into an exact host actuator dispatch plan.
pub fn evaluate_rumble_dispatch(
    policy: RumblePolicy,
    guest_mask: u8,
    test_mask: u8,
) -> RumbleDispatchPlan {
    let (strong_magnitude, weak_magnitude) = policy.scaled_magnitudes();
    if strong_magnitude == 0 && weak_magnitude == 0 {
        return RumbleDispatchPlan {
            active_mask: 0,
            strong_magnitude: 0,
            weak_magnitude: 0,
        };
    }
    RumbleDispatchPlan {
        active_mask: (guest_mask | test_mask) & 0x0F,
        strong_magnitude,
        weak_magnitude,
    }
}

/// Input device mode active when interactive button remapping begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemapInputMode {
    KeyboardMouse,
    Gamepad,
}

/// Outcome recorded when an interactive remap capture completes or exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemapCaptureOutcome {
    BoundKey {
        button: N64Button,
        code: KeyCode,
        swapped_with: Option<N64Button>,
    },
    BoundPad {
        button: N64Button,
        pad_button: Button,
        swapped_with: Option<N64Button>,
    },
    Cancelled {
        button: N64Button,
    },
    TimedOut {
        button: N64Button,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveRemap {
    port: usize,
    button: N64Button,
    mode: RemapInputMode,
    deadline: Instant,
}

/// Interactive button remapper matching `window::RemapCaptureHook`'s
/// surface (`is_listening`, `on_key_press`, `on_pad_press`, `poll`).
///
/// Cancel contract:
/// - In [`RemapInputMode::KeyboardMouse`], `Escape` cancels cleanly; reserved
///   shell keys (`F1`, `F2`, `F3`, `F11`) are ignored; any other key binds
///   with conflict swapping via [`InputConfig::remap_key_swap`].
/// - In [`RemapInputMode::Gamepad`], **every** gamepad button — including
///   `Button::East` (`B`) — can be bound cleanly via
///   [`InputConfig::remap_pad_swap`] without accidentally cancelling; cancel
///   occurs via explicit [`Self::cancel`] or the 5-second countdown expiring.
#[derive(Debug, Default)]
pub struct InteractiveRemapCapture {
    active: Option<ActiveRemap>,
    last_outcome: Option<RemapCaptureOutcome>,
}

impl InteractiveRemapCapture {
    pub const fn new() -> Self {
        Self {
            active: None,
            last_outcome: None,
        }
    }

    pub fn begin(&mut self, button: N64Button, mode: RemapInputMode, now: Instant) {
        self.begin_for_port(0, button, mode, now);
    }

    pub fn begin_for_port(
        &mut self,
        port: usize,
        button: N64Button,
        mode: RemapInputMode,
        now: Instant,
    ) {
        self.last_outcome = None;
        self.active = Some(ActiveRemap {
            port: port.min(3),
            button,
            mode,
            deadline: now + REMAP_CAPTURE_TIMEOUT,
        });
    }

    pub fn cancel(&mut self) -> bool {
        let Some(active) = self.active.take() else {
            return false;
        };
        self.last_outcome = Some(RemapCaptureOutcome::Cancelled {
            button: active.button,
        });
        true
    }

    pub fn is_listening(&self) -> bool {
        self.active.is_some()
    }

    pub fn listening_state(&self, now: Instant) -> Option<RemapListeningState> {
        let active = self.active?;
        let remaining = active.deadline.saturating_duration_since(now);
        let secs = remaining.as_secs().min(u8::MAX as u64) as u8;
        let display_secs = if remaining > Duration::ZERO {
            secs.max(1)
        } else {
            0
        };
        Some(RemapListeningState {
            button: active.button.to_ui(),
            remaining_secs: display_secs,
        })
    }

    pub fn take_outcome(&mut self) -> Option<RemapCaptureOutcome> {
        self.last_outcome.take()
    }

    /// Intercept a keyboard press while listening. Returns `true` when the
    /// keystroke was consumed by the active remap capture.
    pub fn on_key_press(&mut self, config: &mut InputConfig, code: KeyCode) -> bool {
        let Some(active) = self.active else {
            return false;
        };
        if code == KeyCode::Escape {
            self.active = None;
            self.last_outcome = Some(RemapCaptureOutcome::Cancelled {
                button: active.button,
            });
            return true;
        }
        if active.mode != RemapInputMode::KeyboardMouse {
            return false;
        }
        if matches!(code, KeyCode::F1 | KeyCode::F2 | KeyCode::F3 | KeyCode::F11) {
            return true;
        }
        let swapped_with = config.remap_key_swap(active.button, code);
        config.save();
        self.active = None;
        self.last_outcome = Some(RemapCaptureOutcome::BoundKey {
            button: active.button,
            code,
            swapped_with,
        });
        true
    }

    /// Intercept a gamepad button press while listening. Binds every button —
    /// including `Button::East` (`B`) — cleanly with conflict swapping.
    pub fn on_pad_press(&mut self, config: &mut InputConfig, button: Button) -> bool {
        let Some(active) = self.active else {
            return false;
        };
        if active.mode != RemapInputMode::Gamepad {
            return false;
        }
        if button == Button::Unknown {
            return true;
        }
        let swapped_with = config.remap_pad_swap_for_port(active.port, active.button, button);
        config.save();
        self.active = None;
        self.last_outcome = Some(RemapCaptureOutcome::BoundPad {
            button: active.button,
            pad_button: button,
            swapped_with,
        });
        true
    }

    /// Advance the 5-second remap countdown. Returns `true` if listening
    /// expired on this tick so the caller can refresh UI state.
    pub fn poll(&mut self, now: Instant) -> bool {
        let Some(active) = self.active else {
            return false;
        };
        if now >= active.deadline {
            self.active = None;
            self.last_outcome = Some(RemapCaptureOutcome::TimedOut {
                button: active.button,
            });
            return true;
        }
        false
    }

    pub fn active_mode(&self) -> Option<RemapInputMode> {
        self.active.map(|a| a.mode)
    }
}

/// Stable reconnect fingerprint derived from a gamepad's HID UUID and name
/// so mid-session unplug/replug reattaches to the original player port even
/// when the host OS assigns a new `GamepadId`.
pub fn device_reconnect_key(uuid: [u8; 16], name: &str) -> Option<u64> {
    if uuid == [0; 16] && name.trim().is_empty() {
        return None;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in uuid {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(0x0100_0000_01b3);
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(hash)
}

/// Detect the typed [`fn64_ui::ControllerProfile`] from HID GUID
/// vendor/product bytes, device name, mapping name, and button layout.
pub fn detect_controller_profile(
    uuid: [u8; 16],
    device_name: &str,
    map_name: Option<&str>,
    has_button: impl Fn(Button) -> bool,
) -> fn64_ui::ControllerProfile {
    let vid = u16::from_le_bytes([uuid[4], uuid[5]]);
    let pid = u16::from_le_bytes([uuid[8], uuid[9]]);
    let lower_name = device_name.to_ascii_lowercase();
    let lower_map = map_name.map(str::to_ascii_lowercase).unwrap_or_default();
    let layout = Layout::detect(map_name, has_button);

    // 1. NSO N64 / Brawler64 / 8BitDo 64 / USB N64 controllers (1:1 native layout)
    if n64_pads::N64PadModel::identify(uuid, device_name).is_some()
        || matches!(layout, Layout::N64 | Layout::DigitalC)
        || lower_name.contains("n64")
        || lower_name.contains("brawler64")
        || lower_name.contains("brawler 64")
        || lower_name.contains("8bitdo 64")
        || lower_name.contains("tribute64")
        || lower_map.contains("n64")
    {
        return fn64_ui::ControllerProfile::NsoN64;
    }

    // 2. 6-button pads (e.g. 8BitDo M30, Saturn / Mega Drive fightpads)
    if (vid == 0x2DC8 && matches!(pid, 0x5006 | 0x2865 | 0x5101))
        || lower_name.contains("m30")
        || lower_name.contains("6-button")
        || lower_name.contains("6 button")
        || lower_name.contains("six button")
        || lower_name.contains("saturn")
        || lower_name.contains("mega drive")
        || lower_name.contains("fightpad")
        || lower_name.contains("fighting commander")
    {
        return fn64_ui::ControllerProfile::SixButton;
    }

    // 3. PlayStation DualSense / DS4 / DualShock (Sony VID 0x054C)
    if vid == 0x054C
        || lower_name.contains("dualsense")
        || lower_name.contains("dualshock")
        || lower_name.contains("playstation")
        || lower_name.contains("ps5")
        || lower_name.contains("ps4")
        || lower_name.contains("ps3")
    {
        return fn64_ui::ControllerProfile::PlayStation;
    }

    // 4. Nintendo Switch Pro / Joy-Con (Nintendo VID 0x057E excluding NSO N64 above)
    if vid == 0x057E
        || lower_name.contains("switch pro")
        || lower_name.contains("pro controller")
        || lower_name.contains("nintendo switch")
        || lower_name.contains("joy-con")
    {
        return fn64_ui::ControllerProfile::SwitchPro;
    }

    // 5. Xbox Series / One / 360 / XInput (Microsoft VID 0x045E)
    if vid == 0x045E
        || lower_name.contains("xbox")
        || lower_name.contains("xinput")
        || lower_name.contains("x-box")
    {
        return fn64_ui::ControllerProfile::Xbox;
    }

    // 6. Generic fallback gamepad
    fn64_ui::ControllerProfile::GenericGamepad
}

/// Map a `gilrs::Button` to the host-neutral [`fn64_ui::PhysicalButton`].
pub const fn physical_button_from_gilrs(button: Button) -> Option<fn64_ui::PhysicalButton> {
    use fn64_ui::PhysicalButton as P;
    match button {
        Button::South => Some(P::South),
        Button::East => Some(P::East),
        Button::West => Some(P::West),
        Button::North => Some(P::North),
        Button::C => Some(P::C),
        Button::Z => Some(P::Z),
        Button::LeftTrigger => Some(P::LeftBumper),
        Button::RightTrigger => Some(P::RightBumper),
        Button::LeftTrigger2 => Some(P::LeftTrigger),
        Button::RightTrigger2 => Some(P::RightTrigger),
        Button::Start => Some(P::Start),
        Button::Select => Some(P::Select),
        Button::Mode => Some(P::Home),
        Button::LeftThumb => Some(P::LeftThumb),
        Button::RightThumb => Some(P::RightThumb),
        Button::DPadUp => Some(P::DPadUp),
        Button::DPadDown => Some(P::DPadDown),
        Button::DPadLeft => Some(P::DPadLeft),
        Button::DPadRight => Some(P::DPadRight),
        Button::Unknown => None,
    }
}

/// Map a host-neutral [`fn64_ui::PhysicalButton`] back to its digital `gilrs::Button`
/// (`RightStick*` directions are analog axes and return `None`).
pub const fn gilrs_button_from_physical(button: fn64_ui::PhysicalButton) -> Option<Button> {
    use fn64_ui::PhysicalButton as P;
    match button {
        P::South => Some(Button::South),
        P::East => Some(Button::East),
        P::West => Some(Button::West),
        P::North => Some(Button::North),
        P::C => Some(Button::C),
        P::Z => Some(Button::Z),
        P::LeftBumper => Some(Button::LeftTrigger),
        P::RightBumper => Some(Button::RightTrigger),
        P::LeftTrigger => Some(Button::LeftTrigger2),
        P::RightTrigger => Some(Button::RightTrigger2),
        P::Start => Some(Button::Start),
        P::Select => Some(Button::Select),
        P::Home => Some(Button::Mode),
        P::LeftThumb => Some(Button::LeftThumb),
        P::RightThumb => Some(Button::RightThumb),
        P::DPadUp => Some(Button::DPadUp),
        P::DPadDown => Some(Button::DPadDown),
        P::DPadLeft => Some(Button::DPadLeft),
        P::DPadRight => Some(Button::DPadRight),
        P::RightStickUp | P::RightStickDown | P::RightStickLeft | P::RightStickRight => None,
    }
}

/// Detect the neutral [`ControllerFamily`] from HID GUID vendor/product bytes
/// and structural layout without relying on vendor trademark strings.
pub fn detect_controller_family(
    uuid: [u8; 16],
    map_name: Option<&str>,
    has_button: impl Fn(Button) -> bool,
) -> ControllerFamily {
    let vid = u16::from_le_bytes([uuid[4], uuid[5]]);
    let pid = u16::from_le_bytes([uuid[8], uuid[9]]);
    let layout = Layout::detect(map_name, has_button);
    if n64_pads::N64PadModel::from_ids(vid, pid).is_some()
        || matches!(layout, Layout::N64 | Layout::DigitalC)
    {
        return ControllerFamily::ClassicSixButton;
    }
    match vid {
        0x054C => ControllerFamily::ShapeButtons,
        0x045E => ControllerFamily::StandardAbxy,
        0x057E => ControllerFamily::InvertedAbxy,
        0x0000 => ControllerFamily::Generic,
        _ => ControllerFamily::StandardAbxy,
    }
}

pub mod calibration;
pub mod database;
pub mod n64_pads;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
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
    bindings: &BTreeMap<N64Button, Button>,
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

/// Every button gilrs can name.
const NAMED_BUTTONS: [Button; 19] = [
    Button::South,
    Button::East,
    Button::West,
    Button::North,
    Button::C,
    Button::Z,
    Button::LeftTrigger,
    Button::RightTrigger,
    Button::LeftTrigger2,
    Button::RightTrigger2,
    Button::Start,
    Button::Select,
    Button::Mode,
    Button::LeftThumb,
    Button::RightThumb,
    Button::DPadUp,
    Button::DPadDown,
    Button::DPadLeft,
    Button::DPadRight,
];

/// Mask of [`fn64_ui::PhysicalButton::bit`]s for the named buttons held.
fn named_buttons(pressed: impl Fn(Button) -> bool) -> u32 {
    NAMED_BUTTONS
        .into_iter()
        .filter(|&button| pressed(button))
        .filter_map(physical_button_from_gilrs)
        .fold(0, |held, control| held | control.bit())
}

/// How one connected pad's controls reach the N64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PadKind {
    /// A known N64 pad, read through its own button numbering.
    N64Direct(n64_pads::N64PadModel),
    /// A pad read through gilrs names. `n64` marks a real N64 controller.
    Named { layout: Layout, n64: bool },
}

impl PadKind {
    fn detect(pad: &gilrs::Gamepad<'_>) -> Self {
        if let Some(model) = n64_pads::direct_model(pad) {
            return Self::N64Direct(model);
        }
        let layout = Layout::detect(pad.map_name(), |b| pad.button_code(b).is_some());
        Self::Named {
            layout,
            n64: layout != Layout::Standard || n64_pads::identify(pad).is_some(),
        }
    }

    const fn is_n64(self) -> bool {
        match self {
            Self::N64Direct(_) => true,
            Self::Named { n64, .. } => n64,
        }
    }

    /// Whether this pad's buttons go by the glyphs of
    /// [`fn64_ui::ControllerProfile::NsoN64`]: West is B and East is C-Down.
    const fn n64_glyphs(self) -> bool {
        matches!(
            self,
            Self::N64Direct(_)
                | Self::Named {
                    layout: Layout::DigitalC,
                    ..
                }
        )
    }

    fn ui_nav(self, button: Button) -> Option<GamepadNavEvent> {
        if self.n64_glyphs() {
            n64_pads::ui_nav(button)
        } else {
            button_to_ui_nav(button)
        }
    }
}

/// The latest press, kept until press-to-bind capture takes it.
#[derive(Debug, Clone, Copy, Default)]
struct LastPress {
    button: Option<Button>,
    /// The press means Back on the pad it came from.
    back: bool,
}

impl LastPress {
    /// Record a press and return what it does in a menu.
    fn record(&mut self, kind: PadKind, button: Button) -> Option<GamepadNavEvent> {
        let nav = kind.ui_nav(button);
        *self = Self {
            button: Some(button),
            back: nav == Some(GamepadNavEvent::Back),
        };
        nav
    }
}

/// One pad's state at one instant, detached from gilrs so that port
/// resolution can be tested without hardware.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PadSample {
    kind: PadKind,
    /// [`fn64_ui::PhysicalButton::bit`]s, in the N64 glyph layout for
    /// [`PadKind::N64Direct`] and by gilrs name otherwise.
    held: u32,
    left_stick: (f32, f32),
    right_stick: (f32, f32),
}

impl PadSample {
    fn new(kind: PadKind, raw: n64_pads::RawSnapshot, left_stick: (f32, f32)) -> Self {
        let (held, right_stick) = match kind {
            PadKind::N64Direct(model) => {
                let held = model.held(&raw);
                (held, n64_pads::c_stick(held))
            }
            PadKind::Named { .. } => (raw.named, raw.right_stick),
        };
        Self {
            kind,
            held,
            left_stick,
            right_stick,
        }
    }

    fn read(pad: &gilrs::Gamepad<'_>) -> Self {
        Self::new(
            PadKind::detect(pad),
            n64_pads::snapshot(pad),
            (pad.value(Axis::LeftStickX), pad.value(Axis::LeftStickY)),
        )
    }

    fn is_pressed(&self, button: Button) -> bool {
        n64_pads::button_held(self.held, button)
    }

    /// `(buttons, stick_x, stick_y)` for `port` in `set_controller_state` units.
    fn resolve(
        &self,
        port: usize,
        config: &InputConfig,
        tracker: &mut RightStickTracker,
    ) -> (u16, i8, i8) {
        let map = config.pad_map_for_port(port, self.kind.n64_glyphs());
        let buttons = match self.kind {
            PadKind::N64Direct(_) => n64_pads::mapped_buttons(&map, self.held),
            PadKind::Named { layout, .. } => {
                let (cx, cy) = self.right_stick;
                // Right stick -> C-buttons with configurable threshold,
                // hysteresis, and axis invert. Additive with any C bindings.
                mapped_buttons(layout, &map, |b| self.is_pressed(b))
                    | tracker.update(cx, cy, config.effective_right_stick())
            }
        };
        let (sx, sy) = calibration::scale_n64_stick(
            self.left_stick.0,
            self.left_stick.1,
            calibration::StickTuning::for_pad(config, self.kind.is_n64()),
        );
        (buttons, sx, sy)
    }

    fn menu_chord(&self) -> bool {
        (self.is_pressed(Button::Start) && self.is_pressed(Button::Select))
            || (self.kind.is_n64() && n64_pads::menu_chord(|b| self.is_pressed(b)))
    }

    fn menu_button_held(&self) -> bool {
        let buttons: &[Button] = if self.kind.n64_glyphs() {
            &n64_pads::MENU_BUTTONS
        } else {
            &[Button::South, Button::East, Button::Start, Button::Select]
        };
        buttons.iter().any(|&button| self.is_pressed(button))
    }
}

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
/// real controller the player picks up and presses, AND remembers disconnected
/// device fingerprints per port so mid-session hotplug/reconnect reattaches
/// automatically to the player's original port without restarting the game or
/// dropping an online room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSlots<Id: Copy + Eq> {
    slots: [Option<Id>; 4],
    slot_used: [bool; 4],
    slot_keys: [Option<u64>; 4],
    remembered_keys: [Option<u64>; 4],
}

impl<Id: Copy + Eq> Default for PortSlots<Id> {
    fn default() -> Self {
        Self {
            slots: [None; 4],
            slot_used: [false; 4],
            slot_keys: [None; 4],
            remembered_keys: [None; 4],
        }
    }
}

impl<Id: Copy + Eq> PortSlots<Id> {
    pub fn assign(&mut self, id: Id) -> Option<usize> {
        self.assign_with_key(id, None)
    }

    /// Assign `id` to a player port, automatically reattaching to its previous
    /// port when `reconnect_key` matches a recently disconnected occupant.
    pub fn assign_with_key(&mut self, id: Id, reconnect_key: Option<u64>) -> Option<usize> {
        if let Some(existing) = self.port_of(id) {
            if reconnect_key.is_some() {
                self.slot_keys[existing] = reconnect_key;
            }
            return Some(existing);
        }
        // 1. Reattach directly to the controller's remembered port if free.
        if let Some(key) = reconnect_key {
            for port in 0..4 {
                if self.slots[port].is_none() && self.remembered_keys[port] == Some(key) {
                    self.slots[port] = Some(id);
                    self.slot_keys[port] = Some(key);
                    self.remembered_keys[port] = None;
                    self.slot_used[port] = true;
                    return Some(port);
                }
            }
        }
        // 2. Prefer an empty port that is not reserved for another disconnected pad.
        for port in 0..4 {
            if self.slots[port].is_none() && self.remembered_keys[port].is_none() {
                self.slots[port] = Some(id);
                self.slot_keys[port] = reconnect_key;
                self.slot_used[port] = false;
                return Some(port);
            }
        }
        // 3. Fall back to any empty port if all remaining empty ports hold old reservations.
        for port in 0..4 {
            if self.slots[port].is_none() {
                self.slots[port] = Some(id);
                self.slot_keys[port] = reconnect_key;
                self.remembered_keys[port] = None;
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
        if port > 0 && !self.slot_used[0] && self.remembered_keys[0].is_none() {
            self.slots.swap(0, port);
            self.slot_used.swap(0, port);
            self.slot_keys.swap(0, port);
            self.remembered_keys.swap(0, port);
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
                if let Some(key) = self.slot_keys[port].take() {
                    self.remembered_keys[port] = Some(key);
                }
                return Some(port);
            }
        }
        None
    }

    /// Port currently remembering a disconnected device `key`, if any.
    pub fn remembered_port_of_key(&self, key: u64) -> Option<usize> {
        self.remembered_keys
            .iter()
            .position(|remembered| *remembered == Some(key))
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
    fn update_chord(&mut self, chord_held: bool, now: Instant) -> bool {
        if chord_held {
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
    last_press: LastPress,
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
    /// Host haptic policy (on/off toggle + intensity multiplier).
    rumble_policy: RumblePolicy,
    /// Uploaded `(strong, weak)` magnitudes cached per port so intensity changes
    /// rebuild the infinite-repeat effect cleanly.
    uploaded_rumble_magnitudes: [(u16, u16); 4],
    /// Active manual host rumble test pulse deadlines per port.
    test_rumble_until: [Option<Instant>; 4],
    /// Per-port right-stick Schmitt-trigger state for C-button hysteresis.
    right_sticks: [Cell<RightStickTracker>; 4],
    rumble_effects: [Option<Effect>; 4],
    rumble_failed: [bool; 4],
    /// Last observed controls of each directly read N64 pad. gilrs reports
    /// their C-buttons as axis motion, so presses are found by comparison.
    n64_held: HashMap<GamepadId, u32>,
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
                    let key = device_reconnect_key(pad.uuid(), pad.name());
                    if let Some(port) = ports.assign_with_key(id, key) {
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
        Self::with_backend(gilrs, ports)
    }

    fn with_backend(gilrs: Option<Gilrs>, ports: PortSlots<GamepadId>) -> Self {
        Gamepads {
            gilrs,
            sticks: calibration::Session::default(),
            ports,
            last_press: LastPress::default(),
            pending_nav: Vec::new(),
            nav_tracker: UiNavTracker::default(),
            suppress_p1_until_nav_release: false,
            last_rumble_mask: 0,
            guest_rumble_mask: 0,
            rumble_policy: RumblePolicy::default(),
            uploaded_rumble_magnitudes: [(0, 0); 4],
            test_rumble_until: [None; 4],
            right_sticks: std::array::from_fn(|_| Cell::new(RightStickTracker::default())),
            rumble_effects: [None, None, None, None],
            rumble_failed: [false; 4],
            n64_held: HashMap::new(),
        }
    }

    pub fn rumble_policy(&self) -> RumblePolicy {
        self.rumble_policy
    }

    /// Enable or mute host gamepad haptic playback without altering guest N64
    /// Rumble Pak motor state. Turning haptics off stops active motors at once.
    pub fn set_rumble_enabled(&mut self, enabled: bool) {
        if self.rumble_policy.enabled == enabled {
            return;
        }
        self.rumble_policy.enabled = enabled;
        if !enabled {
            for effect in &mut self.rumble_effects {
                if let Some(effect) = effect.as_ref() {
                    let _ = effect.stop();
                }
            }
            self.last_rumble_mask = 0;
        }
    }

    /// Scale host haptic rumble intensity (`0.0..=1.0`). Invalidates cached
    /// effects when magnitudes change so the next pulse plays at the new level.
    pub fn set_rumble_intensity(&mut self, intensity: f32) {
        let next = RumblePolicy {
            enabled: self.rumble_policy.enabled,
            intensity,
        }
        .sanitized();
        if next.scaled_magnitudes() != self.rumble_policy.scaled_magnitudes() {
            for port in 0..4 {
                if let Some(effect) = self.rumble_effects[port].take() {
                    let _ = effect.stop();
                }
                self.uploaded_rumble_magnitudes[port] = (0, 0);
            }
            self.last_rumble_mask = 0;
        }
        self.rumble_policy = next;
    }

    /// Synchronize host haptic enable/intensity settings from [`InputConfig`].
    pub fn apply_rumble_config(&mut self, config: &InputConfig) {
        let next = RumblePolicy::from_config(config);
        self.set_rumble_enabled(next.enabled);
        self.set_rumble_intensity(next.intensity);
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
            // A pad that is already gone has no mapping left to inspect.
            let (kind, direct) = gilrs.connected_gamepad(id).map_or(
                (
                    PadKind::Named {
                        layout: Layout::Standard,
                        n64: false,
                    },
                    None,
                ),
                |pad| match PadKind::detect(&pad) {
                    kind @ PadKind::N64Direct(model) => {
                        (kind, Some(model.held(&n64_pads::snapshot(&pad))))
                    }
                    kind @ PadKind::Named { .. } => (kind, None),
                },
            );
            let (named, n64) = match (direct, event) {
                (Some(held), _) => {
                    let before = self.n64_held.insert(id, held).unwrap_or(0);
                    (None, Some(n64_pads::newly_pressed(held, before)))
                }
                (None, EventType::ButtonPressed(button, _)) => (Some(button), None),
                (None, _) => (None, None),
            };
            for button in named.into_iter().chain(n64.into_iter().flatten()) {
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
                if let Some(nav) = self.last_press.record(kind, button) {
                    self.pending_nav.push(nav);
                }
            }
            match event {
                EventType::Connected => {
                    crate::diagnostics_export::record(crate::diagnostics_export::Event::PadConnected);
                    let pad = gilrs.gamepad(id);
                    let name = pad.name().to_string();
                    let key = device_reconnect_key(pad.uuid(), &name);
                    match self.ports.assign_with_key(id, key) {
                        Some(port) => {
                            if let Some(effect) = self.rumble_effects[port].take() {
                                let _ = effect.stop();
                            }
                            self.uploaded_rumble_magnitudes[port] = (0, 0);
                            self.rumble_failed[port] = false;
                            self.right_sticks[port].set(RightStickTracker::default());
                            self.last_rumble_mask &= !(1u8 << port);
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
                    self.n64_held.remove(&id);
                    crate::diagnostics_export::record(crate::diagnostics_export::Event::PadDisconnected);
                    if let Some(port) = self.ports.remove(id) {
                        println!("[fn64-shell] gamepad disconnected from P{}", port + 1);
                        if let Some(effect) = self.rumble_effects[port].take() {
                            let _ = effect.stop();
                        }
                        self.uploaded_rumble_magnitudes[port] = (0, 0);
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
            let nav_still_held = self
                .p1_pad()
                .is_some_and(|pad| PadSample::read(&pad).menu_button_held());
            if !nav_still_held {
                self.suppress_p1_until_nav_release = false;
            }
        }
    }

    /// Drain edge-triggered gamepad navigation events for `fn64-ui` (including
    /// the 1.0 s Start+Select overlay toggle chord, L+Start on an N64 pad, and
    /// left-stick navigation).
    pub fn poll_ui_nav(&mut self, now: Instant, overlay_open: bool) -> Vec<GamepadNavEvent> {
        let mut out = Vec::new();
        let (chord_held, (sx, sy)) = match self.p1_pad() {
            Some(pad) => {
                let sample = PadSample::read(&pad);
                (sample.menu_chord(), sample.left_stick)
            }
            None => (false, (0.0, 0.0)),
        };
        if self.nav_tracker.update_chord(chord_held, now) {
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
        let plan = evaluate_rumble_dispatch(self.rumble_policy, self.guest_rumble_mask, test_mask);
        let mask = plan.active_mask;
        let target_mags = (plan.strong_magnitude, plan.weak_magnitude);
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
                if self.uploaded_rumble_magnitudes[port] != target_mags {
                    if let Some(old) = self.rumble_effects[port].take() {
                        let _ = old.stop();
                    }
                }
                if self.rumble_effects[port].is_none() && !self.rumble_failed[port] {
                    let built = EffectBuilder::new()
                        .add_effect(BaseEffect {
                            kind: BaseEffectType::Strong {
                                magnitude: plan.strong_magnitude,
                            },
                            scheduling: Replay {
                                play_for: Ticks::from_ms(1_000),
                                with_delay: Ticks::from_ms(0),
                                ..Default::default()
                            },
                            ..Default::default()
                        })
                        .add_effect(BaseEffect {
                            kind: BaseEffectType::Weak {
                                magnitude: plan.weak_magnitude,
                            },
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
                        Ok(effect) => {
                            self.rumble_effects[port] = Some(effect);
                            self.uploaded_rumble_magnitudes[port] = target_mags;
                        }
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
        self.last_press.button.take()
    }

    /// Whether the latest press means Back on the pad it came from: B on an
    /// N64 pad, East on others. Stays readable after [`Self::take_pressed`].
    pub fn last_press_is_back(&self) -> bool {
        self.last_press.back
    }

    /// Whether the pad on 0-based `port` plays with the N64's own layout, see
    /// [`InputConfig::pad_map_for_port`].
    pub fn uses_n64_map(&self, port: usize) -> bool {
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        pad.is_some_and(|pad| PadKind::detect(&pad).n64_glyphs())
    }

    /// No controller backend, so tests do not depend on attached hardware.
    #[cfg(test)]
    pub fn without_hardware() -> Self {
        Self::with_backend(None, PortSlots::default())
    }

    /// Record a press as if a pad of `model` sent it, or a modern pad if `None`.
    #[cfg(test)]
    pub fn press(&mut self, model: Option<n64_pads::N64PadModel>, button: Button) {
        let modern = PadKind::Named {
            layout: Layout::Standard,
            n64: false,
        };
        self.last_press
            .record(model.map_or(modern, PadKind::N64Direct), button);
    }

    /// Raw left-stick position in [-1, 1] per axis, for the overlay's live
    /// scope. Reads the same effective P1 pad that drives P1 gameplay.
    pub fn raw_stick(&self) -> (f32, f32) {
        let Some(pad) = self.p1_pad() else {
            return (0.0, 0.0);
        };
        (pad.value(Axis::LeftStickX), pad.value(Axis::LeftStickY))
    }

    pub fn has_analog_stick(&self) -> bool {
        self.p1_pad().is_some_and(|pad| {
            pad.axis_code(Axis::LeftStickX).is_some() && pad.axis_code(Axis::LeftStickY).is_some()
        })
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

        let sample = PadSample::read(&pad);
        let mut tracker = self.right_sticks[port].get();
        let (mut buttons, sx, sy) = sample.resolve(port, config, &mut tracker);
        self.right_sticks[port].set(tracker);
        if port == 0 && sample.is_pressed(Button::Select) {
            buttons &= !BTN_START;
        }
        (buttons, sx, sy)
    }

    /// True when the P1 pad has `button` currently held -- used by the overlay
    /// to preview bindings consistently with P1 gameplay.
    pub fn is_pressed(&self, button: Button) -> bool {
        self.p1_pad()
            .is_some_and(|pad| PadSample::read(&pad).is_pressed(button))
    }

    /// Human name of the P1 pad, for the overlay header.
    pub fn active_name(&self) -> Option<String> {
        self.p1_pad().map(|p| p.name().to_string())
    }

    /// Detected hardware family of P1's connected gamepad, or
    /// [`ControllerFamily::Unknown`] when playing on keyboard.
    pub fn p1_family(&self) -> ControllerFamily {
        let Some(pad) = self.p1_pad() else {
            return ControllerFamily::Unknown;
        };
        pad_family(&pad)
    }

    /// Build a live P1 [`calibration::OwnedLivePadPreview`] snapshot for FTUE
    /// Step 02 and the Quick Drawer octagonal calibration visualizer.
    pub fn live_pad_preview(&self, config: &InputConfig) -> calibration::OwnedLivePadPreview {
        self.live_pad_preview_for_port(config, 0)
    }

    /// Build a live [`calibration::OwnedLivePadPreview`] snapshot for 0-based
    /// controller `port in 0..4`.
    pub fn live_pad_preview_for_port(
        &self,
        config: &InputConfig,
        port: usize,
    ) -> calibration::OwnedLivePadPreview {
        let port = port.min(3);
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        let connected = pad.is_some();
        let family = match pad {
            Some(p) => pad_family(&p),
            None => ControllerFamily::Unknown,
        };
        let name = pad
            .map(|p| p.name().to_string())
            .unwrap_or_else(|| {
                if port == 0 {
                    family.label().to_owned()
                } else {
                    "No gamepad connected".to_owned()
                }
            });
        let preset = if connected {
            config.effective_controller_preset()
        } else if port == 0 {
            preset_for_family(family)
        } else {
            fn64_ui::couch::ControllerPreset::ModernDualStick
        };
        let raw_stick = if port == 0 {
            self.raw_stick()
        } else {
            pad.map_or((0.0, 0.0), |p| {
                (p.value(Axis::LeftStickX), p.value(Axis::LeftStickY))
            })
        };
        let (buttons_mask, _, _) = self.resolve_port(port, config);
        calibration::build_owned_live_pad_preview(
            name,
            family,
            connected,
            preset,
            raw_stick,
            buttons_mask,
            calibration::StickTuning::for_pad(
                config,
                pad.is_some_and(|p| PadKind::detect(&p).is_n64()),
            ),
        )
    }

    /// Detected [`fn64_ui::ControllerProfile`] for 0-based controller `port in 0..4`.
    pub fn port_detected_profile(&self, port: usize) -> fn64_ui::ControllerProfile {
        let port = port.min(3);
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        match pad {
            Some(p) => detect_controller_profile(p.uuid(), p.name(), p.map_name(), |b| {
                p.button_code(b).is_some()
            }),
            None => fn64_ui::ControllerProfile::Keyboard,
        }
    }

    /// Raw left-stick position in `[-1.0, 1.0]` for 0-based `port in 0..4`.
    pub fn raw_stick_for_port(&self, port: usize) -> (f32, f32) {
        let port = port.min(3);
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        pad.map_or((0.0, 0.0), |p| {
            (p.value(Axis::LeftStickX), p.value(Axis::LeftStickY))
        })
    }

    /// Raw right-stick position in `[-1.0, 1.0]` for 0-based `port in 0..4`.
    pub fn raw_right_stick_for_port(&self, port: usize) -> (f32, f32) {
        let port = port.min(3);
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        pad.map_or((0.0, 0.0), |p| PadSample::read(&p).right_stick)
    }

    /// Bitmask of currently pressed [`fn64_ui::PhysicalButton`]s on 0-based `port`.
    pub fn live_physical_buttons_for_port(&self, port: usize) -> u32 {
        let port = port.min(3);
        let pad = if port == 0 {
            self.p1_pad()
        } else {
            self.pad_for_port(port)
        };
        let Some(p) = pad else {
            return 0;
        };
        let sample = PadSample::read(&p);
        let mut mask = sample.held;
        if matches!(sample.kind, PadKind::N64Direct(_)) {
            return mask;
        }
        let (rx, ry) = sample.right_stick;
        if ry > 0.35 {
            mask |= fn64_ui::PhysicalButton::RightStickUp.bit();
        }
        if ry < -0.35 {
            mask |= fn64_ui::PhysicalButton::RightStickDown.bit();
        }
        if rx < -0.35 {
            mask |= fn64_ui::PhysicalButton::RightStickLeft.bit();
        }
        if rx > 0.35 {
            mask |= fn64_ui::PhysicalButton::RightStickRight.bit();
        }
        mask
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

fn pad_family(pad: &gilrs::Gamepad<'_>) -> ControllerFamily {
    if PadKind::detect(pad).is_n64() {
        return ControllerFamily::ClassicSixButton;
    }
    detect_controller_family(pad.uuid(), pad.map_name(), |b| pad.button_code(b).is_some())
}

fn button_to_ui_nav(button: Button) -> Option<GamepadNavEvent> {
    match button {
        Button::DPadUp => Some(GamepadNavEvent::Up),
        Button::DPadDown => Some(GamepadNavEvent::Down),
        Button::DPadLeft => Some(GamepadNavEvent::Left),
        Button::DPadRight => Some(GamepadNavEvent::Right),
        Button::South => Some(GamepadNavEvent::Activate),
        Button::East => Some(GamepadNavEvent::Back),
        Button::West => Some(GamepadNavEvent::Options),
        Button::LeftTrigger => Some(GamepadNavEvent::PrevTab),
        Button::RightTrigger => Some(GamepadNavEvent::NextTab),
        _ => None,
    }
}

/// Radial deadzone + sensitivity curve + optional N64 octagonal-gate projection.
///
/// Round-stick shorthand for [`calibration::scale_n64_stick`].
#[cfg(test)]
pub fn map_n64_stick(
    x: f32,
    y: f32,
    deadzone: f32,
    sensitivity: f32,
    octagonal_gate: bool,
) -> (i8, i8) {
    calibration::scale_n64_stick(
        x,
        y,
        calibration::StickTuning {
            deadzone,
            sensitivity,
            gate: if octagonal_gate {
                calibration::StickGate::ProjectOctagon
            } else {
                calibration::StickGate::Circular
            },
        },
    )
}

/// Radial deadzone + linear circular rescale (legacy compatibility helper).
#[cfg(test)]
pub fn apply_deadzone(x: f32, y: f32, deadzone: f32) -> (i8, i8) {
    map_n64_stick(x, y, deadzone, 1.0, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid_with_vid_pid(vid: u16, pid: u16) -> [u8; 16] {
        let mut uuid = [0u8; 16];
        let [v0, v1] = vid.to_le_bytes();
        let [p0, p1] = pid.to_le_bytes();
        uuid[4] = v0;
        uuid[5] = v1;
        uuid[8] = p0;
        uuid[9] = p1;
        uuid
    }

    #[test]
    fn detect_controller_profile_identifies_all_families_by_vid_pid_and_name() {
        use fn64_ui::ControllerProfile as P;
        let std_has = |_b: Button| true;

        // Xbox Series / One / XInput
        assert_eq!(
            detect_controller_profile(uuid_with_vid_pid(0x045E, 0x0B12), "Controller", None, std_has),
            P::Xbox
        );
        assert_eq!(
            detect_controller_profile([0; 16], "Xbox Wireless Controller", None, std_has),
            P::Xbox
        );

        // PlayStation DualSense / DS4
        assert_eq!(
            detect_controller_profile(uuid_with_vid_pid(0x054C, 0x0CE6), "Wireless Controller", None, std_has),
            P::PlayStation
        );
        assert_eq!(
            detect_controller_profile([0; 16], "DualSense Wireless Controller", None, std_has),
            P::PlayStation
        );

        // Nintendo Switch Pro
        assert_eq!(
            detect_controller_profile(uuid_with_vid_pid(0x057E, 0x2009), "Pro Controller", None, std_has),
            P::SwitchPro
        );

        // NSO N64 / Brawler64 / 8BitDo 64 / USB N64
        assert_eq!(
            detect_controller_profile(uuid_with_vid_pid(0x057E, 0x2019), "N64 Controller", None, std_has),
            P::NsoN64
        );
        assert_eq!(
            detect_controller_profile([0; 16], "Retro Fighters Brawler64", None, std_has),
            P::NsoN64
        );
        assert_eq!(
            detect_controller_profile([0; 16], "8BitDo 64 Bluetooth", None, std_has),
            P::NsoN64
        );

        // 6-button pads (8BitDo M30)
        assert_eq!(
            detect_controller_profile(uuid_with_vid_pid(0x2DC8, 0x5006), "8BitDo M30", None, std_has),
            P::SixButton
        );
        assert_eq!(
            detect_controller_profile([0; 16], "Retro 6-Button FightPad", None, std_has),
            P::SixButton
        );

        // Generic fallback
        assert_eq!(
            detect_controller_profile(uuid_with_vid_pid(0x1234, 0x5678), "USB Gamepad", None, std_has),
            P::GenericGamepad
        );
    }
    use crate::input_map::STICK_FULL;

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
        assert!(!tracker.update_chord(true, t0));
        assert!(!tracker.update_chord(true, t0 + Duration::from_millis(900)));
        assert!(tracker.update_chord(true, t0 + Duration::from_secs(1)));
        assert!(!tracker.update_chord(true, t0 + Duration::from_secs(2)));
        // Releasing resets the chord so it can fire again later.
        assert!(!tracker.update_chord(false, t0 + Duration::from_secs(3)));
        assert!(!tracker.update_chord(true, t0 + Duration::from_secs(4)));
        assert!(tracker.update_chord(true, t0 + Duration::from_secs(5)));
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

    #[test]
    fn rumble_pak_routing_respects_mute_toggle_and_intensity_scaling() {
        let full = RumblePolicy {
            enabled: true,
            intensity: 1.0,
        };
        assert_eq!(
            evaluate_rumble_dispatch(full, 0b0101, 0b0010),
            RumbleDispatchPlan {
                active_mask: 0b0111,
                strong_magnitude: RUMBLE_STRONG_BASE,
                weak_magnitude: RUMBLE_WEAK_BASE,
            }
        );

        let half = RumblePolicy {
            enabled: true,
            intensity: 0.5,
        };
        assert_eq!(
            evaluate_rumble_dispatch(half, 0b0001, 0),
            RumbleDispatchPlan {
                active_mask: 0b0001,
                strong_magnitude: RUMBLE_STRONG_BASE / 2,
                weak_magnitude: RUMBLE_WEAK_BASE / 2,
            }
        );

        // Master mute suppresses host actuators even when guest motor & test are active.
        let muted = RumblePolicy {
            enabled: false,
            intensity: 1.0,
        };
        assert_eq!(
            evaluate_rumble_dispatch(muted, 0b1111, 0b0001),
            RumbleDispatchPlan {
                active_mask: 0,
                strong_magnitude: 0,
                weak_magnitude: 0,
            }
        );

        // Zero intensity also dispatches neutral magnitudes and mask 0.
        let zero = RumblePolicy {
            enabled: true,
            intensity: 0.0,
        };
        assert_eq!(
            evaluate_rumble_dispatch(zero, 0b0011, 0),
            RumbleDispatchPlan {
                active_mask: 0,
                strong_magnitude: 0,
                weak_magnitude: 0,
            }
        );

        // NaN intensity sanitizes cleanly to full 1.0 instead of corrupting actuators.
        let nan_policy = RumblePolicy {
            enabled: true,
            intensity: f32::NAN,
        };
        assert_eq!(
            evaluate_rumble_dispatch(nan_policy, 0b0001, 0),
            RumbleDispatchPlan {
                active_mask: 0b0001,
                strong_magnitude: RUMBLE_STRONG_BASE,
                weak_magnitude: RUMBLE_WEAK_BASE,
            }
        );
    }

    #[test]
    fn mid_session_disconnect_and_reconnect_reattaches_to_original_port() {
        let key_p1 = device_reconnect_key([1; 16], "Pad One");
        let key_p2 = device_reconnect_key([2; 16], "Pad Two");
        let key_p3 = device_reconnect_key([3; 16], "Pad Three");
        let key_new = device_reconnect_key([9; 16], "Guest Pad");

        let mut slots = PortSlots::<u32>::default();
        assert_eq!(slots.assign_with_key(100, key_p1), Some(0));
        assert_eq!(slots.assign_with_key(200, key_p2), Some(1));
        assert_eq!(slots.assign_with_key(300, key_p3), Some(2));
        slots.note_input(100);
        slots.note_input(200);
        slots.note_input(300);

        // Both P1 and P2 disconnect mid-match (e.g. wireless sleep).
        assert_eq!(slots.remove(100), Some(0));
        assert_eq!(slots.remove(200), Some(1));
        assert_eq!(slots.remembered_port_of_key(key_p1.unwrap()), Some(0));
        assert_eq!(slots.remembered_port_of_key(key_p2.unwrap()), Some(1));
        // P3 stays undisturbed on port 2.
        assert_eq!(slots.get(2), Some(300));

        // P2 reconnects FIRST with a brand-new OS id (201): it MUST snap back
        // to Port 2 (index 1) rather than stealing Port 1 (index 0).
        assert_eq!(slots.assign_with_key(201, key_p2), Some(1));
        assert_eq!(slots.get(0), None);
        assert_eq!(slots.get(1), Some(201));

        // A brand-new guest pad connects while P1 is still away: prefers unreserved Port 4 (index 3).
        assert_eq!(slots.assign_with_key(400, key_new), Some(3));
        assert_eq!(slots.get(3), Some(400));

        // P1 reconnects with a brand-new OS id (101): snaps directly back to Port 1 (index 0).
        assert_eq!(slots.assign_with_key(101, key_p1), Some(0));
        assert_eq!(slots.get(0), Some(101));
        assert_eq!(slots.get(1), Some(201));
        assert_eq!(slots.get(2), Some(300));
        assert_eq!(slots.get(3), Some(400));
    }

    #[test]
    fn p2_input_does_not_steal_p1_port_while_remembered_p1_is_absent() {
        let key_p1 = device_reconnect_key([0x11; 16], "Primary Pad");
        let key_p2 = device_reconnect_key([0x22; 16], "Secondary Pad");

        let mut slots = PortSlots::<u32>::default();
        assert_eq!(slots.assign_with_key(10, key_p1), Some(0));
        assert_eq!(slots.assign_with_key(20, key_p2), Some(1));
        assert_eq!(slots.note_input(10), (Some(0), None));
        assert_eq!(slots.note_input(20), (Some(1), None));

        // P1 unplugs / sleeps mid-session.
        assert_eq!(slots.remove(10), Some(0));
        assert_eq!(slots.get(0), None);
        assert_eq!(slots.remembered_port_of_key(key_p1.unwrap()), Some(0));

        // P2 presses buttons while P1 is away: P2 MUST stay on port 1 and never steal port 0.
        assert_eq!(slots.note_input(20), (Some(1), None));
        assert_eq!(slots.get(0), None);
        assert_eq!(slots.get(1), Some(20));

        // When P1 reconnects with a new OS id (11), P1 returns to port 0 and P2 stays on port 1.
        assert_eq!(slots.assign_with_key(11, key_p1), Some(0));
        assert_eq!(slots.get(0), Some(11));
        assert_eq!(slots.get(1), Some(20));
    }

    #[test]
    fn interactive_remap_capture_swaps_conflicts_allows_binding_east_and_times_out() {
        let mut cfg = InputConfig {
            persist: false,
            ..InputConfig::default()
        };
        let mut capture = InteractiveRemapCapture::new();
        let t0 = Instant::now();

        // Keyboard capture: stray gamepad presses are ignored; Escape cancels cleanly.
        capture.begin(N64Button::A, RemapInputMode::KeyboardMouse, t0);
        assert!(capture.is_listening());
        assert!(!capture.on_pad_press(&mut cfg, Button::East));
        assert!(capture.is_listening());
        assert_eq!(
            capture.listening_state(t0 + Duration::from_secs(1)),
            Some(RemapListeningState {
                button: fn64_ui::N64Button::A,
                remaining_secs: 4,
            })
        );
        assert!(capture.on_key_press(&mut cfg, KeyCode::Escape));
        assert!(!capture.is_listening());
        assert_eq!(
            capture.take_outcome(),
            Some(RemapCaptureOutcome::Cancelled {
                button: N64Button::A
            })
        );

        // Keyboard capture: pressing an already-bound key (KeyZ = B) cleanly swaps A and B.
        capture.begin(N64Button::A, RemapInputMode::KeyboardMouse, t0);
        assert!(capture.on_key_press(&mut cfg, KeyCode::KeyZ));
        assert!(!capture.is_listening());
        assert_eq!(
            capture.take_outcome(),
            Some(RemapCaptureOutcome::BoundKey {
                button: N64Button::A,
                code: KeyCode::KeyZ,
                swapped_with: Some(N64Button::B),
            })
        );
        assert_eq!(cfg.button_for_key(KeyCode::KeyZ), Some(crate::input_map::BTN_A));
        assert_eq!(cfg.button_for_key(KeyCode::KeyX), Some(crate::input_map::BTN_B));

        // Gamepad capture: stray keyboard keys (except Escape) are ignored, while
        // pressing Button::East (B) binds cleanly instead of cancelling!
        capture.begin(N64Button::Z, RemapInputMode::Gamepad, t0);
        assert!(!capture.on_key_press(&mut cfg, KeyCode::KeyQ));
        assert!(capture.is_listening());
        assert!(capture.on_pad_press(&mut cfg, Button::East));
        assert!(!capture.is_listening());
        assert_eq!(
            capture.take_outcome(),
            Some(RemapCaptureOutcome::BoundPad {
                button: N64Button::Z,
                pad_button: Button::East,
                swapped_with: None,
            })
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Z),
            Some(&Button::East)
        );

        // Gamepad capture: 5-second timeout exits cleanly without mutating bindings.
        capture.begin(N64Button::L, RemapInputMode::Gamepad, t0);
        assert!(!capture.poll(t0 + Duration::from_secs(4)));
        assert!(capture.is_listening());
        assert!(capture.poll(t0 + REMAP_CAPTURE_TIMEOUT));
        assert!(!capture.is_listening());
        assert_eq!(
            capture.take_outcome(),
            Some(RemapCaptureOutcome::TimedOut {
                button: N64Button::L
            })
        );
    }

    #[test]
    fn controller_family_detection_classifies_usb_vids_and_six_button_layout() {
        let mut classic_guid = [0u8; 16];
        classic_guid[4..6].copy_from_slice(&0x057Eu16.to_le_bytes());
        classic_guid[8..10].copy_from_slice(&0x2019u16.to_le_bytes());
        assert_eq!(
            detect_controller_family(classic_guid, None, |_| true),
            ControllerFamily::ClassicSixButton
        );

        let mut shape_guid = [0u8; 16];
        shape_guid[4..6].copy_from_slice(&0x054Cu16.to_le_bytes());
        assert_eq!(
            detect_controller_family(shape_guid, None, |_| true),
            ControllerFamily::ShapeButtons
        );

        let mut abxy_guid = [0u8; 16];
        abxy_guid[4..6].copy_from_slice(&0x045Eu16.to_le_bytes());
        assert_eq!(
            detect_controller_family(abxy_guid, None, |_| true),
            ControllerFamily::StandardAbxy
        );
    }

    #[test]
    fn button_to_ui_nav_maps_west_to_options() {
        assert_eq!(
            button_to_ui_nav(Button::West),
            Some(GamepadNavEvent::Options)
        );
        assert_eq!(
            button_to_ui_nav(Button::South),
            Some(GamepadNavEvent::Activate)
        );
        assert_eq!(button_to_ui_nav(Button::East), Some(GamepadNavEvent::Back));
    }
}
