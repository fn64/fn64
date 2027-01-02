//! Non-destructive controller layout presets (`Classic 6-Button`,
//! `Modern Dual-Stick`, `Keyboard`) and ROM-hash-keyed per-game controller
//! profile persistence.
//!
//! Applies controller layout presets cleanly to either the active per-game
//! profile or global `InputConfig` without ever clobbering unrelated games'
//! profiles, `screenshot_key`, `fast_forward_key`, or persistence authority.

use std::collections::BTreeMap;

use fn64_ui::couch::{ControllerFamily, ControllerPreset, P1AccessoryChoice};
use fn64_ui::{
    BindingRowData, BuiltInPreset, ControlScope, ControllerProfile, ControlsInspectorSnapshot,
    CustomPresetSummary, PhysicalButton, PortControlsStatus, StickCalibration,
};
use gilrs::Button as GamepadButton;
use winit::keyboard::KeyCode;

use crate::gamepad::{physical_button_from_gilrs, Gamepads};
use crate::input_map::{
    format_key_code_label, InputConfig, N64Button, PlayerPort, RightStickConfig, StickDir,
    StoredControllerPreset,
};

/// Auto-select the recommended built-in genre preset from a detected profile.
pub const fn builtin_preset_for_profile(profile: ControllerProfile) -> BuiltInPreset {
    profile.default_preset()
}

/// Modern (Right Stick = C) gamepad map: South=A, West=B, LT/L2=Z, LB/L1=L,
/// RB/R1=R, Start=Start, D-Pad=D-Pad, C-buttons driven by Right Stick.
pub fn modern_gamepad_map() -> BTreeMap<N64Button, GamepadButton> {
    modern_dual_stick_gamepad_map()
}

/// Classic / Wrestling (Face + Shoulder C) gamepad map: all 4 C-buttons bound
/// to dedicated face/shoulder buttons so grappling/fighting games and 6-button
/// pads never require a right stick.
pub fn classic_wrestling_gamepad_map() -> BTreeMap<N64Button, GamepadButton> {
    classic_six_button_gamepad_map()
}

/// Dual-Stick Shooter gamepad map: Move on Left Stick, Aim & C-buttons on Right
/// Stick, Z fire on Right Trigger (RT/R2), R aim/zoom on Left Trigger (LT/L2).
pub fn dual_stick_shooter_gamepad_map() -> BTreeMap<N64Button, GamepadButton> {
    BTreeMap::from([
        (N64Button::A, GamepadButton::South),
        (N64Button::B, GamepadButton::West),
        (N64Button::Start, GamepadButton::Start),
        (N64Button::Z, GamepadButton::RightTrigger2),
        (N64Button::R, GamepadButton::LeftTrigger2),
        (N64Button::L, GamepadButton::LeftTrigger),
        (N64Button::DUp, GamepadButton::DPadUp),
        (N64Button::DDown, GamepadButton::DPadDown),
        (N64Button::DLeft, GamepadButton::DPadLeft),
        (N64Button::DRight, GamepadButton::DPadRight),
    ])
}

/// NSO / USB N64 1:1 native layout map.
pub fn nso_n64_gamepad_map() -> BTreeMap<N64Button, GamepadButton> {
    classic_six_button_gamepad_map()
}

/// Resolve the gamepad button map for any [`BuiltInPreset`].
pub fn gamepad_map_for_builtin(preset: BuiltInPreset) -> BTreeMap<N64Button, GamepadButton> {
    match preset {
        BuiltInPreset::Modern => modern_gamepad_map(),
        BuiltInPreset::ClassicWrestling => classic_wrestling_gamepad_map(),
        BuiltInPreset::DualStickShooter => dual_stick_shooter_gamepad_map(),
        BuiltInPreset::NsoN64 => nso_n64_gamepad_map(),
    }
}

/// Apply one of the 4 built-in presets to 0-based `port` (`0..4`).
///
/// Updates the active per-game profile for `port` (P1–P4) when a per-game
/// profile is active, or updates global bindings/per-port preset tracking.
pub fn apply_builtin_preset_for_port(
    config: &mut InputConfig,
    port: usize,
    preset: BuiltInPreset,
) {
    let legacy = preset.to_legacy_preset();
    let stored = StoredControllerPreset::from(legacy);
    let map = gamepad_map_for_builtin(preset);
    let preset_id = preset.id().to_owned();
    if port == 0 {
        if let Some(id) = config.active_game_id.clone() {
            if let Some(profile) = config.game_profiles.get_mut(&id) {
                profile.controller_preset = Some(stored);
                profile.active_preset_id = Some(preset_id.clone());
                profile.port_preset_ids.insert(PlayerPort::P1, preset_id);
                profile.gamepad = map;
                profile.gamepad_unbound.clear();
                for btn in N64Button::ALL {
                    if !profile.gamepad.contains_key(&btn) {
                        profile.gamepad_unbound.insert(btn);
                    }
                }
                profile.right_stick = Some(RightStickConfig::default());
                profile.octagonal_gate = Some(true);
                return;
            }
        }
        config.controller_preset = stored;
        config.active_preset_id = Some(preset_id.clone());
        config.port_preset_ids.insert(PlayerPort::P1, preset_id);
        config.gamepad = map;
        config.right_stick = RightStickConfig::default();
        config.octagonal_gate = true;
        return;
    }
    if let Some(player_port) = PlayerPort::from_zero_based(port) {
        if let Some(id) = config.active_game_id.clone() {
            if let Some(profile) = config.game_profiles.get_mut(&id) {
                profile.port_gamepads.insert(player_port, map);
                profile.port_preset_ids.insert(player_port, preset_id);
                return;
            }
        }
        config.port_gamepads.insert(player_port, map);
        config.port_preset_ids.insert(player_port, preset_id);
    }
}

/// Apply either a built-in preset or a saved custom user preset by its stable `id`.
/// Returns `true` when `id` matched a known preset.
pub fn apply_preset_by_id(config: &mut InputConfig, port: usize, id: &str) -> bool {
    if let Some(builtin) = BuiltInPreset::from_id(id) {
        apply_builtin_preset_for_port(config, port, builtin);
        return true;
    }
    let Some(custom) = config.custom_presets.iter().find(|p| p.id == id).cloned() else {
        return false;
    };
    let legacy = custom
        .base_preset
        .unwrap_or(BuiltInPreset::Modern)
        .to_legacy_preset();
    let stored = StoredControllerPreset::from(legacy);
    if port == 0 {
        if let Some(game_id) = config.active_game_id.clone() {
            if let Some(profile) = config.game_profiles.get_mut(&game_id) {
                profile.controller_preset = Some(stored);
                profile.active_preset_id = Some(custom.id.clone());
                profile
                    .port_preset_ids
                    .insert(PlayerPort::P1, custom.id.clone());
                profile.profile_override =
                    custom.profile.map(crate::input_map::ProfileOverride::Profile);
                if let Some(prof) = custom.profile {
                    profile.port_profile_overrides.insert(
                        PlayerPort::P1,
                        crate::input_map::ProfileOverride::Profile(prof),
                    );
                }
                profile.gamepad = custom.gamepad.clone();
                profile.gamepad_unbound.clear();
                for btn in N64Button::ALL {
                    if !profile.gamepad.contains_key(&btn) {
                        profile.gamepad_unbound.insert(btn);
                    }
                }
                if !custom.keyboard.is_empty() {
                    profile.keyboard = custom.keyboard.clone();
                    profile.keyboard_unbound.clear();
                }
                if !custom.keyboard_stick.is_empty() {
                    profile.keyboard_stick = custom.keyboard_stick.clone();
                    profile.keyboard_stick_unbound.clear();
                }
                profile.deadzone = Some(custom.deadzone);
                profile.octagonal_gate = Some(custom.octagonal_gate);
                profile.right_stick = Some(custom.right_stick);
                return true;
            }
        }
        config.controller_preset = stored;
        config.active_preset_id = Some(custom.id.clone());
        config
            .port_preset_ids
            .insert(PlayerPort::P1, custom.id.clone());
        if let Some(prof) = custom.profile {
            config.profile_overrides.insert(PlayerPort::P1, prof);
        }
        config.gamepad = custom.gamepad;
        if !custom.keyboard.is_empty() {
            config.keyboard = custom.keyboard;
        }
        if !custom.keyboard_stick.is_empty() {
            config.keyboard_stick = custom.keyboard_stick;
        }
        config.deadzone = custom.deadzone;
        config.octagonal_gate = custom.octagonal_gate;
        config.right_stick = custom.right_stick;
        return true;
    }
    if let Some(player_port) = PlayerPort::from_zero_based(port) {
        if let Some(game_id) = config.active_game_id.clone() {
            if let Some(profile) = config.game_profiles.get_mut(&game_id) {
                profile.port_gamepads.insert(player_port, custom.gamepad);
                profile
                    .port_preset_ids
                    .insert(player_port, custom.id.clone());
                if let Some(prof) = custom.profile {
                    profile.port_profile_overrides.insert(
                        player_port,
                        crate::input_map::ProfileOverride::Profile(prof),
                    );
                }
                return true;
            }
        }
        config.port_gamepads.insert(player_port, custom.gamepad);
        config.port_preset_ids.insert(player_port, custom.id);
        if let Some(prof) = custom.profile {
            config.profile_overrides.insert(player_port, prof);
        }
        return true;
    }
    false
}

