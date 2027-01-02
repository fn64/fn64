//! Input bindings -> N64 controller mapping, factored out of the window loop
//! so it can be unit-tested without a live event loop or a linked game.
//!
//! The button bits are the N64 `OSContPad.button` bitmask
//! (`oot-decomp/include/controller.h:4-17`, the same table
//! `fn64_abi::set_controller_state` documents): `A=0x8000`, `B=0x4000`,
//! `Z=0x2000`, `START=0x1000`, d-pad `0x0800..0x0100`, `L=0x0020`,
//! `R=0x0010`, C-buttons `0x0008..0x0001`.
//!
//! Bindings are DATA, not code: [`InputConfig`] holds the keyboard and
//! gamepad maps, serializes to TOML at `~/.config/fn64/input.toml` (or the
//! platform equivalent), and is edited live by the in-game settings overlay
//! (`overlay.rs`). `InputConfig::default()` is the layout the shell has
//! always shipped.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use winit::event::Modifiers;
use winit::keyboard::{KeyCode, ModifiersKeyState, ModifiersState};

// N64 OSContPad.button bits (controller.h:4-17).
pub const BTN_A: u16 = 0x8000;
pub const BTN_B: u16 = 0x4000;
pub const BTN_Z: u16 = 0x2000;
pub const BTN_START: u16 = 0x1000;
pub const BTN_DUP: u16 = 0x0800;
pub const BTN_DDOWN: u16 = 0x0400;
pub const BTN_DLEFT: u16 = 0x0200;
pub const BTN_DRIGHT: u16 = 0x0100;
pub const BTN_L: u16 = 0x0020;
pub const BTN_R: u16 = 0x0010;
pub const BTN_CUP: u16 = 0x0008;
pub const BTN_CDOWN: u16 = 0x0004;
pub const BTN_CLEFT: u16 = 0x0002;
pub const BTN_CRIGHT: u16 = 0x0001;

/// The signed analog value a held direction key applies to the stick axis.
/// N64 `OSContPad.stick_x/y` are `i8`, roughly +/-80 at full deflection on
/// real hardware; 80 is a firm, in-range default for keyboard play and the
/// full-scale value gamepad sticks are mapped onto.
pub const STICK_FULL: i8 = 80;

/// Every N64 controller button, in the overlay's display order. `Ord` so the
/// serialized TOML maps are stable (BTreeMap).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum N64Button {
    A,
    B,
    Start,
    Z,
    L,
    R,
    CUp,
    CDown,
    CLeft,
    CRight,
    DUp,
    DDown,
    DLeft,
    DRight,
}

impl N64Button {
    pub const ALL: [N64Button; 14] = [
        N64Button::A,
        N64Button::B,
        N64Button::Start,
        N64Button::Z,
        N64Button::L,
        N64Button::R,
        N64Button::CUp,
        N64Button::CDown,
        N64Button::CLeft,
        N64Button::CRight,
        N64Button::DUp,
        N64Button::DDown,
        N64Button::DLeft,
        N64Button::DRight,
    ];

    pub fn bit(self) -> u16 {
        match self {
            N64Button::A => BTN_A,
            N64Button::B => BTN_B,
            N64Button::Start => BTN_START,
            N64Button::Z => BTN_Z,
            N64Button::L => BTN_L,
            N64Button::R => BTN_R,
            N64Button::CUp => BTN_CUP,
            N64Button::CDown => BTN_CDOWN,
            N64Button::CLeft => BTN_CLEFT,
            N64Button::CRight => BTN_CRIGHT,
            N64Button::DUp => BTN_DUP,
            N64Button::DDown => BTN_DDOWN,
            N64Button::DLeft => BTN_DLEFT,
            N64Button::DRight => BTN_DRIGHT,
        }
    }

    /// Convert to `fn64_ui::N64Button`.
    pub const fn to_ui(self) -> fn64_ui::N64Button {
        match self {
            N64Button::A => fn64_ui::N64Button::A,
            N64Button::B => fn64_ui::N64Button::B,
            N64Button::Start => fn64_ui::N64Button::Start,
            N64Button::Z => fn64_ui::N64Button::Z,
            N64Button::L => fn64_ui::N64Button::L,
            N64Button::R => fn64_ui::N64Button::R,
            N64Button::CUp => fn64_ui::N64Button::CUp,
            N64Button::CDown => fn64_ui::N64Button::CDown,
            N64Button::CLeft => fn64_ui::N64Button::CLeft,
            N64Button::CRight => fn64_ui::N64Button::CRight,
            N64Button::DUp => fn64_ui::N64Button::DUp,
            N64Button::DDown => fn64_ui::N64Button::DDown,
            N64Button::DLeft => fn64_ui::N64Button::DLeft,
            N64Button::DRight => fn64_ui::N64Button::DRight,
        }
    }

    /// Convert from `fn64_ui::N64Button`.
    pub const fn from_ui(button: fn64_ui::N64Button) -> Self {
        match button {
            fn64_ui::N64Button::A => N64Button::A,
            fn64_ui::N64Button::B => N64Button::B,
            fn64_ui::N64Button::Start => N64Button::Start,
            fn64_ui::N64Button::Z => N64Button::Z,
            fn64_ui::N64Button::L => N64Button::L,
            fn64_ui::N64Button::R => N64Button::R,
            fn64_ui::N64Button::CUp => N64Button::CUp,
            fn64_ui::N64Button::CDown => N64Button::CDown,
            fn64_ui::N64Button::CLeft => N64Button::CLeft,
            fn64_ui::N64Button::CRight => N64Button::CRight,
            fn64_ui::N64Button::DUp => N64Button::DUp,
            fn64_ui::N64Button::DDown => N64Button::DDown,
            fn64_ui::N64Button::DLeft => N64Button::DLeft,
            fn64_ui::N64Button::DRight => N64Button::DRight,
        }
    }

    /// Display label, matching the console's own labeling.
    pub fn label(self) -> &'static str {
        match self {
            N64Button::A => "A",
            N64Button::B => "B",
            N64Button::Start => "Start",
            N64Button::Z => "Z",
            N64Button::L => "L",
            N64Button::R => "R",
            N64Button::CUp => "C-Up",
            N64Button::CDown => "C-Down",
            N64Button::CLeft => "C-Left",
            N64Button::CRight => "C-Right",
            N64Button::DUp => "D-Up",
            N64Button::DDown => "D-Down",
            N64Button::DLeft => "D-Left",
            N64Button::DRight => "D-Right",
        }
    }
}

/// The four keyboard keys that drive the analog stick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum StickDir {
    Up,
    Down,
    Left,
    Right,
}

impl StickDir {
    pub const ALL: [StickDir; 4] = [
        StickDir::Up,
        StickDir::Down,
        StickDir::Left,
        StickDir::Right,
    ];

    pub fn label(self) -> &'static str {
        match self {
            StickDir::Up => "Stick Up",
            StickDir::Down => "Stick Down",
            StickDir::Left => "Stick Left",
            StickDir::Right => "Stick Right",
        }
    }

    /// `(dx, dy)` in `OSContPad.stick_x/stick_y` units (+x right, +y up).
    pub fn delta(self) -> (i8, i8) {
        match self {
            StickDir::Up => (0, STICK_FULL),
            StickDir::Down => (0, -STICK_FULL),
            StickDir::Left => (-STICK_FULL, 0),
            StickDir::Right => (STICK_FULL, 0),
        }
    }
}

/// N64 player controller port for per-port bindings, presets, and profile
/// overrides.
///
/// Strongly typed so TOML table keys are always valid strings (`"p1"`..`"p4"`)
/// and invalid keys (e.g. `"p5"`) fail loudly at parse time rather than being
/// silently ignored at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PlayerPort {
    #[serde(rename = "p1", alias = "1")]
    P1,
    #[serde(rename = "p2", alias = "2")]
    P2,
    #[serde(rename = "p3", alias = "3")]
    P3,
    #[serde(rename = "p4", alias = "4")]
    P4,
}

impl PlayerPort {
    /// Secondary port (`1 => P2`, `2 => P3`, `3 => P4`) for sparse `port_gamepads`
    /// where Port 1 lives in the primary `gamepad` table.
    pub const fn from_zero_based(port: usize) -> Option<Self> {
        match port {
            1 => Some(Self::P2),
            2 => Some(Self::P3),
            3 => Some(Self::P4),
            _ => None,
        }
    }

    /// Any player port (`0 => P1`, `1 => P2`, `2 => P3`, `3 => P4`).
    pub const fn any_from_zero_based(port: usize) -> Option<Self> {
        match port {
            0 => Some(Self::P1),
            1 => Some(Self::P2),
            2 => Some(Self::P3),
            3 => Some(Self::P4),
            _ => None,
        }
    }

    /// Any player port from 1-based number (`1..=4`).
    pub const fn from_one_based(port: u8) -> Option<Self> {
        match port {
            1 => Some(Self::P1),
            2 => Some(Self::P2),
            3 => Some(Self::P3),
            4 => Some(Self::P4),
            _ => None,
        }
    }
}

/// Right-stick-to-C-buttons digital mapping tuning: activation threshold,
/// release hysteresis band, and per-axis inversion.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RightStickConfig {
    /// Deflection (`0.15..=0.90`) at which a C-button asserts.
    pub threshold: f32,
    /// Release hysteresis (`0.0..=0.40`): a held C-button releases only when
    /// the axis falls below `(threshold - hysteresis).max(0.05)`.
    pub hysteresis: f32,
    pub invert_x: bool,
    pub invert_y: bool,
}

impl Default for RightStickConfig {
    fn default() -> Self {
        Self {
            threshold: 0.50,
            hysteresis: 0.10,
            invert_x: false,
            invert_y: false,
        }
    }
}

impl RightStickConfig {
    pub const MIN_THRESHOLD: f32 = 0.15;
    pub const MAX_THRESHOLD: f32 = 0.90;
    pub const MAX_HYSTERESIS: f32 = 0.40;
    pub const MIN_RELEASE: f32 = 0.05;

    pub fn sanitized(self) -> Self {
        let threshold = if self.threshold.is_finite() {
            self.threshold
                .clamp(Self::MIN_THRESHOLD, Self::MAX_THRESHOLD)
        } else {
            Self::default().threshold
        };
        let hysteresis = if self.hysteresis.is_finite() {
            self.hysteresis.clamp(0.0, Self::MAX_HYSTERESIS)
        } else {
            Self::default().hysteresis
        };
        Self {
            threshold,
            hysteresis,
            invert_x: self.invert_x,
            invert_y: self.invert_y,
        }
    }

    /// Axis deflection magnitude below which an asserted C-button releases.
    pub fn release_threshold(self) -> f32 {
        let clean = self.sanitized();
        (clean.threshold - clean.hysteresis).max(Self::MIN_RELEASE)
    }
}

/// Destination for opt-in relative mouse motion routing on controller port 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MouseRoutingTarget {
    #[default]
    Off,
    CButtons,
    AnalogStick,
}

impl MouseRoutingTarget {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::CButtons => "C-Buttons",
            Self::AnalogStick => "Analog Stick",
        }
    }
}

/// Opt-in mouse capture and relative-motion routing configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MouseRoutingConfig {
    pub target: MouseRoutingTarget,
    /// Relative motion sensitivity (`0.1..=5.0`, `1.0` = nominal).
    pub sensitivity: f32,
    pub invert_x: bool,
    pub invert_y: bool,
    /// Per-field motion deadzone in host pixels (`0.0..=32.0`) below which
    /// micro-jitter produces neutral output.
    pub deadzone_px: f32,
}

impl Default for MouseRoutingConfig {
    fn default() -> Self {
        Self {
            target: MouseRoutingTarget::Off,
            sensitivity: 1.0,
            invert_x: false,
            invert_y: false,
            deadzone_px: 2.0,
        }
    }
}

impl MouseRoutingConfig {
    pub const MIN_SENSITIVITY: f32 = 0.1;
    pub const MAX_SENSITIVITY: f32 = 5.0;
    pub const MAX_DEADZONE_PX: f32 = 32.0;

    pub fn sanitized(self) -> Self {
        let sensitivity = if self.sensitivity.is_finite() {
            self.sensitivity
                .clamp(Self::MIN_SENSITIVITY, Self::MAX_SENSITIVITY)
        } else {
            Self::default().sensitivity
        };
        let deadzone_px = if self.deadzone_px.is_finite() {
            self.deadzone_px.clamp(0.0, Self::MAX_DEADZONE_PX)
        } else {
            Self::default().deadzone_px
        };
        Self {
            target: self.target,
            sensitivity,
            invert_x: self.invert_x,
            invert_y: self.invert_y,
            deadzone_px,
        }
    }
}

/// Why active mouse capture was released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseReleaseReason {
    FocusLost,
    DrawerOpened,
    OverlayOpened,
    EscapePressed,
    RoutingDisabled,
    InputBypassed,
}

/// Pure opt-in mouse capture state machine enforcing strict release on window
/// focus loss, Couch Drawer open, settings overlay open, Escape, disabling
/// mouse routing, or entering a mode that bypasses live P1 input (recording,
/// replay, or netplay).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MouseCaptureController {
    captured: bool,
    last_release: Option<MouseReleaseReason>,
}

impl MouseCaptureController {
    pub const fn new() -> Self {
        Self {
            captured: false,
            last_release: None,
        }
    }

    pub const fn is_captured(&self) -> bool {
        self.captured
    }

    pub const fn last_release_reason(&self) -> Option<MouseReleaseReason> {
        self.last_release
    }

    /// Engage capture only when opt-in routing is active, live mouse input is
    /// accepted by `fn64-emu`, and the game canvas has exclusive interactive
    /// focus. Returns `true` when capture transitions from released to active.
    pub fn try_engage(
        &mut self,
        target: MouseRoutingTarget,
        focused: bool,
        overlay_open: bool,
        drawer_visible: bool,
        live_input_allowed: bool,
    ) -> bool {
        if self.captured
            || target == MouseRoutingTarget::Off
            || !live_input_allowed
            || !focused
            || overlay_open
            || drawer_visible
        {
            return false;
        }
        self.captured = true;
        self.last_release = None;
        true
    }

    fn release(&mut self, reason: MouseReleaseReason) -> bool {
        if !self.captured {
            return false;
        }
        self.captured = false;
        self.last_release = Some(reason);
        true
    }

    /// Reconcile capture against live window/UI/session state. Returns the
    /// release reason if capture had to be dropped.
    pub fn reconcile(
        &mut self,
        target: MouseRoutingTarget,
        focused: bool,
        overlay_open: bool,
        drawer_visible: bool,
        live_input_allowed: bool,
    ) -> Option<MouseReleaseReason> {
        let reason = if target == MouseRoutingTarget::Off {
            MouseReleaseReason::RoutingDisabled
        } else if !live_input_allowed {
            MouseReleaseReason::InputBypassed
        } else if !focused {
            MouseReleaseReason::FocusLost
        } else if overlay_open {
            MouseReleaseReason::OverlayOpened
        } else if drawer_visible {
            MouseReleaseReason::DrawerOpened
        } else {
            return None;
        };
        self.release(reason).then_some(reason)
    }

    pub fn on_focus_changed(&mut self, focused: bool) -> bool {
        !focused && self.release(MouseReleaseReason::FocusLost)
    }

    pub fn on_drawer_visibility_changed(&mut self, visible: bool) -> bool {
        visible && self.release(MouseReleaseReason::DrawerOpened)
    }

    pub fn on_overlay_visibility_changed(&mut self, open: bool) -> bool {
        open && self.release(MouseReleaseReason::OverlayOpened)
    }

    pub fn on_routing_target_changed(&mut self, target: MouseRoutingTarget) -> bool {
        target == MouseRoutingTarget::Off && self.release(MouseReleaseReason::RoutingDisabled)
    }

    /// Release capture when Escape is pressed. Returns `true` when Escape was
    /// consumed solely to release mouse capture (so the shell does not also
    /// quit the game on the same keystroke).
    pub fn on_escape_pressed(&mut self) -> bool {
        self.release(MouseReleaseReason::EscapePressed)
    }
}

/// Persisted controller preset choice serialized cleanly into `input.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoredControllerPreset {
    ClassicSixButton,
    #[default]
    ModernDualStick,
    Keyboard,
}

impl From<fn64_ui::couch::ControllerPreset> for StoredControllerPreset {
    fn from(preset: fn64_ui::couch::ControllerPreset) -> Self {
        match preset {
            fn64_ui::couch::ControllerPreset::ClassicSixButton => Self::ClassicSixButton,
            fn64_ui::couch::ControllerPreset::ModernDualStick => Self::ModernDualStick,
            fn64_ui::couch::ControllerPreset::Keyboard => Self::Keyboard,
        }
    }
}

impl From<StoredControllerPreset> for fn64_ui::couch::ControllerPreset {
    fn from(preset: StoredControllerPreset) -> Self {
        match preset {
            StoredControllerPreset::ClassicSixButton => Self::ClassicSixButton,
            StoredControllerPreset::ModernDualStick => Self::ModernDualStick,
            StoredControllerPreset::Keyboard => Self::Keyboard,
        }
    }
}

