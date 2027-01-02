//! Snapshot types for the Couch Drawer's Save States cards, pinned Auto-Save
//! slot, and Undo Load bar.

use super::model::{GameSnapshot, InputGlyphSet, StateSlot};

/// Card thumbnail dimensions in pixels (4:3).
pub const THUMBNAIL_WIDTH: u32 = 160;
pub const THUMBNAIL_HEIGHT: u32 = 120;

/// Default periodic auto-save interval displayed in the pinned Auto-Save card.
pub const DEFAULT_AUTO_SAVE_INTERVAL_MINUTES: u32 = 5;

/// Borrowed RGBA8888 thumbnail pixels plus a host-assigned content id so the
/// UI uploads a GPU texture only when the pixels change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailImage<'a> {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

/// Specific player-facing reason an existing save-state file cannot load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnloadableReason {
    OlderVersion,
    Development,
    NewerVersion,
    DifferentCheats,
    DifferentModProfile,
    DifferentExtension,
    DifferentGame,
    Damaged,
    Incompatible,
}

impl UnloadableReason {
    pub const fn player_note(self) -> &'static str {
        match self {
            Self::Development => {
                "Development state. Recover copies the in-game save to a new file."
            }
            Self::NewerVersion => "Update fn64 to load this save. The original file is unchanged.",
            Self::OlderVersion => "Made with an older fn64. Your in-game save is safe.",
            Self::DifferentCheats => "Made with different cheats. Your in-game save is safe.",
            Self::DifferentModProfile => {
                "Made with a different mod profile. Your in-game save is safe."
            }
            Self::DifferentExtension => {
                "Made with a different extension. Your in-game save is safe."
            }
            Self::DifferentGame => "Belongs to a different game. Your in-game save is safe.",
            Self::Damaged => "Save state file is damaged. Your in-game save is safe.",
            Self::Incompatible => {
                "Incompatible with this session. Your in-game save is safe."
            }
        }
    }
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
    /// Exact unloadable reason per slot when `loadable == false`.
    pub unloadable_reasons: [Option<UnloadableReason>; 4],
    /// Persistent `"Loaded slot N / Undo"` / `"Before your last load / Undo"`
    /// row (with `"Redo"` only when redo history is non-empty).
    pub undo_banner: Option<UndoBanner<'a>>,
    /// Entries currently held in the undo stack.
    pub undo_depth: usize,
    /// Entries currently held in the redo stack.
    pub redo_depth: usize,
    /// Why some earlier Undo or Redo steps are not offered.
    pub history_note: Option<&'a str>,
}

/// Availability of the dedicated offline Auto-Save slot (`auto.fn64save`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AutoSaveAvailability<'a> {
    Available,
    DisabledInMatch { reason: &'a str },
    Unavailable { reason: &'a str },
}

impl Default for AutoSaveAvailability<'_> {
    fn default() -> Self {
        Self::Unavailable {
            reason: "Auto-save is not available in this session.",
        }
    }
}

impl<'a> AutoSaveAvailability<'a> {
    #[allow(dead_code)]
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }

    #[allow(dead_code)]
    pub const fn reason(self) -> Option<&'a str> {
        match self {
            Self::Available => None,
            Self::DisabledInMatch { reason } | Self::Unavailable { reason } => Some(reason),
        }
    }
}

/// Snapshot for the pinned amber `AUTO-SAVE` card at the top of Save States.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub struct AutoSaveCard<'a> {
    pub enabled: bool,
    pub availability: AutoSaveAvailability<'a>,
    pub slot: SlotCardState<'a>,
    pub unloadable_reason: Option<UnloadableReason>,
    pub interval_minutes: u32,
}

impl Default for AutoSaveCard<'_> {
    fn default() -> Self {
        Self {
            enabled: false,
            availability: AutoSaveAvailability::default(),
            slot: SlotCardState::Empty,
            unloadable_reason: None,
            interval_minutes: DEFAULT_AUTO_SAVE_INTERVAL_MINUTES,
        }
    }
}

/// Complete Save States drawer snapshot combining pinned Auto-Save, manual
/// Slots 1–4, persistent `Undo Load` bar, and active single-device glyph family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct SaveManagerView<'a> {
    pub states: Option<&'a SaveStates<'a>>,
    pub auto_save: AutoSaveCard<'a>,
    pub glyph_set: InputGlyphSet,
}

impl<'a> SaveManagerView<'a> {
    /// Derive the Save States drawer view from a [`GameSnapshot`], gating
    /// Auto-Save strictly offline and inheriting lane availability honestly.
    #[allow(dead_code)]
    pub fn from_game_snapshot(snapshot: &'a GameSnapshot<'a>) -> Self {
        let availability = if snapshot.in_match {
            AutoSaveAvailability::DisabledInMatch {
                reason: "Auto-save is disabled during online matches.",
            }
        } else {
            match snapshot.save_states.as_ref().map(|s| s.availability) {
                Some(SaveStatesAvailability::Available) => AutoSaveAvailability::Available,
                Some(SaveStatesAvailability::Unavailable { reason }) => {
                    AutoSaveAvailability::Unavailable { reason }
                }
                None => AutoSaveAvailability::default(),
            }
        };
        Self {
            states: snapshot.save_states.as_ref(),
            auto_save: AutoSaveCard {
                enabled: snapshot.auto_save_enabled,
                availability,
                slot: snapshot.auto_save_card.unwrap_or(SlotCardState::Empty),
                unloadable_reason: snapshot.auto_save_unloadable_reason,
                interval_minutes: DEFAULT_AUTO_SAVE_INTERVAL_MINUTES,
            },
            glyph_set: snapshot.glyph_set,
        }
    }
}