/// Format a physical gamepad button using the detected/selected [`ControllerProfile`].
pub fn format_pad_button_for_profile(
    profile: ControllerProfile,
    button: GamepadButton,
) -> &'static str {
    match physical_button_from_gilrs(button) {
        Some(phys) => profile.glyph_label(phys),
        None => "Btn",
    }
}

/// Owned backing storage for a borrowed [`ControlsInspectorSnapshot`].
pub struct OwnedControlsInspector {
    pub selected_port: u8,
    pub port_names: [Option<String>; 4],
    pub port_connected: [bool; 4],
    pub port_detected: [ControllerProfile; 4],
    pub port_effective: [ControllerProfile; 4],
    pub port_is_auto: [bool; 4],
    pub port_rumble_ready: [bool; 4],
    pub port_guest_motor: [bool; 4],
    pub port_test_rumble: [bool; 4],
    pub scope: ControlScope,
    pub game_title: Option<String>,
    pub can_use_per_game: bool,
    pub has_game_override: bool,
    pub active_preset_id: String,
    pub global_preset_label: String,
    pub custom_presets: Vec<(String, String, usize, String)>,
    pub key_labels: [Option<String>; 14],
    pub pad_buttons: [Option<PhysicalButton>; 14],
    pub pad_fallbacks: [Option<String>; 14],
    pub stick_key_labels: [Option<String>; 4],
    pub raw_stick: (f32, f32),
    pub n64_stick: (i8, i8),
    pub raw_right_stick: (f32, f32),
    pub live_n64_buttons: u16,
    pub live_physical_buttons: u32,
    pub deadzone: f32,
    pub octagonal_gate: bool,
    pub calibration: StickCalibration,
    pub pak_choice: P1AccessoryChoice,
    pub pak_active: P1AccessoryChoice,
    pub pak_restart_required: bool,
    pub pak_locked_reason: Option<String>,
    pub rumble_enabled: bool,
    pub right_stick_threshold_percent: u8,
    pub status_notice: Option<String>,
}

impl OwnedControlsInspector {
    /// Borrow a [`ControlsInspectorSnapshot`] backed by `self` and `custom_buf`.
    pub fn as_snapshot<'a>(
        &'a self,
        custom_buf: &'a mut Vec<CustomPresetSummary<'a>>,
    ) -> ControlsInspectorSnapshot<'a> {
        custom_buf.clear();
        custom_buf.extend(self.custom_presets.iter().map(|(id, name, count, sub)| {
            CustomPresetSummary {
                id: id.as_str(),
                name: name.as_str(),
                bind_count: *count,
                subtitle: sub.as_str(),
            }
        }));
        let ports = std::array::from_fn(|i| PortControlsStatus {
            port: (i + 1) as u8,
            connected: self.port_connected[i],
            device_name: self.port_names[i].as_deref(),
            detected_profile: self.port_detected[i],
            effective_profile: self.port_effective[i],
            profile_is_auto: self.port_is_auto[i],
            rumble_ready: self.port_rumble_ready[i],
            guest_motor_active: self.port_guest_motor[i],
            test_rumble_active: self.port_test_rumble[i],
        });
        let bindings = std::array::from_fn(|i| BindingRowData {
            button: fn64_ui::N64Button::ALL[i],
            key_label: self.key_labels[i].as_deref(),
            pad_button: self.pad_buttons[i],
            pad_fallback_label: self.pad_fallbacks[i].as_deref(),
        });
        let stick_key_labels = std::array::from_fn(|i| self.stick_key_labels[i].as_deref());
        ControlsInspectorSnapshot {
            selected_port: self.selected_port,
            ports,
            scope: self.scope,
            game_title: self.game_title.as_deref(),
            can_use_per_game: self.can_use_per_game,
            has_game_override: self.has_game_override,
            active_preset_id: self.active_preset_id.as_str(),
            global_preset_label: self.global_preset_label.as_str(),
            custom_presets: custom_buf.as_slice(),
            bindings,
            stick_key_labels,
            raw_stick: self.raw_stick,
            n64_stick: self.n64_stick,
            raw_right_stick: self.raw_right_stick,
            live_n64_buttons: self.live_n64_buttons,
            live_physical_buttons: self.live_physical_buttons,
            deadzone: self.deadzone,
            octagonal_gate: self.octagonal_gate,
            calibration: self.calibration,
            pak_choice: self.pak_choice,
            pak_active: self.pak_active,
            pak_restart_required: self.pak_restart_required,
            pak_locked_reason: self.pak_locked_reason.as_deref(),
            rumble_enabled: self.rumble_enabled,
            right_stick_threshold_percent: self.right_stick_threshold_percent,
            status_notice: self.status_notice.as_deref(),
        }
    }
}

/// The physical control the drawing labels with each N64 button. An unbound C
/// direction is on the right stick.
fn drawn_pad_buttons(map: &BTreeMap<N64Button, GamepadButton>) -> [Option<PhysicalButton>; 14] {
    N64Button::ALL.map(|btn| {
        if let Some(&gilrs_btn) = map.get(&btn) {
            return physical_button_from_gilrs(gilrs_btn);
        }
        match btn {
            N64Button::CUp => Some(PhysicalButton::RightStickUp),
            N64Button::CDown => Some(PhysicalButton::RightStickDown),
            N64Button::CLeft => Some(PhysicalButton::RightStickLeft),
            N64Button::CRight => Some(PhysicalButton::RightStickRight),
            _ => None,
        }
    })
}

