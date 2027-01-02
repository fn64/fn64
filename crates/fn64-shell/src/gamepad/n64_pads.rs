//! Per-device identity and direct layout for controllers that already have an
//! N64 button set: Nintendo's Switch Online N64 pad, 8BitDo, Hyperkin,
//! Mayflash and Raphnet.
//!
//! gilrs 0.11.2 cannot express these pads on its own. Its SDL parser drops the
//! sign of `+rightx:b8` / `-rightx:b3`, and a button mapped to an axis always
//! reports `1.0`, so C-Left equals C-Right and C-Up equals C-Down in
//! `RightStickX/Y`. The raw event code still names the button. This module
//! reads those codes and reports each control as the [`PhysicalButton`] that
//! `fn64_ui::ControllerProfile::NsoN64` draws for it, so bindings, the
//! controls inspector and menu navigation all see one layout per device.
//!
//! Provenance: button indices come from SDL_GameControllerDB as shipped by
//! gilrs 0.11.2 (`controllerdb.txt` here is an excerpt of it). SDL's vertical
//! half axes grow downward, so `+righty` is C-Down.
//! `layouts_match_the_stock_database` checks every index below against those
//! rows. Its one exception is the Windows row of 057e:2019, which swaps C-Up
//! and C-Down relative to the macOS and Linux Bluetooth rows. Both systems
//! number the buttons of the same HID report, so the macOS order is used for
//! both. No Windows capture of that pad has confirmed it yet.

use std::collections::BTreeMap;

use fn64_ui::{GamepadNavEvent, PhysicalButton};
use gilrs::{Axis, Button, Gamepad};

use super::database::uuid_vid_pid;
use super::{gilrs_button_from_physical, physical_button_from_gilrs};
use crate::input_map::N64Button;

/// A controller with the N64's own button set and a physically octagonal gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum N64PadModel {
    /// Nintendo Switch Online N64 controller.
    SwitchOnline,
    /// 8BitDo N64 receiver and early modkit firmware (C-buttons are buttons).
    EightBitDoN64,
    /// 8BitDo N64 modkit (C-buttons drive the right-stick axes).
    EightBitDoN64Modkit,
    /// 8BitDo 64 Bluetooth controller.
    EightBitDo64,
    /// Hyperkin Admiral.
    HyperkinAdmiral,
    /// Hyperkin N64 adapter, 2e24:0bff.
    HyperkinAdapter,
    /// Hyperkin N64 adapter, 0079:954e.
    HyperkinAdapterAlt,
    /// Mayflash N64 adapter, 2f24:00f4.
    MayflashAdapter,
    /// Mayflash N64 adapter, 2f24:00f5, with A and B numbered the other way.
    MayflashAdapterSwapped,
    /// Mayflash N64 adapter, 0079:1879.
    MayflashAdapterAlt,
    /// Raphnet N64-to-USB adapter, single and dual port.
    RaphnetAdapter,
    /// Wish Technologies Adaptoid.
    Adaptoid,
    /// RetroUSB N64 RetroPort.
    RetroPort,
}

/// Where a control of one model shows up in gilrs.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// Zero-based HID button, the `n` of an SDL `b<n>`.
    Raw(u8),
    /// A button gilrs already names correctly, such as a D-pad hat.
    Named(Button),
    /// Half of a right-stick axis, in gilrs orientation (up is positive).
    CStick(Axis, f32),
}

/// C-button indices in `up, down, left, right` order, or the right stick.
#[derive(Debug, Clone, Copy)]
enum CButtons {
    Raw([u8; 4]),
    RightStick,
}

#[derive(Debug, Clone, Copy)]
struct Layout {
    a: u8,
    b: u8,
    start: u8,
    z: Source,
    l: u8,
    r: u8,
    c: CButtons,
    /// D-pad button indices in `up, down, left, right` order; `None` is a hat.
    dpad: Option<[u8; 4]>,
    zr: Option<u8>,
    home: Option<u8>,
    /// Capture on the Switch Online pad, Select on the 8BitDo 64.
    capture: Option<u8>,
}

impl Layout {
    const fn new([a, b, start, z, l, r]: [u8; 6], c: CButtons) -> Self {
        Self {
            a,
            b,
            start,
            z: Source::Raw(z),
            l,
            r,
            c,
            dpad: None,
            zr: None,
            home: None,
            capture: None,
        }
    }
}

/// Digital threshold for C-buttons that arrive as right-stick axes.
const C_AXIS_ON: f32 = 0.5;

/// Every control an N64 pad can report, as drawn by the `NsoN64` profile.
const CONTROLS: [PhysicalButton; 17] = [
    PhysicalButton::South,
    PhysicalButton::West,
    PhysicalButton::North,
    PhysicalButton::East,
    PhysicalButton::LeftThumb,
    PhysicalButton::RightThumb,
    PhysicalButton::LeftTrigger,
    PhysicalButton::RightTrigger,
    PhysicalButton::LeftBumper,
    PhysicalButton::RightBumper,
    PhysicalButton::Start,
    PhysicalButton::Select,
    PhysicalButton::Home,
    PhysicalButton::DPadUp,
    PhysicalButton::DPadDown,
    PhysicalButton::DPadLeft,
    PhysicalButton::DPadRight,
];

impl N64PadModel {
    /// Identify a pad by its SDL GUID, falling back to an unambiguous device
    /// name only when the host reported no vendor and product ID.
    pub fn identify(uuid: [u8; 16], name: &str) -> Option<Self> {
        match uuid_vid_pid(uuid) {
            Some((vendor, product)) => Self::from_ids(vendor, product),
            None => Self::from_name(name),
        }
    }

