//! Host-neutral data model for the Modern Controls UX (profiles, physical
//! buttons, built-in & custom presets, conflict detection, and inspector
//! snapshot/action boundary).

use serde::{Deserialize, Serialize};

use crate::couch::model::{ControllerFamily, ControllerPreset, P1AccessoryChoice};
use crate::model::{BindTarget, Capture, N64Button, StickCalibration};

/// Auto-detected (or manually overridden) physical controller profile driving
/// physical button glyphs, sensible defaults, and the left-side visual bridge
/// silhouette.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum ControllerProfile {
    Xbox,
    #[serde(rename = "playstation", alias = "play-station")]
    PlayStation,
    SwitchPro,
    NsoN64,
    SixButton,
    #[default]
    GenericGamepad,
    Keyboard,
}

impl ControllerProfile {
    pub const ALL: [Self; 7] = [
        Self::Xbox,
        Self::PlayStation,
        Self::SwitchPro,
        Self::NsoN64,
        Self::SixButton,
        Self::GenericGamepad,
        Self::Keyboard,
    ];

    pub const GAMEPAD_PROFILES: [Self; 6] = [
        Self::Xbox,
        Self::PlayStation,
        Self::SwitchPro,
        Self::NsoN64,
        Self::SixButton,
        Self::GenericGamepad,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Xbox => "xbox",
            Self::PlayStation => "playstation",
            Self::SwitchPro => "switch-pro",
            Self::NsoN64 => "nso-n64",
            Self::SixButton => "six-button",
            Self::GenericGamepad => "generic-gamepad",
            Self::Keyboard => "keyboard",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "xbox" | "xinput" => Some(Self::Xbox),
            "playstation" | "ps" | "dualsense" | "ds4" => Some(Self::PlayStation),
            "switch-pro" | "switch_pro" | "switch" => Some(Self::SwitchPro),
            "nso-n64" | "nso_n64" | "n64" => Some(Self::NsoN64),
            "six-button" | "six_button" | "6-button" | "m30" => Some(Self::SixButton),
            "generic-gamepad" | "generic_gamepad" | "generic" => Some(Self::GenericGamepad),
            "keyboard" => Some(Self::Keyboard),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Xbox => "Xbox Wireless",
            Self::PlayStation => "DualSense",
            Self::SwitchPro => "Switch Pro",
            Self::NsoN64 => "NSO N64",
            Self::SixButton => "6-Button Pad",
            Self::GenericGamepad => "Generic Gamepad",
            Self::Keyboard => "Keyboard",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Xbox => "Xbox",
            Self::PlayStation => "DualSense",
            Self::SwitchPro => "Switch Pro",
            Self::NsoN64 => "NSO N64",
            Self::SixButton => "6-Btn",
            Self::GenericGamepad => "Gamepad",
            Self::Keyboard => "Keyboard",
        }
    }

    pub const fn is_gamepad(self) -> bool {
        !matches!(self, Self::Keyboard)
    }

    /// Recommended built-in layout preset for this physical controller profile.
    pub const fn default_preset(self) -> BuiltInPreset {
        match self {
            Self::NsoN64 => BuiltInPreset::NsoN64,
            Self::SixButton => BuiltInPreset::ClassicWrestling,
            Self::Xbox
            | Self::PlayStation
            | Self::SwitchPro
            | Self::GenericGamepad
            | Self::Keyboard => BuiltInPreset::Modern,
        }
    }

    pub const fn to_controller_family(self) -> ControllerFamily {
        match self {
            Self::Xbox => ControllerFamily::StandardAbxy,
            Self::PlayStation => ControllerFamily::ShapeButtons,
            Self::SwitchPro => ControllerFamily::InvertedAbxy,
            Self::NsoN64 | Self::SixButton => ControllerFamily::ClassicSixButton,
            Self::GenericGamepad => ControllerFamily::Generic,
            Self::Keyboard => ControllerFamily::Unknown,
        }
    }

    pub const fn from_controller_family(family: ControllerFamily) -> Self {
        match family {
            ControllerFamily::StandardAbxy => Self::Xbox,
            ControllerFamily::ShapeButtons => Self::PlayStation,
            ControllerFamily::InvertedAbxy => Self::SwitchPro,
            ControllerFamily::ClassicSixButton => Self::NsoN64,
            ControllerFamily::Generic => Self::GenericGamepad,
            ControllerFamily::Unknown => Self::Keyboard,
        }
    }

    /// Clean physical button glyph text for `button` on this profile (never raw
    /// `gilrs` names like `"South"` or `"LeftTrigger2"` on named profiles).
    pub const fn glyph_label(self, button: PhysicalButton) -> &'static str {
        match (self, button) {
            // Right-stick C-directions are shared across dual-stick profiles.
            (_, PhysicalButton::RightStickUp) => "RS Up",
            (_, PhysicalButton::RightStickDown) => "RS Dn",
            (_, PhysicalButton::RightStickLeft) => "RS Lt",
            (_, PhysicalButton::RightStickRight) => "RS Rt",
            (_, PhysicalButton::DPadUp) => "D-Up",
            (_, PhysicalButton::DPadDown) => "D-Dn",
            (_, PhysicalButton::DPadLeft) => "D-Lt",
            (_, PhysicalButton::DPadRight) => "D-Rt",

            // Xbox Series / One / XInput
            (Self::Xbox, PhysicalButton::South) => "A",
            (Self::Xbox, PhysicalButton::East) => "B",
            (Self::Xbox, PhysicalButton::West) => "X",
            (Self::Xbox, PhysicalButton::North) => "Y",
            (Self::Xbox, PhysicalButton::C) => "C",
            (Self::Xbox, PhysicalButton::Z) => "Z",
            (Self::Xbox, PhysicalButton::LeftBumper) => "LB",
            (Self::Xbox, PhysicalButton::RightBumper) => "RB",
            (Self::Xbox, PhysicalButton::LeftTrigger) => "LT",
            (Self::Xbox, PhysicalButton::RightTrigger) => "RT",
            (Self::Xbox, PhysicalButton::Start) => "Menu",
            (Self::Xbox, PhysicalButton::Select) => "View",
            (Self::Xbox, PhysicalButton::Home) => "Xbox",
            (Self::Xbox, PhysicalButton::LeftThumb) => "LS",
            (Self::Xbox, PhysicalButton::RightThumb) => "RS",

            // PlayStation DualSense / DS4
            (Self::PlayStation, PhysicalButton::South) => "Cross",
            (Self::PlayStation, PhysicalButton::East) => "Circle",
            (Self::PlayStation, PhysicalButton::West) => "Square",
            (Self::PlayStation, PhysicalButton::North) => "Triangle",
            (Self::PlayStation, PhysicalButton::C) => "C",
            (Self::PlayStation, PhysicalButton::Z) => "Z",
            (Self::PlayStation, PhysicalButton::LeftBumper) => "L1",
            (Self::PlayStation, PhysicalButton::RightBumper) => "R1",
            (Self::PlayStation, PhysicalButton::LeftTrigger) => "L2",
            (Self::PlayStation, PhysicalButton::RightTrigger) => "R2",
            (Self::PlayStation, PhysicalButton::Start) => "Options",
            (Self::PlayStation, PhysicalButton::Select) => "Share",
            (Self::PlayStation, PhysicalButton::Home) => "PS",
            (Self::PlayStation, PhysicalButton::LeftThumb) => "L3",
            (Self::PlayStation, PhysicalButton::RightThumb) => "R3",

            // Nintendo Switch Pro (East=A, South=B, North=X, West=Y)
            (Self::SwitchPro, PhysicalButton::South) => "B",
            (Self::SwitchPro, PhysicalButton::East) => "A",
            (Self::SwitchPro, PhysicalButton::West) => "Y",
            (Self::SwitchPro, PhysicalButton::North) => "X",
            (Self::SwitchPro, PhysicalButton::C) => "C",
            (Self::SwitchPro, PhysicalButton::Z) => "Z",
            (Self::SwitchPro, PhysicalButton::LeftBumper) => "L",
            (Self::SwitchPro, PhysicalButton::RightBumper) => "R",
            (Self::SwitchPro, PhysicalButton::LeftTrigger) => "ZL",
            (Self::SwitchPro, PhysicalButton::RightTrigger) => "ZR",
            (Self::SwitchPro, PhysicalButton::Start) => "+",
            (Self::SwitchPro, PhysicalButton::Select) => "-",
            (Self::SwitchPro, PhysicalButton::Home) => "Home",
            (Self::SwitchPro, PhysicalButton::LeftThumb) => "LS",
            (Self::SwitchPro, PhysicalButton::RightThumb) => "RS",

            // NSO N64 / Brawler64 / 8BitDo 64 / USB N64
            (Self::NsoN64, PhysicalButton::South) => "A",
            (Self::NsoN64, PhysicalButton::West) => "B",
            (Self::NsoN64, PhysicalButton::East) => "C-Dn",
            (Self::NsoN64, PhysicalButton::North) => "C-Up",
            (Self::NsoN64, PhysicalButton::C) => "C-Dn",
            (Self::NsoN64, PhysicalButton::Z) => "Z",
            (Self::NsoN64, PhysicalButton::LeftBumper) => "L",
            (Self::NsoN64, PhysicalButton::RightBumper) => "R",
            (Self::NsoN64, PhysicalButton::LeftTrigger) => "Z",
            (Self::NsoN64, PhysicalButton::RightTrigger) => "ZR",
            (Self::NsoN64, PhysicalButton::Start) => "Start",
            (Self::NsoN64, PhysicalButton::Select) => "Capture",
            (Self::NsoN64, PhysicalButton::Home) => "Home",
            (Self::NsoN64, PhysicalButton::LeftThumb) => "C-Lt",
            (Self::NsoN64, PhysicalButton::RightThumb) => "C-Rt",

            // 6-button pads (e.g., 8BitDo M30)
            (Self::SixButton, PhysicalButton::South) => "A",
            (Self::SixButton, PhysicalButton::East) => "B",
            (Self::SixButton, PhysicalButton::C) => "C",
            (Self::SixButton, PhysicalButton::West) => "X",
            (Self::SixButton, PhysicalButton::North) => "Y",
            (Self::SixButton, PhysicalButton::Z) => "Z",
            (Self::SixButton, PhysicalButton::LeftBumper) => "L",
            (Self::SixButton, PhysicalButton::RightBumper) => "R",
            (Self::SixButton, PhysicalButton::LeftTrigger) => "L2",
            (Self::SixButton, PhysicalButton::RightTrigger) => "R2",
            (Self::SixButton, PhysicalButton::Start) => "Start",
            (Self::SixButton, PhysicalButton::Select) => "Mode",
            (Self::SixButton, PhysicalButton::Home) => "Home",
            (Self::SixButton, PhysicalButton::LeftThumb) => "C",
            (Self::SixButton, PhysicalButton::RightThumb) => "Z",

            // Generic / Keyboard fallback
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::South) => "B1",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::East) => "B2",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::West) => "B3",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::North) => "B4",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::C) => "C",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::Z) => "Z",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::LeftBumper) => "L1",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::RightBumper) => "R1",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::LeftTrigger) => "L2",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::RightTrigger) => "R2",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::Start) => "Start",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::Select) => "Select",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::Home) => "Home",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::LeftThumb) => "L3",
            (Self::GenericGamepad | Self::Keyboard, PhysicalButton::RightThumb) => "R3",
        }
    }

    /// Bottom-bar hint glyph labels `(confirm, clear, rumble, switch_port, back)`.
    pub const fn action_legend_caps(self) -> (&'static str, &'static str, &'static str, &'static str, &'static str) {
        match self {
            Self::Xbox => ("A", "X", "Y", "LB/RB", "B"),
            Self::PlayStation => ("Cross", "Square", "Triangle", "L1/R1", "Circle"),
            Self::SwitchPro => ("A", "Y", "X", "L/R", "B"),
            Self::NsoN64 => ("A", "C-Lt", "C-Up", "L/R", "B"),
            Self::SixButton => ("A", "X", "Y", "L/R", "B"),
            Self::GenericGamepad => ("B1", "B3", "B4", "L1/R1", "B2"),
            Self::Keyboard => ("Enter", "Del", "T", "1-4", "Esc"),
        }
    }
}