/// A user-created custom control preset persisted cleanly in `fn64.toml`
/// (`[[controls.custom-presets]]`) and mirrored in `input.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct CustomControlPreset {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_preset: Option<fn64_ui::BuiltInPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<fn64_ui::ControllerProfile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gamepad: BTreeMap<N64Button, gilrs::Button>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keyboard: BTreeMap<N64Button, KeyCode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keyboard_stick: BTreeMap<StickDir, KeyCode>,
    #[serde(default = "crate::input_map::default_preset_deadzone")]
    pub deadzone: f32,
    #[serde(default = "crate::input_map::default_octagonal_gate")]
    pub octagonal_gate: bool,
    #[serde(default)]
    pub right_stick: RightStickConfig,
}

pub(crate) fn default_preset_deadzone() -> f32 {
    0.15
}

impl Default for CustomControlPreset {
    fn default() -> Self {
        Self {
            id: "custom-1".to_owned(),
            name: "Custom 1".to_owned(),
            base_preset: Some(fn64_ui::BuiltInPreset::Modern),
            profile: None,
            gamepad: BTreeMap::new(),
            keyboard: BTreeMap::new(),
            keyboard_stick: BTreeMap::new(),
            deadzone: default_preset_deadzone(),
            octagonal_gate: default_octagonal_gate(),
            right_stick: RightStickConfig::default(),
        }
    }
}

impl CustomControlPreset {
    pub fn sanitized(mut self) -> Self {
        self.id = slugify_preset_id(&self.id, &self.name);
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() {
            self.name = "Custom Preset".to_owned();
        }
        self.deadzone = if self.deadzone.is_finite() {
            self.deadzone.clamp(0.0, 0.5)
        } else {
            default_preset_deadzone()
        };
        self.right_stick = self.right_stick.sanitized();
        self
    }

    pub fn bind_count(&self) -> usize {
        self.gamepad.len().max(self.keyboard.len())
    }
}

pub fn slugify_preset_id(raw_id: &str, fallback_name: &str) -> String {
    let source = if raw_id.trim().is_empty() {
        fallback_name
    } else {
        raw_id
    };
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in source.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_owned();
    if trimmed.is_empty() || fn64_ui::BuiltInPreset::from_id(&trimmed).is_some() {
        format!("custom-{}", if trimmed.is_empty() { "preset" } else { &trimmed })
    } else {
        trimmed
    }
}

/// Sparse per-game controller profile layered on top of global `input.toml`
/// settings and keyed by canonical normalized ROM SHA-256 identity.
///
/// Any omitted field inherits live from global [`InputConfig`].
/// Per-game controller profile override slot distinguishing an explicit
/// `"auto"` override (suppressing a global override for this game) from an
/// explicit controller profile (`"xbox"`, `"playstation"`, `"keyboard"`, etc.).
/// Absence (`None` / omitted map key) means "inherit global".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileOverride {
    Auto,
    Profile(fn64_ui::ControllerProfile),
}

impl ProfileOverride {
    pub const fn into_option(self) -> Option<fn64_ui::ControllerProfile> {
        match self {
            Self::Auto => None,
            Self::Profile(profile) => Some(profile),
        }
    }
}

impl Serialize for ProfileOverride {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Profile(profile) => profile.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ProfileOverride {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::IntoDeserializer;
        let raw = String::deserialize(deserializer)?;
        if raw.trim().eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        fn64_ui::ControllerProfile::deserialize(raw.into_deserializer()).map(Self::Profile)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameInputProfile {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keyboard: BTreeMap<N64Button, KeyCode>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub keyboard_unbound: BTreeSet<N64Button>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keyboard_stick: BTreeMap<StickDir, KeyCode>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub keyboard_stick_unbound: BTreeSet<StickDir>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gamepad: BTreeMap<N64Button, gilrs::Button>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub gamepad_unbound: BTreeSet<N64Button>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_gamepads: BTreeMap<PlayerPort, BTreeMap<N64Button, gilrs::Button>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_preset: Option<StoredControllerPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_preset_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_preset_ids: BTreeMap<PlayerPort, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_override: Option<ProfileOverride>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_profile_overrides: BTreeMap<PlayerPort, ProfileOverride>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadzone: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stick_sensitivity: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub octagonal_gate: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_stick: Option<RightStickConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mouse_routing: Option<MouseRoutingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rumble_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rumble_intensity: Option<f32>,
}

impl GameInputProfile {
    pub fn sanitized(mut self) -> Self {
        if let Some(dz) = self.deadzone {
            self.deadzone = Some(if dz.is_finite() {
                dz.clamp(0.0, 0.5)
            } else {
                0.15
            });
        }
        if let Some(sens) = self.stick_sensitivity {
            self.stick_sensitivity = Some(if sens.is_finite() {
                sens.clamp(0.5, 2.0)
            } else {
                default_stick_sensitivity()
            });
        }
        if let Some(rs) = self.right_stick {
            self.right_stick = Some(rs.sanitized());
        }
        if let Some(mr) = self.mouse_routing {
            self.mouse_routing = Some(mr.sanitized());
        }
        if let Some(intensity) = self.rumble_intensity {
            self.rumble_intensity = Some(if intensity.is_finite() {
                intensity.clamp(0.0, 1.0)
            } else {
                default_rumble_intensity()
            });
        }
        self
    }

    pub fn is_empty(&self) -> bool {
        self.keyboard.is_empty()
            && self.keyboard_unbound.is_empty()
            && self.keyboard_stick.is_empty()
            && self.keyboard_stick_unbound.is_empty()
            && self.gamepad.is_empty()
            && self.gamepad_unbound.is_empty()
            && self.port_gamepads.is_empty()
            && self.controller_preset.is_none()
            && self.active_preset_id.is_none()
            && self.port_preset_ids.is_empty()
            && self.profile_override.is_none()
            && self.port_profile_overrides.is_empty()
            && self.deadzone.is_none()
            && self.stick_sensitivity.is_none()
            && self.octagonal_gate.is_none()
            && self.right_stick.is_none()
            && self.mouse_routing.is_none()
            && self.rumble_enabled.is_none()
            && self.rumble_intensity.is_none()
    }
}

/// Persisted hold-to-fast-forward keyboard hotkey in `input.toml`.
///
/// Defaults to [`KeyCode::Backquote`] (`` ` ``) rather than `Space` so
/// keyboard players instinctively pressing `Space` for A/Jump/Start never
/// accidentally fast-forward the game. `Space`, `F8`, and `"off"` remain
/// selectable in the Quick Drawer and `input.toml`.
///
/// Serializes [`Self::Disabled`] explicitly as `"off"` rather than omitting
/// the key (as `Option<KeyCode>` would in TOML), so disabling fast-forward
/// persists cleanly across save/reload while older `input.toml` files without
/// the key still default to `Backquote`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FastForwardKey {
    Key(KeyCode),
    Disabled,
}

impl Default for FastForwardKey {
    fn default() -> Self {
        Self::Key(KeyCode::Backquote)
    }
}

impl FastForwardKey {
    pub const fn key_code(self) -> Option<KeyCode> {
        match self {
            Self::Key(code) => Some(code),
            Self::Disabled => None,
        }
    }
}

impl Serialize for FastForwardKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Key(code) => code.serialize(serializer),
            Self::Disabled => serializer.serialize_str("off"),
        }
    }
}

impl<'de> Deserialize<'de> for FastForwardKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::IntoDeserializer;
        let raw = String::deserialize(deserializer)?;
        if raw.is_empty() || raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("disabled")
        {
            return Ok(Self::Disabled);
        }
        KeyCode::deserialize(raw.into_deserializer()).map(Self::Key)
    }
}

/// User-editable input bindings + tuning. One binding per control
/// (ponytail: no alternate bindings; add a second map if anyone asks).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    /// Keyboard key -> N64 button (stored button->key so each control has
    /// exactly one slot the overlay can rebind).
    pub keyboard: BTreeMap<N64Button, KeyCode>,
    /// Keyboard keys driving the analog stick.
    pub keyboard_stick: BTreeMap<StickDir, KeyCode>,
    /// Gamepad button -> N64 button (default / P1 map). C-buttons additionally
    /// come from the right stick regardless of this map (see `gamepad.rs`).
    pub gamepad: BTreeMap<N64Button, gilrs::Button>,
    /// Optional per-port gamepad binding overrides keyed by [`PlayerPort`]
    /// (`p2`/`2`, `p3`/`3`, `p4`/`4`); omitted ports inherit [`Self::gamepad`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_gamepads: BTreeMap<PlayerPort, BTreeMap<N64Button, gilrs::Button>>,
    /// Radial deadzone on the gamepad left stick, as a fraction of full
    /// deflection (0.0..=0.5).
    pub deadzone: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stick_calibrations: Vec<crate::gamepad::calibration::Profile>,
    /// Stick response sensitivity (`0.5..=2.0`, `1.0` = linear, `> 1.0` = more
    /// responsive near center via `norm.powf(1.0 / sensitivity)`, `< 1.0` =
    /// finer precision near center).
    #[serde(default = "crate::input_map::default_stick_sensitivity")]
    pub stick_sensitivity: f32,
    /// Map circular modern analog sticks onto the N64's octagonal gate geometry
    /// (cardinals ±80, 45° diagonals ±68 instead of the circular ±57 deficit).
    #[serde(default = "crate::input_map::default_octagonal_gate")]
    pub octagonal_gate: bool,
    /// Global right-stick-to-C-buttons threshold, hysteresis, and axis invert.
    #[serde(default)]
    pub right_stick: RightStickConfig,
    /// Global active controller layout preset.
    #[serde(default)]
    pub controller_preset: StoredControllerPreset,
    /// Active built-in or user custom preset id for Port 1 (`"modern"`,
    /// `"classic-wrestling"`, `"dual-stick-shooter"`, `"nso-n64"`, or custom id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_preset_id: Option<String>,
    /// Optional per-port active preset ids (`p1`..`p4`) so P2–P4 track their
    /// selected preset independently from Port 1.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_preset_ids: BTreeMap<PlayerPort, String>,
    /// Optional per-port manual controller profile override (`p1`..`p4` -> profile).
    /// Keyed by string-serialized [`PlayerPort`] so TOML serialization never
    /// hits `KeyNotString`. Omitted ports auto-detect from connected hardware.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_overrides: BTreeMap<PlayerPort, fn64_ui::ControllerProfile>,
    /// User-saved custom presets (also synced to `[controls]` in `fn64.toml`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_presets: Vec<CustomControlPreset>,
    /// Global host gamepad haptic rumble enable switch.
    #[serde(default = "crate::input_map::default_rumble_enabled")]
    pub rumble_enabled: bool,
    /// Global host gamepad haptic rumble intensity multiplier (`0.0..=1.0`).
    #[serde(default = "crate::input_map::default_rumble_intensity")]
    pub rumble_intensity: f32,
    /// Global opt-in relative mouse capture & routing settings.
    #[serde(default)]
    pub mouse_routing: MouseRoutingConfig,
    /// Hold-to-fast-forward keyboard hotkey for eligible offline sessions.
    #[serde(default)]
    pub fast_forward_key: FastForwardKey,
    /// Rebindable screenshot keyboard hotkey. Defaults to `Some(KeyCode::F12)`
    /// ONLY when `F12` is not bound to an N64 control; serializes `None` as
    /// `"off"` so disabling persists cleanly across TOML reloads.
    #[serde(
        default = "crate::input_map::default_screenshot_key",
        with = "crate::input_map::option_key_serde"
    )]
    pub screenshot_key: Option<KeyCode>,
    /// Bindable Push-to-Talk keyboard key for online room voice chat.
    /// Defaults to `V` when unbound to any N64 control; serializes `None` as `"off"`.
    #[serde(
        default = "crate::input_map::default_ptt_key",
        with = "crate::input_map::option_key_serde"
    )]
    pub ptt_key: Option<KeyCode>,
    /// Optional bindable Push-to-Talk gamepad button for online room voice chat.
    /// Defaults to `None` (`"off"`).
    #[serde(
        default,
        with = "crate::input_map::option_pad_button_serde"
    )]
    pub ptt_gamepad_button: Option<gilrs::Button>,
    /// Sparse per-game controller profiles layered over global settings, keyed
    /// by canonical normalized ROM SHA-256 hex digest.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub game_profiles: BTreeMap<String, GameInputProfile>,
    /// Canonical normalized ROM SHA-256 of the running game, used to resolve
    /// per-game profile inheritance in memory. Never persisted.
    #[serde(skip)]
    pub active_game_id: Option<String>,
    /// When false, [`InputConfig::save`] is a no-op. Not persisted: it is a
    /// property of THIS in-memory copy, not of the user's settings.
    ///
    /// Exists because the overlay saves whenever a widget marks the config
    /// dirty, and a throwaway config (the `--demo` mode's `default()`) would
    /// otherwise serialize shipped defaults over a real user's `input.toml`
    /// the moment someone dragged the deadzone slider.
    #[serde(skip, default = "crate::input_map::persist_default")]
    pub persist: bool,
    /// A failed read leaves this session without authority to write either
    /// controls file, even after a reset or a transient error clears.
    #[serde(skip)]
    pub(crate) input_load_error: Option<std::sync::Arc<io::Error>>,
    /// Optional explicit config directory (e.g. from `--profile-dir`), isolating
    /// `input.toml` reads and writes from the host platform's default directory.
    #[serde(skip)]
    pub config_dir_override: Option<std::path::PathBuf>,
    /// Optional `fn64.toml` path for mirroring custom presets and per-game
    /// `[game.<sha256>.controls]` assignments cleanly without touching unrelated keys.
    #[serde(skip)]
    pub fn64_toml_path: Option<std::path::PathBuf>,
}

/// Configs that come from disk or `default()` persist; only an explicitly
/// scratch copy opts out.
pub(crate) fn persist_default() -> bool {
    true
}

pub(crate) fn default_stick_sensitivity() -> f32 {
    1.0
}

pub(crate) fn default_octagonal_gate() -> bool {
    true
}

pub(crate) fn default_rumble_enabled() -> bool {
    true
}

pub(crate) fn default_rumble_intensity() -> f32 {
    1.0
}

pub(crate) fn default_screenshot_key() -> Option<KeyCode> {
    Some(KeyCode::F12)
}

pub(crate) fn default_ptt_key() -> Option<KeyCode> {
    Some(KeyCode::KeyV)
}

/// Default in-game Quick Chat shortcut (`/`), unbound in every default keyboard
/// preset (unlike `T`, which is bound to N64 D-Pad Up).
pub const DEFAULT_QUICK_CHAT_KEY: KeyCode = KeyCode::Slash;

/// Custom serde for `Option<gilrs::Button>` so `None` persists as `"off"` in TOML.
pub(crate) mod option_pad_button_serde {
    use gilrs::Button;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Button>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(button) => serde::Serialize::serialize(button, serializer),
            None => serializer.serialize_str("off"),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Button>, D::Error> {
        use serde::de::IntoDeserializer;
        let raw = String::deserialize(deserializer)?;
        if raw.is_empty()
            || raw.eq_ignore_ascii_case("off")
            || raw.eq_ignore_ascii_case("disabled")
        {
            return Ok(None);
        }
        Button::deserialize(raw.into_deserializer()).map(Some)
    }
}

/// Custom serde for `Option<KeyCode>` so `None` persists as `"off"` in TOML
/// while legacy `input.toml` files omitting the key still receive the default.
pub(crate) mod option_key_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use winit::keyboard::KeyCode;

    pub fn serialize<S: Serializer>(
        value: &Option<KeyCode>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(code) => serde::Serialize::serialize(code, serializer),
            None => serializer.serialize_str("off"),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<KeyCode>, D::Error> {
        use serde::de::IntoDeserializer;
        let raw = String::deserialize(deserializer)?;
        if raw.is_empty()
            || raw.eq_ignore_ascii_case("off")
            || raw.eq_ignore_ascii_case("disabled")
        {
            return Ok(None);
        }
        KeyCode::deserialize(raw.into_deserializer()).map(Some)
    }
}

/// Built-in shell hotkeys reserved ahead of configurable shortcuts
/// (`F1` quick drawer/overlay, `F2` legacy screenshot, `F3` HUD, `F11` fullscreen).
const RESERVED_SHELL_KEYS: [KeyCode; 4] = [KeyCode::F1, KeyCode::F2, KeyCode::F3, KeyCode::F11];

/// Whether `code` is free for a configurable shortcut: not reserved by a
/// built-in shell hotkey (`F1`, `F2`, `F3`, `F11`) and not currently bound to
/// any N64 button or analog stick direction (accounting for any active
/// per-game input profile).
pub fn shortcut_unbound(config: &InputConfig, code: KeyCode) -> bool {
    !RESERVED_SHELL_KEYS.contains(&code)
        && config.button_for_key(code).is_none()
        && config.stick_axis(code).is_none()
}

/// Non-breaking default screenshot key: `Some(KeyCode::F12)` ONLY when `F12`
/// is not already bound to an N64 control in `config`.
pub fn default_screenshot_key_for(config: &InputConfig) -> Option<KeyCode> {
    shortcut_unbound(config, KeyCode::F12).then_some(KeyCode::F12)
}

