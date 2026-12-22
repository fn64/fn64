//! Snapshot and command types for the Couch views.

use std::path::PathBuf;

use crate::model::FrameRateTarget;

/// One discovered or recent local ROM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CouchGame<'a> {
    /// Stable host identity, echoed back in commands.
    pub id: &'a str,
    pub title: &'a str,
    /// Short line such as region and save chip.
    pub detail: Option<&'a str>,
    /// Content hash seeding the placeholder cover; the title seeds it if empty.
    pub content_hash: &'a str,
}

/// Who sits on a controller port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PortOccupant {
    /// Free; can be offered as an invite slot.
    #[default]
    Empty,
    Local,
    Remote,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CouchPort<'a> {
    pub occupant: PortOccupant,
    pub name: &'a str,
    pub ready: bool,
    pub speaking: bool,
    pub ping_ms: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomInfo<'a> {
    pub code: &'a str,
}

/// Immutable host state rendered by [`super::CouchUi::run_home`].
#[derive(Debug, Clone, Default)]
pub struct CouchHomeSnapshot<'a> {
    pub games: &'a [CouchGame<'a>],
    /// Ports P1 through P4.
    pub ports: [CouchPort<'a>; 4],
    /// Connected controller name, if any.
    pub controller: Option<&'a str>,
    pub room: Option<RoomInfo<'a>>,
    pub status: Option<&'a str>,
    pub error: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HomeTab {
    #[default]
    Library,
    Multiplayer,
    AddRom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DrawerTab {
    #[default]
    Couch,
    VisualsAndMods,
    Export,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InternalResolution {
    #[default]
    Original,
    Double,
    Quadruple,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GameAspect {
    #[default]
    FourThree,
    SixteenNine,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewFilter {
    #[default]
    Clean,
    CrtScanlines,
    N64Blur,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EngineMode {
    #[default]
    InstantPlay,
    LocalNativeAot,
}

impl EngineMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::InstantPlay => "Instant Play",
            Self::LocalNativeAot => "Local Native AOT",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TexturePack<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VisualsState {
    pub resolution: InternalResolution,
    pub aspect: GameAspect,
    pub filter: ViewFilter,
    pub vsync: bool,
}

/// Progress of "Export Standalone App". Defaults to unavailable so the UI
/// never advertises an export the host has not wired up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportStatus<'a> {
    Unavailable { reason: &'a str },
    Ready,
    Running { step: &'a str },
    Done { path: &'a str },
    Failed { message: &'a str },
}

impl Default for ExportStatus<'_> {
    fn default() -> Self {
        Self::Unavailable {
            reason: "Export is not available in this build.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatLine<'a> {
    pub author: &'a str,
    pub text: &'a str,
}

/// Immutable host state rendered by [`super::CouchUi::run_game`].
#[derive(Debug, Clone, Default)]
pub struct GameSnapshot<'a> {
    pub ports: [CouchPort<'a>; 4],
    /// `None` when not in a room; chat and link sharing are then disabled.
    pub room: Option<RoomInfo<'a>>,
    pub chat: &'a [ChatLine<'a>],
    pub muted: bool,
    pub deafened: bool,
    pub save_chip: Option<&'a str>,
    pub fps: Option<f32>,
    pub engine: EngineMode,
    pub visuals: VisualsState,
    /// Shown under the V-Sync control when the host paces frames itself.
    pub frame_rate: Option<FrameRateTarget>,
    pub texture_packs: &'a [TexturePack<'a>],
    pub export: ExportStatus<'a>,
}

/// Typed user actions from either Couch view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CouchCommand {
    /// Show the host's native file picker for a ROM.
    OpenRomDialog,
    /// A `.z64`/`.n64`/`.v64` file was dropped. Content is not yet validated.
    RomDropped(PathBuf),
    Play {
        id: String,
    },
    HostOnline {
        id: String,
    },
    JoinRoom {
        code: String,
    },
    /// Invite someone to the empty port (`1..=4`).
    InvitePort {
        port: u8,
    },
    CopyRoomLink,
    SetMuted(bool),
    SetDeafened(bool),
    /// Emitted on press (`true`) and release (`false`).
    SetPushToTalk(bool),
    SendChat(String),
    SetResolution(InternalResolution),
    SetAspect(GameAspect),
    SetFilter(ViewFilter),
    SetVsync(bool),
    AddTexturePackDialog,
    /// A non-ROM path dropped while the Visuals & Mods tab was showing.
    TexturePackDropped(PathBuf),
    SetTexturePack {
        id: String,
        enabled: bool,
    },
    SetEngineMode(EngineMode),
    ExportStandaloneApp,
    /// Recompute the game viewport.
    SetDrawerOpen(bool),
}