/// Host-neutral representation of a physical gamepad control (button or
/// right-stick direction), decoupling `fn64-ui` from `gilrs` while giving the
/// glyph painter, conflict detector, and Comp C visual bridge exact identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PhysicalButton {
    South,
    East,
    West,
    North,
    C,
    Z,
    LeftBumper,
    RightBumper,
    LeftTrigger,
    RightTrigger,
    Start,
    Select,
    Home,
    LeftThumb,
    RightThumb,
    DPadUp,
    DPadDown,
    DPadLeft,
    DPadRight,
    RightStickUp,
    RightStickDown,
    RightStickLeft,
    RightStickRight,
}

impl PhysicalButton {
    pub const fn bit(self) -> u32 {
        1u32 << (self as u32)
    }

    pub const fn is_right_stick(self) -> bool {
        matches!(
            self,
            Self::RightStickUp | Self::RightStickDown | Self::RightStickLeft | Self::RightStickRight
        )
    }

    pub const fn is_dpad(self) -> bool {
        matches!(
            self,
            Self::DPadUp | Self::DPadDown | Self::DPadLeft | Self::DPadRight
        )
    }
}

/// Built-in curated N64 genre layout presets.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum BuiltInPreset {
    /// Right stick drives all four yellow C-buttons; standard A/B/Z/L/R.
    #[default]
    Modern,
    /// Dedicated face + shoulder C-buttons for grappling/fighting & 6-button pads.
    ClassicWrestling,
    /// Move on Left Stick, Aim & C-buttons on Right Stick, Z fire on RT/LT.
    DualStickShooter,
    /// Authentic 1:1 layout for NSO N64, Brawler64, 8BitDo 64, and USB N64 pads.
    NsoN64,
}

