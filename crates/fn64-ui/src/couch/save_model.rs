//! Snapshot types for the Couch Drawer's Save States cards and Undo Load bar.

use super::model::StateSlot;

/// Card thumbnail dimensions in pixels (4:3).
pub const THUMBNAIL_WIDTH: u32 = 160;
pub const THUMBNAIL_HEIGHT: u32 = 120;

/// Borrowed RGBA8888 thumbnail pixels plus a host-assigned content id so the
/// UI uploads a GPU texture only when the pixels change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailImage<'a> {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

/// Visual and interactive state of one save-state slot card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SlotCardState<'a> {
    #[default]
    Empty,
    Filled {
        thumbnail: Option<ThumbnailImage<'a>>,
        /// Relative time, e.g. `"4 min ago"`.
        relative_time: &'a str,
        /// Absolute timestamp shown on hover, e.g. `"2026-12-23 14:42:19 UTC"`.
        absolute_time: &'a str,
        /// Guest play time where known, e.g. `"14m 05s"`.
        play_time: Option<&'a str>,
        /// `false` when the slot's save file is damaged or incompatible; keeps
        /// Load plain rather than highlighted while leaving Load enabled.
        loadable: bool,
    },
    Loading {
        thumbnail: Option<ThumbnailImage<'a>>,
        /// Short progress line, e.g. `"Loading…"` or `"Saving…"`.
        status: &'a str,
    },
    Unavailable {
        reason: &'a str,
    },
}

/// Persistent banner shown after a load or on restart with undo/redo history:
/// `"Loaded slot N"`, `"Before your last load"`, or `"Undid load"` alongside
/// its Undo / Redo buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndoBanner<'a> {
    /// Context line describing the current history position.
    pub label: &'a str,
    /// True when stepping back through undo history is available.
    pub can_undo: bool,
    /// True when stepping forward through undone states is available.
    /// Redo appears only when `can_redo` is true.
    pub can_redo: bool,
    /// True while a Load, Undo, or Redo transition is in flight.
    pub busy: bool,
}

/// Whether save states are supported on the active emulation lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveStatesAvailability<'a> {
    Available,
    Unavailable { reason: &'a str },
}

impl Default for SaveStatesAvailability<'_> {
    fn default() -> Self {
        Self::Unavailable {
            reason: "Save states are not available in this session.",
        }
    }
}

/// Effective save-state hotkey bindings reported by the host.
///
/// `None` means the shortcut is currently inactive (for example, rebound to an
/// N64 controller input or blocked by flight recording).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveStateBindings<'a> {
    /// Active key label for quick-saving the selected slot (e.g. `"F5"`).
    pub save_key: Option<&'a str>,
    /// Active key label for quick-loading the selected slot (e.g. `"F9"`).
    pub load_key: Option<&'a str>,
    /// Optional explanation when one or both hotkeys are currently inactive.
    pub note: Option<&'a str>,
}

/// Host snapshot for the Couch Drawer's Saves tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveStates<'a> {
    pub availability: SaveStatesAvailability<'a>,
    /// The slot quick-save and quick-load act on.
    pub active: StateSlot,
    /// Actual currently-bound save/load hotkeys (never hardcoded by the UI).
    pub bindings: SaveStateBindings<'a>,
    /// Live `"now"` preview above the cards, refreshed at most 2 Hz while open.
    pub live_preview: Option<ThumbnailImage<'a>>,
    /// Current session play time, shown beside the `"now"` preview if known.
    pub live_play_time: Option<&'a str>,
    /// Visual state for slots 1 through 4.
    pub cards: [SlotCardState<'a>; 4],
    /// Persistent `"Loaded slot N · Undo"` / `"Before your last load · Undo"`
    /// row (with `"Redo"` only when redo history is non-empty).
    pub undo_banner: Option<UndoBanner<'a>>,
    /// Entries currently held in the undo stack.
    pub undo_depth: usize,
    /// Entries currently held in the redo stack.
    pub redo_depth: usize,
    /// Why some earlier Undo or Redo steps are not offered.
    pub history_note: Option<&'a str>,
}
