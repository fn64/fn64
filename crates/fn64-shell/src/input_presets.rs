//! Non-destructive controller layout presets (`Classic 6-Button`,
//! `Modern Dual-Stick`, `Keyboard`) and ROM-hash-keyed per-game controller
//! profile persistence.
//!
//! Applies controller layout presets cleanly to either the active per-game
//! profile or global `InputConfig` without ever clobbering unrelated games'
//! profiles, `screenshot_key`, `fast_forward_key`, or persistence authority.

use std::collections::BTreeMap;

use fn64_ui::couch::{ControllerFamily, ControllerPreset};
use gilrs::Button as GamepadButton;
use winit::keyboard::KeyCode;

use crate::input_map::{
    InputConfig, N64Button, PlayerPort, RightStickConfig, StickDir, StoredControllerPreset,
};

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
    if let Some(id) = config.active_game_id.clone() {
        if let Some(profile) = config.game_profiles.get_mut(&id) {
            profile.controller_preset = Some(stored);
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
            config
                .port_gamepads
                .insert(player_port, classic_six_button_gamepad_map());
        }
        ControllerPreset::ModernDualStick => {
            config
                .port_gamepads
                .insert(player_port, modern_dual_stick_gamepad_map());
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
}