impl BuiltInPreset {
    pub const ALL: [Self; 4] = [
        Self::Modern,
        Self::ClassicWrestling,
        Self::DualStickShooter,
        Self::NsoN64,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Modern => "modern",
            Self::ClassicWrestling => "classic-wrestling",
            Self::DualStickShooter => "dual-stick-shooter",
            Self::NsoN64 => "nso-n64",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "modern" | "modern-dual-stick" => Some(Self::Modern),
            "classic-wrestling" | "classic" | "wrestling" | "classic-six-button" => {
                Some(Self::ClassicWrestling)
            }
            "dual-stick-shooter" | "shooter" | "fps" => Some(Self::DualStickShooter),
            "nso-n64" | "nso" | "n64" => Some(Self::NsoN64),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Modern => "Modern",
            Self::ClassicWrestling => "Classic / Wrestling",
            Self::DualStickShooter => "Dual-Stick Shooter",
            Self::NsoN64 => "NSO N64",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Modern => "Right Stick = C",
            Self::ClassicWrestling => "Face + Shoulder C",
            Self::DualStickShooter => "Move L · Aim & C on R",
            Self::NsoN64 => "1:1 N64 native layout",
        }
    }

    pub const fn to_legacy_preset(self) -> ControllerPreset {
        match self {
            Self::Modern | Self::DualStickShooter => ControllerPreset::ModernDualStick,
            Self::ClassicWrestling | Self::NsoN64 => ControllerPreset::ClassicSixButton,
        }
    }

    pub const fn from_legacy_preset(preset: ControllerPreset) -> Self {
        match preset {
            ControllerPreset::ClassicSixButton => Self::ClassicWrestling,
            ControllerPreset::ModernDualStick | ControllerPreset::Keyboard => Self::Modern,
        }
    }
}

