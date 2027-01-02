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

    /// Built-in presets relevant to this physical controller profile.
    pub const fn visible_builtin_presets(self) -> &'static [BuiltInPreset] {
        visible_builtin_presets_for_profile(self)
    }

    /// Segmented [`ControllerPreset`] choices `(preset, label)` relevant to this
    /// physical controller profile in Couch drawers and Home Settings.
    pub const fn visible_couch_presets(self) -> &'static [(ControllerPreset, &'static str)] {
        visible_couch_presets_for_profile(self)
    }

    /// True when `preset` is one of the segmented choices shown for this profile.
    pub fn is_couch_preset_visible(self, preset: ControllerPreset) -> bool {
        visible_couch_presets_for_profile(self)
            .iter()
            .any(|&(choice, _)| choice == preset)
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
            Self::NsoN64 => "Original N64",
        }
    }

    /// Calm short title used on the Concept 1 One Pad list.
    pub const fn one_pad_title(self) -> &'static str {
        match self {
            Self::Modern => "Modern",
            Self::ClassicWrestling => "Classic",
            Self::DualStickShooter => "Shooter",
            Self::NsoN64 => "Original N64",
        }
    }

    /// Plain-language one-line description shown on the active One Pad card.
    pub const fn one_pad_subtitle(self) -> &'static str {
        match self {
            Self::Modern => "Right stick works the C buttons",
            Self::ClassicWrestling => "Face and shoulder C buttons",
            Self::DualStickShooter => "Move on left, aim on right",
            Self::NsoN64 => "1:1 native N64 layout",
        }
    }

    /// Built-in presets visible for `profile`.
    ///
    /// Delegates to [`visible_builtin_presets_for_profile`] so every Controls
    /// surface shares one authoritative profile filter.
    pub const fn visible_for_profile(profile: ControllerProfile) -> &'static [Self] {
        visible_builtin_presets_for_profile(profile)
    }

    /// Profile-aware `[N64Button::index()] -> Option<PhysicalButton>` preview
    /// table so hovering/selecting any built-in preset repaints the controller
    /// accurately for `profile`.
    ///
    /// On [`ControllerProfile::NsoN64`], real 6-face-button N64 pads always map
    /// all four yellow C-buttons 1:1 (`CUp=North`, `CDown=East`,
    /// `CLeft=LeftThumb`, `CRight=RightThumb`), never mapping `North -> C-Left`
    /// or blanking C-buttons onto a nonexistent right stick.
    pub fn preview_pad_buttons_for_profile(
        self,
        profile: ControllerProfile,
    ) -> [Option<PhysicalButton>; 14] {
        if profile == ControllerProfile::NsoN64 {
            return Self::NsoN64.preview_pad_buttons();
        }
        self.preview_pad_buttons()
    }

    /// Canonical `[N64Button::index()] -> Option<PhysicalButton>` preview table
    /// so moving through the One Pad layout list repaints the controller live.
    pub fn preview_pad_buttons(self) -> [Option<PhysicalButton>; 14] {
        use PhysicalButton as P;
        let mut out = [None; 14];
        out[N64Button::A.index()] = Some(P::South);
        out[N64Button::B.index()] = Some(P::West);
        out[N64Button::Start.index()] = Some(P::Start);
        out[N64Button::DUp.index()] = Some(P::DPadUp);
        out[N64Button::DDown.index()] = Some(P::DPadDown);
        out[N64Button::DLeft.index()] = Some(P::DPadLeft);
        out[N64Button::DRight.index()] = Some(P::DPadRight);
        match self {
            Self::Modern => {
                out[N64Button::Z.index()] = Some(P::LeftTrigger);
                out[N64Button::L.index()] = Some(P::LeftBumper);
                out[N64Button::R.index()] = Some(P::RightBumper);
                out[N64Button::CUp.index()] = Some(P::RightStickUp);
                out[N64Button::CDown.index()] = Some(P::East);
                out[N64Button::CLeft.index()] = Some(P::North);
                out[N64Button::CRight.index()] = Some(P::RightStickRight);
            }
            Self::ClassicWrestling | Self::NsoN64 => {
                out[N64Button::Z.index()] = Some(P::LeftTrigger);
                out[N64Button::L.index()] = Some(P::LeftBumper);
                out[N64Button::R.index()] = Some(P::RightBumper);
                out[N64Button::CUp.index()] = Some(P::North);
                out[N64Button::CDown.index()] = Some(P::East);
                out[N64Button::CLeft.index()] = Some(P::LeftThumb);
                out[N64Button::CRight.index()] = Some(P::RightThumb);
            }
            Self::DualStickShooter => {
                out[N64Button::Z.index()] = Some(P::RightTrigger);
                out[N64Button::L.index()] = Some(P::LeftBumper);
                out[N64Button::R.index()] = Some(P::LeftTrigger);
                out[N64Button::CUp.index()] = Some(P::RightStickUp);
                out[N64Button::CDown.index()] = Some(P::RightStickDown);
                out[N64Button::CLeft.index()] = Some(P::RightStickLeft);
                out[N64Button::CRight.index()] = Some(P::RightStickRight);
            }
        }
        out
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

/// Built-in presets visible for a physical [`ControllerProfile`].
///
/// - [`ControllerProfile::NsoN64`]: shows only [`BuiltInPreset::NsoN64`]
///   (`"Original N64"`), hiding dual-stick presets (`Modern`, `Classic`,
///   `Dual-Stick Shooter`) that do not match a single-stick N64 controller.
/// - All other profiles (`Xbox`, `PlayStation`, `SwitchPro`, `SixButton`,
///   `GenericGamepad`, `Keyboard`): shows `Modern`, `ClassicWrestling`, and
///   `DualStickShooter`, hiding `NsoN64`.
pub const fn visible_builtin_presets_for_profile(
    profile: ControllerProfile,
) -> &'static [BuiltInPreset] {
    match profile {
        ControllerProfile::NsoN64 => &[BuiltInPreset::NsoN64],
        ControllerProfile::Xbox
        | ControllerProfile::PlayStation
        | ControllerProfile::SwitchPro
        | ControllerProfile::SixButton
        | ControllerProfile::GenericGamepad
        | ControllerProfile::Keyboard => &[
            BuiltInPreset::Modern,
            BuiltInPreset::ClassicWrestling,
            BuiltInPreset::DualStickShooter,
        ],
    }
}