/// Build a full [`OwnedControlsInspector`] snapshot from live shell state.
#[allow(clippy::too_many_arguments)]
pub fn build_controls_inspector(
    config: &InputConfig,
    gamepads: &Gamepads,
    selected_port: usize,
    game_title: Option<&str>,
    pak_choice: P1AccessoryChoice,
    pak_active: P1AccessoryChoice,
    pak_locked_reason: Option<&str>,
    status_notice: Option<&str>,
) -> OwnedControlsInspector {
    let port_idx = selected_port.min(3);
    let now = std::time::Instant::now();
    let hw_reports = gamepads.port_hardware_reports(now);

    let mut port_names: [Option<String>; 4] = Default::default();
    let mut port_connected = [false; 4];
    let mut port_detected = [ControllerProfile::Keyboard; 4];
    let mut port_effective = [ControllerProfile::Keyboard; 4];
    let mut port_is_auto = [true; 4];
    let mut port_rumble_ready = [false; 4];
    let mut port_guest_motor = [false; 4];
    let mut port_test_rumble = [false; 4];

    for i in 0..4 {
        let rep = &hw_reports[i];
        port_connected[i] = rep.gamepad_connected;
        port_names[i] = if rep.gamepad_connected {
            rep.device_name.clone()
        } else {
            None
        };
        let detected = gamepads.port_detected_profile(i);
        port_detected[i] = detected;
        let override_prof = config.effective_profile_override(i);
        port_is_auto[i] = override_prof.is_none();
        port_effective[i] = override_prof.unwrap_or(detected);
        port_rumble_ready[i] = rep.host_haptic_support.can_test();
        port_guest_motor[i] = rep.guest_motor_active;
        port_test_rumble[i] = rep.test_rumble_active;
    }

    let eff_kb = config.effective_keyboard();
    let eff_stick = config.effective_keyboard_stick();
    let eff_pad = config.pad_map_for_port(port_idx, gamepads.uses_n64_map(port_idx));

    let key_labels = std::array::from_fn(|i| {
        let btn = N64Button::ALL[i];
        eff_kb.get(&btn).map(|&code| format_key_code_label(code))
    });
    let pad_buttons = drawn_pad_buttons(&eff_pad);
    let pad_fallbacks = std::array::from_fn(|i| {
        let btn = N64Button::ALL[i];
        if eff_pad.contains_key(&btn) {
            None
        } else {
            match btn {
                N64Button::CUp => Some("RS Up".to_owned()),
                N64Button::CDown => Some("RS Dn".to_owned()),
                N64Button::CLeft => Some("RS Lt".to_owned()),
                N64Button::CRight => Some("RS Rt".to_owned()),
                _ => None,
            }
        }
    });
    let stick_key_labels = std::array::from_fn(|i| {
        let dir = StickDir::ALL[i];
        eff_stick.get(&dir).map(|&code| format_key_code_label(code))
    });

    let raw_stick = gamepads.raw_stick_for_port(port_idx);
    let raw_right_stick = gamepads.raw_right_stick_for_port(port_idx);
    let (live_n64_buttons, sx, sy) = gamepads.resolve_port(port_idx, config);
    let live_physical_buttons = gamepads.live_physical_buttons_for_port(port_idx);

    let custom_presets = config
        .custom_presets
        .iter()
        .map(|p| {
            let count = p.bind_count();
            let sub = format!("Custom · {count} binds");
            (p.id.clone(), p.name.clone(), count, sub)
        })
        .collect();

    let can_use_per_game = config.active_game_id().is_some();
    let has_game_override = config.has_active_game_profile();
    let scope = if has_game_override {
        ControlScope::PerGame
    } else {
        ControlScope::Global
    };

    let global_preset_id = config.global_active_preset_id_for_port(port_idx);
    let global_preset_label = if let Some(builtin) = BuiltInPreset::from_id(&global_preset_id) {
        builtin.one_pad_title().to_owned()
    } else if let Some(custom) = config.custom_presets.iter().find(|p| p.id == global_preset_id) {
        custom.name.clone()
    } else {
        BuiltInPreset::Modern.one_pad_title().to_owned()
    };

    OwnedControlsInspector {
        selected_port: (port_idx + 1) as u8,
        port_names,
        port_connected,
        port_detected,
        port_effective,
        port_is_auto,
        port_rumble_ready,
        port_guest_motor,
        port_test_rumble,
        scope,
        game_title: game_title.map(str::to_owned),
        can_use_per_game,
        has_game_override,
        active_preset_id: config.effective_active_preset_id_for_port(port_idx),
        global_preset_label,
        custom_presets,
        key_labels,
        pad_buttons,
        pad_fallbacks,
        stick_key_labels,
        raw_stick,
        n64_stick: (sx, sy),
        raw_right_stick,
        live_n64_buttons,
        live_physical_buttons,
        deadzone: config.effective_deadzone(),
        octagonal_gate: config.effective_octagonal_gate(),
        calibration: gamepads.sticks.status(),
        pak_choice,
        pak_active,
        pak_restart_required: pak_choice != pak_active,
        pak_locked_reason: pak_locked_reason.map(str::to_owned),
        rumble_enabled: config.effective_rumble_enabled(),
        right_stick_threshold_percent: (config.effective_right_stick().threshold * 100.0).round()
            as u8,
        status_notice: status_notice.map(str::to_owned),
    }
}

/// Auto-select the recommended curated preset from P1's detected hardware family.
pub const fn preset_for_family(family: ControllerFamily) -> ControllerPreset {
    match family {
        ControllerFamily::ClassicSixButton => ControllerPreset::ClassicSixButton,
        ControllerFamily::StandardAbxy
        | ControllerFamily::ShapeButtons
        | ControllerFamily::InvertedAbxy
        | ControllerFamily::Generic => ControllerPreset::ModernDualStick,
        ControllerFamily::Unknown => ControllerPreset::Keyboard,
    }
}

/// 1:1 six-button classic layout: face A/B, dedicated digital C-buttons,
/// L2/ZL -> Z-trigger, L1/R1 shoulders, D-Pad, and Start.
pub fn classic_six_button_gamepad_map() -> BTreeMap<N64Button, GamepadButton> {
    BTreeMap::from([
        (N64Button::A, GamepadButton::South),
        (N64Button::B, GamepadButton::West),
        (N64Button::Start, GamepadButton::Start),
        (N64Button::Z, GamepadButton::LeftTrigger2),
        (N64Button::L, GamepadButton::LeftTrigger),
        (N64Button::R, GamepadButton::RightTrigger),
        (N64Button::CUp, GamepadButton::North),
        (N64Button::CDown, GamepadButton::East),
        (N64Button::CLeft, GamepadButton::LeftThumb),
        (N64Button::CRight, GamepadButton::RightThumb),
        (N64Button::DUp, GamepadButton::DPadUp),
        (N64Button::DDown, GamepadButton::DPadDown),
        (N64Button::DLeft, GamepadButton::DPadLeft),
        (N64Button::DRight, GamepadButton::DPadRight),
    ])
}

/// Modern dual-stick layout: right stick drives all four C-buttons via
/// [`RightStickConfig`], the two spare face buttons (`East` and `North`) also
/// drive `C-Down` and `C-Left` out of the box alongside the right stick,
/// L2/ZL drives Z-trigger, face South/West drive A/B, bumpers drive L/R, and
/// D-Pad maps 1:1.
pub fn modern_dual_stick_gamepad_map() -> BTreeMap<N64Button, GamepadButton> {
    BTreeMap::from([
        (N64Button::A, GamepadButton::South),
        (N64Button::B, GamepadButton::West),
        (N64Button::CDown, GamepadButton::East),
        (N64Button::CLeft, GamepadButton::North),
        (N64Button::Start, GamepadButton::Start),
        (N64Button::Z, GamepadButton::LeftTrigger2),
        (N64Button::L, GamepadButton::LeftTrigger),
        (N64Button::R, GamepadButton::RightTrigger),
        (N64Button::DUp, GamepadButton::DPadUp),
        (N64Button::DDown, GamepadButton::DPadDown),
        (N64Button::DLeft, GamepadButton::DPadLeft),
        (N64Button::DRight, GamepadButton::DPadRight),
    ])
}

/// Curated keyboard preset (`WASD` analog stick, `X`/`Z` face buttons,
/// `L-Shift` Z-trigger, `Q`/`E` shoulders, `IJKL` C-buttons, `TFGH` D-Pad).
pub fn default_keyboard_maps() -> (BTreeMap<N64Button, KeyCode>, BTreeMap<StickDir, KeyCode>) {
    let buttons = BTreeMap::from([
        (N64Button::A, KeyCode::KeyX),
        (N64Button::B, KeyCode::KeyZ),
        (N64Button::Z, KeyCode::ShiftLeft),
        (N64Button::L, KeyCode::KeyQ),
        (N64Button::R, KeyCode::KeyE),
        (N64Button::Start, KeyCode::Enter),
        (N64Button::CUp, KeyCode::KeyI),
        (N64Button::CDown, KeyCode::KeyK),
        (N64Button::CLeft, KeyCode::KeyJ),
        (N64Button::CRight, KeyCode::KeyL),
        (N64Button::DUp, KeyCode::KeyT),
        (N64Button::DDown, KeyCode::KeyG),
        (N64Button::DLeft, KeyCode::KeyF),
        (N64Button::DRight, KeyCode::KeyH),
    ]);
    let stick = BTreeMap::from([
        (StickDir::Up, KeyCode::KeyW),
        (StickDir::Down, KeyCode::KeyS),
        (StickDir::Left, KeyCode::KeyA),
        (StickDir::Right, KeyCode::KeyD),
    ]);
    (buttons, stick)
}

