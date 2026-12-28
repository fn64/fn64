//! Non-destructive controller layout presets (`Classic 6-Button`,
//! `Modern Dual-Stick`, `Keyboard`).

use fn64_ui::couch::ControllerPreset;

use crate::input_map::InputConfig;

/// Apply a controller preset to `config` without destroying unrelated
/// per-game profiles. Placeholder until preset mappings are installed.
pub fn apply_controller_preset(_config: &mut InputConfig, _preset: ControllerPreset) {}