impl Default for InputConfig {
    fn default() -> Self {
        use gilrs::Button as GB;
        use KeyCode as K;
        let keyboard = BTreeMap::from([
            (N64Button::A, K::KeyX),
            (N64Button::B, K::KeyZ),
            (N64Button::Z, K::ShiftLeft),
            (N64Button::L, K::KeyQ),
            (N64Button::R, K::KeyE),
            (N64Button::Start, K::Enter),
            (N64Button::CUp, K::KeyI),
            (N64Button::CDown, K::KeyK),
            (N64Button::CLeft, K::KeyJ),
            (N64Button::CRight, K::KeyL),
            (N64Button::DUp, K::KeyT),
            (N64Button::DDown, K::KeyG),
            (N64Button::DLeft, K::KeyF),
            (N64Button::DRight, K::KeyH),
        ]);
        let keyboard_stick = BTreeMap::from([
            (StickDir::Up, K::KeyW),
            (StickDir::Down, K::KeyS),
            (StickDir::Left, K::KeyA),
            (StickDir::Right, K::KeyD),
        ]);
        // Standard-layout pad: face South/West = A/B (the common emulator
        // convention), left trigger = Z (it IS a trigger on the N64), bumpers
        // = L/R, d-pad = d-pad. C-buttons default to the RIGHT STICK (axis
        // path in gamepad.rs), so they carry no button binding here.
        let gamepad = BTreeMap::from([
            (N64Button::A, GB::South),
            (N64Button::B, GB::West),
            (N64Button::Start, GB::Start),
            (N64Button::Z, GB::LeftTrigger2),
            (N64Button::L, GB::LeftTrigger),
            (N64Button::R, GB::RightTrigger),
            (N64Button::DUp, GB::DPadUp),
            (N64Button::DDown, GB::DPadDown),
            (N64Button::DLeft, GB::DPadLeft),
            (N64Button::DRight, GB::DPadRight),
        ]);
        InputConfig {
            keyboard,
            keyboard_stick,
            gamepad,
            port_gamepads: BTreeMap::new(),
            deadzone: 0.15,
            stick_calibrations: Vec::new(),
            stick_sensitivity: default_stick_sensitivity(),
            octagonal_gate: default_octagonal_gate(),
            right_stick: RightStickConfig::default(),
            controller_preset: StoredControllerPreset::default(),
            active_preset_id: None,
            port_preset_ids: BTreeMap::new(),
            profile_overrides: BTreeMap::new(),
            custom_presets: Vec::new(),
            rumble_enabled: default_rumble_enabled(),
            rumble_intensity: default_rumble_intensity(),
            mouse_routing: MouseRoutingConfig::default(),
            fast_forward_key: FastForwardKey::default(),
            screenshot_key: default_screenshot_key(),
            ptt_key: default_ptt_key(),
            ptt_gamepad_button: None,
            game_profiles: BTreeMap::new(),
            active_game_id: None,
            persist: true,
            input_load_error: None,
            config_dir_override: None,
            fn64_toml_path: None,
        }
    }
}

const N64_C_BUTTONS: [N64Button; 4] = [
    N64Button::CUp,
    N64Button::CDown,
    N64Button::CLeft,
    N64Button::CRight,
];

/// Give each unbound C direction its hardware C-button, unless that button
/// already does something else.
fn fill_native_c_buttons(map: &mut BTreeMap<N64Button, gilrs::Button>) {
    let native = crate::input_presets::nso_n64_gamepad_map();
    for c in N64_C_BUTTONS {
        let host = native[&c];
        if !map.contains_key(&c) && !map.values().any(|&bound| bound == host) {
            map.insert(c, host);
        }
    }
}

impl InputConfig {
    /// Return the gamepad button map for 0-based N64 port `port in 0..4`,
    /// falling back to the primary [`Self::gamepad`] map when no per-port
    /// override exists. Zero allocations.
    pub fn gamepad_map_for_port(&self, port: usize) -> &BTreeMap<N64Button, gilrs::Button> {
        PlayerPort::from_zero_based(port)
            .and_then(|p| self.port_gamepads.get(&p))
            .unwrap_or(&self.gamepad)
    }

    /// Select the running game's canonical ROM identity (`64` lowercase hex
    /// SHA-256) for per-game profile resolution.
    pub fn set_active_game(&mut self, rom_sha256: Option<String>) {
        self.active_game_id = rom_sha256.filter(|id| fn64_boot_harness::is_valid_sha256_hex(id));
    }

    pub fn active_game_id(&self) -> Option<&str> {
        self.active_game_id.as_deref()
    }

    pub fn active_game_profile(&self) -> Option<&GameInputProfile> {
        let id = self.active_game_id.as_deref()?;
        self.game_profiles.get(id)
    }

    pub fn has_active_game_profile(&self) -> bool {
        self.active_game_profile().is_some()
    }

    /// Create (or retrieve) a sparse per-game profile for the active ROM,
    /// initially inheriting every setting from global `input.toml`.
    pub fn enable_active_game_profile(&mut self) -> Option<&mut GameInputProfile> {
        let id = self.active_game_id.clone()?;
        Some(self.game_profiles.entry(id).or_default())
    }

    /// Remove the active game's per-game profile so it inherits purely from
    /// global `input.toml` again, leaving all other games' profiles untouched.
    pub fn reset_active_game_profile(&mut self) -> bool {
        let Some(id) = self.active_game_id.as_deref() else {
            return false;
        };
        self.game_profiles.remove(id).is_some()
    }