/// Apply a controller preset to `config` without destroying unrelated
/// per-game profiles, `screenshot_key`, `fast_forward_key`, or persistence flags.
///
/// When a per-game profile is active for the running ROM, writes the preset
/// exclusively into that ROM's profile; otherwise updates global bindings.
pub fn apply_controller_preset(config: &mut InputConfig, preset: ControllerPreset) {
    let stored = StoredControllerPreset::from(preset);
    let preset_id = BuiltInPreset::from_legacy_preset(preset).id().to_owned();
    if let Some(id) = config.active_game_id.clone() {
        if let Some(profile) = config.game_profiles.get_mut(&id) {
            profile.controller_preset = Some(stored);
            profile.active_preset_id = Some(preset_id);
            match preset {
                ControllerPreset::ClassicSixButton => {
                    profile.gamepad_unbound.clear();
                    profile.gamepad = classic_six_button_gamepad_map();
                    profile.octagonal_gate = Some(true);
                }
                ControllerPreset::ModernDualStick => {
                    profile.gamepad = modern_dual_stick_gamepad_map();
                    profile.gamepad_unbound.clear();
                    for c_btn in [N64Button::CUp, N64Button::CRight] {
                        profile.gamepad_unbound.insert(c_btn);
                    }
                    profile.right_stick = Some(RightStickConfig::default());
                    profile.octagonal_gate = Some(true);
                }
                ControllerPreset::Keyboard => {
                    let (kb, stick) = default_keyboard_maps();
                    profile.keyboard_unbound.clear();
                    profile.keyboard_stick_unbound.clear();
                    profile.keyboard = kb;
                    profile.keyboard_stick = stick;
                }
            }
            return;
        }
    }

    config.controller_preset = stored;
    config.active_preset_id = Some(preset_id);
    match preset {
        ControllerPreset::ClassicSixButton => {
            config.gamepad = classic_six_button_gamepad_map();
            config.octagonal_gate = true;
        }
        ControllerPreset::ModernDualStick => {
            config.gamepad = modern_dual_stick_gamepad_map();
            config.right_stick = RightStickConfig::default();
            config.octagonal_gate = true;
        }
        ControllerPreset::Keyboard => {
            let (kb, stick) = default_keyboard_maps();
            config.keyboard = kb;
            config.keyboard_stick = stick;
        }
    }
}

/// Activate `rom_sha256` on `config` and report whether a persisted per-game
/// profile already exists for that ROM hash.
pub fn load_rom_profile(config: &mut InputConfig, rom_sha256: &str) -> bool {
    config.load_game_profile_for_rom(rom_sha256).is_some()
}

/// Ensure a per-game profile exists for `rom_sha256` and save `input.toml`.
pub fn save_rom_profile(config: &mut InputConfig, rom_sha256: &str) -> bool {
    config.save_game_profile_for_rom(rom_sha256)
}

/// One-click Reset to Preset for the active scope (either the active ROM's
/// per-game profile or global bindings): clears custom remaps and restores the
/// specified preset's bindings and default deadzone without touching other ROMs.
pub fn reset_to_preset(config: &mut InputConfig, preset: ControllerPreset) {
    if let Some(id) = config.active_game_id.clone() {
        if let Some(profile) = config.game_profiles.get_mut(&id) {
            profile.keyboard.clear();
            profile.keyboard_unbound.clear();
            profile.keyboard_stick.clear();
            profile.keyboard_stick_unbound.clear();
            profile.gamepad.clear();
            profile.gamepad_unbound.clear();
            profile.deadzone = Some(0.15);
            profile.stick_sensitivity = Some(1.0);
            profile.right_stick = Some(RightStickConfig::default());
        }
    } else {
        config.deadzone = 0.15;
        config.stick_sensitivity = 1.0;
        config.right_stick = RightStickConfig::default();
    }
    apply_controller_preset(config, preset);
}

/// One-click Reset to Preset for a specific ROM hash, persisting the updated
/// profile cleanly while keeping every other ROM's profile untouched.
pub fn reset_rom_profile_to_preset(
    config: &mut InputConfig,
    rom_sha256: &str,
    preset: ControllerPreset,
) -> bool {
    config.set_active_game(Some(rom_sha256.to_owned()));
    if config.enable_active_game_profile().is_none() {
        return false;
    }
    reset_to_preset(config, preset);
    config.try_save()
}

/// Apply a controller preset to 0-based `port` (`0..4`). Port 0 updates the
/// primary global or per-game profile; ports 1..3 update their sparse
/// `port_gamepads` map without disturbing Port 1.
pub fn apply_controller_preset_for_port(
    config: &mut InputConfig,
    port: usize,
    preset: ControllerPreset,
) {
    if port == 0 {
        apply_controller_preset(config, preset);
        return;
    }
    let Some(player_port) = PlayerPort::from_zero_based(port) else {
        return;
    };
    match preset {
        ControllerPreset::ClassicSixButton => {
            let map = classic_six_button_gamepad_map();
            let id = BuiltInPreset::ClassicWrestling.id().to_owned();
            if let Some(game_id) = config.active_game_id.clone() {
                if let Some(profile) = config.game_profiles.get_mut(&game_id) {
                    profile.port_gamepads.insert(player_port, map);
                    profile.port_preset_ids.insert(player_port, id);
                    return;
                }
            }
            config.port_gamepads.insert(player_port, map);
            config.port_preset_ids.insert(player_port, id);
        }
        ControllerPreset::ModernDualStick => {
            let map = modern_dual_stick_gamepad_map();
            let id = BuiltInPreset::Modern.id().to_owned();
            if let Some(game_id) = config.active_game_id.clone() {
                if let Some(profile) = config.game_profiles.get_mut(&game_id) {
                    profile.port_gamepads.insert(player_port, map);
                    profile.port_preset_ids.insert(player_port, id);
                    return;
                }
            }
            config.port_gamepads.insert(player_port, map);
            config.port_preset_ids.insert(player_port, id);
        }
        ControllerPreset::Keyboard => {
            let (kb, stick) = default_keyboard_maps();
            config.keyboard = kb;
            config.keyboard_stick = stick;
        }
    }
}

/// Build display binding labels for all 14 N64 buttons on 0-based `port` (`0..4`).
pub fn build_binding_labels_for_port(
    config: &InputConfig,
    port: usize,
    prefer_gamepad: bool,
) -> [(fn64_ui::N64Button, String); 14] {
    std::array::from_fn(|idx| {
        let button = N64Button::ALL[idx];
        (
            button.to_ui(),
            config.binding_label_for_button_on_port(port, button, prefer_gamepad),
        )
    })
}