    /// The combined Raphnet GameCube/N64 adapters (289b:0032 and 289b:0060)
    /// are absent on purpose: the IDs do not say which pad is plugged in.
    pub const fn from_ids(vendor: u16, product: u16) -> Option<Self> {
        Some(match (vendor, product) {
            (0x057E, 0x2019) => Self::SwitchOnline,
            (0x2DC8, 0x9002 | 0x3830) => Self::EightBitDoN64,
            (0x2DC8, 0x2869) => Self::EightBitDoN64Modkit,
            (0x2DC8, 0x3019) => Self::EightBitDo64,
            (0x2E24, 0x200B) => Self::HyperkinAdmiral,
            (0x2E24, 0x0BFF) => Self::HyperkinAdapter,
            (0x0079, 0x954E) => Self::HyperkinAdapterAlt,
            (0x2F24, 0x00F4) => Self::MayflashAdapter,
            (0x2F24, 0x00F5) => Self::MayflashAdapterSwapped,
            (0x0079, 0x1879) => Self::MayflashAdapterAlt,
            (0x289B, 0x003C | 0x0061 | 0x0063 | 0x0064) => Self::RaphnetAdapter,
            (0x06F7, 0x0001) => Self::Adaptoid,
            (0x1234, 0x0004) => Self::RetroPort,
            _ => return None,
        })
    }

    /// Names shared by several layouts (`8BitDo N64`, `Mayflash N64 Adapter`,
    /// `Hyperkin N64 Adapter`) are left out, since a name alone cannot pick one.
    fn from_name(name: &str) -> Option<Self> {
        const NAMES: [(&str, N64PadModel); 10] = [
            ("N64 Controller", N64PadModel::SwitchOnline),
            ("NSO N64 Controller", N64PadModel::SwitchOnline),
            ("8BitDo N64 Modkit", N64PadModel::EightBitDoN64Modkit),
            ("8BitDo 64", N64PadModel::EightBitDo64),
            ("8BitDo 64 Bluetooth Controller", N64PadModel::EightBitDo64),
            ("Hyperkin Pad", N64PadModel::HyperkinAdmiral),
            (
                "Hyperkin Admiral N64 Controller",
                N64PadModel::HyperkinAdmiral,
            ),
            ("Raphnet N64 Adapter", N64PadModel::RaphnetAdapter),
            ("N64 Adaptoid", N64PadModel::Adaptoid),
            ("RetroUSB N64 RetroPort", N64PadModel::RetroPort),
        ];
        let name = name.trim();
        NAMES
            .iter()
            .find_map(|(known, model)| known.eq_ignore_ascii_case(name).then_some(*model))
    }

    const fn layout(self) -> Layout {
        use CButtons::{Raw, RightStick};
        match self {
            Self::SwitchOnline => Layout {
                zr: Some(10),
                home: Some(12),
                capture: Some(13),
                ..Layout::new([1, 0, 9, 6, 4, 5], Raw([2, 7, 3, 8]))
            },
            Self::EightBitDoN64 => Layout::new([0, 1, 11, 10, 6, 7], Raw([8, 3, 4, 9])),
            Self::EightBitDoN64Modkit => Layout {
                zr: Some(9),
                home: Some(12),
                ..Layout::new([0, 1, 11, 8, 6, 7], RightStick)
            },
            Self::EightBitDo64 => Layout {
                zr: Some(9),
                home: Some(12),
                capture: Some(10),
                ..Layout::new([0, 1, 11, 8, 6, 7], RightStick)
            },
            Self::HyperkinAdmiral => Layout::new([1, 0, 9, 14, 4, 5], Raw([12, 13, 8, 11])),
            Self::HyperkinAdapter | Self::MayflashAdapter => {
                Layout::new([1, 2, 9, 6, 4, 5], RightStick)
            }
            // Z is button 4 on Windows and axis 3 on macOS.
            Self::HyperkinAdapterAlt => Layout {
                z: Source::Named(Button::LeftTrigger2),
                ..Layout::new([1, 2, 9, 4, 7, 5], RightStick)
            },
            Self::MayflashAdapterSwapped => Layout::new([2, 1, 9, 6, 4, 5], RightStick),
            Self::MayflashAdapterAlt => Layout::new([1, 2, 8, 9, 6, 7], RightStick),
            Self::RaphnetAdapter => Layout {
                dpad: Some([10, 11, 12, 13]),
                ..Layout::new([0, 1, 3, 2, 4, 5], Raw([6, 7, 8, 9]))
            },
            Self::Adaptoid => Layout {
                dpad: Some([10, 11, 12, 13]),
                ..Layout::new([0, 3, 8, 9, 6, 7], Raw([5, 1, 4, 2]))
            },
            Self::RetroPort => Layout {
                dpad: Some([3, 2, 1, 0]),
                ..Layout::new([7, 6, 4, 5, 13, 12], Raw([11, 10, 9, 8]))
            },
        }
    }

    fn source(self, control: PhysicalButton) -> Option<Source> {
        use PhysicalButton as P;
        let layout = self.layout();
        let c = |index: usize, axis, sign| match layout.c {
            CButtons::Raw(raw) => Source::Raw(raw[index]),
            CButtons::RightStick => Source::CStick(axis, sign),
        };
        let dpad = |index: usize, named| {
            layout
                .dpad
                .map_or(Source::Named(named), |raw| Source::Raw(raw[index]))
        };
        Some(match control {
            P::South => Source::Raw(layout.a),
            P::West => Source::Raw(layout.b),
            P::Start => Source::Raw(layout.start),
            P::LeftTrigger => layout.z,
            P::LeftBumper => Source::Raw(layout.l),
            P::RightBumper => Source::Raw(layout.r),
            P::North => c(0, Axis::RightStickY, 1.0),
            P::East => c(1, Axis::RightStickY, -1.0),
            P::LeftThumb => c(2, Axis::RightStickX, -1.0),
            P::RightThumb => c(3, Axis::RightStickX, 1.0),
            P::DPadUp => dpad(0, Button::DPadUp),
            P::DPadDown => dpad(1, Button::DPadDown),
            P::DPadLeft => dpad(2, Button::DPadLeft),
            P::DPadRight => dpad(3, Button::DPadRight),
            P::RightTrigger => Source::Raw(layout.zr?),
            P::Home => Source::Raw(layout.home?),
            P::Select => Source::Raw(layout.capture?),
            _ => return None,
        })
    }