/// Active editing scope in the Controls Inspector (`All Games (Default)` vs `This Game`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ControlScope {
    #[default]
    Global,
    PerGame,
}

/// Whether the binding rows prioritize Gamepad (`Pad`) or Keyboard (`Keys`) rebinding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InputEditMode {
    #[default]
    Pad,
    Keys,
}

/// Summary of one user-saved custom preset persisted in `fn64.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomPresetSummary<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub bind_count: usize,
    pub subtitle: &'a str,
}

/// Live status of one N64 controller port (`P1..=P4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortControlsStatus<'a> {
    pub port: u8,
    pub connected: bool,
    pub device_name: Option<&'a str>,
    pub detected_profile: ControllerProfile,
    pub effective_profile: ControllerProfile,
    pub profile_is_auto: bool,
    pub rumble_ready: bool,
    pub guest_motor_active: bool,
    pub test_rumble_active: bool,
}

impl Default for PortControlsStatus<'_> {
    fn default() -> Self {
        Self {
            port: 1,
            connected: false,
            device_name: None,
            detected_profile: ControllerProfile::Keyboard,
            effective_profile: ControllerProfile::Keyboard,
            profile_is_auto: true,
            rumble_ready: false,
            guest_motor_active: false,
            test_rumble_active: false,
        }
    }
}

