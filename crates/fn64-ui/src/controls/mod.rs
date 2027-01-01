//! Modern Controls UX: auto-detected controller profiles, physical glyphs,
//! built-in and custom presets, per-game scope assignment, live dual-controller
//! visual bridge (Comp C), and Console Split Inspector (Comp B + C hybrid).

pub mod bridge;
pub mod glyphs;
pub mod model;
pub mod panel;

pub use model::{
    BindingRowData, BuiltInPreset, ConflictMap, ControlScope, ControllerProfile, ControlsAction,
    ControlsInspectorSnapshot, ControlsInspectorState, CustomPresetSummary, InputEditMode,
    PhysicalButton, PortControlsStatus,
};
pub use panel::{draw_controls_inspector, ControlsInspectorMode};