/// Build display binding labels for all 14 N64 buttons in canonical UI order.
pub fn build_binding_labels(
    config: &InputConfig,
    prefer_gamepad: bool,
) -> [(fn64_ui::N64Button, String); 14] {
    build_binding_labels_for_port(config, 0, prefer_gamepad)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_map::{BindTarget, BTN_A, BTN_B, BTN_Z};

    #[test]
    fn auto_preset_selection_matches_every_controller_family() {
        assert_eq!(
            preset_for_family(ControllerFamily::ClassicSixButton),
            ControllerPreset::ClassicSixButton
        );
        assert_eq!(
            preset_for_family(ControllerFamily::StandardAbxy),
            ControllerPreset::ModernDualStick
        );
        assert_eq!(
            preset_for_family(ControllerFamily::ShapeButtons),
            ControllerPreset::ModernDualStick
        );
        assert_eq!(
            preset_for_family(ControllerFamily::InvertedAbxy),
            ControllerPreset::ModernDualStick
        );
        assert_eq!(
            preset_for_family(ControllerFamily::Generic),
            ControllerPreset::ModernDualStick
        );
        assert_eq!(
            preset_for_family(ControllerFamily::Unknown),
            ControllerPreset::Keyboard
        );
    }

    #[test]
    fn a_fresh_profile_draws_the_c_buttons_of_the_pad_in_use() {
        use PhysicalButton as P;
        const C_BUTTONS: [N64Button; 4] = [
            N64Button::CUp,
            N64Button::CDown,
            N64Button::CLeft,
            N64Button::CRight,
        ];
        let drawn = |config: &InputConfig, port, n64_pad| {
            drawn_pad_buttons(&config.pad_map_for_port(port, n64_pad))
        };
        let row = |buttons: [Option<P>; 14], n64: N64Button| {
            buttons[N64Button::ALL.iter().position(|b| *b == n64).unwrap()]
        };

        let fresh = InputConfig::default();
        for port in 0..4 {
            let n64 = drawn(&fresh, port, true);
            assert_eq!(n64, BuiltInPreset::NsoN64.preview_pad_buttons());
            assert!(n64.iter().all(Option::is_some));
            let dualsense = drawn(&fresh, port, false);
            assert_eq!(
                C_BUTTONS.map(|c| row(dualsense, c)),
                [
                    Some(P::RightStickUp),
                    Some(P::RightStickDown),
                    Some(P::RightStickLeft),
                    Some(P::RightStickRight),
                ]
            );
        }

        // Modern's spare face buttons are drawn on a DualSense alone.
        let mut modern = InputConfig::default();
        apply_builtin_preset_for_port(&mut modern, 0, BuiltInPreset::Modern);
        assert_eq!(
            drawn(&modern, 0, true),
            BuiltInPreset::NsoN64.preview_pad_buttons()
        );
        assert_eq!(
            drawn(&modern, 0, false),
            BuiltInPreset::Modern.preview_pad_buttons()
        );
    }

    #[test]
    fn no_hardware_leaves_every_port_on_the_stored_map() {
        let gamepads = Gamepads::without_hardware();
        assert!((0..4).all(|port| !gamepads.uses_n64_map(port)));
    }

    #[test]
    fn classic_modern_and_keyboard_presets_apply_cleanly_without_destroying_other_state() {
        let rom_other = "1".repeat(64);
        let mut cfg = InputConfig::default();
        cfg.persist = false;
        cfg.screenshot_key = Some(KeyCode::F10);
        cfg.set_active_game(Some(rom_other.clone()));
        cfg.enable_active_game_profile();
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::KeyV);
        cfg.set_active_game(None);

        // Apply ClassicSixButton: all 4 C-buttons are mapped 1:1 on gamepad.
        apply_controller_preset(&mut cfg, ControllerPreset::ClassicSixButton);
        assert_eq!(
            cfg.effective_controller_preset(),
            ControllerPreset::ClassicSixButton
        );
        let classic = cfg.effective_gamepad_map_for_port(0);
        assert_eq!(classic.get(&N64Button::A), Some(&GamepadButton::South));
        assert_eq!(classic.get(&N64Button::Z), Some(&GamepadButton::LeftTrigger2));
        assert_eq!(classic.get(&N64Button::CUp), Some(&GamepadButton::North));
        assert_eq!(classic.get(&N64Button::CDown), Some(&GamepadButton::East));
        assert_eq!(classic.get(&N64Button::CLeft), Some(&GamepadButton::LeftThumb));
        assert_eq!(classic.get(&N64Button::CRight), Some(&GamepadButton::RightThumb));

        // Switch to ModernDualStick: C-Up and C-Right remain right-stick driven,
        // East/North bind C-Down and C-Left alongside the right stick, L2/ZL
        // stays Z-trigger, and unrelated settings remain intact.
        apply_controller_preset(&mut cfg, ControllerPreset::ModernDualStick);
        assert_eq!(
            cfg.effective_controller_preset(),
            ControllerPreset::ModernDualStick
        );
        let modern = cfg.effective_gamepad_map_for_port(0);
        assert_eq!(modern.get(&N64Button::Z), Some(&GamepadButton::LeftTrigger2));
        assert!(!modern.contains_key(&N64Button::CUp));
        assert_eq!(modern.get(&N64Button::CDown), Some(&GamepadButton::East));
        assert_eq!(modern.get(&N64Button::CLeft), Some(&GamepadButton::North));
        assert!(!modern.contains_key(&N64Button::CRight));

        // Corrupt keyboard bindings then apply Keyboard preset: restores clean keyboard layout.
        cfg.bind_key(BindTarget::Button(N64Button::A), KeyCode::KeyP);
        apply_controller_preset(&mut cfg, ControllerPreset::Keyboard);
        assert_eq!(cfg.effective_controller_preset(), ControllerPreset::Keyboard);
        assert_eq!(cfg.button_for_key(KeyCode::KeyX), Some(BTN_A));
        assert_eq!(cfg.button_for_key(KeyCode::KeyZ), Some(BTN_B));
        assert_eq!(cfg.button_for_key(KeyCode::ShiftLeft), Some(BTN_Z));

        // Unrelated state survived every preset switch untouched.
        assert!(!cfg.persist);
        assert_eq!(cfg.screenshot_key, Some(KeyCode::F10));
        cfg.set_active_game(Some(rom_other));
        assert_eq!(cfg.button_for_key(KeyCode::KeyV), Some(BTN_A));
    }

    #[test]
    fn per_game_profile_persists_by_rom_hash_and_resets_to_preset_in_one_click() {
        let dir = tempfile::tempdir().unwrap();
        let rom_a = "a".repeat(64);
        let rom_b = "b".repeat(64);

        let mut cfg = InputConfig::load_in(Some(dir.path()));
        assert!(!load_rom_profile(&mut cfg, &rom_a));

        // Create and save custom per-game overrides for ROM A.
        assert!(save_rom_profile(&mut cfg, &rom_a));
        apply_controller_preset(&mut cfg, ControllerPreset::ClassicSixButton);
        cfg.remap_pad_swap(N64Button::A, GamepadButton::East);
        cfg.set_deadzone_percent(22);
        assert!(save_rom_profile(&mut cfg, &rom_a));

        // Create an independent per-game profile for ROM B.
        assert!(save_rom_profile(&mut cfg, &rom_b));
        apply_controller_preset(&mut cfg, ControllerPreset::Keyboard);
        cfg.bind_key(BindTarget::Button(N64Button::Start), KeyCode::KeyM);
        assert!(save_rom_profile(&mut cfg, &rom_b));

        // Reload from disk and verify ROM A overrides persisted cleanly.
        let mut reloaded = InputConfig::load_in(Some(dir.path()));
        assert!(load_rom_profile(&mut reloaded, &rom_a));
        assert_eq!(
            reloaded.effective_controller_preset(),
            ControllerPreset::ClassicSixButton
        );
        assert_eq!(
            reloaded.effective_gamepad_map_for_port(0).get(&N64Button::A),
            Some(&GamepadButton::East)
        );
        assert_eq!(reloaded.effective_deadzone_percent(), 22);

        // One-click Reset to Preset restores ModernDualStick defaults for ROM A only.
        assert!(reset_rom_profile_to_preset(
            &mut reloaded,
            &rom_a,
            ControllerPreset::ModernDualStick
        ));
        let mut after_reset = InputConfig::load_in(Some(dir.path()));
        assert!(load_rom_profile(&mut after_reset, &rom_a));
        assert_eq!(
            after_reset.effective_controller_preset(),
            ControllerPreset::ModernDualStick
        );
        assert_eq!(
            after_reset
                .effective_gamepad_map_for_port(0)
                .get(&N64Button::A),
            Some(&GamepadButton::South)
        );
        assert!(
            !after_reset
                .effective_gamepad_map_for_port(0)
                .contains_key(&N64Button::CUp)
        );
        assert_eq!(after_reset.effective_deadzone_percent(), 15);

        // ROM B was completely untouched by ROM A's reset.
        assert!(load_rom_profile(&mut after_reset, &rom_b));
        assert_eq!(
            after_reset.effective_controller_preset(),
            ControllerPreset::Keyboard
        );
        assert_eq!(
            after_reset.button_for_key(KeyCode::KeyM),
            Some(crate::input_map::BTN_START)
        );
    }

    #[test]
    fn binding_labels_cover_all_14_buttons_in_canonical_order() {
        let cfg = InputConfig::default();
        let pad_labels = build_binding_labels(&cfg, true);
        let kb_labels = build_binding_labels(&cfg, false);
        assert_eq!(pad_labels.len(), 14);
        assert_eq!(kb_labels.len(), 14);
        assert_eq!(pad_labels[0].0, fn64_ui::N64Button::A);
        assert_eq!(pad_labels[0].1, "South");
        assert_eq!(pad_labels[3].0, fn64_ui::N64Button::Z);
        assert_eq!(pad_labels[3].1, "L2");
        assert_eq!(pad_labels[6].1, "R-Stick Up");
        assert_eq!(kb_labels[0].1, "X");
        assert_eq!(kb_labels[3].1, "L-Shift");
    }

    #[test]
    fn four_builtin_presets_custom_crud_and_fn64_toml_roundtrip_preserve_backwards_compat() {
        let dir = tempfile::tempdir().unwrap();
        let fn64_toml = dir.path().join("fn64.toml");
        // Seed an older fn64.toml with NO [controls] section to prove 100% backwards compatibility.
        std::fs::write(
            &fn64_toml,
            "[video]\ninteger-scale = true\n\n[audio]\nvolume = 0.8\n",
        )
        .unwrap();

        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(fn64_toml.clone());
        assert!(cfg.custom_presets.is_empty());

        // 1. Apply all 4 built-in presets and verify Dual-Stick Shooter maps Z=RT, R=LT.
        for preset in BuiltInPreset::ALL {
            assert!(apply_preset_by_id(&mut cfg, 0, preset.id()));
            assert_eq!(cfg.effective_active_preset_id(), preset.id());
        }
        assert!(apply_preset_by_id(
            &mut cfg,
            0,
            BuiltInPreset::DualStickShooter.id()
        ));
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Z),
            Some(&GamepadButton::RightTrigger2)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::R),
            Some(&GamepadButton::LeftTrigger2)
        );

        // 2. Save custom preset, duplicate, rename, persist into fn64.toml.
        cfg.set_deadzone(0.18);
        let saved = cfg.save_custom_preset("My Shooter", 0);
        assert_eq!(saved.name, "My Shooter");
        assert_eq!(cfg.effective_active_preset_id(), saved.id);

        let dup = cfg
            .duplicate_preset(&saved.id, "My Shooter Alt", 0)
            .expect("duplicate custom preset");
        assert_ne!(dup.id, saved.id);
        assert!(cfg.rename_custom_preset(&dup.id, "Arena Custom"));
        assert_eq!(
            cfg.custom_presets
                .iter()
                .find(|p| p.id == dup.id)
                .unwrap()
                .name,
            "Arena Custom"
        );

        // 3. Per-game assignment under [game.<sha256>.controls] in fn64.toml.
        let rom_sha = "c".repeat(64);
        cfg.set_active_game(Some(rom_sha.clone()));
        cfg.enable_active_game_profile();
        assert!(apply_preset_by_id(&mut cfg, 0, &saved.id));
        cfg.set_profile_override(1, Some(ControllerProfile::PlayStation));
        cfg.save();

        // Reload fresh from fn64.toml and verify older [video]/[audio] survived alongside [controls] + [game.<sha>.controls]!
        let raw_toml = std::fs::read_to_string(&fn64_toml).unwrap();
        let parsed = crate::cli::parse_file_config(&raw_toml)
            .expect("fn64.toml with [controls] and [game.<sha>.controls] parses cleanly");
        assert_eq!(parsed.ignored_keys, Vec::<String>::new());
        assert_eq!(parsed.config.video.integer_scale, Some(true));
        assert_eq!(parsed.config.controls.custom_presets.len(), 2);

        let mut fresh = InputConfig::default();
        fresh.persist = false;
        crate::cli::load_controls_from_fn64_toml(&fn64_toml, &mut fresh);
        assert_eq!(fresh.custom_presets.len(), 2);
        fresh.set_active_game(Some(rom_sha));
        assert_eq!(fresh.effective_active_preset_id(), saved.id);
        assert_eq!(
            fresh.effective_profile_override(0),
            Some(ControllerProfile::PlayStation)
        );

        // 4. Delete custom preset cleanly falls back to "modern".
        assert!(fresh.delete_custom_preset(&saved.id));
        assert_eq!(fresh.effective_active_preset_id(), BuiltInPreset::Modern.id());
    }

    #[test]
    fn profile_glyph_labels_cover_xbox_playstation_switch_nso_and_six_button() {
        assert_eq!(
            format_pad_button_for_profile(ControllerProfile::Xbox, GamepadButton::LeftTrigger2),
            "LT"
        );
        assert_eq!(
            format_pad_button_for_profile(ControllerProfile::PlayStation, GamepadButton::South),
            "Cross"
        );
        assert_eq!(
            format_pad_button_for_profile(ControllerProfile::PlayStation, GamepadButton::Start),
            "Options"
        );
        assert_eq!(
            format_pad_button_for_profile(ControllerProfile::SwitchPro, GamepadButton::LeftTrigger2),
            "ZL"
        );
        assert_eq!(
            format_pad_button_for_profile(ControllerProfile::SwitchPro, GamepadButton::Start),
            "+"
        );
        assert_eq!(
            format_pad_button_for_profile(ControllerProfile::NsoN64, GamepadButton::LeftTrigger2),
            "Z"
        );
        assert_eq!(
            format_pad_button_for_profile(ControllerProfile::SixButton, GamepadButton::North),
            "Y"
        );
    }

    #[test]
    fn b1_global_and_p2_profile_overrides_roundtrip_toml_without_key_not_string_panic() {
        let dir = tempfile::tempdir().unwrap();
        let fn64_toml = dir.path().join("fn64.toml");
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(fn64_toml.clone());

        // Setting non-Auto profiles globally for P1 and P2 must serialize cleanly
        // to valid TOML string keys ("p1"/"p2"), never panicking with KeyNotString.
        cfg.set_profile_override(1, Some(ControllerProfile::PlayStation));
        cfg.set_profile_override(2, Some(ControllerProfile::SwitchPro));
        assert!(cfg.try_save());
        cfg.save();

        let reloaded = InputConfig::load_in(Some(dir.path()));
        assert_eq!(
            reloaded.effective_profile_override(0),
            Some(ControllerProfile::PlayStation)
        );
        assert_eq!(
            reloaded.effective_profile_override(1),
            Some(ControllerProfile::SwitchPro)
        );

        let raw = std::fs::read_to_string(&fn64_toml).unwrap();
        let parsed = crate::cli::parse_file_config(&raw).expect("fn64.toml parses");
        assert_eq!(
            parsed
                .config
                .controls
                .port_profile_overrides
                .get(&PlayerPort::P2),
            Some(&ControllerProfile::SwitchPro)
        );
    }

    #[test]
    fn b3_viewing_global_scope_never_deletes_stored_game_profile() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(dir.path().join("fn64.toml"));
        let sha = "a".repeat(64);
        cfg.set_active_game(Some(sha.clone()));
        cfg.enable_active_game_profile();
        assert!(apply_preset_by_id(
            &mut cfg,
            0,
            BuiltInPreset::DualStickShooter.id()
        ));
        cfg.save();
        assert!(cfg.has_active_game_profile());

        // Switching scope to Global must NOT delete the saved per-game profile.
        let mut video = crate::video_config::VideoConfig::default();
        let mut audio = crate::audio_config::AudioConfig::default();
        crate::overlay::apply_commands_with_lock_and_port(
            &[fn64_ui::UiCommand::SetControlScope(ControlScope::Global)],
            &mut cfg,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            false,
            0,
            [false; 4],
        );
        assert!(
            cfg.has_active_game_profile(),
            "SetControlScope(Global) must never silently delete the game's profile"
        );

        // Only explicit UseGlobalControlsForGame clears the game's override.
        crate::overlay::apply_commands_with_lock_and_port(
            &[fn64_ui::UiCommand::UseGlobalControlsForGame],
            &mut cfg,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            false,
            0,
            [false; 4],
        );
        assert!(!cfg.has_active_game_profile());
    }

    #[test]
    fn b4_save_game_controls_merges_uppercase_game_table_without_shadowing() {
        let dir = tempfile::tempdir().unwrap();
        let fn64_toml = dir.path().join("fn64.toml");
        let upper = "ABCDEF0123456789".repeat(4);
        let lower = upper.to_ascii_lowercase();
        std::fs::write(
            &fn64_toml,
            format!("[game.{upper}]\ntitle = \"Alpenglow GP\"\ncamera = \"widescreen\"\n"),
        )
        .unwrap();

        let ctrl = crate::cli::FileGameControlsConfig {
            preset: Some(BuiltInPreset::DualStickShooter.id().to_owned()),
            deadzone: Some(0.18),
            ..Default::default()
        };
        crate::cli::save_game_controls_to_fn64_toml(&fn64_toml, &lower, Some(&ctrl))
            .expect("save game controls");

        let raw = std::fs::read_to_string(&fn64_toml).unwrap();
        // Zero duplicate uppercase table remaining; existing title/camera preserved!
        assert!(
            !raw.contains(&upper),
            "uppercase duplicate [game.<SHA>] must be merged into lowercase: {raw}"
        );
        let parsed = crate::cli::parse_file_config(&raw).expect("merged fn64.toml parses");
        let games = crate::cli::FileConfig::normalized_games(parsed.config.game, false);
        let entry = games.get(&lower).expect("canonical lowercase entry exists");
        assert_eq!(entry.title.as_deref(), Some("Alpenglow GP"));
        assert_eq!(
            entry.controls.as_ref().and_then(|c| c.preset.as_deref()),
            Some(BuiltInPreset::DualStickShooter.id())
        );
    }

    #[test]
    fn b6_p2_unbind_and_one_pad_physical_swap_leave_p1_intact() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(dir.path().join("fn64.toml"));
        assert!(apply_preset_by_id(&mut cfg, 0, BuiltInPreset::Modern.id()));
        // P2 initially inherits P1 (no port_gamepads[P2] entry yet).
        assert!(!cfg.port_gamepads.contains_key(&PlayerPort::P2));

        // Unbinding Z on P2 must materialize P2 and remove Z without affecting P1.
        cfg.unbind_pad_for_port(1, N64Button::Z);
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Z),
            Some(&GamepadButton::LeftTrigger2)
        );
        assert_eq!(cfg.effective_gamepad_map_for_port(1).get(&N64Button::Z), None);

        // One Pad physical-button-first swap on P1: L2 (Z) <-> R1 (R).
        let swapped =
            cfg.swap_physical_pad_button_for_port(0, GamepadButton::LeftTrigger2, Some(N64Button::R));
        assert_eq!(swapped, Some(N64Button::Z));
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::R),
            Some(&GamepadButton::LeftTrigger2)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Z),
            Some(&GamepadButton::RightTrigger)
        );
    }

    #[test]
    fn b7_p2_preset_selection_and_per_game_override_track_independently_from_p1() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(dir.path().join("fn64.toml"));
        assert!(apply_preset_by_id(&mut cfg, 0, BuiltInPreset::Modern.id()));
        let sha = "b".repeat(64);
        cfg.set_active_game(Some(sha));
        cfg.enable_active_game_profile();

        assert!(apply_preset_by_id(&mut cfg, 0, BuiltInPreset::Modern.id()));
        assert!(apply_preset_by_id(
            &mut cfg,
            1,
            BuiltInPreset::DualStickShooter.id()
        ));

        assert_eq!(
            cfg.effective_active_preset_id_for_port(0),
            BuiltInPreset::Modern.id()
        );
        assert_eq!(
            cfg.effective_active_preset_id_for_port(1),
            BuiltInPreset::DualStickShooter.id()
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Z),
            Some(&GamepadButton::LeftTrigger2)
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(1).get(&N64Button::Z),
            Some(&GamepadButton::RightTrigger2)
        );

        // Clearing active game must not have leaked P2's per-game Shooter preset into global P2.
        cfg.set_active_game(None);
        assert_eq!(
            cfg.effective_active_preset_id_for_port(1),
            BuiltInPreset::Modern.id()
        );
    }

    #[test]
    fn n2_ingame_only_in_game_keeps_global_intact_and_in_every_game_clears_override() {
        let dir = tempfile::tempdir().unwrap();
        let fn64_toml = dir.path().join("fn64.toml");
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(fn64_toml.clone());
        assert!(apply_preset_by_id(&mut cfg, 0, BuiltInPreset::Modern.id()));
        cfg.save();

        let game_a = "1".repeat(64);
        let game_b = "2".repeat(64);
        let mut video = crate::video_config::VideoConfig::default();
        let mut audio = crate::audio_config::AudioConfig::default();

        // Launch Game A -> switch to Shooter -> KeepControlsForGameOnly.
        cfg.set_active_game(Some(game_a.clone()));
        crate::overlay::apply_commands_with_lock_and_port(
            &[
                fn64_ui::UiCommand::SelectControlPreset(
                    BuiltInPreset::DualStickShooter.id().to_owned(),
                ),
                fn64_ui::UiCommand::KeepControlsForGameOnly,
            ],
            &mut cfg,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            false,
            0,
            [false; 4],
        );

        // Global preset stays Modern ("Other games stay on Modern"), Game A uses Shooter.
        assert_eq!(
            cfg.global_active_preset_id_for_port(0),
            BuiltInPreset::Modern.id()
        );
        assert_eq!(
            cfg.effective_active_preset_id_for_port(0),
            BuiltInPreset::DualStickShooter.id()
        );

        // Reload fresh from disk: Game A uses Shooter, Game B still uses Modern!
        let mut reloaded = InputConfig::load_in(Some(dir.path()));
        reloaded.fn64_toml_path = Some(fn64_toml.clone());
        reloaded.set_active_game(Some(game_a.clone()));
        assert_eq!(
            reloaded.effective_active_preset_id_for_port(0),
            BuiltInPreset::DualStickShooter.id()
        );
        reloaded.set_active_game(Some(game_b.clone()));
        assert_eq!(
            reloaded.effective_active_preset_id_for_port(0),
            BuiltInPreset::Modern.id()
        );

        // Choose "Same as other games" on Game A -> returns to Modern.
        reloaded.set_active_game(Some(game_a.clone()));
        crate::overlay::apply_commands_with_lock_and_port(
            &[fn64_ui::UiCommand::UseGlobalControlsForGame],
            &mut reloaded,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            false,
            0,
            [false; 4],
        );
        assert!(!reloaded.has_active_game_profile());
        assert_eq!(
            reloaded.effective_active_preset_id_for_port(0),
            BuiltInPreset::Modern.id()
        );

        // Switch to Classic -> "In every game" promotes globally AND clears Game A override
        // so Game B inherits Classic and future global edits reach Game A too.
        crate::overlay::apply_commands_with_lock_and_port(
            &[
                fn64_ui::UiCommand::SelectControlPreset(
                    BuiltInPreset::ClassicWrestling.id().to_owned(),
                ),
                fn64_ui::UiCommand::KeepControlsForEveryGame,
            ],
            &mut reloaded,
            &mut video,
            &mut audio,
            None,
            true,
            None,
            false,
            0,
            [false; 4],
        );
        assert!(!reloaded.has_active_game_profile());
        reloaded.set_active_game(Some(game_b));
        assert_eq!(
            reloaded.effective_active_preset_id_for_port(0),
            BuiltInPreset::ClassicWrestling.id()
        );
    }

    #[test]
    fn n4_undo_after_saving_custom_layout_preserves_saved_custom_preset_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let fn64_toml = dir.path().join("fn64.toml");
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(fn64_toml.clone());
        assert!(apply_preset_by_id(&mut cfg, 0, BuiltInPreset::Modern.id()));

        let before_first_swap = cfg.clone();
        cfg.swap_physical_pad_button_for_port(0, GamepadButton::LeftTrigger2, Some(N64Button::R));
        let saved = cfg.save_custom_preset("Mine", 0);
        cfg.save();
        assert_eq!(cfg.custom_presets.len(), 1);

        // Swap again, then Undo using restore_bindings_from_snapshot: custom preset "Mine" MUST survive!
        let before_second_swap = cfg.clone();
        cfg.swap_physical_pad_button_for_port(0, GamepadButton::South, Some(N64Button::B));
        cfg.restore_bindings_from_snapshot(&before_second_swap);
        // Even restoring an older pre-save snapshot must never delete saved custom presets!
        cfg.restore_bindings_from_snapshot(&before_first_swap);
        cfg.save();

        assert_eq!(cfg.custom_presets.len(), 1);
        assert_eq!(cfg.custom_presets[0].id, saved.id);

        let reloaded = InputConfig::load_in(Some(dir.path()));
        assert_eq!(reloaded.custom_presets.len(), 1);
        assert_eq!(reloaded.custom_presets[0].name, "Mine");
    }

    #[test]
    fn b7_deleting_active_custom_preset_resets_live_bindings_back_to_modern() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        cfg.fn64_toml_path = Some(dir.path().join("fn64.toml"));
        assert!(apply_preset_by_id(
            &mut cfg,
            0,
            BuiltInPreset::DualStickShooter.id()
        ));
        // Z is currently RightTrigger2 in Shooter. Save as custom & activate.
        let custom = cfg.save_custom_preset("CustomZ", 0);
        assert_eq!(cfg.effective_active_preset_id_for_port(0), custom.id);
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Z),
            Some(&GamepadButton::RightTrigger2)
        );

        // Deleting the active custom preset must fall back to Modern ID AND Modern bindings (Z = LeftTrigger2).
        assert!(cfg.delete_custom_preset(&custom.id));
        assert_eq!(
            cfg.effective_active_preset_id_for_port(0),
            BuiltInPreset::Modern.id()
        );
        assert_eq!(
            cfg.effective_gamepad_map_for_port(0).get(&N64Button::Z),
            Some(&GamepadButton::LeftTrigger2)
        );
    }

    fn r4_run_overlay_commands(cfg: &mut InputConfig, cmds: &[fn64_ui::UiCommand], port: usize) {
        let mut video = crate::video_config::VideoConfig::default();
        let mut audio = crate::audio_config::AudioConfig::default();
        crate::overlay::apply_commands_with_lock_and_port(
            cmds, cfg, &mut video, &mut audio, None, true, None, false, port,
            [false; 4],
        );
    }

    #[test]
    fn r4_blocker1_p2_every_game_keeps_p1_game_override_and_other_game_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        let game_sha = "1".repeat(64);
        apply_preset_by_id(&mut cfg, 0, BuiltInPreset::Modern.id());
        cfg.set_active_game(Some(game_sha.clone()));

        // P1 customizes Shooter for this game, plus non-promoted per-game tuning.
        r4_run_overlay_commands(
            &mut cfg,
            &[
                fn64_ui::UiCommand::SelectControlPreset(
                    BuiltInPreset::DualStickShooter.id().to_owned(),
                ),
                fn64_ui::UiCommand::KeepControlsForGameOnly,
            ],
            0,
        );
        cfg.enable_active_game_profile()
            .expect("game profile")
            .stick_sensitivity = Some(1.4);
        cfg.set_rumble_intensity(0.6);
        let mut mouse = crate::input_map::MouseRoutingConfig::default();
        mouse.sensitivity = 1.75;
        mouse.invert_y = true;
        cfg.set_mouse_routing(mouse);
        cfg.save();

        assert_eq!(
            cfg.effective_active_preset_id_for_port(0),
            BuiltInPreset::DualStickShooter.id()
        );

        // P2 switches to Classic and chooses "In every game".
        r4_run_overlay_commands(
            &mut cfg,
            &[
                fn64_ui::UiCommand::SelectControlPreset(
                    BuiltInPreset::ClassicWrestling.id().to_owned(),
                ),
                fn64_ui::UiCommand::KeepControlsForEveryGame,
            ],
            1,
        );
        assert_eq!(
            cfg.effective_active_preset_id_for_port(1),
            BuiltInPreset::ClassicWrestling.id()
        );

        // Reload from disk: P1's per-game Shooter layout AND unrelated per-game settings survive!
        let mut reloaded = InputConfig::load_in(Some(dir.path()));
        reloaded.set_active_game(Some(game_sha.clone()));
        assert_eq!(
            reloaded.effective_active_preset_id_for_port(0),
            BuiltInPreset::DualStickShooter.id(),
            "P1 per-game layout lost after P2 chose In every game"
        );
        assert_eq!(
            reloaded.effective_active_preset_id_for_port(1),
            BuiltInPreset::ClassicWrestling.id(),
            "P2 global promotion must persist"
        );
        assert!((reloaded.effective_stick_sensitivity() - 1.4).abs() < 1e-4);
        assert!((reloaded.effective_rumble_intensity() - 0.6).abs() < 1e-4);
        assert!((reloaded.effective_mouse_routing().sensitivity - 1.75).abs() < 1e-4);
        assert!(reloaded.effective_mouse_routing().invert_y);

        // Now P1 promotes to every game: P1's game fields clear while unrelated per-game
        // settings (stick_sensitivity / rumble_intensity / mouse_routing) STILL survive!
        r4_run_overlay_commands(
            &mut reloaded,
            &[fn64_ui::UiCommand::KeepControlsForEveryGame],
            0,
        );
        assert_eq!(
            reloaded.global_active_preset_id_for_port(0),
            BuiltInPreset::DualStickShooter.id()
        );
        assert!((reloaded.effective_stick_sensitivity() - 1.4).abs() < 1e-4);
        assert!((reloaded.effective_rumble_intensity() - 0.6).abs() < 1e-4);
        assert!((reloaded.effective_mouse_routing().sensitivity - 1.75).abs() < 1e-4);
        assert!(reloaded.effective_mouse_routing().invert_y);

        // On a fresh game with only P1 preset override, P1 "In every game" prunes the empty profile.
        let game_b = "2".repeat(64);
        reloaded.set_active_game(Some(game_b.clone()));
        r4_run_overlay_commands(
            &mut reloaded,
            &[
                fn64_ui::UiCommand::SelectControlPreset(BuiltInPreset::Modern.id().to_owned()),
                fn64_ui::UiCommand::KeepControlsForEveryGame,
            ],
            0,
        );
        assert!(
            !reloaded.has_active_game_profile(),
            "empty per-game profile should be pruned after promoting its only field"
        );
    }

    #[test]
    fn r4_blocker2_ingame_vibration_toggle_keeps_global_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        let game_sha = "1".repeat(64);
        cfg.set_active_game(Some(game_sha.clone()));
        assert!(cfg.rumble_enabled);

        // Exact production order in Overlay::render_over: pre-command helper, then apply_commands.
        crate::overlay::apply_ingame_rumble_toggle(&mut cfg, false);
        r4_run_overlay_commands(&mut cfg, &[fn64_ui::UiCommand::SetRumbleEnabled(false)], 0);

        assert!(
            cfg.rumble_enabled,
            "global rumble must not be mutated by in-game Vibration toggle"
        );
        assert!(
            !cfg.effective_rumble_enabled(),
            "active game should see rumble disabled"
        );

        let mut reloaded = InputConfig::load_in(Some(dir.path()));
        assert!(reloaded.rumble_enabled, "global rumble on disk stays enabled");
        reloaded.set_active_game(Some(game_sha));
        assert!(
            !reloaded.effective_rumble_enabled(),
            "per-game rumble disable persists across reload"
        );
    }

    #[test]
    fn r4_blocker3_ingame_auto_profile_overrides_global_and_roundtrips_toml() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = InputConfig::load_in(Some(dir.path()));
        let game_sha = "1".repeat(64);
        cfg.set_profile_override(1, Some(ControllerProfile::Keyboard));
        cfg.save();

        cfg.set_active_game(Some(game_sha.clone()));
        assert_eq!(
            cfg.effective_profile_override(0),
            Some(ControllerProfile::Keyboard)
        );

        r4_run_overlay_commands(
            &mut cfg,
            &[fn64_ui::UiCommand::SetControllerProfile {
                port: 1,
                profile: None,
            }],
            0,
        );
        assert_eq!(
            cfg.effective_profile_override(0),
            None,
            "Auto in-game must override a global profile override"
        );

        // Verify zero unknown keys in fn64.toml AND full persistence across reload!
        let fn64_text = std::fs::read_to_string(dir.path().join("fn64.toml")).unwrap();
        let parsed = crate::cli::parse_file_config(&fn64_text).expect("fn64.toml parses");
        assert!(
            parsed.ignored_keys.is_empty(),
            "auto override must not trigger unknown keys: {:?}",
            parsed.ignored_keys
        );

        let mut reloaded = InputConfig::load_in(Some(dir.path()));
        // Global remains Keyboard for other games:
        assert_eq!(
            reloaded.effective_profile_override(0),
            Some(ControllerProfile::Keyboard)
        );
        // Active game keeps explicit Auto:
        reloaded.set_active_game(Some(game_sha));
        assert_eq!(
            reloaded.effective_profile_override(0),
            None,
            "per-game Auto override must survive reload"
        );
    }

    #[test]
    fn r4_cleanup1_delete_then_undo_has_no_dangling_id() {
        let mut cfg = InputConfig::default();
        cfg.persist = false;
        let c = cfg.save_custom_preset("Mine", 0);
        let snap = cfg.clone();
        cfg.swap_physical_pad_button_for_port(0, GamepadButton::South, Some(N64Button::B));
        cfg.delete_custom_preset(&c.id);
        cfg.restore_bindings_from_snapshot(&snap);
        let id = cfg.effective_active_preset_id_for_port(0);
        assert!(
            BuiltInPreset::from_id(&id).is_some()
                || cfg.custom_presets.iter().any(|p| p.id == id),
            "dangling active preset id {id}"
        );
    }
}
