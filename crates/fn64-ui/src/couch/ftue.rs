//! 3-step First-Time User Experience (FTUE) onboarding view.

use egui::Ui;

use super::model::{CouchCommand, FtueState};

/// Persistent UI state for the FTUE onboarding screen.
#[derive(Debug, Default)]
pub struct FtueViewState;

/// Render the 3-step FTUE welcome stage. Returns `true` when this view painted
/// the active screen (stub returns `false` so existing home behavior stays
/// intact until the panel is implemented).
pub fn draw(
    _ui: &mut Ui,
    _state: &FtueState<'_>,
    _view: &mut FtueViewState,
    _commands: &mut Vec<CouchCommand>,
) -> bool {
    false
}