/// One N64 button row's display and physical-mapping data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingRowData<'a> {
    pub button: N64Button,
    pub key_label: Option<&'a str>,
    pub pad_button: Option<PhysicalButton>,
    /// Optional fallback text when `pad_button` is `None` (e.g. `"RS Up"`).
    pub pad_fallback_label: Option<&'a str>,
}

impl<'a> BindingRowData<'a> {
    pub const fn empty(button: N64Button) -> Self {
        Self {
            button,
            key_label: None,
            pad_button: None,
            pad_fallback_label: None,
        }
    }

    /// Friendly human title shown on the binding card.
    pub const fn display_name(button: N64Button) -> &'static str {
        match button {
            N64Button::A => "A Button",
            N64Button::B => "B Button",
            N64Button::Start => "Start",
            N64Button::Z => "Z Trigger",
            N64Button::L => "L Shoulder",
            N64Button::R => "R Shoulder",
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

    /// Short contextual role hint shown underneath the button title.
    pub const fn role_hint(button: N64Button) -> &'static str {
        match button {
            N64Button::A => "Jump / Confirm",
            N64Button::B => "Action / Attack",
            N64Button::Start => "Pause",
            N64Button::Z => "Crouch / Fire",
            N64Button::L => "Left Bumper",
            N64Button::R => "Camera / Target",
            N64Button::CUp => "Camera Up",
            N64Button::CDown => "Camera Zoom",
            N64Button::CLeft => "Camera Left",
            N64Button::CRight => "Camera Right",
            N64Button::DUp => "D-Pad Up",
            N64Button::DDown => "D-Pad Down",
            N64Button::DLeft => "D-Pad Left",
            N64Button::DRight => "D-Pad Right",
        }
    }
}

/// Deterministic conflict table for all 14 N64 buttons.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictMap {
    /// For each `N64Button::index()`, the first conflicting `N64Button` sharing
    /// the same physical input (if any).
    conflicts: [Option<N64Button>; 14],
}

