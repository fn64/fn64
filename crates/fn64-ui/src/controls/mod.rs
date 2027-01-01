//! Modern Controls UX: Concept 1 ("One Pad") and Concept 4 ("Side Rail")
//! in-game pause companion, built on auto-detected controller profiles,
//! physical glyphs, built-in and custom presets, and atomic button swapping.

pub mod glyphs;
pub mod model;
pub mod one_pad;
pub mod panel;

pub use model::{
    BindingRowData, BuiltInPreset, ConflictMap, ControlScope, ControllerProfile, ControlsAction,
    ControlsInspectorSnapshot, ControlsInspectorState, CustomPresetSummary, InputEditMode,
    OnePadScreen, PhysicalButton, PortControlsStatus,
};
pub use panel::{
    draw_controls_inspector, draw_controls_side_rail, handle_back_step, ControlsInspectorMode,
};