    /// Controls held in `snapshot`, as a mask of [`PhysicalButton::bit`]s.
    pub fn held(self, snapshot: &RawSnapshot) -> u32 {
        CONTROLS
            .into_iter()
            .filter(|&control| {
                self.source(control).is_some_and(|source| match source {
                    Source::Raw(index) => snapshot.raw & (1 << index) != 0,
                    Source::Named(button) => button_held(snapshot.named, button),
                    Source::CStick(Axis::RightStickX, sign) => {
                        snapshot.right_stick.0 * sign > C_AXIS_ON
                    }
                    Source::CStick(_, sign) => snapshot.right_stick.1 * sign > C_AXIS_ON,
                })
            })
            .fold(0, |held, control| held | control.bit())
    }
}

/// Device state before any N64 interpretation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RawSnapshot {
    /// Bit `n` is zero-based HID button `n`.
    pub raw: u64,
    /// Buttons by gilrs name, as [`PhysicalButton::bit`]s.
    pub named: u32,
    pub right_stick: (f32, f32),
}

/// `Code::into_u32` in gilrs-core 0.6.8's Windows.Gaming.Input backend: the
/// element kind (0 is a button) above a zero-based 16-bit index.
const fn wgi_button_index(code: u32) -> Option<u8> {
    if code < 64 {
        Some(code as u8)
    } else {
        None
    }
}

/// `Code::into_u32` in gilrs-core 0.6.8's IOKit backend: the HID usage page
/// above the usage, where page 9 holds buttons numbered from one.
const fn iokit_button_index(code: u32) -> Option<u8> {
    let usage = code & 0xFFFF;
    if code >> 16 == 9 && usage >= 1 && usage <= 64 {
        Some((usage - 1) as u8)
    } else {
        None
    }
}

fn raw_button_index(code: u32) -> Option<u8> {
    if cfg!(windows) {
        wgi_button_index(code)
    } else if cfg!(target_os = "macos") {
        iokit_button_index(code)
    } else {
        None
    }
}

/// The model of `pad`, whether or not its raw codes can be read.
pub fn identify(pad: &Gamepad<'_>) -> Option<N64PadModel> {
    N64PadModel::identify(pad.uuid(), pad.os_name())
}

/// The model of `pad` when its raw button codes carry the layout.
///
/// Linux event codes are not HID button indices, and a nil GUID on Windows
/// means WGI already translated the pad to its standard gamepad. Stock N64
/// rows never map West, so an SDL mapping that does is the player's own.
pub fn direct_model(pad: &Gamepad<'_>) -> Option<N64PadModel> {
    let numbered = cfg!(target_os = "macos") || (cfg!(windows) && pad.uuid() != [0; 16]);
    let player_mapping = pad.map_name().is_some() && pad.button_code(Button::West).is_some();
    if !numbered || player_mapping {
        return None;
    }
    identify(pad)
}

pub fn snapshot(pad: &Gamepad<'_>) -> RawSnapshot {
    let state = pad.state();
    // A button mapped to half an axis is stored as an axis under its own code.
    let as_axis = state
        .axes()
        .filter(|(_, data)| data.value() > 0.5)
        .map(|(code, _)| code);
    let as_button = state
        .buttons()
        .filter(|(_, data)| data.is_pressed())
        .map(|(code, _)| code);
    RawSnapshot {
        raw: as_axis
            .chain(as_button)
            .filter_map(|code| raw_button_index(code.into_u32()))
            .fold(0, |raw, index| raw | (1 << index)),
        named: super::named_buttons(|button| pad.is_pressed(button)),
        right_stick: (pad.value(Axis::RightStickX), pad.value(Axis::RightStickY)),
    }
}

pub fn button_held(held: u32, button: Button) -> bool {
    physical_button_from_gilrs(button).is_some_and(|control| held & control.bit() != 0)
}

/// Buttons in `held` that were not in `before`.
pub fn newly_pressed(held: u32, before: u32) -> impl Iterator<Item = Button> {
    CONTROLS
        .into_iter()
        .filter(move |control| held & !before & control.bit() != 0)
        .filter_map(gilrs_button_from_physical)
}

pub fn mapped_buttons(bindings: &BTreeMap<N64Button, Button>, held: u32) -> u16 {
    bindings
        .iter()
        .filter(|(_, &button)| button_held(held, button))
        .fold(0, |bits, (n64, _)| bits | n64.bit())
}

/// The C-buttons as a stick position, for displays that draw a right stick.
pub fn c_stick(held: u32) -> (f32, f32) {
    let axis = |positive, negative| {
        f32::from(i8::from(button_held(held, positive)) - i8::from(button_held(held, negative)))
    };
    (
        axis(Button::RightThumb, Button::LeftThumb),
        axis(Button::North, Button::East),
    )
}

/// Menu navigation with the glyphs of `ControllerProfile::NsoN64`: A confirms,
/// B goes back and C-Left opens options.
pub fn ui_nav(button: Button) -> Option<GamepadNavEvent> {
    match button {
        Button::West => Some(GamepadNavEvent::Back),
        Button::LeftThumb => Some(GamepadNavEvent::Options),
        Button::East => None,
        other => super::button_to_ui_nav(other),
    }
}

/// Buttons that act on a menu and must be released before play resumes.
pub const MENU_BUTTONS: [Button; 6] = [
    Button::South,
    Button::West,
    Button::Start,
    Button::Select,
    Button::LeftTrigger,
    Button::LeftThumb,
];