impl ConflictMap {
    /// Compute gamepad or keyboard binding conflicts across all 14 N64 buttons.
    pub fn compute(bindings: &[BindingRowData<'_>; 14], mode: InputEditMode) -> Self {
        let mut conflicts = [None; 14];
        match mode {
            InputEditMode::Pad => {
                for i in 0..14 {
                    let Some(phys) = bindings[i].pad_button else {
                        continue;
                    };
                    for j in 0..14 {
                        if i != j && bindings[j].pad_button == Some(phys) {
                            conflicts[i] = Some(bindings[j].button);
                            break;
                        }
                    }
                }
            }
            InputEditMode::Keys => {
                for i in 0..14 {
                    let Some(k) = bindings[i].key_label.filter(|s| !s.is_empty() && *s != "--")
                    else {
                        continue;
                    };
                    for j in 0..14 {
                        if i != j
                            && bindings[j]
                                .key_label
                                .is_some_and(|other| other.eq_ignore_ascii_case(k))
                        {
                            conflicts[i] = Some(bindings[j].button);
                            break;
                        }
                    }
                }
            }
        }
        Self { conflicts }
    }

    pub const fn conflict_for(&self, button: N64Button) -> Option<N64Button> {
        self.conflicts[button.index()]
    }

    pub fn count(&self) -> usize {
        self.conflicts.iter().filter(|c| c.is_some()).count()
    }

    pub fn has_any(&self) -> bool {
        self.conflicts.iter().any(Option::is_some)
    }
}

/// Complete read-only snapshot rendered by the Comp B + Comp C Controls Inspector.
#[derive(Debug, Clone)]
pub struct ControlsInspectorSnapshot<'a> {
    /// 1-based selected port (`1..=4`).
    pub selected_port: u8,
    pub ports: [PortControlsStatus<'a>; 4],
    pub scope: ControlScope,
    /// Display label for the running/selected game when `can_use_per_game` is true.
    pub game_title: Option<&'a str>,
    pub can_use_per_game: bool,
    pub has_game_override: bool,
    /// Active preset id (`"modern"`, `"classic-wrestling"`, `"dual-stick-shooter"`,
    /// `"nso-n64"`, or a custom preset id).
    pub active_preset_id: &'a str,
    pub custom_presets: &'a [CustomPresetSummary<'a>],
    pub bindings: [BindingRowData<'a>; 14],
    pub stick_key_labels: [Option<&'a str>; 4],
    /// Raw left-stick coordinates in `-1.0..=1.0`.
    pub raw_stick: (f32, f32),
    /// Calibrated N64 stick output in `-80..=80`.
    pub n64_stick: (i8, i8),
    /// Raw right-stick coordinates in `-1.0..=1.0` for live bridge highlight.
    pub raw_right_stick: (f32, f32),
    /// Active N64 `OSContPad.button` bitmask pressed live.
    pub live_n64_buttons: u16,
    /// Active [`PhysicalButton::bit`] bitmask pressed live on the selected pad.
    pub live_physical_buttons: u32,
    pub deadzone: f32,
    pub octagonal_gate: bool,
    pub calibration: StickCalibration,
    pub pak_choice: P1AccessoryChoice,
    pub pak_active: P1AccessoryChoice,
    pub pak_restart_required: bool,
    pub pak_locked_reason: Option<&'a str>,
    pub rumble_enabled: bool,
    pub right_stick_threshold_percent: u8,
    pub status_notice: Option<&'a str>,
}

impl Default for ControlsInspectorSnapshot<'_> {
    fn default() -> Self {
        Self {
            selected_port: 1,
            ports: [
                PortControlsStatus {
                    port: 1,
                    ..Default::default()
                },
                PortControlsStatus {
                    port: 2,
                    ..Default::default()
                },
                PortControlsStatus {
                    port: 3,
                    ..Default::default()
                },
                PortControlsStatus {
                    port: 4,
                    ..Default::default()
                },
            ],
            scope: ControlScope::Global,
            game_title: None,
            can_use_per_game: false,
            has_game_override: false,
            active_preset_id: BuiltInPreset::Modern.id(),
            custom_presets: &[],
            bindings: std::array::from_fn(|i| BindingRowData::empty(N64Button::ALL[i])),
            stick_key_labels: [None; 4],
            raw_stick: (0.0, 0.0),
            n64_stick: (0, 0),
            raw_right_stick: (0.0, 0.0),
            live_n64_buttons: 0,
            live_physical_buttons: 0,
            deadzone: 0.15,
            octagonal_gate: true,
            calibration: StickCalibration::Hidden,
            pak_choice: P1AccessoryChoice::RumblePak,
            pak_active: P1AccessoryChoice::RumblePak,
            pak_restart_required: false,
            pak_locked_reason: None,
            rumble_enabled: true,
            right_stick_threshold_percent: 50,
            status_notice: None,
        }
    }
}

impl<'a> ControlsInspectorSnapshot<'a> {
    pub fn active_port_index(&self) -> usize {
        usize::from(self.selected_port.clamp(1, 4) - 1)
    }

