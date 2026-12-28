//! Frictionless Join Room modal with invite preflight, custom-relay
//! confirmation banner, and Open Rooms quick list.

use egui::Ui;

use super::model::{CouchCommand, CouchHomeSnapshot};

/// Persistent UI state for the Frictionless Join Room modal.
#[derive(Debug, Default)]
pub struct JoinModalState {
    pub input: String,
}

/// Render the Join Room modal when open. Returns `true` when this modal
/// painted over the current view (stub returns `false` until the panel is implemented).
pub fn draw(
    _ui: &mut Ui,
    _snapshot: &CouchHomeSnapshot<'_>,
    _state: &mut JoinModalState,
    _commands: &mut Vec<CouchCommand>,
) -> bool {
    false
}
