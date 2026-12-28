//! Floating Quick Drawer — Video Enhancements panel.

use egui::Ui;

use super::model::{CouchCommand, GameSnapshot};

/// Render the Video Enhancements sub-view. Returns `true` when rendered;
/// returns `false` while stubbed so `drawer.rs` preserves existing behavior.
pub fn draw(_ui: &mut Ui, _snapshot: &GameSnapshot<'_>, _commands: &mut Vec<CouchCommand>) -> bool {
    false
}