    /// Effective keyboard button map with any active per-game overrides
    /// layered over global `input.toml`.
    pub fn effective_keyboard(&self) -> Cow<'_, BTreeMap<N64Button, KeyCode>> {
        let Some(profile) = self.active_game_profile() else {
            return Cow::Borrowed(&self.keyboard);
        };
        if profile.keyboard.is_empty()
            && profile.keyboard_unbound.is_empty()
            && profile.keyboard_stick.is_empty()
        {
            return Cow::Borrowed(&self.keyboard);
        }
        let mut map = self.keyboard.clone();
        for button in &profile.keyboard_unbound {
            map.remove(button);
        }
        for &key in profile.keyboard_stick.values() {
            map.retain(|_, &mut k| k != key);
        }
        for (&button, &key) in &profile.keyboard {
            map.retain(|_, &mut k| k != key);
            map.insert(button, key);
        }
        Cow::Owned(map)
    }

    /// Effective keyboard stick map with any active per-game overrides layered
    /// over global `input.toml`.
    pub fn effective_keyboard_stick(&self) -> Cow<'_, BTreeMap<StickDir, KeyCode>> {
        let Some(profile) = self.active_game_profile() else {
            return Cow::Borrowed(&self.keyboard_stick);
        };
        if profile.keyboard_stick.is_empty()
            && profile.keyboard_stick_unbound.is_empty()
            && profile.keyboard.is_empty()
        {
            return Cow::Borrowed(&self.keyboard_stick);
        }
        let mut map = self.keyboard_stick.clone();
        for dir in &profile.keyboard_stick_unbound {
            map.remove(dir);
        }
        for &key in profile.keyboard.values() {
            map.retain(|_, &mut k| k != key);
        }
        for (&dir, &key) in &profile.keyboard_stick {
            map.retain(|_, &mut k| k != key);
            map.insert(dir, key);
        }
        Cow::Owned(map)
    }

    /// Effective gamepad button map for 0-based N64 port `port in 0..4`.
    /// Per-game gamepad overrides layer on top of P1 (`gamepad`/`gamepad_unbound`)
    /// and P2–P4 (`port_gamepads`); omitted secondary ports fall back to global
    /// `port_gamepads` or P1.
    pub fn effective_gamepad_map_for_port(
        &self,
        port: usize,
    ) -> Cow<'_, BTreeMap<N64Button, gilrs::Button>> {
        if port != 0 {
            if let Some(player_port) = PlayerPort::from_zero_based(port) {
                if let Some(game_map) = self
                    .active_game_profile()
                    .and_then(|p| p.port_gamepads.get(&player_port))
                {
                    return Cow::Borrowed(game_map);
                }
            }
            return Cow::Borrowed(self.gamepad_map_for_port(port));
        }
        let base = self.gamepad_map_for_port(0);
        let Some(profile) = self.active_game_profile() else {
            return Cow::Borrowed(base);
        };
        if profile.gamepad.is_empty() && profile.gamepad_unbound.is_empty() {
            return Cow::Borrowed(base);
        }
        let mut map = base.clone();
        for button in &profile.gamepad_unbound {
            map.remove(button);
        }
        for (&n64, &pad_button) in &profile.gamepad {
            map.retain(|_, &mut b| b != pad_button);
            map.insert(n64, pad_button);
        }
        Cow::Owned(map)
    }

    /// Effective map for 0-based `port` when a real N64 controller drives it,
    /// named by the glyph layout of [`fn64_ui::ControllerProfile::NsoN64`].
    ///
    /// The player's own bindings win. What belongs to other pads does not
    /// carry over: a built-in preset a secondary port merely inherits from P1,
    /// and the spare face buttons **Modern** adds as extra C-buttons. As on
    /// other pads, an unbound C direction falls back to the hardware C input.
    pub fn effective_n64_pad_map_for_port(
        &self,
        port: usize,
    ) -> BTreeMap<N64Button, gilrs::Button> {
        use fn64_ui::BuiltInPreset;
        use gilrs::Button as GB;
        let native = crate::input_presets::nso_n64_gamepad_map();
        let mut map = self.effective_gamepad_map_for_port(port).into_owned();
        let own_map = PlayerPort::from_zero_based(port).is_none_or(|player| {
            self.port_gamepads.contains_key(&player)
                || self
                    .active_game_profile()
                    .is_some_and(|game| game.port_gamepads.contains_key(&player))
        });
        let built_in = |preset| map == crate::input_presets::gamepad_map_for_builtin(preset);
        if !own_map && BuiltInPreset::ALL.into_iter().any(built_in) {
            return native;
        }
        if map.get(&N64Button::CDown) == Some(&GB::East)
            && map.get(&N64Button::CLeft) == Some(&GB::North)
            && !map.contains_key(&N64Button::CUp)
            && !map.contains_key(&N64Button::CRight)
        {
            map.remove(&N64Button::CDown);
            map.remove(&N64Button::CLeft);
        }
        fill_native_c_buttons(&mut map);
        map
    }

    /// The map 0-based `port` plays with. `n64_pad` says whether the pad there
    /// has the N64's own button layout.
    pub fn pad_map_for_port(
        &self,
        port: usize,
        n64_pad: bool,
    ) -> Cow<'_, BTreeMap<N64Button, gilrs::Button>> {
        if n64_pad {
            Cow::Owned(self.effective_n64_pad_map_for_port(port))
        } else {
            self.effective_gamepad_map_for_port(port)
        }
    }

    /// [`Self::swap_physical_pad_button_for_port`] for the map the pad on
    /// `port` plays with, so the swap matches what the controls drawing shows.
    /// Moving a button off a C direction of an N64 pad hands that direction to
    /// the displaced button; clearing one returns it to its hardware C-button.
    pub fn swap_pad_button_for_port(
        &mut self,
        port: usize,
        n64_pad: bool,
        physical: gilrs::Button,
        target: Option<N64Button>,
    ) {
        if !n64_pad {
            self.swap_physical_pad_button_for_port(port, physical, target);
            return;
        }
        let mut wanted = self.effective_n64_pad_map_for_port(port);
        let previous = wanted
            .iter()
            .find_map(|(&n64, &host)| (host == physical).then_some(n64));
        if previous == target {
            return;
        }
        let displaced = target.and_then(|n64| wanted.get(&n64).copied());
        wanted.retain(|_, host| *host != physical && Some(*host) != displaced);
        if let Some(n64) = target {
            wanted.insert(n64, physical);
            if let (Some(previous), Some(host)) = (previous, displaced) {
                wanted.insert(previous, host);
            }
        }
        fill_native_c_buttons(&mut wanted);
        self.store_n64_pad_map(port, &wanted);
    }

    /// Edit the stored bindings until an N64 pad on `port` plays with `wanted`.
    /// Hardware C-buttons stay unstored, so modern pads that share the map do
    /// not gain them. One edit can expose another binding that `wanted` lacks,
    /// hence the repeated passes.
    fn store_n64_pad_map(&mut self, port: usize, wanted: &BTreeMap<N64Button, gilrs::Button>) {
        let native = crate::input_presets::nso_n64_gamepad_map();
        for _ in N64Button::ALL {
            let mut settled = true;
            for n64 in N64Button::ALL {
                let want = wanted.get(&n64);
                if self.effective_n64_pad_map_for_port(port).get(&n64) == want {
                    continue;
                }
                settled = false;
                match want {
                    Some(&host) if !(N64_C_BUTTONS.contains(&n64) && native[&n64] == host) => {
                        self.bind_pad_for_port(port, n64, host);
                    }
                    _ => self.unbind_pad_for_port(port, n64),
                }
            }
            if settled {
                return;
            }
        }
    }

    pub fn effective_deadzone(&self) -> f32 {
        self.active_game_profile()
            .and_then(|p| p.deadzone)
            .unwrap_or(self.deadzone)
            .clamp(0.0, 0.5)
    }

    pub fn effective_stick_sensitivity(&self) -> f32 {
        self.active_game_profile()
            .and_then(|p| p.stick_sensitivity)
            .unwrap_or(self.stick_sensitivity)
            .clamp(0.5, 2.0)
    }

    pub fn effective_octagonal_gate(&self) -> bool {
        self.active_game_profile()
            .and_then(|p| p.octagonal_gate)
            .unwrap_or(self.octagonal_gate)
    }

    pub fn effective_right_stick(&self) -> RightStickConfig {
        self.active_game_profile()
            .and_then(|p| p.right_stick)
            .unwrap_or(self.right_stick)
            .sanitized()
    }

    pub fn effective_mouse_routing(&self) -> MouseRoutingConfig {
        self.active_game_profile()
            .and_then(|p| p.mouse_routing)
            .unwrap_or(self.mouse_routing)
            .sanitized()
    }

    pub fn effective_controller_preset(&self) -> fn64_ui::couch::ControllerPreset {
        self.active_game_profile()
            .and_then(|p| p.controller_preset)
            .unwrap_or(self.controller_preset)
            .into()
    }

    /// Active global (all-games) preset id for 0-based `port in 0..4`, ignoring
    /// any per-game override. Used by "Keep this layout?" so `"Other games stay
    /// on ..."` names the true global layout.
    pub fn global_active_preset_id_for_port(&self, port: usize) -> String {
        if let Some(p) = PlayerPort::any_from_zero_based(port) {
            if let Some(id) = self.port_preset_ids.get(&p) {
                return id.clone();
            }
        }
        if port == 0 {
            if let Some(id) = self.active_preset_id.as_deref() {
                return id.to_owned();
            }
            return fn64_ui::BuiltInPreset::from_legacy_preset(self.controller_preset.into())
                .id()
                .to_owned();
        }
        let base = self.gamepad_map_for_port(port);
        for builtin in fn64_ui::BuiltInPreset::ALL {
            if *base == crate::input_presets::gamepad_map_for_builtin(builtin) {
                return builtin.id().to_owned();
            }
        }
        for custom in &self.custom_presets {
            if *base == custom.gamepad {
                return custom.id.clone();
            }
        }
        self.active_preset_id.clone().unwrap_or_else(|| {
            fn64_ui::BuiltInPreset::from_legacy_preset(self.controller_preset.into())
                .id()
                .to_owned()
        })
    }

    /// Restore live bindings, tuning, presets, and per-game profiles from a
    /// pre-edit undo snapshot WITHOUT wiping any user-saved `custom_presets`,
    /// scrubbing any restored preset id that refers to a deleted custom preset
    /// back to `"modern"`.
    pub fn restore_bindings_from_snapshot(&mut self, prev: &InputConfig) {
        self.keyboard = prev.keyboard.clone();
        self.keyboard_stick = prev.keyboard_stick.clone();
        self.gamepad = prev.gamepad.clone();
        self.port_gamepads = prev.port_gamepads.clone();
        self.deadzone = prev.deadzone;
        self.stick_sensitivity = prev.stick_sensitivity;
        self.octagonal_gate = prev.octagonal_gate;
        self.right_stick = prev.right_stick;
        self.controller_preset = prev.controller_preset;
        self.active_preset_id = prev.active_preset_id.clone();
        self.port_preset_ids = prev.port_preset_ids.clone();
        self.profile_overrides = prev.profile_overrides.clone();
        self.rumble_enabled = prev.rumble_enabled;
        self.rumble_intensity = prev.rumble_intensity;
        self.game_profiles = prev.game_profiles.clone();

        let fallback = fn64_ui::BuiltInPreset::Modern.id().to_owned();
        let is_valid = |id: &str, customs: &[CustomControlPreset]| {
            fn64_ui::BuiltInPreset::from_id(id).is_some()
                || customs.iter().any(|p| p.id == id)
        };
        if let Some(id) = self.active_preset_id.as_deref() {
            if !is_valid(id, &self.custom_presets) {
                self.active_preset_id = Some(fallback.clone());
            }
        }
        for preset_id in self.port_preset_ids.values_mut() {
            if !is_valid(preset_id, &self.custom_presets) {
                *preset_id = fallback.clone();
            }
        }
        for profile in self.game_profiles.values_mut() {
            if let Some(id) = profile.active_preset_id.as_deref() {
                if !is_valid(id, &self.custom_presets) {
                    profile.active_preset_id = Some(fallback.clone());
                }
            }
            for preset_id in profile.port_preset_ids.values_mut() {
                if !is_valid(preset_id, &self.custom_presets) {
                    *preset_id = fallback.clone();
                }
            }
        }
    }

    /// Active preset id (`"modern"`, `"classic-wrestling"`, `"dual-stick-shooter"`,
    /// `"nso-n64"`, or a custom preset id) for 0-based `port in 0..4`.
    pub fn effective_active_preset_id_for_port(&self, port: usize) -> String {
        if let Some(p) = PlayerPort::any_from_zero_based(port) {
            if let Some(game) = self.active_game_profile() {
                if let Some(id) = game.port_preset_ids.get(&p) {
                    return id.clone();
                }
                if port == 0 {
                    if let Some(id) = game.active_preset_id.as_deref() {
                        return id.to_owned();
                    }
                }
            }
            if let Some(id) = self.port_preset_ids.get(&p) {
                return id.clone();
            }
        }
        if port == 0 {
            if let Some(id) = self.active_preset_id.as_deref() {
                return id.to_owned();
            }
            return fn64_ui::BuiltInPreset::from_legacy_preset(self.effective_controller_preset())
                .id()
                .to_owned();
        }
        // Derive secondary port's preset from its effective map if it has a
        // custom map without an explicit preset id; otherwise inherit P1.
        let eff = self.effective_gamepad_map_for_port(port);
        for builtin in fn64_ui::BuiltInPreset::ALL {
            if *eff == crate::input_presets::gamepad_map_for_builtin(builtin) {
                return builtin.id().to_owned();
            }
        }
        for custom in &self.custom_presets {
            if *eff == custom.gamepad {
                return custom.id.clone();
            }
        }
        self.effective_active_preset_id()
    }

    /// Active preset id for Port 1 (`"modern"`, `"classic-wrestling"`,
    /// `"dual-stick-shooter"`, `"nso-n64"`, or a custom preset id).
    pub fn effective_active_preset_id(&self) -> String {
        if let Some(id) = self
            .active_game_profile()
            .and_then(|p| {
                p.port_preset_ids
                    .get(&PlayerPort::P1)
                    .map(String::as_str)
                    .or(p.active_preset_id.as_deref())
            })
        {
            return id.to_owned();
        }
        if let Some(id) = self
            .port_preset_ids
            .get(&PlayerPort::P1)
            .map(String::as_str)
            .or(self.active_preset_id.as_deref())
        {
            return id.to_owned();
        }
        fn64_ui::BuiltInPreset::from_legacy_preset(self.effective_controller_preset())
            .id()
            .to_owned()
    }

    /// Effective manual controller profile override for 0-based `port in 0..4`.
    pub fn effective_profile_override(&self, port: usize) -> Option<fn64_ui::ControllerProfile> {
        let p = PlayerPort::any_from_zero_based(port.min(3))?;
        if let Some(game) = self.active_game_profile() {
            if let Some(over) = game.port_profile_overrides.get(&p).copied() {
                return over.into_option();
            }
            if p == PlayerPort::P1 {
                if let Some(over) = game.profile_override {
                    return over.into_option();
                }
            }
        }
        self.profile_overrides.get(&p).copied()
    }

    /// Set (`Some`) or clear (`None` = Auto) manual controller profile override
    /// for 1-based `port in 1..=4`.
    pub fn set_profile_override(
        &mut self,
        port: u8,
        profile: Option<fn64_ui::ControllerProfile>,
    ) {
        let Some(p) = PlayerPort::from_one_based(port.clamp(1, 4)) else {
            return;
        };
        let has_global_override = self.profile_overrides.contains_key(&p);
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(game) = self.game_profiles.get_mut(id) {
                match profile {
                    Some(prof) => {
                        let over = ProfileOverride::Profile(prof);
                        game.port_profile_overrides.insert(p, over);
                        if p == PlayerPort::P1 {
                            game.profile_override = Some(over);
                        }
                    }
                    None => {
                        if has_global_override {
                            game.port_profile_overrides.insert(p, ProfileOverride::Auto);
                            if p == PlayerPort::P1 {
                                game.profile_override = Some(ProfileOverride::Auto);
                            }
                        } else {
                            game.port_profile_overrides.remove(&p);
                            if p == PlayerPort::P1 {
                                game.profile_override = None;
                            }
                        }
                    }
                }
                return;
            }
        }
        match profile {
            Some(prof) => {
                self.profile_overrides.insert(p, prof);
            }
            None => {
                self.profile_overrides.remove(&p);
            }
        }
    }

    /// Save the active effective bindings as a new named custom user preset.
    pub fn save_custom_preset(&mut self, name: &str, port: usize) -> CustomControlPreset {
        let clean_name = name.trim();
        let display_name = if clean_name.is_empty() {
            format!("Custom {}", self.custom_presets.len() + 1)
        } else {
            clean_name.to_owned()
        };
        let base_slug = slugify_preset_id("", &display_name);
        let mut id = base_slug.clone();
        let mut suffix = 2usize;
        while self.custom_presets.iter().any(|p| p.id == id) {
            id = format!("{base_slug}-{suffix}");
            suffix += 1;
        }
        let preset = CustomControlPreset {
            id: id.clone(),
            name: display_name,
            base_preset: fn64_ui::BuiltInPreset::from_id(
                &self.effective_active_preset_id_for_port(port),
            ),
            profile: self.effective_profile_override(port),
            gamepad: self.effective_gamepad_map_for_port(port).into_owned(),
            keyboard: self.effective_keyboard().into_owned(),
            keyboard_stick: self.effective_keyboard_stick().into_owned(),
            deadzone: self.effective_deadzone(),
            octagonal_gate: self.effective_octagonal_gate(),
            right_stick: self.effective_right_stick(),
        }
        .sanitized();
        self.custom_presets.push(preset.clone());
        if let Some(p) = PlayerPort::any_from_zero_based(port) {
            if let Some(game_id) = self.active_game_id.as_deref() {
                if let Some(profile) = self.game_profiles.get_mut(game_id) {
                    profile.port_preset_ids.insert(p, preset.id.clone());
                    if p == PlayerPort::P1 {
                        profile.active_preset_id = Some(preset.id.clone());
                    }
                    return preset;
                }
            }
            self.port_preset_ids.insert(p, preset.id.clone());
            if p == PlayerPort::P1 {
                self.active_preset_id = Some(preset.id.clone());
            }
        }
        preset
    }

    /// Duplicate an existing built-in or custom preset into a new custom preset.
    pub fn duplicate_preset(
        &mut self,
        source_id: &str,
        new_name: &str,
        port: usize,
    ) -> Option<CustomControlPreset> {
        let mut cloned = if let Some(existing) =
            self.custom_presets.iter().find(|p| p.id == source_id).cloned()
        {
            existing
        } else if let Some(builtin) = fn64_ui::BuiltInPreset::from_id(source_id) {
            let (kb, stick) = crate::input_presets::default_keyboard_maps();
            CustomControlPreset {
                id: String::new(),
                name: new_name.to_owned(),
                base_preset: Some(builtin),
                profile: self.effective_profile_override(port),
                gamepad: crate::input_presets::gamepad_map_for_builtin(builtin),
                keyboard: kb,
                keyboard_stick: stick,
                deadzone: self.effective_deadzone(),
                octagonal_gate: self.effective_octagonal_gate(),
                right_stick: self.effective_right_stick(),
            }
        } else {
            return None;
        };
        let display_name = if new_name.trim().is_empty() {
            format!("{} Copy", cloned.name)
        } else {
            new_name.trim().to_owned()
        };
        let base_slug = slugify_preset_id("", &display_name);
        let mut id = base_slug.clone();
        let mut suffix = 2usize;
        while self.custom_presets.iter().any(|p| p.id == id) {
            id = format!("{base_slug}-{suffix}");
            suffix += 1;
        }
        cloned.id = id.clone();
        cloned.name = display_name;
        let cloned = cloned.sanitized();
        self.custom_presets.push(cloned.clone());
        Some(cloned)
    }

    /// Rename a custom user preset in place (preserving its stable id).
    pub fn rename_custom_preset(&mut self, id: &str, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Some(preset) = self.custom_presets.iter_mut().find(|p| p.id == id) else {
            return false;
        };
        preset.name = trimmed.to_owned();
        true
    }

    /// Delete a custom user preset, falling back to `"modern"` AND restoring
    /// Modern gamepad bindings wherever the deleted preset was active.
    pub fn delete_custom_preset(&mut self, id: &str) -> bool {
        let before = self.custom_presets.len();
        self.custom_presets.retain(|p| p.id != id);
        if self.custom_presets.len() == before {
            return false;
        }
        let fallback = fn64_ui::BuiltInPreset::Modern.id().to_owned();
        let modern_map = crate::input_presets::modern_gamepad_map();
        let modern_stored = StoredControllerPreset::from(
            fn64_ui::BuiltInPreset::Modern.to_legacy_preset(),
        );
        if self.active_preset_id.as_deref() == Some(id)
            || self.port_preset_ids.get(&PlayerPort::P1).map(String::as_str) == Some(id)
        {
            self.active_preset_id = Some(fallback.clone());
            self.port_preset_ids.insert(PlayerPort::P1, fallback.clone());
            self.controller_preset = modern_stored;
            self.gamepad = modern_map.clone();
        }
        for (&port, preset_id) in self.port_preset_ids.iter_mut() {
            if preset_id == id {
                *preset_id = fallback.clone();
                if port != PlayerPort::P1 {
                    self.port_gamepads.insert(port, modern_map.clone());
                }
            }
        }
        for profile in self.game_profiles.values_mut() {
            if profile.active_preset_id.as_deref() == Some(id)
                || profile
                    .port_preset_ids
                    .get(&PlayerPort::P1)
                    .map(String::as_str)
                    == Some(id)
            {
                profile.active_preset_id = Some(fallback.clone());
                profile
                    .port_preset_ids
                    .insert(PlayerPort::P1, fallback.clone());
                profile.controller_preset = Some(modern_stored);
                profile.gamepad = modern_map.clone();
                profile.gamepad_unbound.clear();
                for btn in N64Button::ALL {
                    if !profile.gamepad.contains_key(&btn) {
                        profile.gamepad_unbound.insert(btn);
                    }
                }
            }
            for (&port, preset_id) in profile.port_preset_ids.iter_mut() {
                if preset_id == id {
                    *preset_id = fallback.clone();
                    if port != PlayerPort::P1 {
                        profile.port_gamepads.insert(port, modern_map.clone());
                    }
                }
            }
        }
        true
    }

    pub fn set_controller_preset(&mut self, preset: fn64_ui::couch::ControllerPreset) {
        let stored = StoredControllerPreset::from(preset);
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.controller_preset = Some(stored);
                return;
            }
        }
        self.controller_preset = stored;
    }

    pub fn effective_rumble_enabled(&self) -> bool {
        self.active_game_profile()
            .and_then(|p| p.rumble_enabled)
            .unwrap_or(self.rumble_enabled)
    }

    pub fn set_rumble_enabled(&mut self, enabled: bool) {
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.rumble_enabled = Some(enabled);
                return;
            }
        }
        self.rumble_enabled = enabled;
    }

    pub fn effective_rumble_intensity(&self) -> f32 {
        let raw = self
            .active_game_profile()
            .and_then(|p| p.rumble_intensity)
            .unwrap_or(self.rumble_intensity);
        if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            default_rumble_intensity()
        }
    }

    pub fn set_rumble_intensity(&mut self, intensity: f32) {
        let clean = if intensity.is_finite() {
            intensity.clamp(0.0, 1.0)
        } else {
            default_rumble_intensity()
        };
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.rumble_intensity = Some(clean);
                return;
            }
        }
        self.rumble_intensity = clean;
    }

    /// Rounded deadzone percentage (`0..=50`) reflecting the active effective deadzone.
    pub fn effective_deadzone_percent(&self) -> u8 {
        (self.effective_deadzone() * 100.0)
            .round()
            .clamp(0.0, 50.0) as u8
    }

    /// Set deadzone from the controller studio's 5%..=25% stepper.
    pub fn set_deadzone_percent(&mut self, percent: u8) {
        let clamped = percent.clamp(5, 25);
        self.set_deadzone(f32::from(clamped) / 100.0);
    }

    /// Update octagonal gate mode in the active per-game profile when enabled,
    /// otherwise in global `input.toml`.
    pub fn set_octagonal_gate(&mut self, enabled: bool) {
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.octagonal_gate = Some(enabled);
                return;
            }
        }
        self.octagonal_gate = enabled;
    }

    /// Update deadzone in the active per-game profile when enabled, otherwise
    /// in global `input.toml`.
    pub fn set_deadzone(&mut self, deadzone: f32) {
        let clamped = if deadzone.is_finite() {
            deadzone.clamp(0.0, 0.5)
        } else {
            0.15
        };
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.deadzone = Some(clamped);
                return;
            }
        }
        self.deadzone = clamped;
    }

    /// Update right-stick tuning in the active per-game profile when enabled,
    /// otherwise in global `input.toml`.
    pub fn set_right_stick(&mut self, cfg: RightStickConfig) {
        let clean = cfg.sanitized();
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.right_stick = Some(clean);
                return;
            }
        }
        self.right_stick = clean;
    }

    /// Update opt-in mouse routing in the active per-game profile when enabled,
    /// otherwise in global `input.toml`.
    pub fn set_mouse_routing(&mut self, cfg: MouseRoutingConfig) {
        let clean = cfg.sanitized();
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.mouse_routing = Some(clean);
                return;
            }
        }
        self.mouse_routing = clean;
    }

    /// Active hold-to-fast-forward keyboard hotkey, yielding `None` if the
    /// configured key is currently bound to an N64 button or stick direction.
    pub fn effective_fast_forward_key(&self) -> Option<KeyCode> {
        let key = self.fast_forward_key.key_code()?;
        if !shortcut_unbound(self, key) {
            return None;
        }
        Some(key)
    }

    /// Active screenshot keyboard hotkey, yielding `None` if disabled or if
    /// the configured key (including the default `F12`) is bound to an N64
    /// button or stick direction so existing user bindings are never stolen.
    pub fn effective_screenshot_key(&self) -> Option<KeyCode> {
        let key = self.screenshot_key?;
        shortcut_unbound(self, key).then_some(key)
    }
    /// `~/.config/fn64/input.toml` (platform equivalent via `dirs`).
    pub fn path() -> Option<std::path::PathBuf> {
        Some(dirs::config_dir()?.join("fn64").join("input.toml"))
    }

    fn effective_path(&self) -> Option<std::path::PathBuf> {
        match &self.config_dir_override {
            Some(dir) => Some(dir.join("input.toml")),
            None => Self::path(),
        }
    }

    /// Missing files start a new configuration. A failed load leaves the
    /// controls usable in memory and blocks persistence until a clean reload.
    pub fn load() -> Self {
        Self::load_in(None)
    }

    /// Only a missing file authorizes creating a new set of bindings.
    fn read_file(path: &Path) -> io::Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        if text.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty input file",
            ));
        }
        let config: Self =
            toml::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if config
            .game_profiles
            .keys()
            .any(|id| !fn64_boot_harness::is_valid_sha256_hex(id))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid game profile key",
            ));
        }
        Ok(Some(config))
    }

    /// Pin future saves to the same profile directory used for this load.
    pub fn load_in(config_dir_override: Option<&Path>) -> Self {
        let path = match config_dir_override {
            Some(dir) => Some(dir.join("input.toml")),
            None => Self::path(),
        };
        let Some(path) = path else {
            eprintln!("[fn64-shell] no config directory available for input bindings");
            return Self {
                persist: false,
                ..Self::default()
            };
        };
        let mut loaded = match Self::read_file(&path) {
            Ok(None) => Self::default(),
            Ok(Some(mut config)) => {
                // A hand-edited deadzone outside the slider's range
                // breaks apply_deadzone (1.0 divides by zero; >1.0 kills
                // the stick). Clamp to what the UI allows.
                config.deadzone = if config.deadzone.is_finite() {
                    config.deadzone.clamp(0.0, 0.5)
                } else {
                    eprintln!(
                        "[fn64-shell] non-finite deadzone ({:?}) in {} -- using default 0.15",
                        config.deadzone,
                        path.display()
                    );
                    0.15
                };
                config.stick_sensitivity = if config.stick_sensitivity.is_finite() {
                    config.stick_sensitivity.clamp(0.5, 2.0)
                } else {
                    eprintln!(
                        "[fn64-shell] non-finite stick_sensitivity ({:?}) in {} -- using default 1.0",
                        config.stick_sensitivity,
                        path.display()
                    );
                    default_stick_sensitivity()
                };
                config.right_stick = config.right_stick.sanitized();
                config.mouse_routing = config.mouse_routing.sanitized();
                config.rumble_intensity = if config.rumble_intensity.is_finite() {
                    config.rumble_intensity.clamp(0.0, 1.0)
                } else {
                    default_rumble_intensity()
                };
                config.game_profiles = config
                    .game_profiles
                    .into_iter()
                    .map(|(id, profile)| (id, profile.sanitized()))
                    .collect();
                config.custom_presets = config
                    .custom_presets
                    .into_iter()
                    .map(CustomControlPreset::sanitized)
                    .collect();
                println!("[fn64-shell] input config loaded from {}", path.display());
                config
            }
            Err(err) => {
                eprintln!(
                    "[fn64-shell] cannot load {}: {err}. Input changes will not be saved this session.",
                    path.display()
                );
                Self {
                    input_load_error: Some(err.into()),
                    ..Self::default()
                }
            }
        };
        loaded.config_dir_override = config_dir_override.map(std::path::Path::to_path_buf);
        let fn64_path = match config_dir_override {
            Some(dir) => Some(dir.join("fn64.toml")),
            None => crate::profile_paths::ProfilePaths::resolve(None).fn64_toml_path(),
        };
        if let Some(fn64_path) = fn64_path {
            crate::cli::load_controls_from_fn64_toml(&fn64_path, &mut loaded);
        }
        loaded
    }

    /// Persist to disk. Failures are logged, never fatal -- the in-memory
    /// config stays live for this session either way.
    pub fn save(&self) {
        if self.try_save() {
            self.sync_controls_to_fn64_toml();
        }
    }

    /// Mirror custom presets, global control defaults, and the active game's
    /// `[game.<sha256>.controls]` section into `fn64.toml` when configured.
    pub fn sync_controls_to_fn64_toml(&self) {
        if !self.persist || self.input_load_error.is_some() {
            return;
        }
        let path = self.fn64_toml_path.clone().or_else(|| match self.config_dir_override.as_deref() {
            Some(dir) => Some(dir.join("fn64.toml")),
            None => crate::profile_paths::ProfilePaths::resolve(None).fn64_toml_path(),
        });
        let Some(path) = path else {
            return;
        };
        let global = crate::cli::FileControlsConfig {
            default_preset: self.active_preset_id.clone(),
            port_presets: self.port_preset_ids.clone(),
            profile_override: self.profile_overrides.get(&PlayerPort::P1).copied(),
            port_profile_overrides: self.profile_overrides.clone(),
            custom_presets: self.custom_presets.clone(),
        };
        if let Err(err) = crate::cli::save_controls_to_fn64_toml(&path, &global) {
            eprintln!(
                "[fn64-shell] failed to sync [controls] to {}: {err}",
                path.display()
            );
        }
        if let Some(rom_sha) = self.active_game_id.as_deref() {
            let game_controls = self.game_profiles.get(rom_sha).map(|p| {
                crate::cli::FileGameControlsConfig::from_game_input_profile(p)
            });
            if let Err(err) =
                crate::cli::save_game_controls_to_fn64_toml(&path, rom_sha, game_controls.as_ref())
            {
                eprintln!(
                    "[fn64-shell] failed to sync [game.{rom_sha}.controls] to {}: {err}",
                    path.display()
                );
            }
        }
    }

    pub(crate) fn try_save(&self) -> bool {
        if !self.persist || self.input_load_error.is_some() {
            return false;
        }
        let Some(path) = self.effective_path() else {
            eprintln!(
                "[fn64-shell] no config directory on this platform -- input config not saved"
            );
            return false;
        };
        let text = match toml::to_string_pretty(self) {
            Ok(text) => text,
            Err(err) => {
                eprintln!(
                    "[fn64-shell] failed to serialize input config {}: {err}",
                    path.display()
                );
                return false;
            }
        };
        // An external edit can make a previously valid file unreadable while
        // the settings window remains open.
        let result =
            Self::read_file(&path).and_then(|_| crate::video_config::write_atomic(&path, &text));
        if let Err(e) = result {
            eprintln!(
                "[fn64-shell] failed to save input config {}: {e}",
                path.display()
            );
            return false;
        }
        true
    }

    /// The N64 button a keyboard key drives, or `None` if the key is a
    /// stick key or unbound. Resolves active per-game profile overrides first.
    pub fn button_for_key(&self, key: KeyCode) -> Option<u16> {
        self.effective_keyboard()
            .iter()
            .find(|&(_, &k)| k == key)
            .map(|(&b, _)| b.bit())
    }

    /// The stick delta a keyboard key drives, or `None` for non-stick keys.
    /// Resolves active per-game profile overrides first.
    pub fn stick_axis(&self, key: KeyCode) -> Option<(i8, i8)> {
        self.effective_keyboard_stick()
            .iter()
            .find(|&(_, &k)| k == key)
            .map(|(&d, _)| d.delta())
    }

    /// Bind `key` to a control, clearing any other control that key was
    /// bound to (a key drives at most one control). When a per-game profile is
    /// active for the running ROM, writes to that profile without mutating
    /// global `input.toml`.
    pub fn bind_key(&mut self, target: BindTarget, key: KeyCode) {
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                let global_button_conflict: Vec<N64Button> = self
                    .keyboard
                    .iter()
                    .filter_map(|(&b, &k)| (k == key).then_some(b))
                    .collect();
                let global_stick_conflict: Vec<StickDir> = self
                    .keyboard_stick
                    .iter()
                    .filter_map(|(&d, &k)| (k == key).then_some(d))
                    .collect();
                profile.keyboard.retain(|_, &mut k| k != key);
                profile.keyboard_stick.retain(|_, &mut k| k != key);
                for b in global_button_conflict {
                    profile.keyboard_unbound.insert(b);
                }
                for d in global_stick_conflict {
                    profile.keyboard_stick_unbound.insert(d);
                }
                match target {
                    BindTarget::Button(b) => {
                        profile.keyboard_unbound.remove(&b);
                        profile.keyboard.insert(b, key);
                    }
                    BindTarget::Stick(d) => {
                        profile.keyboard_stick_unbound.remove(&d);
                        profile.keyboard_stick.insert(d, key);
                    }
                }
                return;
            }
        }
        self.keyboard.retain(|_, &mut k| k != key);
        self.keyboard_stick.retain(|_, &mut k| k != key);
        match target {
            BindTarget::Button(b) => {
                self.keyboard.insert(b, key);
            }
            BindTarget::Stick(d) => {
                self.keyboard_stick.insert(d, key);
            }
        }
    }

    /// Remove the keyboard binding for one exact UI slot.
    pub fn unbind_key(&mut self, target: BindTarget) {
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                match target {
                    BindTarget::Button(button) => {
                        profile.keyboard.remove(&button);
                        profile.keyboard_unbound.insert(button);
                    }
                    BindTarget::Stick(direction) => {
                        profile.keyboard_stick.remove(&direction);
                        profile.keyboard_stick_unbound.insert(direction);
                    }
                }
                return;
            }
        }
        match target {
            BindTarget::Button(button) => {
                self.keyboard.remove(&button);
            }
            BindTarget::Stick(direction) => {
                self.keyboard_stick.remove(&direction);
            }
        }
    }

    /// Bind a gamepad button to an N64 button, clearing any other N64
    /// button it was bound to. (The analog stick isn't a gamepad-bind
    /// target: it's always the physical left stick.)
    pub fn bind_pad(&mut self, target: N64Button, button: gilrs::Button) {
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                let global_conflict: Vec<N64Button> = self
                    .gamepad
                    .iter()
                    .filter_map(|(&n64, &b)| (b == button).then_some(n64))
                    .collect();
                profile.gamepad.retain(|_, &mut b| b != button);
                for n64 in global_conflict {
                    profile.gamepad_unbound.insert(n64);
                }
                profile.gamepad_unbound.remove(&target);
                profile.gamepad.insert(target, button);
                return;
            }
        }
        self.gamepad.retain(|_, &mut b| b != button);
        self.gamepad.insert(target, button);
    }

    /// Remove the gamepad binding for one exact N64 button.
    pub fn unbind_pad(&mut self, target: N64Button) {
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                profile.gamepad.remove(&target);
                profile.gamepad_unbound.insert(target);
                return;
            }
        }
        self.gamepad.remove(&target);
    }

    /// Interactive keyboard remap with conflict swapping: if `new_key` is
    /// already bound to another N64 button, that button receives `target`'s
    /// previous key instead of becoming silently unbound. Returns the swapped
    /// button when a conflict swap took place.
    pub fn remap_key_swap(&mut self, target: N64Button, new_key: KeyCode) -> Option<N64Button> {
        let effective = self.effective_keyboard().into_owned();
        let prev_key = effective.get(&target).copied();
        let conflict = effective
            .iter()
            .find_map(|(&btn, &key)| (btn != target && key == new_key).then_some(btn));
        self.bind_key(BindTarget::Button(target), new_key);
        if let (Some(other), Some(old)) = (conflict, prev_key) {
            if old != new_key {
                self.bind_key(BindTarget::Button(other), old);
            }
        }
        conflict
    }

    /// Effective Push-to-Talk keyboard key, suppressed when the key is bound
    /// to an N64 control or reserved shell hotkey.
    pub fn effective_ptt_key(&self) -> Option<KeyCode> {
        self.ptt_key.filter(|&code| shortcut_unbound(self, code))
    }

    /// Effective in-game Quick Chat keyboard key (`/` by default), suppressed
    /// when bound to an N64 control or reserved shell hotkey.
    pub fn effective_quick_chat_key(&self) -> Option<KeyCode> {
        shortcut_unbound(self, DEFAULT_QUICK_CHAT_KEY).then_some(DEFAULT_QUICK_CHAT_KEY)
    }

    /// Display label for [`Self::effective_quick_chat_key`], or `None` when
    /// suppressed by an N64 binding.
    pub fn quick_chat_key_label(&self) -> Option<String> {
        self.effective_quick_chat_key().map(format_key_code_label)
    }

    pub fn ptt_key_label(&self) -> String {
        self.effective_ptt_key()
            .map(format_key_code_label)
            .unwrap_or_else(|| "Off".to_owned())
    }

    pub fn ptt_gamepad_label(&self) -> &'static str {
        self.ptt_gamepad_button
            .map(format_pad_button_label)
            .unwrap_or("Off")
    }

    /// Bind a gamepad button for 0-based port `port in 0..4`. Port 0 delegates
    /// to [`Self::bind_pad`]; ports 1..3 store sparse per-port overrides in the
    /// active game profile (when enabled) or global [`Self::port_gamepads`].
    pub fn bind_pad_for_port(&mut self, port: usize, target: N64Button, button: gilrs::Button) {
        if port == 0 {
            self.bind_pad(target, button);
            return;
        }
        let Some(player_port) = PlayerPort::from_zero_based(port) else {
            return;
        };
        let base = self.effective_gamepad_map_for_port(port).into_owned();
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                let map = profile.port_gamepads.entry(player_port).or_insert(base);
                map.retain(|_, &mut b| b != button);
                map.insert(target, button);
                return;
            }
        }
        let map = self.port_gamepads.entry(player_port).or_insert(base);
        map.retain(|_, &mut b| b != button);
        map.insert(target, button);
    }

    /// Unbind one N64 button for 0-based port `port in 0..4`, materializing
    /// inherited P2–P4 maps so unbinding on a secondary port never mutates P1
    /// and never silently no-ops.
    pub fn unbind_pad_for_port(&mut self, port: usize, target: N64Button) {
        if port == 0 {
            self.unbind_pad(target);
            return;
        }
        let Some(player_port) = PlayerPort::from_zero_based(port) else {
            return;
        };
        let base = self.effective_gamepad_map_for_port(port).into_owned();
        if let Some(id) = self.active_game_id.as_deref() {
            if let Some(profile) = self.game_profiles.get_mut(id) {
                let map = profile.port_gamepads.entry(player_port).or_insert(base);
                map.remove(&target);
                return;
            }
        }
        let map = self.port_gamepads.entry(player_port).or_insert(base);
        map.remove(&target);
    }

    /// Physical-button-first One Pad remap/swap for 0-based port `0..4`:
    /// assigns `physical` to `target` (`Some(n64)`) or unbinds `physical`
    /// (`None`). When `target` is already bound to another physical button AND
    /// `physical` previously drove a different N64 button, the two swap cleanly
    /// without leaving any shared/conflicting bindings.
    pub fn swap_physical_pad_button_for_port(
        &mut self,
        port: usize,
        physical: gilrs::Button,
        target: Option<N64Button>,
    ) -> Option<N64Button> {
        let effective = self.effective_gamepad_map_for_port(port).into_owned();
        let prev_n64_on_physical = effective
            .iter()
            .find_map(|(&btn, &pad)| (pad == physical).then_some(btn));
        match target {
            None => {
                if let Some(btn) = prev_n64_on_physical {
                    self.unbind_pad_for_port(port, btn);
                }
                prev_n64_on_physical
            }
            Some(dest_n64) => {
                let prev_phys_on_dest = effective.get(&dest_n64).copied();
                if prev_phys_on_dest == Some(physical) {
                    return None;
                }
                if let Some(old_n64) = prev_n64_on_physical {
                    if old_n64 != dest_n64 {
                        self.unbind_pad_for_port(port, old_n64);
                    }
                }
                self.bind_pad_for_port(port, dest_n64, physical);
                if let (Some(old_n64), Some(other_phys)) = (prev_n64_on_physical, prev_phys_on_dest)
                {
                    if old_n64 != dest_n64 && other_phys != physical {
                        self.bind_pad_for_port(port, old_n64, other_phys);
                        return Some(old_n64);
                    }
                }
                prev_n64_on_physical.filter(|&b| b != dest_n64)
            }
        }
    }

    /// Promote the active game's per-game controls settings (if any) into global
    /// defaults for `port`, then clear ONLY the promoted fields for that `port`
    /// from the active game profile (removing the game profile entry iff empty)
    /// so other ports' per-game layouts and unrelated per-game settings
    /// (`mouse_routing`, `stick_sensitivity`, `rumble_intensity`) are preserved.
    pub fn promote_port_controls_to_global(&mut self, port: usize) {
        let map = self.effective_gamepad_map_for_port(port).into_owned();
        let preset_id = self.effective_active_preset_id_for_port(port);
        let profile_override = self.effective_profile_override(port);

        if port == 0 {
            let kb = self.effective_keyboard().into_owned();
            let kb_stick = self.effective_keyboard_stick().into_owned();
            let deadzone = self.effective_deadzone();
            let octagonal = self.effective_octagonal_gate();
            let rumble = self.effective_rumble_enabled();
            let right_stick = self.effective_right_stick();
            let controller_preset = StoredControllerPreset::from(self.effective_controller_preset());

            self.gamepad = map;
            self.keyboard = kb;
            self.keyboard_stick = kb_stick;
            self.deadzone = deadzone;
            self.octagonal_gate = octagonal;
            self.rumble_enabled = rumble;
            self.right_stick = right_stick;
            self.controller_preset = controller_preset;
            self.active_preset_id = Some(preset_id.clone());
            self.port_preset_ids.insert(PlayerPort::P1, preset_id);
        } else if let Some(p) = PlayerPort::from_zero_based(port) {
            self.port_gamepads.insert(p, map);
            self.port_preset_ids.insert(p, preset_id);
        }
        if let Some(p) = PlayerPort::any_from_zero_based(port) {
            match profile_override {
                Some(prof) => {
                    self.profile_overrides.insert(p, prof);
                }
                None => {
                    self.profile_overrides.remove(&p);
                }
            }
        }

        let Some(game_id) = self.active_game_id.clone() else {
            return;
        };
        let remove_profile = if let Some(game) = self.game_profiles.get_mut(&game_id) {
            if port == 0 {
                game.gamepad.clear();
                game.gamepad_unbound.clear();
                game.keyboard.clear();
                game.keyboard_unbound.clear();
                game.keyboard_stick.clear();
                game.keyboard_stick_unbound.clear();
                game.deadzone = None;
                game.octagonal_gate = None;
                game.rumble_enabled = None;
                game.right_stick = None;
                game.controller_preset = None;
                game.active_preset_id = None;
                game.port_preset_ids.remove(&PlayerPort::P1);
                game.profile_override = None;
                game.port_profile_overrides.remove(&PlayerPort::P1);
            } else if let Some(p) = PlayerPort::from_zero_based(port) {
                game.port_gamepads.remove(&p);
                game.port_preset_ids.remove(&p);
                game.port_profile_overrides.remove(&p);
            }
            game.is_empty()
        } else {
            false
        };
        if remove_profile {
            self.game_profiles.remove(&game_id);
        }
    }

    /// Interactive gamepad remap with conflict swapping for 0-based port `0..4`.
    pub fn remap_pad_swap_for_port(
        &mut self,
        port: usize,
        target: N64Button,
        new_button: gilrs::Button,
    ) -> Option<N64Button> {
        let effective = self.effective_gamepad_map_for_port(port).into_owned();
        let prev_button = effective.get(&target).copied();
        let conflict = effective
            .iter()
            .find_map(|(&btn, &pad)| (btn != target && pad == new_button).then_some(btn));
        self.bind_pad_for_port(port, target, new_button);
        if let (Some(other), Some(old)) = (conflict, prev_button) {
            if old != new_button {
                self.bind_pad_for_port(port, other, old);
            }
        }
        conflict
    }

    /// Interactive gamepad remap with conflict swapping: if `new_button` is
    /// already bound to another N64 button, that button receives `target`'s
    /// previous gamepad button instead of becoming silently unbound. Returns
    /// the swapped button when a conflict swap took place.
    pub fn remap_pad_swap(
        &mut self,
        target: N64Button,
        new_button: gilrs::Button,
    ) -> Option<N64Button> {
        self.remap_pad_swap_for_port(0, target, new_button)
    }

    /// Activate `rom_sha256` and return its persisted per-game profile if one exists.
    pub fn load_game_profile_for_rom(&mut self, rom_sha256: &str) -> Option<&GameInputProfile> {
        self.set_active_game(Some(rom_sha256.to_owned()));
        self.active_game_profile()
    }

    /// Ensure a per-game profile exists for `rom_sha256` and persist `input.toml`.
    pub fn save_game_profile_for_rom(&mut self, rom_sha256: &str) -> bool {
        self.set_active_game(Some(rom_sha256.to_owned()));
        if self.enable_active_game_profile().is_none() {
            return false;
        }
        self.try_save()
    }

    /// Short ASCII display label for `button`'s active binding on 0-based `port`
    /// (`0..4`) in the Controllers & Paks studio panel.
    pub fn binding_label_for_button_on_port(
        &self,
        port: usize,
        button: N64Button,
        prefer_gamepad: bool,
    ) -> String {
        if prefer_gamepad || port > 0 {
            if let Some(&pad) = self.effective_gamepad_map_for_port(port).get(&button) {
                return format_pad_button_label(pad).to_owned();
            }
            return match button {
                N64Button::CUp => "R-Stick Up".to_owned(),
                N64Button::CDown => "R-Stick Down".to_owned(),
                N64Button::CLeft => "R-Stick Left".to_owned(),
                N64Button::CRight => "R-Stick Right".to_owned(),
                _ => "--".to_owned(),
            };
        }
        self.effective_keyboard()
            .get(&button)
            .map(|&code| format_key_code_label(code))
            .unwrap_or_else(|| "--".to_owned())
    }

    /// Short ASCII display label for `button`'s active binding in the
    /// Controllers & Paks studio panel.
    pub fn binding_label_for_button(&self, button: N64Button, prefer_gamepad: bool) -> String {
        self.binding_label_for_button_on_port(0, button, prefer_gamepad)
    }

    /// Restore shipped defaults cleanly without destroying unrelated ROMs'
    /// per-game profiles or changing persistence authority.
    ///
    /// - When a per-game profile is active for the running ROM, resets ONLY
    ///   that active ROM's profile (reverting to global inheritance) while
    ///   leaving global settings and all other ROMs' profiles intact.
    /// - When no per-game profile is active, resets global settings to shipped
    ///   defaults while preserving every saved per-game profile in
    ///   [`Self::game_profiles`].
    pub fn restore_defaults(&mut self) {
        if self.has_active_game_profile() {
            self.reset_active_game_profile();
            return;
        }
        let persist = self.persist;
        let config_dir_override = self.config_dir_override.clone();
        let fn64_toml_path = self.fn64_toml_path.clone();
        let active_game_id = self.active_game_id.clone();
        let game_profiles = std::mem::take(&mut self.game_profiles);
        let custom_presets = std::mem::take(&mut self.custom_presets);
        *self = Self {
            persist,
            input_load_error: self.input_load_error.clone(),
            config_dir_override,
            fn64_toml_path,
            active_game_id,
            game_profiles,
            custom_presets,
            ..Self::default()
        };
    }
}