/// Menu chord for pads without a Home button: L and Start, held.
///
/// R cancels it because L+R+Start re-centers a real N64 controller's stick.
pub fn menu_chord(pressed: impl Fn(Button) -> bool) -> bool {
    pressed(Button::LeftTrigger) && pressed(Button::Start) && !pressed(Button::RightTrigger)
}

#[cfg(test)]
mod tests {
    use super::super::calibration::{build_owned_live_pad_preview, StickTuning};
    use super::super::{PadKind, PadSample, RightStickTracker, UiNavTracker, OVERLAY_CHORD_HOLD};
    use super::*;
    use crate::input_map::{InputConfig, PlayerPort};
    use crate::input_presets::{apply_builtin_preset_for_port, gamepad_map_for_builtin};
    use fn64_ui::{BuiltInPreset, ControllerProfile};
    use std::time::{Duration, Instant};

    const ALL_BUTTONS: u16 = 0xFF3F;

    /// Rows gilrs 0.11.2 ships that the test excerpt leaves out, because their
    /// name has no `N64` token.
    const EIGHT_BIT_DO_64_ROWS: &str = "\
03000000c82d00001930000000000000,8BitDo 64,a:b0,b:b1,back:b10,dpdown:h0.4,dpleft:h0.8,dpright:h0.2,dpup:h0.1,guide:b12,leftshoulder:b6,leftstick:b13,lefttrigger:b8,leftx:a0,lefty:a1,rightshoulder:b7,righttrigger:b9,rightx:a3,righty:a4,start:b11,platform:Windows,
03000000c82d00001930000001000000,8BitDo 64,a:b0,b:b1,back:b10,dpdown:h0.4,dpleft:h0.8,dpright:h0.2,dpup:h0.1,guide:b12,leftshoulder:b6,leftstick:b13,lefttrigger:b8,leftx:a0,lefty:a1,rightshoulder:b7,righttrigger:b9,rightx:a2,righty:a3,start:b11,platform:Mac OS X,";

    struct Row {
        label: String,
        model: N64PadModel,
        fields: BTreeMap<&'static str, &'static str>,
    }