    pub fn active_port(&self) -> &PortControlsStatus<'a> {
        &self.ports[self.active_port_index()]
    }

    pub fn active_preset_label(&self) -> &str {
        if let Some(builtin) = BuiltInPreset::from_id(self.active_preset_id) {
            return builtin.label();
        }
        if let Some(custom) = self
            .custom_presets
            .iter()
            .find(|p| p.id == self.active_preset_id)
        {
            return custom.name;
        }
        BuiltInPreset::Modern.label()
    }

    pub fn active_custom_preset(&self) -> Option<&CustomPresetSummary<'a>> {
        self.custom_presets
            .iter()
            .find(|p| p.id == self.active_preset_id)
    }
}

/// Active inline preset modal editor inside the Controls Inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetEditorMode {
    SaveNew,
    Rename { id: String },
    Duplicate { source_id: String },
}

/// Transient UI-only presentation state for the Controls Inspector (never
/// persisted directly; lives inside `Overlay` and `HomeState`).
#[derive(Debug, Clone)]
pub struct ControlsInspectorState {
    pub edit_mode: InputEditMode,
    /// True after the user manually toggled Pad/Keys; avoids snapping back on hotplug.
    pub edit_mode_pinned: bool,
    pub bridge_expanded: bool,
    pub stick_dpad_expanded: bool,
    /// Most recently hovered or focused N64 button for the Comp C visual bridge.
    pub inspected_button: Option<N64Button>,
    /// True when the Analog Stick summary card is hovered/focused.
    pub inspecting_stick: bool,
    /// Inline preset name editor state (`+ Save Preset` / `Rename` / `Duplicate`).
    pub preset_editor: Option<PresetEditorMode>,
    pub preset_name_buf: String,
    pub focus_preset_name_next: bool,
    pub confirm_delete_preset_id: Option<String>,
    pub confirm_reset_armed: bool,
}

impl Default for ControlsInspectorState {
    fn default() -> Self {
        Self {
            edit_mode: InputEditMode::Pad,
            edit_mode_pinned: false,
            bridge_expanded: true,
            stick_dpad_expanded: false,
            inspected_button: None,
            inspecting_stick: false,
            preset_editor: None,
            preset_name_buf: String::new(),
            focus_preset_name_next: false,
            confirm_delete_preset_id: None,
            confirm_reset_armed: false,
        }
    }
}

impl ControlsInspectorState {
    pub fn sync_default_edit_mode(&mut self, pad_connected: bool) {
        if !self.edit_mode_pinned {
            self.edit_mode = if pad_connected {
                InputEditMode::Pad
            } else {
                InputEditMode::Keys
            };
        }
    }
}