/// Segmented [`ControllerPreset`] choices `(preset, compact_label)` visible for
/// a physical [`ControllerProfile`] in the in-game Controllers & Paks rail
/// (`couch/controller_panel.rs`) and Couch Home Settings (`couch/home.rs`).
///
/// Mirrors [`visible_builtin_presets_for_profile`] so all Controls surfaces stay
/// in lockstep:
/// - [`ControllerProfile::NsoN64`]: shows `"Original N64"` (`ClassicSixButton`)
///   and `"Keyboard"`, hiding the irrelevant `"Dual-Stick"` preset.
/// - All other profiles: shows `"Classic 6-Btn"`, `"Dual-Stick"`, and
///   `"Keyboard"`.
///
/// Callers passing this slice to `form_segmented` should pass the true stored
/// `active_preset` rather than a clamped fallback so clicking `"Original N64"`
/// still emits `SelectControllerPreset(ClassicSixButton)` when a hidden
/// dual-stick preset was previously stored.
pub const fn visible_couch_presets_for_profile(
    profile: ControllerProfile,
) -> &'static [(ControllerPreset, &'static str)] {
    match profile {
        ControllerProfile::NsoN64 => &[
            (ControllerPreset::ClassicSixButton, "Original N64"),
            (ControllerPreset::Keyboard, "Keyboard"),
        ],
        ControllerProfile::Xbox
        | ControllerProfile::PlayStation
        | ControllerProfile::SwitchPro
        | ControllerProfile::SixButton
        | ControllerProfile::GenericGamepad
        | ControllerProfile::Keyboard => &[
            (ControllerPreset::ClassicSixButton, "Classic 6-Btn"),
            (ControllerPreset::ModernDualStick, "Dual-Stick"),
            (ControllerPreset::Keyboard, "Keyboard"),
        ],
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
                for (i, row) in bindings.iter().enumerate() {
                    let Some(phys) = row.pad_button else {
                        continue;
                    };
                    for (j, other) in bindings.iter().enumerate() {
                        if i != j && other.pad_button == Some(phys) {
                            conflicts[i] = Some(other.button);
                            break;
                        }
                    }
                }
            }
            InputEditMode::Keys => {
                for (i, row) in bindings.iter().enumerate() {
                    let Some(k) = row.key_label.filter(|s| !s.is_empty() && *s != "--") else {
                        continue;
                    };
                    for (j, other) in bindings.iter().enumerate() {
                        if i != j
                            && other
                                .key_label
                                .is_some_and(|other_k| other_k.eq_ignore_ascii_case(k))
                        {
                            conflicts[i] = Some(other.button);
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
    /// Human label of the global (all-games) preset so "Keep this layout?"
    /// accurately says "Other games stay on <global_preset_label>".
    pub global_preset_label: &'a str,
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
            global_preset_label: BuiltInPreset::Modern.one_pad_title(),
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

/// Active sub-screen inside Concept 1 ("One Pad") and Concept 4 ("Side Rail").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum OnePadScreen {
    #[default]
    Main,
    ChangeButton,
    KeepLayout,
    StickAndPak,
}

/// Active inline preset modal editor inside the Controls Inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetEditorMode {
    SaveNew,
    Rename { id: String },
    Duplicate { source_id: String },
}

/// Transient UI-only presentation state for the One Pad Controls screen and
/// in-game Side Rail (never persisted directly; lives in `Overlay` and `HomeState`).
#[derive(Debug, Clone)]
pub struct ControlsInspectorState {
    pub screen: OnePadScreen,
    pub edit_mode: InputEditMode,
    /// True after the user manually toggled Pad/Keys; avoids snapping back on hotplug.
    pub edit_mode_pinned: bool,
    pub bridge_expanded: bool,
    pub stick_dpad_expanded: bool,
    /// Hovered or focused layout id on the main list (repaints the pad live).
    pub preview_preset_id: Option<String>,
    /// Selected physical gamepad button in `OnePadScreen::ChangeButton`.
    pub selected_physical: Option<PhysicalButton>,
    /// Hovered or focused N64 target (`Some(btn)` or `None` = Unbind) in `ChangeButton`
    /// so the pad previews the exact swap before confirming.
    pub preview_target: Option<Option<N64Button>>,
    /// Tucked-away controller type override popover toggled from the pad title.
    pub profile_picker_open: bool,
    /// Whether the user has made a change in the current editing session that
    /// should ask "Keep this layout?" when leaving (when a game is active).
    pub draft_dirty: bool,
    /// Human-readable summary of the last edit (e.g. `"You swapped L2 and R1."`).
    pub draft_summary: Option<String>,
    /// Bitmask of [`PhysicalButton::bit`] entries touched by the latest swap
    /// so `KeepLayout` can outline them cleanly on the One Pad.
    pub changed_physicals_mask: u32,
    /// Whether the "Save as custom layout..." inline name box is expanded.
    pub keep_custom_naming: bool,
    pub keep_custom_name_buf: String,
    /// Most recently hovered or focused N64 button.
    pub inspected_button: Option<N64Button>,
    /// True when the Analog Stick summary card is hovered/focused.
    pub inspecting_stick: bool,
    /// Inline preset name editor state (`+ Save Preset` / `Rename` / `Duplicate`).
    pub preset_editor: Option<PresetEditorMode>,
    pub preset_name_buf: String,
    pub focus_preset_name_next: bool,
    pub confirm_delete_preset_id: Option<String>,
    /// Egui input-time deadline (`seconds`) until which `confirm_delete_preset_id`
    /// stays armed for a 2nd confirmation press before auto-disarming.
    pub confirm_delete_until_secs: Option<f64>,
    /// True after arming delete via keyboard until the confirm key (`Enter`/`Space`)
    /// is physically released, preventing a held key from confirming deletion.
    pub confirm_delete_wait_release: bool,
    pub confirm_reset_armed: bool,
    /// Focused custom preset id showing inline Rename / Delete actions.
    pub managing_preset_id: Option<String>,
    /// Requests initial focus on the primary control (active layout card) on
    /// the next rendered frame rather than landing on `< Settings`.
    pub request_initial_focus: bool,
    /// Widget IDs of the 15-item 5x3 N64 target grid in `ChangeButton` so
    /// D-pad Up/Down steps by 5 (one row) and Left/Right steps by 1.
    pub target_grid_ids: [Option<egui::Id>; 15],
    /// When true in Keyboard `Change a key`, clicking any mapped key on the
    /// visual keyboard unbinds it immediately.
    pub key_unbind_mode: bool,
}

impl Default for ControlsInspectorState {
    fn default() -> Self {
        Self {
            screen: OnePadScreen::Main,
            edit_mode: InputEditMode::Pad,
            edit_mode_pinned: false,
            bridge_expanded: true,
            stick_dpad_expanded: false,
            preview_preset_id: None,
            selected_physical: None,
            preview_target: None,
            profile_picker_open: false,
            draft_dirty: false,
            draft_summary: None,
            changed_physicals_mask: 0,
            keep_custom_naming: false,
            keep_custom_name_buf: String::new(),
            inspected_button: None,
            inspecting_stick: false,
            preset_editor: None,
            preset_name_buf: String::new(),
            focus_preset_name_next: false,
            confirm_delete_preset_id: None,
            confirm_delete_until_secs: None,
            confirm_delete_wait_release: false,
            confirm_reset_armed: false,
            managing_preset_id: None,
            request_initial_focus: true,
            target_grid_ids: [None; 15],
            key_unbind_mode: false,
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

    /// True when the One Pad screen is waiting for the user to press ANY
    /// physical controller button to choose which button to change.
    pub const fn awaiting_physical_button(&self) -> bool {
        matches!(self.screen, OnePadScreen::ChangeButton)
            && matches!(self.edit_mode, InputEditMode::Pad)
            && self.selected_physical.is_none()
    }

    /// Select a physical button (from a live controller press or clicking the
    /// pad) while in `ChangeButton`.
    pub fn select_physical_button(&mut self, button: PhysicalButton) {
        if matches!(self.screen, OnePadScreen::ChangeButton) && !button.is_right_stick() {
            self.selected_physical = Some(button);
            self.preview_target = None;
            self.request_initial_focus = true;
        }
    }

    /// Reset transient sub-screen state when closing Controls.
    pub fn reset_subscreen(&mut self) {
        self.screen = OnePadScreen::Main;
        self.preview_preset_id = None;
        self.selected_physical = None;
        self.preview_target = None;
        self.profile_picker_open = false;
        self.keep_custom_naming = false;
        self.preset_editor = None;
        self.confirm_delete_preset_id = None;
        self.confirm_delete_until_secs = None;
        self.confirm_delete_wait_release = false;
        self.confirm_reset_armed = false;
        self.managing_preset_id = None;
        self.request_initial_focus = true;
        self.target_grid_ids = [None; 15];
        self.key_unbind_mode = false;
    }

    /// Move 2D focus inside the 5x3 N64 target grid (`dx` in `-1..=1`, `dy` in `-1..=1`).
    /// Returns `true` when focus was inside the grid and moved cleanly.
    pub fn step_target_grid_focus(&self, ctx: &egui::Context, dx: isize, dy: isize) -> bool {
        if self.screen != OnePadScreen::ChangeButton {
            return false;
        }
        let Some(focused) = ctx.memory(|m| m.focused()) else {
            return false;
        };
        let Some(idx) = self.target_grid_ids.iter().position(|&id| id == Some(focused)) else {
            return false;
        };
        let row = (idx / 5) as isize;
        let col = (idx % 5) as isize;
        let next_row = (row + dy).rem_euclid(3) as usize;
        let next_col = (col + dx).rem_euclid(5) as usize;
        let next_idx = next_row * 5 + next_col;
        if let Some(next_id) = self.target_grid_ids[next_idx] {
            ctx.memory_mut(|m| m.request_focus(next_id));
            return true;
        }
        false
    }

    /// Clear draft state after Keep or Undo completes.
    pub fn clear_draft(&mut self) {
        self.draft_dirty = false;
        self.draft_summary = None;
        self.changed_physicals_mask = 0;
        self.keep_custom_naming = false;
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
    /// Physical-button-first One Pad remap/swap (`target: None` = Unbind).
    SwapPhysicalButton {
        port: u8,
        physical: PhysicalButton,
        target: Option<N64Button>,
    },
    /// Clear the current game's per-game override ("Same as other games").
    UseGlobalForGame,
    /// Commit the current draft strictly to this game ("Only in [Game]").
    KeepForGameOnly,
    /// Commit the current draft as the global layout ("In every game").
    KeepForEveryGame,
    /// Revert the current editing draft ("Undo the swap" / "Undo").
    UndoDraft,
    /// Close Controls / Resume game.
    Close,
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

    #[test]
    fn visible_builtin_presets_filter_nso_n64_vs_dual_stick_profiles() {
        assert_eq!(
            visible_builtin_presets_for_profile(ControllerProfile::NsoN64),
            &[BuiltInPreset::NsoN64]
        );
        assert_eq!(
            BuiltInPreset::visible_for_profile(ControllerProfile::NsoN64),
            &[BuiltInPreset::NsoN64]
        );
        assert_eq!(BuiltInPreset::NsoN64.one_pad_title(), "Original N64");

        for profile in [
            ControllerProfile::Xbox,
            ControllerProfile::PlayStation,
            ControllerProfile::SwitchPro,
            ControllerProfile::SixButton,
            ControllerProfile::GenericGamepad,
            ControllerProfile::Keyboard,
        ] {
            let visible = visible_builtin_presets_for_profile(profile);
            assert_eq!(
                visible,
                &[
                    BuiltInPreset::Modern,
                    BuiltInPreset::ClassicWrestling,
                    BuiltInPreset::DualStickShooter,
                ],
                "unexpected built-in presets for {profile:?}"
            );
            assert!(!visible.contains(&BuiltInPreset::NsoN64));
        }
    }

    #[test]
    fn visible_couch_presets_hide_dual_stick_on_nso_n64_and_report_visibility() {
        let nso = visible_couch_presets_for_profile(ControllerProfile::NsoN64);
        assert_eq!(
            nso,
            &[
                (ControllerPreset::ClassicSixButton, "Original N64"),
                (ControllerPreset::Keyboard, "Keyboard"),
            ]
        );
        assert!(
            !ControllerProfile::NsoN64.is_couch_preset_visible(ControllerPreset::ModernDualStick),
            "NSO N64 must hide ModernDualStick"
        );
        assert!(
            ControllerProfile::NsoN64.is_couch_preset_visible(ControllerPreset::ClassicSixButton)
        );
        assert!(ControllerProfile::NsoN64.is_couch_preset_visible(ControllerPreset::Keyboard));

        for profile in [
            ControllerProfile::Xbox,
            ControllerProfile::PlayStation,
            ControllerProfile::SwitchPro,
            ControllerProfile::SixButton,
            ControllerProfile::GenericGamepad,
            ControllerProfile::Keyboard,
        ] {
            let choices = visible_couch_presets_for_profile(profile);
            assert_eq!(
                choices,
                &[
                    (ControllerPreset::ClassicSixButton, "Classic 6-Btn"),
                    (ControllerPreset::ModernDualStick, "Dual-Stick"),
                    (ControllerPreset::Keyboard, "Keyboard"),
                ],
                "unexpected couch presets for {profile:?}"
            );
            assert!(profile.is_couch_preset_visible(ControllerPreset::ModernDualStick));
        }
    }

    #[test]
    fn preview_pad_buttons_for_profile_keeps_nso_n64_c_buttons_intact() {
        use PhysicalButton as P;
        for preset in BuiltInPreset::ALL {
            let map = preset.preview_pad_buttons_for_profile(ControllerProfile::NsoN64);
            assert_eq!(
                map[N64Button::CUp.index()],
                Some(P::North),
                "{preset:?} on NsoN64 must map C-Up to North"
            );
            assert_eq!(
                map[N64Button::CDown.index()],
                Some(P::East),
                "{preset:?} on NsoN64 must map C-Down to East"
            );
            assert_eq!(
                map[N64Button::CLeft.index()],
                Some(P::LeftThumb),
                "{preset:?} on NsoN64 must map C-Left to LeftThumb (never North)"
            );
            assert_eq!(
                map[N64Button::CRight.index()],
                Some(P::RightThumb),
                "{preset:?} on NsoN64 must map C-Right to RightThumb"
            );
            assert!(
                map.iter().all(Option::is_some),
                "{preset:?} on NsoN64 must not blank any button"
            );
        }

        // Dual-stick profiles retain their exact preset previews.
        for profile in [
            ControllerProfile::Xbox,
            ControllerProfile::PlayStation,
            ControllerProfile::SwitchPro,
            ControllerProfile::GenericGamepad,
        ] {
            let modern = BuiltInPreset::Modern.preview_pad_buttons_for_profile(profile);
            assert_eq!(modern[N64Button::CUp.index()], Some(P::RightStickUp));
            assert_eq!(modern[N64Button::CDown.index()], Some(P::East));
            assert_eq!(modern[N64Button::CLeft.index()], Some(P::North));
            assert_eq!(modern[N64Button::CRight.index()], Some(P::RightStickRight));

            let shooter = BuiltInPreset::DualStickShooter.preview_pad_buttons_for_profile(profile);
            assert_eq!(shooter[N64Button::Z.index()], Some(P::RightTrigger));
            assert_eq!(shooter[N64Button::CLeft.index()], Some(P::RightStickLeft));
        }
    }
}