/// Human-readable neutral ASCII label for a physical gamepad button.
pub fn format_pad_button_label(button: gilrs::Button) -> &'static str {
    match button {
        gilrs::Button::South => "South",
        gilrs::Button::East => "East",
        gilrs::Button::West => "West",
        gilrs::Button::North => "North",
        gilrs::Button::C => "C",
        gilrs::Button::Z => "Z",
        gilrs::Button::LeftTrigger => "L1",
        gilrs::Button::LeftTrigger2 => "L2",
        gilrs::Button::RightTrigger => "R1",
        gilrs::Button::RightTrigger2 => "R2",
        gilrs::Button::Select => "Select",
        gilrs::Button::Start => "Start",
        gilrs::Button::Mode => "Home",
        gilrs::Button::LeftThumb => "L3",
        gilrs::Button::RightThumb => "R3",
        gilrs::Button::DPadUp => "D-Up",
        gilrs::Button::DPadDown => "D-Down",
        gilrs::Button::DPadLeft => "D-Left",
        gilrs::Button::DPadRight => "D-Right",
        gilrs::Button::Unknown => "Btn",
    }
}

/// Human-readable neutral ASCII label for a keyboard `KeyCode`.
pub fn format_key_code_label(code: KeyCode) -> String {
    match code {
        KeyCode::ShiftLeft => "L-Shift".to_owned(),
        KeyCode::ShiftRight => "R-Shift".to_owned(),
        KeyCode::ControlLeft => "L-Ctrl".to_owned(),
        KeyCode::ControlRight => "R-Ctrl".to_owned(),
        KeyCode::AltLeft => "L-Alt".to_owned(),
        KeyCode::AltRight => "R-Alt".to_owned(),
        KeyCode::Enter => "Enter".to_owned(),
        KeyCode::Space => "Space".to_owned(),
        KeyCode::Tab => "Tab".to_owned(),
        KeyCode::Backspace => "Bksp".to_owned(),
        KeyCode::Slash => "/".to_owned(),
        KeyCode::ArrowUp => "Up".to_owned(),
        KeyCode::ArrowDown => "Down".to_owned(),
        KeyCode::ArrowLeft => "Left".to_owned(),
        KeyCode::ArrowRight => "Right".to_owned(),
        other => {
            let dbg = format!("{other:?}");
            if let Some(ch) = dbg.strip_prefix("Key") {
                ch.to_owned()
            } else if let Some(d) = dbg.strip_prefix("Digit") {
                d.to_owned()
            } else {
                dbg
            }
        }
    }
}