/// Typed actions emitted by the Controls Inspector panel, translated into
/// [`crate::UiCommand`] in `Overlay` or [`crate::couch::CouchCommand`] in `CouchUi`.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlsAction {
    SelectPort(u8),
    SetScope(ControlScope),
    SetProfileOverride {
        port: u8,
        profile: Option<ControllerProfile>,
    },
    SelectPreset(String),
    SaveCustomPreset {
        name: String,
    },
    DuplicatePreset {
        source_id: String,
        new_name: String,
    },
    RenameCustomPreset {
        id: String,
        new_name: String,
    },
    DeleteCustomPreset {
        id: String,
    },
    ResetToDefault,
    ArmCapture(Capture),
    ClearKeyBind(BindTarget),
    ClearPadBind(N64Button),
    CancelCapture,
    SetDeadzone {
        deadzone: f32,
        commit: bool,
    },
    CalibrateStick,
    SaveStickCalibration,
    CancelStickCalibration,
    ResetStickCalibration,
    SetPak(P1AccessoryChoice),
    RestartForPak,
    SetRumbleEnabled(bool),
    TestRumble {
        port: u8,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_emit_physical_glyphs_instead_of_raw_gilrs_names() {
        assert_eq!(ControllerProfile::Xbox.glyph_label(PhysicalButton::South), "A");
        assert_eq!(ControllerProfile::Xbox.glyph_label(PhysicalButton::West), "X");
        assert_eq!(
            ControllerProfile::Xbox.glyph_label(PhysicalButton::LeftTrigger),
            "LT"
        );
        assert_eq!(
            ControllerProfile::Xbox.glyph_label(PhysicalButton::Start),
            "Menu"
        );

        assert_eq!(
            ControllerProfile::PlayStation.glyph_label(PhysicalButton::South),
            "Cross"
        );
        assert_eq!(
            ControllerProfile::PlayStation.glyph_label(PhysicalButton::LeftTrigger),
            "L2"
        );
        assert_eq!(
            ControllerProfile::PlayStation.glyph_label(PhysicalButton::Start),
            "Options"
        );

        assert_eq!(
            ControllerProfile::SwitchPro.glyph_label(PhysicalButton::South),
            "B"
        );
        assert_eq!(
            ControllerProfile::SwitchPro.glyph_label(PhysicalButton::East),
            "A"
        );
        assert_eq!(
            ControllerProfile::SwitchPro.glyph_label(PhysicalButton::LeftTrigger),
            "ZL"
        );
        assert_eq!(
            ControllerProfile::SwitchPro.glyph_label(PhysicalButton::Start),
            "+"
        );

        assert_eq!(
            ControllerProfile::NsoN64.glyph_label(PhysicalButton::LeftTrigger),
            "Z"
        );
        assert_eq!(
            ControllerProfile::SixButton.glyph_label(PhysicalButton::North),
            "Y"
        );
    }

    #[test]
    fn conflict_map_detects_shared_gamepad_and_keyboard_inputs() {
        let mut rows: [BindingRowData<'_>; 14] =
            std::array::from_fn(|i| BindingRowData::empty(N64Button::ALL[i]));
        rows[N64Button::L.index()].pad_button = Some(PhysicalButton::LeftBumper);
        rows[N64Button::CLeft.index()].pad_button = Some(PhysicalButton::LeftBumper);
        rows[N64Button::A.index()].pad_button = Some(PhysicalButton::South);
        rows[N64Button::A.index()].key_label = Some("Space");
        rows[N64Button::B.index()].key_label = Some("Space");

        let pad_conflicts = ConflictMap::compute(&rows, InputEditMode::Pad);
        assert_eq!(
            pad_conflicts.conflict_for(N64Button::L),
            Some(N64Button::CLeft)
        );
        assert_eq!(
            pad_conflicts.conflict_for(N64Button::CLeft),
            Some(N64Button::L)
        );
        assert_eq!(pad_conflicts.conflict_for(N64Button::A), None);

        let key_conflicts = ConflictMap::compute(&rows, InputEditMode::Keys);
        assert_eq!(key_conflicts.conflict_for(N64Button::A), Some(N64Button::B));
        assert_eq!(key_conflicts.conflict_for(N64Button::B), Some(N64Button::A));
        assert_eq!(key_conflicts.conflict_for(N64Button::L), None);
    }

    #[test]
    fn builtin_presets_roundtrip_ids() {
        for preset in BuiltInPreset::ALL {
            assert_eq!(BuiltInPreset::from_id(preset.id()), Some(preset));
        }
    }
}