    /// Windows and macOS rows of every pad this module recognizes.
    fn rows() -> Vec<Row> {
        include_str!("controllerdb.txt")
            .lines()
            .chain(EIGHT_BIT_DO_64_ROWS.lines())
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                let mut columns = line.split(',');
                let guid = columns.next().unwrap();
                let name = columns.next().unwrap();
                let fields: BTreeMap<_, _> = columns.filter_map(|f| f.split_once(':')).collect();
                let platform = fields["platform"];
                if !matches!(platform, "Windows" | "Mac OS X") {
                    return None;
                }
                let (vendor, product) = super::super::database::parse_sdl_guid_vid_pid(guid)?;
                Some(Row {
                    label: format!("{name} {guid} {platform}"),
                    model: N64PadModel::from_ids(vendor, product)?,
                    fields,
                })
            })
            .collect()
    }

    /// What gilrs 0.11.2 reports while the control behind SDL `key` is held.
    fn press(row: &Row, key: &str) -> Option<RawSnapshot> {
        let named = match key {
            "a" => Some(Button::South),
            "b" => Some(Button::East),
            "start" => Some(Button::Start),
            "back" => Some(Button::Select),
            "guide" => Some(Button::Mode),
            "leftshoulder" => Some(Button::LeftTrigger),
            "rightshoulder" => Some(Button::RightTrigger),
            "lefttrigger" => Some(Button::LeftTrigger2),
            "righttrigger" => Some(Button::RightTrigger2),
            "dpup" => Some(Button::DPadUp),
            "dpdown" => Some(Button::DPadDown),
            "dpleft" => Some(Button::DPadLeft),
            "dpright" => Some(Button::DPadRight),
            _ => None,
        };
        let mut state = RawSnapshot {
            named: named
                .and_then(physical_button_from_gilrs)
                .map_or(0, PhysicalButton::bit),
            ..RawSnapshot::default()
        };
        if let Some(value) = row.fields.get(key) {
            if let Some(index) = value.strip_prefix('b') {
                state.raw = 1 << index.parse::<u32>().unwrap();
            }
            // The sign of a half axis is lost: every press reads as +1.
            match key {
                "+rightx" | "-rightx" => state.right_stick.0 = 1.0,
                "+righty" | "-righty" => state.right_stick.1 = 1.0,
                _ => {}
            }
            return Some(state);
        }
        // A full right-stick axis keeps its direction, and gilrs points Y up.
        let (axis, stick) = match key {
            "+rightx" => ("rightx", (1.0, 0.0)),
            "-rightx" => ("rightx", (-1.0, 0.0)),
            "+righty" => ("righty", (0.0, -1.0)),
            "-righty" => ("righty", (0.0, 1.0)),
            _ => return None,
        };
        row.fields.get(axis)?;
        state.right_stick = stick;
        Some(state)
    }

    fn n64_keys(row: &Row) -> [(N64Button, &'static str); 14] {
        // See the module docs for the swapped Windows row of 057e:2019.
        let swapped = row.model == N64PadModel::SwitchOnline && row.fields["platform"] == "Windows";
        let (up, down) = if swapped {
            ("+righty", "-righty")
        } else {
            ("-righty", "+righty")
        };
        let r = if row.model == N64PadModel::MayflashAdapterAlt {
            "righttrigger"
        } else {
            "rightshoulder"
        };
        [
            (N64Button::A, "a"),
            (N64Button::B, "b"),
            (N64Button::Start, "start"),
            (N64Button::Z, "lefttrigger"),
            (N64Button::L, "leftshoulder"),
            (N64Button::R, r),
            (N64Button::CUp, up),
            (N64Button::CDown, down),
            (N64Button::CLeft, "-rightx"),
            (N64Button::CRight, "+rightx"),
            (N64Button::DUp, "dpup"),
            (N64Button::DDown, "dpdown"),
            (N64Button::DLeft, "dpleft"),
            (N64Button::DRight, "dpright"),
        ]
    }

    fn n64(model: N64PadModel, raw: RawSnapshot, stick: (f32, f32)) -> PadSample {
        PadSample::new(PadKind::N64Direct(model), raw, stick)
    }

    /// A DualSense or Xbox pad holding `buttons`.
    fn modern(buttons: &[Button], left: (f32, f32), right: (f32, f32)) -> PadSample {
        let raw = RawSnapshot {
            named: super::super::named_buttons(|b| buttons.contains(&b)),
            right_stick: right,
            ..RawSnapshot::default()
        };
        let kind = PadKind::Named {
            layout: super::super::Layout::detect(Some("PS5 Controller"), |_| true),
            n64: false,
        };
        PadSample::new(kind, raw, left)
    }

    fn resolve(sample: PadSample, port: usize, config: &InputConfig) -> (u16, i8, i8) {
        sample.resolve(port, config, &mut RightStickTracker::default())
    }

    fn raw(indices: &[u8]) -> RawSnapshot {
        RawSnapshot {
            raw: indices.iter().fold(0, |raw, index| raw | (1 << index)),
            ..RawSnapshot::default()
        }
    }

    #[test]
    fn layouts_match_the_stock_database() {
        let config = InputConfig::default();
        let rows = rows();
        assert_eq!(rows.len(), 23);
        for row in &rows {
            let mut everything = 0;
            for (button, key) in n64_keys(row) {
                let state = press(row, key).unwrap_or_else(|| panic!("{} {key}", row.label));
                for port in 0..4 {
                    assert_eq!(
                        resolve(n64(row.model, state, (0.0, 0.0)), port, &config),
                        (button.bit(), 0, 0),
                        "{} {key} on port {port}",
                        row.label
                    );
                }
                let held = row.model.held(&state);
                assert_eq!(held.count_ones(), 1, "{} {key}", row.label);
                everything |= held;
            }
            let bits = mapped_buttons(&config.effective_n64_pad_map_for_port(0), everything);
            assert_eq!(bits, ALL_BUTTONS, "{}", row.label);

            // Controls an N64 lacks never reach the game.
            for (key, control) in [
                ("guide", PhysicalButton::Home),
                ("misc1", PhysicalButton::Select),
                ("back", PhysicalButton::Select),
                ("righttrigger", PhysicalButton::RightTrigger),
            ] {
                if !row.fields.contains_key(key) || n64_keys(row).iter().any(|k| k.1 == key) {
                    continue;
                }
                let state = press(row, key).unwrap();
                assert_eq!(row.model.held(&state), control.bit(), "{} {key}", row.label);
                assert_eq!(
                    resolve(n64(row.model, state, (0.0, 0.0)), 0, &config).0,
                    0,
                    "{} {key}",
                    row.label
                );
            }
        }
        use N64PadModel as M;
        for model in [
            M::SwitchOnline,
            M::EightBitDoN64,
            M::EightBitDoN64Modkit,
            M::EightBitDo64,
            M::HyperkinAdmiral,
            M::HyperkinAdapter,
            M::HyperkinAdapterAlt,
            M::MayflashAdapter,
            M::MayflashAdapterSwapped,
            M::MayflashAdapterAlt,
            M::RaphnetAdapter,
            M::Adaptoid,
            M::RetroPort,
        ] {
            assert!(rows.iter().any(|row| row.model == model), "{model:?}");
        }
    }

    #[test]
    fn opposite_c_buttons_stay_apart_and_diagonals_combine() {
        let config = InputConfig::default();
        // gilrs shows the same +1 right stick for all of these.
        let stick = |indices: &[u8]| RawSnapshot {
            right_stick: (1.0, 1.0),
            ..raw(indices)
        };
        for (indices, expected) in [
            (&[3][..], N64Button::CLeft.bit()),
            (&[8], N64Button::CRight.bit()),
            (&[2, 8], N64Button::CUp.bit() | N64Button::CRight.bit()),
            (&[7, 3], N64Button::CDown.bit() | N64Button::CLeft.bit()),
            (&[3, 8], N64Button::CLeft.bit() | N64Button::CRight.bit()),
        ] {
            let sample = n64(N64PadModel::SwitchOnline, stick(indices), (0.0, 0.0));
            assert_eq!(resolve(sample, 0, &config).0, expected, "{indices:?}");
        }
        // The right-stick settings of a modern pad do not flip real C-buttons.
        let mut inverted = InputConfig::default();
        inverted.right_stick.invert_x = true;
        let sample = n64(N64PadModel::SwitchOnline, raw(&[3]), (0.0, 0.0));
        assert_eq!(resolve(sample, 0, &inverted).0, N64Button::CLeft.bit());
    }

    #[test]
    fn identity_needs_an_exact_id_or_an_unambiguous_name() {
        let guid = |vendor: u16, product: u16| {
            let mut uuid = [0u8; 16];
            uuid[0] = 3;
            uuid[4..6].copy_from_slice(&vendor.to_le_bytes());
            uuid[8..10].copy_from_slice(&product.to_le_bytes());
            uuid
        };
        let identify = N64PadModel::identify;
        assert_eq!(
            identify(guid(0x057E, 0x2019), "anything"),
            Some(N64PadModel::SwitchOnline)
        );
        for (vendor, product, name) in [
            (0x054C, 0x0CE6, "DualSense Wireless Controller"),
            (0x045E, 0x0B13, "Xbox Wireless Controller"),
            (0x057E, 0x2009, "Pro Controller"),
            (0x2DC8, 0x5006, "8BitDo M30"),
            // Not N64 pads, or not known to be one: a 2600 stick, a SNES pad,
            // a GameCube adapter and the combined GameCube/N64 adapters.
            (0x2E24, 0x386A, "Hyperkin Trooper 2"),
            (0x2E24, 0x200A, "Hyperkin Scout"),
            (0x0079, 0x1843, "Mayflash GameCube Adapter"),
            (0x289B, 0x0032, "Raphnet GC and N64 Adapter"),
            (0x289B, 0x0060, "Raphnet GC and N64 Adapter"),
            // A real ID outranks a name.
            (0x054C, 0x0CE6, "N64 Controller"),
        ] {
            assert_eq!(identify(guid(vendor, product), name), None, "{name}");
        }
        assert_eq!(
            identify([0; 16], " n64 controller "),
            Some(N64PadModel::SwitchOnline)
        );
        for name in ["Mayflash N64 Adapter", "8BitDo N64", "Wireless N64 Pad", ""] {
            assert_eq!(identify([0; 16], name), None, "{name}");
        }
    }

    #[test]
    fn raw_codes_decode_to_hid_button_indices() {
        assert_eq!(wgi_button_index(0), Some(0));
        assert_eq!(wgi_button_index(13), Some(13));
        assert_eq!(wgi_button_index(1 << 16), None); // axis 0
        assert_eq!(wgi_button_index(2 << 16), None); // hat X
        assert_eq!(wgi_button_index(u32::MAX - 3), None); // synthetic D-pad up
        assert_eq!(iokit_button_index(0x0009_0001), Some(0));
        assert_eq!(iokit_button_index(0x0009_000E), Some(13));
        assert_eq!(iokit_button_index(0x0009_0000), None);
        assert_eq!(iokit_button_index(0x0001_0030), None); // X axis
        assert_eq!(iokit_button_index(0x000C_0223), None); // consumer page
    }

    #[test]
    fn mixed_ports_keep_their_own_layouts() {
        let config = InputConfig::default();
        for (n64_port, modern_port) in [(0, 1), (1, 0)] {
            // N64 B is the button gilrs calls East. On a DualSense, East is
            // Circle, which the stock layout leaves unbound.
            let b = n64(N64PadModel::SwitchOnline, raw(&[0]), (0.0, 0.0));
            assert_eq!(resolve(b, n64_port, &config).0, N64Button::B.bit());
            let circle = modern(&[Button::East], (0.0, 0.0), (0.0, 0.0));
            assert_eq!(resolve(circle, modern_port, &config).0, 0);

            for (buttons, right, expected) in [
                (&[Button::West][..], (0.0, 0.0), N64Button::B),
                (&[Button::South], (0.0, 0.0), N64Button::A),
                (&[Button::LeftTrigger2], (0.0, 0.0), N64Button::Z),
                (&[], (0.0, 1.0), N64Button::CUp),
                (&[], (0.0, -1.0), N64Button::CDown),
                (&[], (-1.0, 0.0), N64Button::CLeft),
                (&[], (1.0, 0.0), N64Button::CRight),
            ] {
                let sample = modern(buttons, (0.0, 0.0), right);
                assert_eq!(
                    resolve(sample, modern_port, &config).0,
                    expected.bit(),
                    "{buttons:?} {right:?}"
                );
            }
        }
    }

    #[test]
    fn built_in_presets_for_modern_pads_do_not_reach_an_n64_pad() {
        let native = gamepad_map_for_builtin(BuiltInPreset::NsoN64);
        for preset in BuiltInPreset::ALL {
            let mut config = InputConfig::default();
            apply_builtin_preset_for_port(&mut config, 0, preset);
            for port in 1..4 {
                assert_eq!(config.effective_n64_pad_map_for_port(port), native);
            }
            // P2's DualSense still gets what it got before.
            assert_eq!(
                *config.effective_gamepad_map_for_port(1),
                gamepad_map_for_builtin(preset)
            );
        }
        // On its own port, Modern adds nothing an N64 pad needs, while the
        // shooter preset is a real choice: fire on ZR, aim on Z.
        let mut config = InputConfig::default();
        apply_builtin_preset_for_port(&mut config, 0, BuiltInPreset::Modern);
        assert_eq!(config.effective_n64_pad_map_for_port(0), native);
        apply_builtin_preset_for_port(&mut config, 0, BuiltInPreset::DualStickShooter);
        let zr = n64(N64PadModel::SwitchOnline, raw(&[10]), (0.0, 0.0));
        assert_eq!(resolve(zr, 0, &config).0, N64Button::Z.bit());
        let c_up = n64(N64PadModel::SwitchOnline, raw(&[2]), (0.0, 0.0));
        assert_eq!(resolve(c_up, 0, &config).0, N64Button::CUp.bit());
    }

    #[test]
    fn explicit_bindings_win_and_are_never_rewritten() {
        let mut config = InputConfig {
            persist: false,
            ..InputConfig::default()
        };
        let pad = |indices: &[u8]| n64(N64PadModel::SwitchOnline, raw(indices), (0.0, 0.0));

        // P1 swaps A and B, and puts C-Left on the C-Up button.
        config.remap_pad_swap_for_port(0, N64Button::A, Button::West);
        config.bind_pad_for_port(0, N64Button::CLeft, Button::North);
        let saved = config.gamepad.clone();
        assert_eq!(resolve(pad(&[0]), 0, &config).0, N64Button::A.bit());
        assert_eq!(resolve(pad(&[1]), 0, &config).0, N64Button::B.bit());
        assert_eq!(resolve(pad(&[2]), 0, &config).0, N64Button::CLeft.bit());
        assert_eq!(resolve(pad(&[3]), 0, &config).0, 0);
        assert_eq!(resolve(pad(&[8]), 0, &config).0, N64Button::CRight.bit());
        assert_eq!(config.gamepad, saved);

        // A P2 binding stays on P2, and an unbound button stays unbound.
        config.restore_defaults();
        config.bind_pad_for_port(1, N64Button::Z, Button::RightTrigger2);
        config.unbind_pad_for_port(1, N64Button::L);
        assert!(config.port_gamepads.contains_key(&PlayerPort::P2));
        assert_eq!(resolve(pad(&[10]), 1, &config).0, N64Button::Z.bit());
        assert_eq!(resolve(pad(&[6]), 1, &config).0, 0);
        assert_eq!(resolve(pad(&[4]), 1, &config).0, 0);
        assert_eq!(resolve(pad(&[6]), 0, &config).0, N64Button::Z.bit());

        // A per-game binding applies to that game alone.
        config.restore_defaults();
        config.set_active_game(Some("a".repeat(64)));
        config.enable_active_game_profile();
        config.bind_pad_for_port(0, N64Button::B, Button::RightTrigger2);
        assert_eq!(resolve(pad(&[10]), 0, &config).0, N64Button::B.bit());
        config.set_active_game(None);
        assert_eq!(resolve(pad(&[10]), 0, &config).0, 0);
        assert_eq!(resolve(pad(&[0]), 0, &config).0, N64Button::B.bit());
    }

    #[test]
    fn swaps_match_the_drawing_from_every_preset() {
        let hosts: Vec<Button> = CONTROLS
            .into_iter()
            .filter_map(gilrs_button_from_physical)
            .collect();
        let owner = |map: &BTreeMap<N64Button, Button>, host| {
            map.iter().find_map(|(&n64, &h)| (h == host).then_some(n64))
        };
        for preset in [None].into_iter().chain(BuiltInPreset::ALL.map(Some)) {
            for per_game in [false, true] {
                let mut start = InputConfig {
                    persist: false,
                    ..InputConfig::default()
                };
                if let Some(preset) = preset {
                    apply_builtin_preset_for_port(&mut start, 0, preset);
                }
                if per_game {
                    start.set_active_game(Some("a".repeat(64)));
                    start.enable_active_game_profile();
                }
                for port in 0..2 {
                    let before = start.effective_n64_pad_map_for_port(port);
                    for &host in &hosts {
                        for target in N64Button::ALL {
                            let mut config = start.clone();
                            config.swap_pad_button_for_port(port, true, host, Some(target));
                            let after = config.effective_n64_pad_map_for_port(port);
                            let case = format!("{preset:?} {per_game} P{port} {host:?} {target:?}");
                            assert_eq!(after.get(&target), Some(&host), "{case}");
                            let (previous, displaced) =
                                (owner(&before, host), before.get(&target).copied());
                            for n64 in N64Button::ALL {
                                if n64 == target {
                                    continue;
                                }
                                let expected = if previous == Some(n64) {
                                    displaced
                                } else {
                                    before.get(&n64).copied()
                                };
                                let refilled = expected.is_none() && native_c(n64) == displaced;
                                if !refilled {
                                    assert_eq!(
                                        after.get(&n64).copied(),
                                        expected,
                                        "{case} {n64:?}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn native_c(n64: N64Button) -> Option<Button> {
        matches!(
            n64,
            N64Button::CUp | N64Button::CDown | N64Button::CLeft | N64Button::CRight
        )
        .then(|| gamepad_map_for_builtin(BuiltInPreset::NsoN64)[&n64])
    }

    #[test]
    fn a_swap_leaves_modern_pads_on_the_same_map_alone() {
        let mut config = InputConfig {
            persist: false,
            ..InputConfig::default()
        };
        apply_builtin_preset_for_port(&mut config, 0, BuiltInPreset::Modern);
        config.swap_pad_button_for_port(0, true, Button::LeftTrigger2, Some(N64Button::L));
        let mut modern = gamepad_map_for_builtin(BuiltInPreset::Modern);
        modern.insert(N64Button::L, Button::LeftTrigger2);
        modern.insert(N64Button::Z, Button::LeftTrigger);
        assert_eq!(config.gamepad, modern);

        // Clearing C-Up cannot silence the hardware button behind it.
        config.restore_defaults();
        config.swap_pad_button_for_port(0, true, Button::North, None);
        assert_eq!(config.gamepad, InputConfig::default().gamepad);
        config.swap_pad_button_for_port(0, true, Button::LeftTrigger, None);
        assert!(!config.gamepad.contains_key(&N64Button::L));
    }

    #[test]
    fn a_digital_sdl_override_gets_the_n64_layout_too() {
        let digital = PadKind::Named {
            layout: super::super::Layout::DigitalC,
            n64: true,
        };
        let pad = |button| {
            let raw = RawSnapshot {
                named: super::super::named_buttons(|b| b == button),
                ..RawSnapshot::default()
            };
            PadSample::new(digital, raw, (0.0, 0.0))
        };
        let mut config = InputConfig::default();
        apply_builtin_preset_for_port(&mut config, 0, BuiltInPreset::Modern);
        for (button, n64) in [
            (Button::West, N64Button::B),
            (Button::North, N64Button::CUp),
            (Button::East, N64Button::CDown),
            (Button::LeftThumb, N64Button::CLeft),
            (Button::RightThumb, N64Button::CRight),
        ] {
            assert_eq!(resolve(pad(button), 0, &config).0, n64.bit(), "{button:?}");
        }
        assert_eq!(digital.ui_nav(Button::West), Some(GamepadNavEvent::Back));
        assert_eq!(digital.ui_nav(Button::East), None);
        assert!(pad(Button::West).menu_button_held());
        // Without a West button, East is the B that gilrs names.
        let two_face = PadKind::Named {
            layout: super::super::Layout::N64,
            n64: true,
        };
        assert_eq!(two_face.ui_nav(Button::East), Some(GamepadNavEvent::Back));
    }

    #[test]
    fn a_real_octagonal_gate_is_not_projected_again() {
        let mut config = InputConfig::default();
        let pad = |x, y| n64(N64PadModel::SwitchOnline, RawSnapshot::default(), (x, y));
        let stick = |sample, config: &InputConfig| {
            let (_, x, y) = resolve(sample, 0, config);
            (x, y)
        };
        for (raw, expected) in [
            ((1.0, 0.0), (80, 0)),
            ((0.0, -1.0), (0, -80)),
            ((0.85, 0.85), (68, 68)),
            ((-0.85, 0.85), (-68, 68)),
            ((1.0, 1.0), (68, 68)),
            ((0.1, 0.1), (0, 0)),
            ((f32::NAN, 0.0), (0, 0)),
        ] {
            assert_eq!(stick(pad(raw.0, raw.1), &config), expected, "{raw:?}");
        }

        // Halfway to a notch is halfway, which projection would overshoot.
        config.deadzone = 0.0;
        assert_eq!(stick(pad(0.425, 0.425), &config), (34, 34));
        assert_eq!(stick(pad(0.5, 0.0), &config), (40, 0));
        let round = modern(&[], (0.425, 0.425), (0.0, 0.0));
        assert_eq!(stick(round, &config), (41, 41));

        // A round stick still reaches the notches, and only it follows the
        // player's setting.
        config.deadzone = 0.15;
        let d = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(stick(modern(&[], (d, d), (0.0, 0.0)), &config), (68, 68));
        config.octagonal_gate = false;
        assert_eq!(stick(modern(&[], (d, d), (0.0, 0.0)), &config), (57, 57));
        assert_eq!(stick(pad(0.85, 0.85), &config), (68, 68));
    }

    #[test]
    fn menus_open_from_home_or_a_held_chord() {
        let config = InputConfig::default();
        let model = N64PadModel::SwitchOnline;
        let home = model.held(&raw(&[12]));
        assert_eq!(newly_pressed(home, 0).collect::<Vec<_>>(), [Button::Mode]);
        assert_eq!(newly_pressed(home, home).count(), 0);

        // Every adapter has L and Start, including the ones without Home.
        for row in rows() {
            let hold = |keys: &[&str]| {
                let raw = keys.iter().fold(RawSnapshot::default(), |sum, key| {
                    let next = press(&row, key).unwrap();
                    RawSnapshot {
                        raw: sum.raw | next.raw,
                        named: sum.named | next.named,
                        ..sum
                    }
                });
                n64(row.model, raw, (0.0, 0.0))
            };
            let r = n64_keys(&row)[5].1;
            assert!(
                hold(&["leftshoulder", "start"]).menu_chord(),
                "{}",
                row.label
            );
            assert!(!hold(&["leftshoulder", "start", r]).menu_chord());
            assert!(!hold(&["start"]).menu_chord());
            assert!(!hold(&["leftshoulder"]).menu_chord());
            // The game still sees both buttons until the hold completes.
            assert_eq!(
                resolve(hold(&["leftshoulder", "start"]), 0, &config).0,
                N64Button::L.bit() | N64Button::Start.bit()
            );
        }
        let bumper = modern(
            &[Button::LeftTrigger, Button::Start],
            (0.0, 0.0),
            (0.0, 0.0),
        );
        assert!(!bumper.menu_chord());

        let mut tracker = UiNavTracker::default();
        let now = Instant::now();
        assert!(!tracker.update_chord(true, now));
        assert!(!tracker.update_chord(true, now + OVERLAY_CHORD_HOLD - Duration::from_millis(1)));
        assert!(tracker.update_chord(true, now + OVERLAY_CHORD_HOLD));
    }

    #[test]
    fn menu_navigation_follows_the_printed_buttons() {
        let model = N64PadModel::SwitchOnline;
        for (index, expected) in [
            (1, Some(GamepadNavEvent::Activate)),
            (0, Some(GamepadNavEvent::Back)),
            (3, Some(GamepadNavEvent::Options)),
            (4, Some(GamepadNavEvent::PrevTab)),
            (5, Some(GamepadNavEvent::NextTab)),
            (7, None),
        ] {
            let pressed: Vec<_> = newly_pressed(model.held(&raw(&[index])), 0).collect();
            assert_eq!(pressed.len(), 1);
            assert_eq!(ui_nav(pressed[0]), expected, "b{index}");
        }
        // B closes the menu, so it must be let go before it reaches the game.
        assert!(n64(model, raw(&[0]), (0.0, 0.0)).menu_button_held());
        assert!(!n64(model, raw(&[6]), (0.0, 0.0)).menu_button_held());
    }

    #[test]
    fn the_visualizer_lights_the_control_that_was_pressed() {
        let config = InputConfig::default();
        let model = N64PadModel::SwitchOnline;
        for (index, label, button) in [
            (1, "A", N64Button::A),
            (0, "B", N64Button::B),
            (9, "Start", N64Button::Start),
            (6, "Z", N64Button::Z),
            (4, "L", N64Button::L),
            (5, "R", N64Button::R),
            (2, "C-Up", N64Button::CUp),
            (7, "C-Dn", N64Button::CDown),
            (3, "C-Lt", N64Button::CLeft),
            (8, "C-Rt", N64Button::CRight),
        ] {
            let sample = n64(model, raw(&[index]), (1.0, 0.0));
            let lit = CONTROLS
                .into_iter()
                .find(|control| control.bit() == sample.held)
                .unwrap();
            assert_eq!(ControllerProfile::NsoN64.glyph_label(lit), label);
            let (bits, x, y) = resolve(sample, 0, &config);
            let preview = build_owned_live_pad_preview(
                "N64 Controller",
                fn64_ui::couch::ControllerFamily::ClassicSixButton,
                true,
                fn64_ui::couch::ControllerPreset::ClassicSixButton,
                sample.left_stick,
                bits,
                StickTuning::for_pad(&config, true),
            );
            assert_eq!(preview.buttons_mask, button.bit());
            assert_eq!((preview.n64_stick_x, preview.n64_stick_y), (x, y));
            assert_eq!((x, y), (80, 0));
        }
        assert_eq!(c_stick(model.held(&raw(&[2, 3]))), (-1.0, 1.0));
        assert_eq!(c_stick(model.held(&raw(&[7, 8]))), (1.0, -1.0));
    }
}