/// A rebindable keyboard slot: an N64 button or a stick direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindTarget {
    Button(N64Button),
    Stick(StickDir),
}

/// Map a human key name (as passed via `FN64_INPUT_PROBE`) to its
/// [`KeyCode`], for the headless input-seam self-test. Accepts the winit
/// `KeyCode` debug spellings (`Enter`, `KeyX`, `ArrowUp`, ...) plus a few
/// friendly aliases (`x`, `z`, `up`).
pub fn key_from_name(name: &str) -> Option<KeyCode> {
    Some(match name.trim() {
        "Enter" | "enter" | "start" | "Start" => KeyCode::Enter,
        "KeyX" | "x" | "X" | "a" | "A" => KeyCode::KeyX,
        "KeyZ" | "z" | "Z" | "b" | "B" => KeyCode::KeyZ,
        "KeyW" | "w" | "W" => KeyCode::KeyW,
        "KeyS" | "s" | "S" => KeyCode::KeyS,
        "KeyA" | "left_stick" => KeyCode::KeyA,
        "KeyD" => KeyCode::KeyD,
        "ArrowUp" | "up" | "Up" => KeyCode::ArrowUp,
        "ArrowDown" | "down" | "Down" => KeyCode::ArrowDown,
        "ArrowLeft" | "ArrowRight" => {
            if name.contains("Left") {
                KeyCode::ArrowLeft
            } else {
                KeyCode::ArrowRight
            }
        }
        "ShiftLeft" | "shift" | "z_trigger" => KeyCode::ShiftLeft,
        _ => return None,
    })
}

/// Per-modifier-family OS state used to reconcile latched modifier keys in
/// [`PadState::sync_modifiers`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierPairState {
    /// OS aggregate flag (e.g. `ModifiersState::SHIFT`). When `false`, neither
    /// the left nor the right key in this family is physically held.
    pub active: bool,
    /// Platform-reported per-side state when available (e.g. macOS
    /// `NX_DEVICEL*KEYMASK`). Both `left_pressed` and `right_pressed` are
    /// `false` on platforms that do not expose per-side metadata.
    pub left_pressed: bool,
    pub right_pressed: bool,
}

impl ModifierPairState {
    fn from_winit(active: bool, left: ModifiersKeyState, right: ModifiersKeyState) -> Self {
        Self {
            active,
            left_pressed: left == ModifiersKeyState::Pressed,
            right_pressed: right == ModifiersKeyState::Pressed,
        }
    }
}

/// Snapshot of live OS modifier state across all four modifier families.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierSnapshot {
    pub shift: ModifierPairState,
    pub control: ModifierPairState,
    pub alt: ModifierPairState,
    pub super_key: ModifierPairState,
}

impl From<Modifiers> for ModifierSnapshot {
    fn from(modifiers: Modifiers) -> Self {
        let state = modifiers.state();
        Self {
            shift: ModifierPairState::from_winit(
                state.shift_key(),
                modifiers.lshift_state(),
                modifiers.rshift_state(),
            ),
            control: ModifierPairState::from_winit(
                state.control_key(),
                modifiers.lcontrol_state(),
                modifiers.rcontrol_state(),
            ),
            alt: ModifierPairState::from_winit(
                state.alt_key(),
                modifiers.lalt_state(),
                modifiers.ralt_state(),
            ),
            super_key: ModifierPairState::from_winit(
                state.super_key(),
                modifiers.lsuper_state(),
                modifiers.rsuper_state(),
            ),
        }
    }
}

impl From<ModifiersState> for ModifierSnapshot {
    fn from(state: ModifiersState) -> Self {
        Self::from(Modifiers::from(state))
    }
}

/// Accumulates the live pad state from key-down/key-up events, then resolves
/// it to the `(buttons, stick_x, stick_y)` tuple
/// `fn64_abi::set_controller_state` expects. Holding two opposing stick keys
/// cancels on that axis (matching how a real stick can't point both ways).
#[derive(Default, Debug, Clone)]
pub struct PadState {
    /// Bitwise-OR of every currently-held button key's bit.
    buttons: u16,
    /// Held stick contributions, summed then clamped at resolve time.
    stick_x: i32,
    stick_y: i32,
    /// Keys with a latched press, so a release without one (e.g. after
    /// `clear()` ran at overlay-open with the key still physically held)
    /// can't subtract a stick delta that was never added.
    held: std::collections::HashSet<KeyCode>,
}

impl PadState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply a key press/release under `config`'s bindings. `pressed=true`
    /// on key-down, `false` on key-up. Returns `true` if the resolved pad
    /// state changed, so a caller can skip a redundant
    /// `set_controller_state` call.
    pub fn apply(&mut self, config: &InputConfig, key: KeyCode, pressed: bool) -> bool {
        // The +/- stick accumulator below only balances if every release is
        // paired with a latched press: drop repeats and unpaired releases.
        if pressed {
            if !self.held.insert(key) {
                return false;
            }
        } else if !self.held.remove(&key) {
            return false;
        }
        let before = self.resolve();
        if let Some(bit) = config.button_for_key(key) {
            if pressed {
                self.buttons |= bit;
            } else {
                self.buttons &= !bit;
            }
        } else if let Some((dx, dy)) = config.stick_axis(key) {
            // +/- so releasing removes exactly what pressing added, and two
            // opposed keys held at once net to zero on that axis.
            let sign = if pressed { 1 } else { -1 };
            self.stick_x += sign * dx as i32;
            self.stick_y += sign * dy as i32;
        } else {
            return false;
        }
        self.resolve() != before
    }

    /// Reconcile latched modifier keys against live OS modifier state.
    ///
    /// On macOS/AppKit, winit emits `ModifiersChanged` without a matching
    /// `KeyboardInput` key-up when modifiers reset on focus loss, when a
    /// `flagsChanged:` event carries `keyCode == 0`, or when a non-modifier
    /// event observes cleared modifier flags. Without this pass, a
    /// modifier-mapped N64 button (notably `ShiftLeft` -> `Z`) stays stuck.
    ///
    /// Never releases a side while its aggregate flag is active unless the OS
    /// explicitly reports the opposite side as the sole pressed key, so
    /// platforms without per-side metadata never suffer false releases.
    pub fn sync_modifiers(&mut self, config: &InputConfig, snapshot: ModifierSnapshot) -> bool {
        let mut changed = false;
        let families = [
            (snapshot.shift, KeyCode::ShiftLeft, KeyCode::ShiftRight),
            (
                snapshot.control,
                KeyCode::ControlLeft,
                KeyCode::ControlRight,
            ),
            (snapshot.alt, KeyCode::AltLeft, KeyCode::AltRight),
            (snapshot.super_key, KeyCode::SuperLeft, KeyCode::SuperRight),
        ];
        for (pair, left_key, right_key) in families {
            if !pair.active {
                changed |= self.apply(config, left_key, false);
                changed |= self.apply(config, right_key, false);
            } else if pair.left_pressed && !pair.right_pressed {
                changed |= self.apply(config, right_key, false);
            } else if pair.right_pressed && !pair.left_pressed {
                changed |= self.apply(config, left_key, false);
            }
        }
        changed
    }

    /// Drop all held state (used when the settings overlay opens or window
    /// focus is lost, so held keys don't stay latched into the game).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Drop all held state and return `true` if the resolved pad state was
    /// non-neutral before clearing.
    pub fn clear_if_active(&mut self) -> bool {
        let was_active = self.resolve() != (0, 0, 0);
        self.clear();
        was_active
    }

    /// The current `(buttons, stick_x, stick_y)` to hand to
    /// `fn64_abi::set_controller_state`. Stick axes are clamped to `i8` range.
    pub fn resolve(&self) -> (u16, i8, i8) {
        let clamp = |v: i32| v.clamp(i8::MIN as i32, i8::MAX as i32) as i8;
        (self.buttons, clamp(self.stick_x), clamp(self.stick_y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_layout_is_the_shipped_layout() {
        // The two face buttons a player will actually press first.
        let c = InputConfig::default();
        assert_eq!(c.button_for_key(KeyCode::KeyX), Some(BTN_A));
        assert_eq!(c.button_for_key(KeyCode::KeyZ), Some(BTN_B));
        assert_eq!(c.button_for_key(KeyCode::Enter), Some(BTN_START));
    }

    #[test]
    fn restore_defaults_preserves_persistence_authority() {
        let mut config = InputConfig {
            persist: false,
            ..InputConfig::default()
        };
        config.bind_key(BindTarget::Button(N64Button::A), KeyCode::F12);
        config.deadzone = 0.42;

        config.restore_defaults();

        assert!(!config.persist);
        assert_eq!(config.button_for_key(KeyCode::KeyX), Some(BTN_A));
        assert_eq!(config.deadzone, 0.15);
    }

    #[test]
    fn unbind_targets_only_the_selected_slot() {
        let mut config = InputConfig::default();

        config.unbind_key(BindTarget::Button(N64Button::A));
        config.unbind_key(BindTarget::Stick(StickDir::Up));
        config.unbind_pad(N64Button::Start);

        assert!(!config.keyboard.contains_key(&N64Button::A));
        assert!(!config.keyboard_stick.contains_key(&StickDir::Up));
        assert!(!config.gamepad.contains_key(&N64Button::Start));
        assert!(config.keyboard.contains_key(&N64Button::B));
        assert!(config.keyboard_stick.contains_key(&StickDir::Down));
        assert!(config.gamepad.contains_key(&N64Button::A));
    }

    #[test]
    fn wasd_drives_stick() {
        let c = InputConfig::default();
        assert_eq!(c.stick_axis(KeyCode::KeyW), Some((0, STICK_FULL)));
        assert_eq!(c.stick_axis(KeyCode::KeyA), Some((-STICK_FULL, 0)));
        assert_eq!(c.stick_axis(KeyCode::KeyD), Some((STICK_FULL, 0)));
        // A stick key is NOT also a button.
        assert_eq!(c.button_for_key(KeyCode::KeyW), None);
    }

    #[test]
    fn press_start_sets_exactly_the_start_bit() {
        let c = InputConfig::default();
        let mut pad = PadState::new();
        assert!(pad.apply(&c, KeyCode::Enter, true));
        assert_eq!(pad.resolve(), (BTN_START, 0, 0));
        // Release clears it, back to neutral.
        assert!(pad.apply(&c, KeyCode::Enter, false));
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn two_buttons_or_together() {
        let c = InputConfig::default();
        let mut pad = PadState::new();
        pad.apply(&c, KeyCode::KeyX, true); // A
        pad.apply(&c, KeyCode::ShiftLeft, true); // Z
        assert_eq!(pad.resolve(), (BTN_A | BTN_Z, 0, 0));
    }

    #[test]
    fn opposing_stick_keys_cancel() {
        let c = InputConfig::default();
        let mut pad = PadState::new();
        pad.apply(&c, KeyCode::KeyA, true);
        pad.apply(&c, KeyCode::KeyD, true);
        // Left (-80) + Right (+80) net to zero on X.
        assert_eq!(pad.resolve(), (0, 0, 0));
        // Releasing right leaves a clean full-left deflection.
        pad.apply(&c, KeyCode::KeyD, false);
        assert_eq!(pad.resolve(), (0, -STICK_FULL, 0));
    }

    #[test]
    fn unbound_key_changes_nothing() {
        let c = InputConfig::default();
        let mut pad = PadState::new();
        assert!(!pad.apply(&c, KeyCode::F12, true));
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn rebind_steals_the_key_from_its_old_control() {
        let mut c = InputConfig::default();
        // X currently drives A; rebind X to B.
        c.bind_key(BindTarget::Button(N64Button::B), KeyCode::KeyX);
        assert_eq!(c.button_for_key(KeyCode::KeyX), Some(BTN_B));
        // A no longer has a keyboard binding at all.
        assert!(!c.keyboard.contains_key(&N64Button::A));
        // Rebinding a stick key clears it from the stick map too.
        c.bind_key(BindTarget::Button(N64Button::A), KeyCode::KeyW);
        assert_eq!(c.button_for_key(KeyCode::KeyW), Some(BTN_A));
        assert_eq!(c.stick_axis(KeyCode::KeyW), None);
    }

    #[test]
    fn release_without_latched_press_is_ignored() {
        // The overlay-open path clears the pad while a stick key may still
        // be physically held; the eventual release after the overlay closes
        // must not drive the stick negative.
        let c = InputConfig::default();
        let mut pad = PadState::new();
        pad.apply(&c, KeyCode::KeyW, true);
        pad.clear();
        assert!(!pad.apply(&c, KeyCode::KeyW, false));
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn repeated_press_does_not_accumulate() {
        let c = InputConfig::default();
        let mut pad = PadState::new();
        pad.apply(&c, KeyCode::KeyW, true);
        assert!(!pad.apply(&c, KeyCode::KeyW, true));
        // One release fully returns to neutral.
        pad.apply(&c, KeyCode::KeyW, false);
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn malformed_bindings_cannot_overwrite_input_or_mirrored_controls() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.toml");
        let mirror = dir.path().join("fn64.toml");
        let controls = "[controls]\ndefault_preset = \"modern\"\n";
        let game = "a".repeat(64);
        let profile = format!("[game_profiles.{game}]\ndeadzone = 0.25\n");
        for broken in [
            "[keyboard",
            "[port_gamepads.p5]\nA = \"East\"",
            "[game_profiles.invalid]",
        ] {
            let original = format!("{profile}{broken}\n");
            std::fs::write(&input, &original).unwrap();
            std::fs::write(&mirror, controls).unwrap();
            let mut config = InputConfig::load_in(Some(dir.path()));
            assert_eq!(
                config.input_load_error.as_ref().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
            config.restore_defaults();
            config.save();
            assert_eq!(std::fs::read(&input).unwrap(), original.as_bytes());
            assert_eq!(std::fs::read(&mirror).unwrap(), controls.as_bytes());
            assert!(!config.save_game_profile_for_rom(&"b".repeat(64)));
        }
    }

    #[test]
    fn unreadable_bindings_stay_unsavable_even_after_the_io_error_clears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.toml");
        std::fs::create_dir(&path).unwrap();
        let config = InputConfig::load_in(Some(dir.path()));
        std::fs::remove_dir(&path).unwrap();
        let original = b"deadzone = 0.22\n";
        std::fs::write(&path, original).unwrap();
        assert!(!config.try_save());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(!InputConfig::load_in(Some(dir.path())).try_save());
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xfe]);
    }

    #[test]
    fn malformed_edit_after_loading_stops_both_writes() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.toml");
        let config = InputConfig::load_in(Some(dir.path()));
        assert!(config.try_save());
        for bad in ["", "[keyboard"] {
            std::fs::write(&input, bad).unwrap();
            config.save();
            assert_eq!(std::fs::read(&input).unwrap(), bad.as_bytes());
            assert!(!dir.path().join("fn64.toml").try_exists().unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn failed_input_replace_preserves_the_previous_file_and_removes_its_stage() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.toml");
        let original = b"deadzone = 0.24\n";
        std::fs::write(&path, original).unwrap();
        let mut config = InputConfig::load_in(Some(dir.path()));
        config.deadzone = 0.31;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        assert!(!config.try_save());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(held);
        assert!(config.try_save());
        assert_eq!(InputConfig::load_in(Some(dir.path())).deadzone, 0.31);
    }

    #[test]
    fn input_save_replaces_the_file_without_truncating_an_open_snapshot() {
        use std::io::Read as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.toml");
        let mut config = InputConfig::load_in(Some(dir.path()));
        let other_game = "b".repeat(64);
        assert!(config.save_game_profile_for_rom(&other_game));
        let original = std::fs::read(&path).unwrap();
        let mut snapshot = std::fs::File::open(&path).unwrap();
        config = InputConfig::load_in(Some(dir.path()));
        config.deadzone = 0.27;
        assert!(config.try_save());
        let mut previous = Vec::new();
        snapshot.read_to_end(&mut previous).unwrap();
        assert_eq!(previous, original);
        let loaded = InputConfig::load_in(Some(dir.path()));
        assert_eq!(loaded.deadzone, 0.27);
        assert!(loaded.game_profiles.contains_key(&other_game));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn config_roundtrips_through_toml() {
        let mut c = InputConfig {
            deadzone: 0.25,
            ..Default::default()
        };
        c.bind_key(BindTarget::Button(N64Button::A), KeyCode::Space);
        c.bind_pad(N64Button::CDown, gilrs::Button::East);
        let text = toml::to_string_pretty(&c).expect("serializes");
        let back: InputConfig = toml::from_str(&text).expect("deserializes");
        assert_eq!(back.deadzone, 0.25);
        assert_eq!(back.button_for_key(KeyCode::Space), Some(BTN_A));
        assert_eq!(back.gamepad[&N64Button::CDown], gilrs::Button::East);
    }

    #[test]
    fn partial_config_file_fills_missing_fields_with_defaults() {
        // A user hand-editing the TOML shouldn't lose everything they
        // didn't mention: serde(default) fills the rest.
        let back: InputConfig = toml::from_str("deadzone = 0.3\n").expect("deserializes");
        assert_eq!(back.deadzone, 0.3);
        assert_eq!(back.button_for_key(KeyCode::KeyX), Some(BTN_A));
        assert!((back.stick_sensitivity - 1.0).abs() < 1e-6);
        assert!(back.octagonal_gate);
    }

    #[test]
    fn per_port_gamepad_overrides_and_stick_calibration_roundtrip_toml() {
        let mut c = InputConfig {
            stick_sensitivity: 1.35,
            octagonal_gate: false,
            ..Default::default()
        };
        c.port_gamepads.insert(
            PlayerPort::P2,
            BTreeMap::from([(N64Button::A, gilrs::Button::East)]),
        );
        let text = toml::to_string_pretty(&c).expect("serializes");
        let back: InputConfig = toml::from_str(&text).expect("deserializes");
        assert!((back.stick_sensitivity - 1.35).abs() < 1e-6);
        assert!(!back.octagonal_gate);
        assert_eq!(
            back.gamepad_map_for_port(1).get(&N64Button::A),
            Some(&gilrs::Button::East)
        );
        // Unspecified port 3 falls back to primary P1 gamepad map.
        assert_eq!(
            back.gamepad_map_for_port(2).get(&N64Button::A),
            Some(&gilrs::Button::South)
        );
        // Invalid port key fails loudly at TOML parse time.
        let invalid = "[port_gamepads.p5]\nA = \"East\"\n";
        assert!(toml::from_str::<InputConfig>(invalid).is_err());
    }

    #[test]
    fn missing_shift_key_up_clears_when_modifiers_report_no_shift() {
        let c = InputConfig::default();
        let mut pad = PadState::new();

        // ShiftLeft is mapped to N64 Z by default.
        assert!(pad.apply(&c, KeyCode::ShiftLeft, true));
        assert_eq!(pad.resolve(), (BTN_Z, 0, 0));

        // While OS still reports Shift active, Z stays held.
        assert!(!pad.sync_modifiers(&c, ModifiersState::SHIFT.into()));
        assert_eq!(pad.resolve(), (BTN_Z, 0, 0));

        // Dropped KeyboardInput key-up: ModifiersChanged reports !shift.
        assert!(pad.sync_modifiers(&c, ModifiersState::empty().into()));
        assert_eq!(pad.resolve(), (0, 0, 0));

        // A late or duplicate release after modifier reconciliation is a no-op.
        assert!(!pad.apply(&c, KeyCode::ShiftLeft, false));
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn focus_loss_clear_releases_latched_shift_and_stick_without_drift() {
        let c = InputConfig::default();
        let mut pad = PadState::new();

        assert!(pad.apply(&c, KeyCode::ShiftLeft, true));
        assert!(pad.apply(&c, KeyCode::KeyW, true));
        assert_eq!(pad.resolve(), (BTN_Z, 0, STICK_FULL));

        assert!(pad.clear_if_active());
        assert_eq!(pad.resolve(), (0, 0, 0));
        assert!(!pad.clear_if_active());

        // Late unpaired releases after focus returns must not corrupt stick axes.
        assert!(!pad.apply(&c, KeyCode::ShiftLeft, false));
        assert!(!pad.apply(&c, KeyCode::KeyW, false));
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn normal_shift_lifecycle_and_left_right_transitions_work_cleanly() {
        let mut c = InputConfig::default();
        c.bind_key(BindTarget::Button(N64Button::L), KeyCode::ShiftRight);
        let mut pad = PadState::new();

        // 1. Normal press/hold/release with aggregate-only ModifiersState.
        assert!(pad.apply(&c, KeyCode::ShiftLeft, true));
        assert!(!pad.sync_modifiers(&c, ModifiersState::SHIFT.into()));
        assert_eq!(pad.resolve(), (BTN_Z, 0, 0));
        assert!(pad.apply(&c, KeyCode::ShiftLeft, false));
        assert!(!pad.sync_modifiers(&c, ModifiersState::empty().into()));
        assert_eq!(pad.resolve(), (0, 0, 0));

        // 2. Press both shifts, release Left normally while holding Right.
        assert!(pad.apply(&c, KeyCode::ShiftLeft, true));
        assert!(pad.apply(&c, KeyCode::ShiftRight, true));
        assert_eq!(pad.resolve(), (BTN_Z | BTN_L, 0, 0));
        assert!(!pad.sync_modifiers(&c, ModifiersState::SHIFT.into()));
        assert!(pad.apply(&c, KeyCode::ShiftLeft, false));
        assert_eq!(pad.resolve(), (BTN_L, 0, 0));
        // Aggregate Shift is still active, so ShiftRight stays held.
        assert!(!pad.sync_modifiers(&c, ModifiersState::SHIFT.into()));
        assert_eq!(pad.resolve(), (BTN_L, 0, 0));
        // Dropped ShiftRight key-up clears when aggregate Shift drops.
        assert!(pad.sync_modifiers(&c, ModifiersState::empty().into()));
        assert_eq!(pad.resolve(), (0, 0, 0));

        // 3. Per-side metadata (macOS): press both shifts, drop ShiftLeft key-up
        //    while ShiftRight stays held -> ShiftLeft clears immediately.
        assert!(pad.apply(&c, KeyCode::ShiftLeft, true));
        assert!(pad.apply(&c, KeyCode::ShiftRight, true));
        let both = ModifierSnapshot {
            shift: ModifierPairState {
                active: true,
                left_pressed: true,
                right_pressed: true,
            },
            ..ModifierSnapshot::default()
        };
        assert!(!pad.sync_modifiers(&c, both));
        assert_eq!(pad.resolve(), (BTN_Z | BTN_L, 0, 0));

        let right_only = ModifierSnapshot {
            shift: ModifierPairState {
                active: true,
                left_pressed: false,
                right_pressed: true,
            },
            ..ModifierSnapshot::default()
        };
        assert!(pad.sync_modifiers(&c, right_only));
        assert_eq!(pad.resolve(), (BTN_L, 0, 0));

        assert!(pad.sync_modifiers(&c, ModifierSnapshot::default()));
        assert_eq!(pad.resolve(), (0, 0, 0));
    }

    #[test]
    fn modifier_sync_reconciles_all_families_and_modifier_bound_stick_without_touching_other_keys() {
        let mut c = InputConfig::default();
        c.bind_key(BindTarget::Button(N64Button::L), KeyCode::ControlLeft);
        c.bind_key(BindTarget::Button(N64Button::R), KeyCode::AltLeft);
        c.bind_key(BindTarget::Button(N64Button::Start), KeyCode::SuperLeft);
        c.bind_key(BindTarget::Stick(StickDir::Up), KeyCode::ShiftRight);
        let mut pad = PadState::new();

        pad.apply(&c, KeyCode::KeyX, true); // non-modifier A
        pad.apply(&c, KeyCode::ShiftLeft, true); // Z
        pad.apply(&c, KeyCode::ShiftRight, true); // Stick Up
        pad.apply(&c, KeyCode::ControlLeft, true); // L
        pad.apply(&c, KeyCode::AltLeft, true); // R
        pad.apply(&c, KeyCode::SuperLeft, true); // Start
        assert_eq!(
            pad.resolve(),
            (BTN_A | BTN_Z | BTN_L | BTN_R | BTN_START, 0, STICK_FULL)
        );

        // Drop Shift only: clears ShiftLeft (Z) and ShiftRight (Stick Up),
        // leaving Control/Alt/Super and non-modifier A intact.
        let without_shift = ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER;
        assert!(pad.sync_modifiers(&c, without_shift.into()));
        assert_eq!(pad.resolve(), (BTN_A | BTN_L | BTN_R | BTN_START, 0, 0));

        // Drop Control, Alt, Super: only non-modifier A remains.
        assert!(pad.sync_modifiers(&c, ModifiersState::empty().into()));
        assert_eq!(pad.resolve(), (BTN_A, 0, 0));
    }

    #[test]
    fn f3_per_game_profile_inherits_global_isolates_across_roms_and_resets_cleanly() {
        let rom_a = "a".repeat(64);
        let rom_b = "b".repeat(64);

        let mut cfg = InputConfig::default();
        cfg.set_active_game(Some(rom_a.clone()));
        assert!(!cfg.has_active_game_profile());

        // Enable a per-game profile for ROM A and override only A, deadzone, right-stick, and mouse.
        cfg.enable_active_game_profile();
        assert!(cfg.has_active_game_profile());
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::KeyC);
        cfg.bind_pad(N64Button::Start, gilrs::Button::East);
        cfg.set_right_stick(RightStickConfig {
            threshold: 0.65,
            hysteresis: 0.15,
            invert_x: true,
            invert_y: false,
        });
        cfg.set_mouse_routing(MouseRoutingConfig {
            target: MouseRoutingTarget::CButtons,
            sensitivity: 1.75,
            invert_x: false,
            invert_y: true,
            deadzone_px: 3.0,
        });
        cfg.game_profiles.get_mut(&rom_a).unwrap().deadzone = Some(0.28);

        // ROM A sees its overrides AND inherits unmodified global bindings (B -> KeyZ, Stick Up -> KeyW).
        assert_eq!(cfg.button_for_key(KeyCode::KeyC), Some(BTN_A));
        assert_eq!(cfg.button_for_key(KeyCode::KeyX), None);
        assert_eq!(cfg.button_for_key(KeyCode::KeyZ), Some(BTN_B));
        assert_eq!(cfg.stick_axis(KeyCode::KeyW), Some((0, STICK_FULL)));
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Start),
            Some(&gilrs::Button::East)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::A),
            Some(&gilrs::Button::South)
        );
        assert!((cfg.effective_deadzone() - 0.28).abs() < 1e-6);
        assert!(cfg.effective_right_stick().invert_x);
        assert_eq!(
            cfg.effective_mouse_routing().target,
            MouseRoutingTarget::CButtons
        );

        // Updating a global binding propagates automatically into ROM A's inherited keys.
        cfg.keyboard.insert(N64Button::B, KeyCode::KeyV);
        assert_eq!(cfg.button_for_key(KeyCode::KeyV), Some(BTN_B));

        // Round-trip through TOML: ROM A keeps overrides; ROM B stays completely isolated on global.
        let toml_text = toml::to_string_pretty(&cfg).expect("serialize with game_profiles");
        let mut reloaded: InputConfig = toml::from_str(&toml_text).expect("deserialize");
        reloaded.set_active_game(Some(rom_b.clone()));
        assert!(!reloaded.has_active_game_profile());
        assert_eq!(reloaded.button_for_key(KeyCode::KeyX), Some(BTN_A));
        assert_eq!(reloaded.button_for_key(KeyCode::KeyC), None);
        assert!((reloaded.effective_deadzone() - 0.15).abs() < 1e-6);
        assert!(!reloaded.effective_right_stick().invert_x);
        assert_eq!(
            reloaded.effective_mouse_routing().target,
            MouseRoutingTarget::Off
        );

        // Switch back to ROM A and reset to global: inherits global cleanly without touching other entries.
        reloaded.game_profiles.insert(
            rom_b.clone(),
            GameInputProfile {
                deadzone: Some(0.35),
                ..Default::default()
            },
        );
        reloaded.set_active_game(Some(rom_a.clone()));
        assert!(reloaded.has_active_game_profile());
        assert!(reloaded.reset_active_game_profile());
        assert!(!reloaded.has_active_game_profile());
        assert_eq!(reloaded.button_for_key(KeyCode::KeyX), Some(BTN_A));
        assert!((reloaded.effective_deadzone() - 0.15).abs() < 1e-6);
        assert_eq!(
            reloaded.effective_mouse_routing().target,
            MouseRoutingTarget::Off
        );
        // ROM B's profile remained untouched.
        reloaded.set_active_game(Some(rom_b));
        assert!((reloaded.effective_deadzone() - 0.35).abs() < 1e-6);
    }

    #[test]
    fn f3_mouse_capture_strictly_releases_on_focus_loss_drawer_overlay_and_escape() {
        let mut cap = MouseCaptureController::new();

        // Off target cannot capture.
        assert!(!cap.try_engage(MouseRoutingTarget::Off, true, false, false, true));
        assert!(!cap.is_captured());

        // Unfocused, drawer open, overlay open, or bypassed input (recording/replay/netplay) cannot capture.
        assert!(!cap.try_engage(MouseRoutingTarget::AnalogStick, false, false, false, true));
        assert!(!cap.try_engage(MouseRoutingTarget::AnalogStick, true, true, false, true));
        assert!(!cap.try_engage(MouseRoutingTarget::AnalogStick, true, false, true, true));
        assert!(!cap.try_engage(MouseRoutingTarget::AnalogStick, true, false, false, false));
        assert!(!cap.is_captured());

        // Opt-in engage succeeds when focused, UI closed, and live input allowed.
        assert!(cap.try_engage(MouseRoutingTarget::AnalogStick, true, false, false, true));
        assert!(cap.is_captured());

        // Entering bypassed input mode (e.g. play-recording) strictly releases capture.
        assert_eq!(
            cap.reconcile(MouseRoutingTarget::AnalogStick, true, false, false, false),
            Some(MouseReleaseReason::InputBypassed)
        );
        assert!(!cap.is_captured());

        // Focus loss strictly releases capture.
        assert!(cap.try_engage(MouseRoutingTarget::AnalogStick, true, false, false, true));
        assert!(cap.on_focus_changed(false));
        assert!(!cap.is_captured());
        assert_eq!(cap.last_release_reason(), Some(MouseReleaseReason::FocusLost));

        // Re-engage, then drawer open strictly releases capture.
        assert!(cap.try_engage(MouseRoutingTarget::CButtons, true, false, false, true));
        assert!(cap.on_drawer_visibility_changed(true));
        assert!(!cap.is_captured());
        assert_eq!(
            cap.last_release_reason(),
            Some(MouseReleaseReason::DrawerOpened)
        );

        // Re-engage, then overlay open strictly releases capture.
        assert!(cap.try_engage(MouseRoutingTarget::CButtons, true, false, false, true));
        assert!(cap.on_overlay_visibility_changed(true));
        assert!(!cap.is_captured());
        assert_eq!(
            cap.last_release_reason(),
            Some(MouseReleaseReason::OverlayOpened)
        );

        // Re-engage, then Escape strictly releases capture (consuming the first Escape only).
        assert!(cap.try_engage(MouseRoutingTarget::CButtons, true, false, false, true));
        assert!(cap.on_escape_pressed());
        assert!(!cap.is_captured());
        assert_eq!(
            cap.last_release_reason(),
            Some(MouseReleaseReason::EscapePressed)
        );
        assert!(!cap.on_escape_pressed());

        // Switching mouse routing off while captured releases immediately.
        assert!(cap.try_engage(MouseRoutingTarget::AnalogStick, true, false, false, true));
        assert_eq!(
            cap.reconcile(MouseRoutingTarget::Off, true, false, false, true),
            Some(MouseReleaseReason::RoutingDisabled)
        );
        assert!(!cap.is_captured());
    }

    #[test]
    fn f7_fast_forward_key_yields_when_rebound_and_persists_disabled_through_toml() {
        let mut cfg = InputConfig::default();
        assert_eq!(cfg.effective_fast_forward_key(), Some(KeyCode::Backquote));
        assert_ne!(cfg.effective_fast_forward_key(), Some(KeyCode::Space));
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::Backquote);
        assert_eq!(cfg.effective_fast_forward_key(), None);
        cfg.fast_forward_key = FastForwardKey::Key(KeyCode::Space);
        assert_eq!(cfg.effective_fast_forward_key(), Some(KeyCode::Space));
        cfg.fast_forward_key = FastForwardKey::Key(KeyCode::F8);
        assert_eq!(cfg.effective_fast_forward_key(), Some(KeyCode::F8));

        // Disabling fast-forward must survive TOML save -> reload as Disabled (not Backquote!).
        cfg.fast_forward_key = FastForwardKey::Disabled;
        let text = toml::to_string_pretty(&cfg).expect("serialize disabled ff key");
        assert!(
            text.contains("fast_forward_key = \"off\""),
            "expected explicit off sentinel in TOML:\n{text}"
        );
        let reloaded: InputConfig = toml::from_str(&text).expect("deserialize disabled ff key");
        assert_eq!(reloaded.fast_forward_key, FastForwardKey::Disabled);
        assert_eq!(reloaded.effective_fast_forward_key(), None);

        // Legacy TOML files without `fast_forward_key` default cleanly to Backquote.
        let legacy: InputConfig = toml::from_str("deadzone = 0.2\n").expect("deserialize legacy");
        assert_eq!(
            legacy.fast_forward_key,
            FastForwardKey::Key(KeyCode::Backquote)
        );
        assert_eq!(
            legacy.effective_fast_forward_key(),
            Some(KeyCode::Backquote)
        );
    }

    #[test]
    fn f3_restore_defaults_preserves_other_roms_per_game_profiles() {
        let rom_a = "a".repeat(64);
        let rom_b = "b".repeat(64);

        let mut cfg = InputConfig::default();
        cfg.deadzone = 0.35;
        cfg.bind_key(BindTarget::Button(N64Button::B), KeyCode::KeyV);

        // Create profiles for both ROM A and ROM B.
        cfg.set_active_game(Some(rom_a.clone()));
        cfg.enable_active_game_profile();
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::KeyC);
        cfg.set_deadzone(0.40);

        cfg.set_active_game(Some(rom_b.clone()));
        cfg.enable_active_game_profile();
        cfg.bind_key(BindTarget::Button(N64Button::Start), KeyCode::KeyP);
        cfg.set_deadzone(0.22);

        // Case 1: restore_defaults while ROM A's per-game profile is active resets ONLY ROM A,
        // preserving both global custom settings and ROM B's profile.
        cfg.set_active_game(Some(rom_a.clone()));
        cfg.restore_defaults();
        assert!(!cfg.has_active_game_profile());
        assert_eq!(cfg.button_for_key(KeyCode::KeyX), Some(BTN_A));
        assert_eq!(cfg.button_for_key(KeyCode::KeyV), Some(BTN_B));
        assert!((cfg.effective_deadzone() - 0.35).abs() < 1e-6);

        // ROM B is completely untouched.
        cfg.set_active_game(Some(rom_b.clone()));
        assert!(cfg.has_active_game_profile());
        assert_eq!(cfg.button_for_key(KeyCode::KeyP), Some(BTN_START));
        assert!((cfg.effective_deadzone() - 0.22).abs() < 1e-6);

        // Case 2: restore_defaults while NO per-game profile is active (ROM A now inherits global)
        // resets global defaults while STILL preserving ROM B's saved profile.
        cfg.set_active_game(Some(rom_a));
        cfg.restore_defaults();
        assert_eq!(cfg.button_for_key(KeyCode::KeyZ), Some(BTN_B));
        assert!((cfg.deadzone - 0.15).abs() < 1e-6);

        cfg.set_active_game(Some(rom_b));
        assert!(cfg.has_active_game_profile());
        assert_eq!(cfg.button_for_key(KeyCode::KeyP), Some(BTN_START));
        assert!((cfg.effective_deadzone() - 0.22).abs() < 1e-6);
    }

    #[test]
    fn shortcut_unbound_and_non_breaking_f12_screenshot_default() {
        let mut cfg = InputConfig::default();
        assert!(shortcut_unbound(&cfg, KeyCode::F12));
        assert!(!shortcut_unbound(&cfg, KeyCode::KeyX));
        assert!(!shortcut_unbound(&cfg, KeyCode::KeyW));
        for reserved in [KeyCode::F1, KeyCode::F2, KeyCode::F3, KeyCode::F11] {
            assert!(
                !shortcut_unbound(&cfg, reserved),
                "built-in shell key {reserved:?} must not report unbound"
            );
        }
        assert_eq!(default_screenshot_key_for(&cfg), Some(KeyCode::F12));
        assert_eq!(cfg.screenshot_key, Some(KeyCode::F12));
        assert_eq!(cfg.effective_screenshot_key(), Some(KeyCode::F12));

        // Binding F12 to an N64 button must never be stolen by the default F12 shortcut,
        // and unbinding F12 restores the screenshot shortcut automatically.
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::F12);
        assert!(!shortcut_unbound(&cfg, KeyCode::F12));
        assert_eq!(default_screenshot_key_for(&cfg), None);
        assert_eq!(cfg.screenshot_key, Some(KeyCode::F12));
        assert_eq!(cfg.effective_screenshot_key(), None);
        cfg.unbind_key(BindTarget::Button(N64Button::A));
        assert!(shortcut_unbound(&cfg, KeyCode::F12));
        assert_eq!(cfg.effective_screenshot_key(), Some(KeyCode::F12));

        // Default Quick Chat key (`/`) is unbound in default keyboard presets,
        // whereas `T` is bound to N64 D-Up and must never be treated as unbound.
        assert!(!shortcut_unbound(&InputConfig::default(), KeyCode::KeyT));
        assert_eq!(
            InputConfig::default().effective_quick_chat_key(),
            Some(KeyCode::Slash)
        );
        assert_eq!(
            InputConfig::default().quick_chat_key_label().as_deref(),
            Some("/")
        );
        let mut bound_chat = InputConfig::default();
        bound_chat.bind_key(BindTarget::Button(N64Button::DUp), KeyCode::Slash);
        assert_eq!(bound_chat.effective_quick_chat_key(), None);
        assert_eq!(bound_chat.quick_chat_key_label(), None);

        // Built-in shell keys cannot be hijacked via screenshot_key either.
        cfg.screenshot_key = Some(KeyCode::F1);
        assert_eq!(cfg.effective_screenshot_key(), None);

        // Rebinding screenshot_key to an unbound key works; disabling persists as "off".
        cfg.screenshot_key = Some(KeyCode::F10);
        assert_eq!(cfg.effective_screenshot_key(), Some(KeyCode::F10));
        cfg.screenshot_key = None;
        let text = toml::to_string_pretty(&cfg).expect("serialize disabled screenshot key");
        assert!(
            text.contains("screenshot_key = \"off\""),
            "expected explicit off sentinel in TOML:\n{text}"
        );
        let reloaded: InputConfig =
            toml::from_str(&text).expect("deserialize disabled screenshot key");
        assert_eq!(reloaded.screenshot_key, None);
        assert_eq!(reloaded.effective_screenshot_key(), None);
    }

    #[test]
    fn legacy_input_toml_without_screenshot_key_preserves_f12_across_unbind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.toml");

        // Case 1: legacy file without screenshot_key and F12 unbound -> defaults to F12.
        std::fs::write(&path, "deadzone = 0.2\n").unwrap();
        let loaded_free = InputConfig::load_in(Some(dir.path()));
        assert_eq!(loaded_free.screenshot_key, Some(KeyCode::F12));
        assert_eq!(loaded_free.effective_screenshot_key(), Some(KeyCode::F12));

        // Case 2: legacy file where user already bound F12 to N64 A -> suppressed dynamically
        // at runtime without overwriting screenshot_key, so unbinding F12 restores it.
        std::fs::write(&path, "[keyboard]\nA = \"F12\"\n").unwrap();
        let mut loaded_bound = InputConfig::load_in(Some(dir.path()));
        assert!(!shortcut_unbound(&loaded_bound, KeyCode::F12));
        assert_eq!(loaded_bound.screenshot_key, Some(KeyCode::F12));
        assert_eq!(loaded_bound.effective_screenshot_key(), None);
        loaded_bound.unbind_key(BindTarget::Button(N64Button::A));
        assert!(shortcut_unbound(&loaded_bound, KeyCode::F12));
        assert_eq!(loaded_bound.effective_screenshot_key(), Some(KeyCode::F12));
    }

    #[test]
    fn remap_swap_exchanges_conflicting_bindings_in_global_and_per_game_profiles() {
        let mut cfg = InputConfig::default();
        // Default keyboard: A=KeyX, B=KeyZ. Swapping A -> KeyZ puts KeyX on B.
        assert_eq!(cfg.remap_key_swap(N64Button::A, KeyCode::KeyZ), Some(N64Button::B));
        assert_eq!(cfg.button_for_key(KeyCode::KeyZ), Some(BTN_A));
        assert_eq!(cfg.button_for_key(KeyCode::KeyX), Some(BTN_B));

        // Default gamepad: A=South, B=West. Swapping A -> West puts South on B.
        assert_eq!(
            cfg.remap_pad_swap(N64Button::A, gilrs::Button::West),
            Some(N64Button::B)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::A),
            Some(&gilrs::Button::West)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::B),
            Some(&gilrs::Button::South)
        );

        // Per-game profile swap leaves global map untouched.
        let rom_sha = "c".repeat(64);
        cfg.set_active_game(Some(rom_sha));
        cfg.enable_active_game_profile();
        assert_eq!(
            cfg.remap_pad_swap(N64Button::A, gilrs::Button::South),
            Some(N64Button::B)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::A),
            Some(&gilrs::Button::South)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::B),
            Some(&gilrs::Button::West)
        );
        // Global map still holds the global swap.
        assert_eq!(cfg.gamepad.get(&N64Button::A), Some(&gilrs::Button::West));
    }

    #[test]
    fn rumble_and_preset_settings_persist_per_game_and_sanitize_nan() {
        let dir = tempfile::tempdir().unwrap();
        let rom_sha = "d".repeat(64);
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.set_rumble_enabled(false);
        cfg.set_rumble_intensity(0.65);
        cfg.set_deadzone_percent(18);
        cfg.set_controller_preset(fn64_ui::couch::ControllerPreset::ClassicSixButton);
        cfg.save();

        let mut loaded = InputConfig::load_in(Some(dir.path()));
        assert!(!loaded.effective_rumble_enabled());
        assert!((loaded.effective_rumble_intensity() - 0.65).abs() < 1e-6);
        assert_eq!(loaded.effective_deadzone_percent(), 18);
        assert_eq!(
            loaded.effective_controller_preset(),
            fn64_ui::couch::ControllerPreset::ClassicSixButton
        );

        // Per-game override persists cleanly for ROM hash without mutating global.
        loaded.set_active_game(Some(rom_sha.clone()));
        loaded.enable_active_game_profile();
        loaded.set_rumble_enabled(true);
        loaded.set_rumble_intensity(f32::NAN);
        assert!((loaded.effective_rumble_intensity() - 1.0).abs() < 1e-6);
        loaded.set_rumble_intensity(0.4);
        assert!(loaded.save_game_profile_for_rom(&rom_sha));

        let mut reloaded = InputConfig::load_in(Some(dir.path()));
        assert!(!reloaded.effective_rumble_enabled());
        assert!(reloaded.load_game_profile_for_rom(&rom_sha).is_some());
        assert!(reloaded.effective_rumble_enabled());
        assert!((reloaded.effective_rumble_intensity() - 0.4).abs() < 1e-6);
        // Rebindable screenshot_key remains untouched.
        assert_eq!(reloaded.effective_screenshot_key(), Some(KeyCode::F12));
    }

    #[test]
    fn ptt_key_and_gamepad_button_roundtrip_and_respect_n64_conflicts() {
        let mut cfg = InputConfig::default();
        assert_eq!(cfg.ptt_key, Some(KeyCode::KeyV));
        assert_eq!(cfg.effective_ptt_key(), Some(KeyCode::KeyV));
        assert_eq!(cfg.ptt_gamepad_button, None);

        // Binding KeyV to an N64 button suppresses the default PTT shortcut cleanly.
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::KeyV);
        assert_eq!(cfg.effective_ptt_key(), None);
        cfg.unbind_key(BindTarget::Button(N64Button::A));
        assert_eq!(cfg.effective_ptt_key(), Some(KeyCode::KeyV));

        // Explicit rebind + gamepad PTT button round-trips through TOML, and "off" disables it.
        cfg.ptt_key = Some(KeyCode::KeyB);
        cfg.ptt_gamepad_button = Some(gilrs::Button::RightThumb);
        let text = toml::to_string_pretty(&cfg).expect("serialize ptt bindings");
        let reloaded: InputConfig = toml::from_str(&text).expect("deserialize ptt bindings");
        assert_eq!(reloaded.effective_ptt_key(), Some(KeyCode::KeyB));
        assert_eq!(
            reloaded.ptt_gamepad_button,
            Some(gilrs::Button::RightThumb)
        );

        cfg.ptt_key = None;
        cfg.ptt_gamepad_button = None;
        let disabled_text = toml::to_string_pretty(&cfg).expect("serialize disabled ptt");
        assert!(disabled_text.contains("ptt_key = \"off\""), "{disabled_text}");
        let disabled: InputConfig = toml::from_str(&disabled_text).expect("deserialize disabled ptt");
        assert_eq!(disabled.effective_ptt_key(), None);
        assert_eq!(disabled.ptt_gamepad_button, None);
    }

    #[test]
    fn port_2_to_4_gamepad_remapping_isolates_overrides_from_port_1() {
        let mut cfg = InputConfig::default();
        cfg.persist = false;
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::A),
            Some(&gilrs::Button::South)
        );

        // Remapping port 2 (index 1) must not alter port 1 or port 3.
        assert_eq!(
            cfg.remap_pad_swap_for_port(1, N64Button::A, gilrs::Button::West),
            Some(N64Button::B)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(1).get(&N64Button::A),
            Some(&gilrs::Button::West)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(1).get(&N64Button::B),
            Some(&gilrs::Button::South)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::A),
            Some(&gilrs::Button::South)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(2).get(&N64Button::A),
            Some(&gilrs::Button::South)
        );
    }
}
