//! Snapshot and command types for the Couch views.

use std::path::PathBuf;
use std::time::Duration;

/// Expected launch route shown on the selected shelf card before clicking Play.
///
/// Surfaces what clicking Play will do (cached native binary, wait for a cold
/// or in-progress native build/trial, or immediate dynamic play) without ever
/// promising live mid-session migration from dynamic to native.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LaunchRoute<'a> {
    /// Still scanning or not supplied by the host.
    #[default]
    Unknown,
    /// A cached, trial-passed native binary launches immediately.
    CachedNative,
    /// No native build yet and automatic builds are on: Play waits for a
    /// one-time compile and trial, or the player can play on Dynamic now while
    /// it builds for a future restart.
    BuildAndWait,
    /// A native build is already queued or compiling and automatic builds are
    /// on: Play waits for it, or the player can play on Dynamic now while it
    /// finishes for a future restart.
    BuildingAndWait,
    /// A native build is compiled and awaiting its out-of-sight trial before
    /// native play (automatic builds on).
    TrialAndWait,
    /// A previous native build failed while automatic builds are on: clicking
    /// Play opens the retry/fallback prompt (`LaunchStage::Stopped`), or the
    /// player can choose `Play on Dynamic` directly (`--no-build-first`).
    FailedPrompt {
        reason: &'a str,
    },
    /// Play starts immediately on the dynamic engine (Instant Play).
    Dynamic {
        /// Why Play uses the dynamic engine (missing engine, automatic builds
        /// off, Instant Play chosen, crashed early last time, or build failed).
        reason: &'a str,
        /// Optional note explaining when a background build can be used (on a
        /// later restart once tested — never switched live mid-session).
        background_note: Option<&'a str>,
    },
    /// Player is in an online room; solo Play is blocked and native builds
    /// pause during matches.
    InRoom,
}

impl LaunchRoute<'_> {
    /// Whether clicking the default Play action is expected to hold on the
    /// waiting screen before launching.
    pub const fn expects_wait(self) -> bool {
        matches!(
            self,
            Self::BuildAndWait | Self::BuildingAndWait | Self::TrialAndWait
        )
    }

    /// Whether an explicit Play-on-Dynamic shortcut (`--no-build-first`) makes
    /// sense beside the default Play button.
    pub const fn can_play_dynamic_now(self) -> bool {
        self.expects_wait() || matches!(self, Self::FailedPrompt { .. })
    }

    pub const fn label(self) -> Option<&'static str> {
        match self {
            Self::Unknown => None,
            Self::CachedNative => Some("Ready"),
            Self::BuildAndWait | Self::BuildingAndWait => Some("Preparing..."),
            Self::TrialAndWait => Some("Preparing..."),
            Self::FailedPrompt { .. } => Some("Try Again or Compatibility Fallback"),
            Self::Dynamic { .. } => Some("Compatibility Fallback"),
            Self::InRoom => Some("In Online Room"),
        }
    }

    pub const fn detail(&self) -> Option<&str> {
        match self {
            Self::Unknown | Self::CachedNative => None,
            Self::BuildAndWait | Self::BuildingAndWait | Self::TrialAndWait => Some(
                "Compiles Native AOT once for smooth gameplay before starting.",
            ),
            Self::FailedPrompt { reason } => Some(reason),
            Self::Dynamic { reason, .. } => Some(reason),
            Self::InRoom => {
                Some("Leave the room to play solo. Native builds pause during matches.")
            }
        }
    }

    pub const fn background_note(&self) -> Option<&str> {
        match self {
            Self::FailedPrompt { .. } => {
                Some("Try again or use Compatibility Fallback in Per-Game Settings.")
            }
            Self::Dynamic {
                background_note, ..
            } => *background_note,
            _ => None,
        }
    }
}

/// One discovered or recent local ROM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CouchGame<'a> {
    /// Stable host identity, echoed back in commands.
    pub id: &'a str,
    pub title: &'a str,
    /// Optional raw/original ROM title before catalog or custom rename, kept
    /// searchable and visible inside the focused game's Options popover.
    pub raw_title: Option<&'a str>,
    /// Optional resolved genre powering the dynamic Library filter pills and
    /// focused bottom launch dock metadata.
    pub genre: Option<&'a str>,
    /// Optional release year from exact-SHA art catalog metadata.
    pub year: Option<u16>,
    /// Optional developer studio from exact-SHA art catalog metadata.
    pub developer: Option<&'a str>,
    /// Optional player count label (for example `"1-4P"`) from art catalog metadata.
    pub players: Option<&'a str>,
    /// Optional 1-line summary from exact-SHA art catalog metadata.
    pub summary: Option<&'a str>,
    /// Short line such as source, region, or path context.
    pub detail: Option<&'a str>,
    /// Extra path label shown on the dock when another shelf entry shares `title`.
    pub disambiguator: Option<&'a str>,
    /// Content hash seeding the placeholder cover; the title seeds it if empty.
    pub content_hash: &'a str,
    pub native: NativeStatus<'a>,
    /// Live elapsed duration when a native build or trial is running for this game.
    pub native_elapsed: Option<Duration>,
    /// Whether this game belongs to the recently played list.
    pub recent: bool,
    /// `false` when a remembered or added ROM path is currently unreachable.
    pub available: bool,
    /// Expected launch route shown on the focused game before Play.
    pub launch_route: LaunchRoute<'a>,
    /// Whether the player starred this game as a favorite in the active profile.
    pub favorite: bool,
    /// Count of additional canonical duplicate files grouped under this entry.
    pub duplicate_count: usize,
    /// Opt-in local custom cover raster decoded off the UI thread; falls back
    /// to procedural cover art when `None`.
    pub custom_cover: Option<ThumbnailImage<'a>>,
    /// True when the game currently has a user-selected local cover configured.
    pub has_custom_cover: bool,
}

/// Bounded concurrent native build slots preference (`Auto` / `1` / `2`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BuildConcurrency {
    #[default]
    Auto,
    One,
    Two,
}

impl BuildConcurrency {
    pub const ALL: [Self; 3] = [Self::Auto, Self::One, Self::Two];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::One => "1",
            Self::Two => "2",
        }
    }

    pub const fn toml_token(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::One => "1",
            Self::Two => "2",
        }
    }

    pub fn from_toml_token(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "1" | "one" => Some(Self::One),
            "2" | "two" => Some(Self::Two),
            _ => None,
        }
    }

    /// Resolve effective concurrent build slots for `logical_cores`:
    /// `Auto` runs `2` concurrent builds on `>= 8` logical cores and `1` on `< 8` cores.
    pub const fn resolved_slots(self, logical_cores: usize) -> usize {
        match self {
            Self::Auto => {
                if logical_cores >= 8 {
                    2
                } else {
                    1
                }
            }
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

impl serde::Serialize for BuildConcurrency {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.toml_token())
    }
}

impl<'de> serde::Deserialize<'de> for BuildConcurrency {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BuildConcurrency;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("build concurrency \"auto\", \"1\", or \"2\" (or integer 1 or 2)")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                BuildConcurrency::from_toml_token(value)
                    .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Str(value), &self))
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                match value {
                    1 => Ok(BuildConcurrency::One),
                    2 => Ok(BuildConcurrency::Two),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Unsigned(value), &self)),
                }
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                match value {
                    1 => Ok(BuildConcurrency::One),
                    2 => Ok(BuildConcurrency::Two),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Signed(value), &self)),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Live stage displayed for an actively running build in the Build Queue panel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BuildQueueStage {
    #[default]
    Discovering,
    Compiling,
    Linking,
    Verifying,
}

impl BuildQueueStage {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Discovering => "Discovering",
            Self::Compiling => "Compiling",
            Self::Linking => "Linking",
            Self::Verifying => "Verifying",
        }
    }
}

/// One actively building game in the top-down Build Queue panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildQueueActiveItem<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub stage: BuildQueueStage,
    /// Stage + elapsed progress fill in `0..=100`.
    pub progress_percent: u8,
    pub elapsed: Duration,
    /// True when this build is a foreground Launch preempting background slots.
    pub foreground: bool,
    /// Compiler worker jobs (`FN64_RECOMPILE_JOBS`) granted to this slot.
    pub compiler_jobs: usize,
}

/// One waiting game in the ordered Up Next section of the Build Queue panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildQueueWaitingItem<'a> {
    pub id: &'a str,
    pub title: &'a str,
    /// 1-based queue position within the Up Next list.
    pub position: usize,
    /// Short work label (`"Build"` or `"Verify"`).
    pub work_label: &'a str,
    /// False for pinned foreground Launch entries that cannot be reordered.
    pub can_reorder: bool,
}

/// Top-down Build Queue snapshot surfaced in the Build Queue panel/drawer and
/// the compact Library header pill whenever native builds are active or queued.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildQueueUi<'a> {
    pub active: &'a [BuildQueueActiveItem<'a>],
    pub waiting: &'a [BuildQueueWaitingItem<'a>],
    pub concurrency: BuildConcurrency,
    pub effective_slots: usize,
    pub total_core_budget: usize,
    pub per_slot_core_budget: usize,
}

impl BuildQueueUi<'_> {
    pub const fn has_items(&self) -> bool {
        !self.active.is_empty() || !self.waiting.is_empty()
    }

    pub fn has_cancellable_items(&self) -> bool {
        !self.waiting.is_empty() || self.active.iter().any(|item| !item.foreground)
    }

    /// Compact Library header pill text (for example `"Building 2 - 14 queued"` with middle dot).
    pub fn pill_label(&self) -> String {
        match (self.active.len(), self.waiting.len()) {
            (0, 0) => "Build Queue".to_owned(),
            (a, 0) => format!("Building {a}"),
            (0, w) => format!("{w} queued"),
            (a, w) => format!("Building {a} \u{00B7} {w} queued"),
        }
    }

    /// Build Queue header summary (for example `"2 building - 14 queued"` with middle dot).
    pub fn header_summary(&self) -> String {
        match (self.active.len(), self.waiting.len()) {
            (0, 0) => "Idle".to_owned(),
            (a, 0) => format!("{a} building"),
            (0, w) => format!("{w} queued"),
            (a, w) => format!("{a} building \u{00B7} {w} queued"),
        }
    }
}

/// Out-of-sight native trial outcome surfaced in the Native Build Center.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BuildTrialUi<'a> {
    #[default]
    NotTested,
    Passed {
        fields: u32,
        flat: bool,
    },
    Undecided {
        attempts: u32,
        max_attempts: u32,
    },
    Refused {
        reason: &'a str,
        attempts: u32,
    },
}

/// One row in the Native Build Center (active queue, trial result, failure
/// reason, separate time-to-input vs time-to-native-readiness, cache bytes,
/// and Retry/Stop controls).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildQueueRow<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub status: NativeStatus<'a>,
    pub work_label: &'a str,
    pub pace_label: Option<&'a str>,
    pub trial: BuildTrialUi<'a>,
    pub failure_reason: Option<&'a str>,
    pub time_to_input_label: &'a str,
    pub native_readiness_label: &'a str,
    pub cache_bytes: u64,
    pub can_retry: bool,
    pub can_stop: bool,
}

/// Actionable state of the in-app layered Native Speed setup card inside the
/// Native Build Center.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NativeSetupState<'a> {
    /// Local Native Engine, pinned compiler, and host linker are all ready.
    #[default]
    Ready,
    /// One or more layers can be installed in-app on explicit user action.
    NeedsInstall {
        action_label: &'a str,
        download_bytes: u64,
    },
    /// macOS host is missing Apple Command Line Tools (`xcode-select --install`).
    NeedsAppleClt {
        action_label: &'a str,
        recheck_label: &'a str,
    },
    /// Prerequisites require manual host packages or a stamped release build.
    ManualRequired {
        command_hint: Option<&'a str>,
    },
    /// In-app layered download, verification, or atomic install is in flight.
    Installing {
        phase_label: &'a str,
        received_bytes: u64,
        total_bytes: u64,
        step_index: u8,
        step_count: u8,
        cancelling: bool,
    },
    /// Previous setup attempt failed or was cancelled; user can retry cleanly.
    Failed {
        error: &'a str,
        retry_label: &'a str,
        retry_launches_clt: bool,
    },
}

/// Layered Native Speed setup summary rendered inside the Native Build Center.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeSetupUi<'a> {
    pub summary: &'a str,
    pub detail: Option<&'a str>,
    pub state: NativeSetupState<'a>,
}

/// Native Build Center snapshot rendered in the Home view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildCenterUi<'a> {
    pub automatic: Option<bool>,
    pub play_while_building: Option<bool>,
    pub engine_ready: bool,
    pub engine_requirement: &'a str,
    pub play_state_label: &'a str,
    pub cache_total_bytes: u64,
    pub cache_entry_count: usize,
    pub active_count: usize,
    pub rows: &'a [BuildQueueRow<'a>],
    pub native_setup: Option<NativeSetupUi<'a>>,
}

/// Outcome of one pre-join netplay invite preflight check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightCheckStatus {
    Pass,
    /// Requires host/room state not carried in the invite link; verified on lobby connect.
    Pending,
    Warning,
    Fail,
}

/// One domain checked during pre-join netplay invite preflight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightCheckKind {
    BuildProtocol,
    LocalRom,
    SimulationSettings,
    PortAvailability,
    HostSavePolicy,
    RelayLatency,
}

impl PreflightCheckKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::BuildProtocol => "fn64 version",
            Self::LocalRom => "Your game",
            Self::SimulationSettings => "Game settings",
            Self::PortAvailability => "Seats",
            Self::HostSavePolicy => "Saves",
            Self::RelayLatency => "Connection",
        }
    }
}

/// One invite check. Keep its identity independent of the displayed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreflightCheckRow<'a> {
    pub kind: PreflightCheckKind,
    pub status: PreflightCheckStatus,
    pub summary: &'a str,
    pub remedy: Option<&'a str>,
}

/// Pre-join netplay invite preflight snapshot rendered in the Multiplayer tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InvitePreflightUi<'a> {
    pub invite_code: &'a str,
    pub relay_url: &'a str,
    pub busy: bool,
    pub ready_to_join: bool,
    pub host_save_disclosure: &'a str,
    pub checks: &'a [PreflightCheckRow<'a>],
}

/// Where a game stands on its way to native code compiled on this machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NativeStatus<'a> {
    /// Not known yet, or this build cannot compile games.
    #[default]
    Unavailable,
    /// Playable now without native code.
    InstantReady,
    Queued,
    Discovering,
    Compiling,
    Linking,
    /// Built, and to be tested before it is offered. Nothing is about to.
    Untried,
    /// The same, and it is tested as soon as no game runs.
    TrialQueued,
    Trying,
    Ready,
    /// Ready, but the player went back to Instant Play.
    Declined,
    Failed {
        reason: &'a str,
    },
}

/// Plain-English explanation shown when a portable preview build ships without
/// a bundled native AOT compiler.
pub const PORTABLE_PREVIEW_ENGINE_NOTE: &str =
    "Compatibility fallback only in this portable preview build (no native compiler bundled)";

/// Visual semantic tone for [`EngineStatusPill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnginePillTone {
    Native,
    Building,
    InstantPlay,
    Failed,
}

/// Crisp, scannable engine status pill shared by Home game cards, the Home
/// launch strip, and the top of the in-game Quick Drawer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineStatusPill {
    pub label: String,
    pub tone: EnginePillTone,
    pub detail: Option<String>,
}

impl EngineStatusPill {
    /// Classify a shelf game's Native AOT status for Home cards and the launch strip.
    pub fn for_home(
        status: NativeStatus<'_>,
        elapsed: Option<Duration>,
        unavailable_note: Option<&str>,
    ) -> Self {
        match status {
            NativeStatus::Ready => Self {
                label: "Ready".to_owned(),
                tone: EnginePillTone::Native,
                detail: None,
            },
            NativeStatus::Compiling => {
                let detail = match elapsed {
                    Some(d) => format!("Compiling Native AOT ({}s)", d.as_secs()),
                    None => "Compiling Native AOT".to_owned(),
                };
                Self {
                    label: "Compiling...".to_owned(),
                    tone: EnginePillTone::Building,
                    detail: Some(detail),
                }
            }
            NativeStatus::Linking => {
                let detail = match elapsed {
                    Some(d) => format!("Linking Native AOT ({}s)", d.as_secs()),
                    None => "Linking Native AOT".to_owned(),
                };
                Self {
                    label: "Linking...".to_owned(),
                    tone: EnginePillTone::Building,
                    detail: Some(detail),
                }
            }
            NativeStatus::Queued
            | NativeStatus::Discovering
            | NativeStatus::TrialQueued
            | NativeStatus::Trying => {
                let stage = status.stage_name().unwrap_or("preparing");
                let detail = match elapsed {
                    Some(d) => format!("Preparing Native AOT ({stage}, {}s)", d.as_secs()),
                    None => format!("Preparing Native AOT ({stage})"),
                };
                Self {
                    label: "Preparing...".to_owned(),
                    tone: EnginePillTone::Building,
                    detail: Some(detail),
                }
            }
            NativeStatus::Declined => Self {
                label: "Compatibility Fallback".to_owned(),
                tone: EnginePillTone::InstantPlay,
                detail: Some(
                    "Compatibility fallback enabled in Per-Game Settings (cached native build ready)."
                        .to_owned(),
                ),
            },
            NativeStatus::Failed { reason } => Self {
                label: "Compatibility Fallback".to_owned(),
                tone: EnginePillTone::Failed,
                detail: Some(format!("Native build failed: {reason}")),
            },
            NativeStatus::Unavailable => Self {
                label: "Needs Setup".to_owned(),
                tone: EnginePillTone::InstantPlay,
                detail: unavailable_note.map(str::to_owned),
            },
            NativeStatus::InstantReady | NativeStatus::Untried => Self {
                label: "Needs Setup".to_owned(),
                tone: EnginePillTone::InstantPlay,
                detail: Some("Native AOT builds automatically on first launch.".to_owned()),
            },
        }
    }

    /// Classify the running session's engine status for the top of the in-game
    /// Quick Drawer.
    pub fn for_game(
        engine: EngineMode,
        status: NativeStatus<'_>,
        elapsed: Option<Duration>,
        unavailable_note: Option<&str>,
    ) -> Self {
        if engine == EngineMode::LocalNativeAot {
            return Self {
                label: "Native".to_owned(),
                tone: EnginePillTone::Native,
                detail: None,
            };
        }
        if status == NativeStatus::Compiling {
            let detail = match elapsed {
                Some(d) => format!(
                    "Compiling Native AOT ({}s). Applies after a restart once testing passes.",
                    d.as_secs()
                ),
                None => "Applies after a restart once testing passes.".to_owned(),
            };
            return Self {
                label: "Compiling...".to_owned(),
                tone: EnginePillTone::Building,
                detail: Some(detail),
            };
        }
        if status == NativeStatus::Linking {
            let detail = match elapsed {
                Some(d) => format!(
                    "Linking Native AOT ({}s). Applies after a restart once testing passes.",
                    d.as_secs()
                ),
                None => "Applies after a restart once testing passes.".to_owned(),
            };
            return Self {
                label: "Linking...".to_owned(),
                tone: EnginePillTone::Building,
                detail: Some(detail),
            };
        }
        if status.in_progress() {
            let stage = status.stage_name().unwrap_or("preparing");
            let detail = match elapsed {
                Some(d) => format!(
                    "Preparing Native AOT ({stage}, {}s). Applies after a restart once testing passes.",
                    d.as_secs()
                ),
                None => "Applies after a restart once testing passes.".to_owned(),
            };
            return Self {
                label: "Preparing...".to_owned(),
                tone: EnginePillTone::Building,
                detail: Some(detail),
            };
        }
        if status.is_ready() {
            return Self {
                label: "Native Ready (Restart)".to_owned(),
                tone: EnginePillTone::Native,
                detail: None,
            };
        }
        match status {
            NativeStatus::Failed { reason } => Self {
                label: "Compatibility Fallback".to_owned(),
                tone: EnginePillTone::Failed,
                detail: Some(format!("Native build failed: {reason}")),
            },
            NativeStatus::Unavailable => Self {
                label: "Needs Setup".to_owned(),
                tone: EnginePillTone::InstantPlay,
                detail: unavailable_note.map(str::to_owned),
            },
            _ => Self {
                label: "Compatibility Fallback".to_owned(),
                tone: EnginePillTone::InstantPlay,
                detail: None,
            },
        }
    }
}

impl NativeStatus<'_> {
    pub const fn stage_name(self) -> Option<&'static str> {
        match self {
            Self::Queued => Some("queued"),
            Self::Discovering => Some("discovering"),
            Self::Compiling => Some("compiling"),
            Self::Linking => Some("linking"),
            Self::TrialQueued => Some("trial queued"),
            Self::Trying => Some("testing"),
            _ => None,
        }
    }

    pub const fn label(self) -> Option<&'static str> {
        match self {
            Self::Unavailable => Some("Needs Setup"),
            Self::InstantReady => Some("Needs Setup"),
            Self::Queued => Some("Preparing..."),
            Self::Discovering => Some("Preparing..."),
            Self::Compiling => Some("Compiling..."),
            Self::Linking => Some("Linking..."),
            Self::Untried => Some("Needs Setup"),
            Self::TrialQueued => Some("Preparing..."),
            Self::Trying => Some("Preparing..."),
            Self::Ready => Some("Ready"),
            Self::Declined => Some("Compatibility Fallback"),
            Self::Failed { .. } => Some("Native Unavailable"),
        }
    }

    /// Whether asking for a build, or for what it still lacks, makes sense now.
    pub const fn can_compile(self) -> bool {
        matches!(
            self,
            Self::InstantReady | Self::Untried | Self::Failed { .. }
        )
    }

    pub const fn in_progress(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Discovering
                | Self::Compiling
                | Self::Linking
                | Self::TrialQueued
                | Self::Trying
        )
    }

    /// Whether the native version can be played after a restart.
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready | Self::Declined)
    }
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
    pub ping_ms: Option<u32>,
}

/// Whether a room member can play the room's game.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemberGame {
    #[default]
    Checking,
    Ready,
    DifferentVersion,
    Missing,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoomMember<'a> {
    /// Echoed back in [`CouchCommand::AssignSeat`].
    pub id: u8,
    pub name: &'a str,
    /// Controller port `1..=4`; `None` is watching.
    pub seat: Option<u8>,
    pub game: MemberGame,
    pub ping_ms: Option<u32>,
    pub me: bool,
    pub host: bool,
    /// Host-enforced room chat and voice mute, independent of local playback.
    pub chat_muted: bool,
    /// Per-player explicit lobby readiness toggle (Room Protocol v5).
    pub ready: bool,
    /// Optional region label (e.g. `US-East`) shown in staging seat metadata.
    pub region: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RoomPhase {
    #[default]
    Lobby,
    Preparing,
    Playing,
    /// A match runs without this member.
    OthersPlaying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkQuality {
    /// Input delay of the running match.
    pub delay_ms: u32,
    /// Slowest round trip to another player.
    pub ping_ms: u32,
}

/// What last ended or changed a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomNotice<'a> {
    Desync { detail: &'a str },
    RunnerGone { title: &'a str, detail: &'a str },
    Refused { detail: &'a str },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VoiceModeChoice {
    #[default]
    Muted,
    PushToTalk,
    OpenMic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoicePeerUi {
    pub member_id: u8,
    pub speaking: bool,
    /// Smoothed RMS activity meter (`0..=100`).
    pub level_pct: u8,
    pub muted: bool,
    /// Local volume multiplier in percent (`0..=200`).
    pub volume_pct: u16,
}

impl Default for VoicePeerUi {
    fn default() -> Self {
        Self {
            member_id: 0,
            speaking: false,
            level_pct: 0,
            muted: false,
            volume_pct: 100,
        }
    }
}

impl VoicePeerUi {
    pub fn level(self) -> f32 {
        f32::from(self.level_pct.min(100)) / 100.0
    }

    pub fn volume(self) -> f32 {
        f32::from(self.volume_pct.min(200)) / 100.0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoiceState<'a> {
    pub mode: VoiceModeChoice,
    pub muted: bool,
    pub deafened: bool,
    pub ptt_active: bool,
    pub local_speaking: bool,
    /// Smoothed local mic RMS activity meter (`0..=100`).
    pub local_level_pct: u8,
    pub input_device: Option<&'a str>,
    pub input_devices: &'a [&'a str],
    pub status: Option<&'a str>,
    pub peers: &'a [VoicePeerUi],
}

impl VoiceState<'_> {
    pub fn local_level(&self) -> f32 {
        f32::from(self.local_level_pct.min(100)) / 100.0
    }

    pub fn peer(&self, member_id: u8) -> VoicePeerUi {
        self.peers
            .iter()
            .copied()
            .find(|peer| peer.member_id == member_id)
            .unwrap_or(VoicePeerUi {
                member_id,
                ..VoicePeerUi::default()
            })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoomInfo<'a> {
    pub cheat_labels: &'a [String],
    pub host_cheats: Option<Result<&'a [String], &'a str>>,
    pub review_policy: Option<[u8; 32]>,
    pub policy_error: Option<&'a str>,
    pub code: &'a str,
    pub is_host: bool,
    pub game: Option<&'a str>,
    pub members: &'a [RoomMember<'a>],
    pub phase: RoomPhase,
    /// Why the host cannot start a match yet.
    pub start_block: Option<&'a str>,
    pub link: Option<LinkQuality>,
    pub notice: Option<RoomNotice<'a>>,
    pub voice: Option<VoiceState<'a>>,
    /// One-line lockstep stall attribution shown during gameplay when paused on a peer.
    pub stall_text: Option<&'a str>,
    /// Optional ROM hash seed for the staging header box-art thumbnail.
    pub game_cover_hash: &'a str,
    /// Optional custom box-art cover for the room's active game.
    pub game_custom_cover: Option<ThumbnailImage<'a>>,
}

impl RoomInfo<'_> {
    pub(super) fn muted_by_host(&self) -> bool {
        self.members
            .iter()
            .any(|member| member.me && member.chat_muted)
    }
}

/// A game the player started that waits for its native build. Shown in place
/// of the tabs until it starts or they go back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchCard<'a> {
    pub title: &'a str,
    pub stage: LaunchStage<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchStage<'a> {
    Building {
        step: NativeStatus<'a>,
        elapsed: Duration,
    },
    /// Nothing is coming unless the player asks again.
    Stopped { reason: &'a str },
}

/// One package row inside [`ModProfilePreviewUi`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModProfilePackageUi<'a> {
    pub id: &'a str,
    pub version: &'a str,
    pub summary: &'a str,
    pub permissions: &'a str,
}

/// Pre-launch preview and approval card for a resolved M2 mod profile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModProfilePreviewUi<'a> {
    pub profile_id: &'a str,
    pub source_summary: &'a str,
    pub derived_summary: &'a str,
    pub receipt_prefix: &'a str,
    pub sim_policy_prefix: &'a str,
    pub effects_summary: &'a str,
    pub permissions_summary: &'a str,
    pub conflicts_summary: Option<&'a str>,
    pub save_location: &'a str,
    pub packages: &'a [ModProfilePackageUi<'a>],
    pub already_approved: bool,
}

/// Single active input glyph family rendered across a screen so keyboard
/// keycaps and gamepad button pills are never mixed on the same frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InputGlyphSet {
    #[default]
    KeyboardMouse,
    /// Four-button diamond with A/B/X/Y labels, LB/RB shoulders, and Menu.
    StandardAbxy,
    /// Four-button geometric shape layout (Cross/Circle/Square/Triangle, L1/R1, Options).
    ShapeButtons,
    /// Six-button classic layout (A/B, C-buttons, Z, L/R, ZR, Start).
    ClassicSixButton,
}

impl InputGlyphSet {
    pub const fn label(self) -> &'static str {
        match self {
            Self::KeyboardMouse => "Keyboard & Mouse",
            Self::StandardAbxy => "Standard Gamepad",
            Self::ShapeButtons => "Shape-Button Gamepad",
            Self::ClassicSixButton => "Classic 6-Button",
        }
    }

    pub const fn is_gamepad(self) -> bool {
        !matches!(self, Self::KeyboardMouse)
    }

    pub const fn from_controller_family(family: ControllerFamily) -> Self {
        family.glyph_set()
    }
}

/// Detected physical controller hardware family for Port 1 dynamic glyphs and
/// preset auto-selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ControllerFamily {
    #[default]
    Unknown,
    StandardAbxy,
    ShapeButtons,
    ClassicSixButton,
    InvertedAbxy,
    Generic,
}

impl ControllerFamily {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Keyboard",
            Self::StandardAbxy => "Standard Gamepad",
            Self::ShapeButtons => "Shape-Button Gamepad",
            Self::ClassicSixButton => "Classic 6-Button Controller",
            Self::InvertedAbxy => "East-Confirm Gamepad",
            Self::Generic => "Gamepad",
        }
    }

    pub const fn glyph_set(self) -> InputGlyphSet {
        match self {
            Self::Unknown => InputGlyphSet::KeyboardMouse,
            Self::StandardAbxy | Self::InvertedAbxy | Self::Generic => InputGlyphSet::StandardAbxy,
            Self::ShapeButtons => InputGlyphSet::ShapeButtons,
            Self::ClassicSixButton => InputGlyphSet::ClassicSixButton,
        }
    }
}

/// Curated non-destructive controller layout presets selectable in FTUE and
/// the Controllers & Paks drawer panel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ControllerPreset {
    ClassicSixButton,
    #[default]
    ModernDualStick,
    Keyboard,
}

impl ControllerPreset {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ClassicSixButton => "Classic 6-Button",
            Self::ModernDualStick => "Modern Dual-Stick",
            Self::Keyboard => "Keyboard",
        }
    }
}

/// Read-only live P1 controller telemetry consumed by FTUE Step 02 and the
/// Controllers & Paks calibration canvas.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LivePadPreview<'a> {
    pub device_name: &'a str,
    pub family: ControllerFamily,
    pub connected: bool,
    pub preset: ControllerPreset,
    /// Raw normalized host stick coordinates in `-1.0..=1.0`.
    pub raw_stick_x: f32,
    pub raw_stick_y: f32,
    /// Calibrated N64 stick output in `-80..=80` (`OSContPad.stick_x/y`).
    pub n64_stick_x: i8,
    pub n64_stick_y: i8,
    /// Active N64 `OSContPad.button` bitmask for live button test chips.
    pub buttons_mask: u16,
}

/// Immutable host state for the First-Time User Experience screen.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FtueState<'a> {
    pub auto_fetch_art: bool,
    pub has_analog_stick: bool,
    pub visible: bool,
    pub completed: bool,
    pub indexed_game_count: usize,
    pub pad_preview: Option<LivePadPreview<'a>>,
    pub auto_save_on_exit: bool,
    pub glyph_set: InputGlyphSet,
}

/// Exception-only status classification for one public lobby room card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OpenRoomStatus {
    /// Exact local ROM & protocol match with an open seat (zero badge clutter).
    #[default]
    Joinable,
    /// Room uses another build/protocol or another edition of the same game.
    WrongVersion,
    /// Player does not have a matching local ROM yet.
    RomRequired,
    /// Room is currently playing a match (disabled `In Match` action, never `Watch`).
    InMatch,
    /// All player seats are currently filled.
    Full,
}

/// One public room entry displayed in the Online Lobby browser and Join Room modal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenRoomItem<'a> {
    pub code: &'a str,
    pub game_title: &'a str,
    pub host_name: &'a str,
    pub seated_count: u8,
    pub max_seats: u8,
    pub ping_ms: Option<u32>,
    pub region: Option<&'a str>,
    pub library_match: bool,
    /// Hex SHA-256 of the room's ROM (for procedural art seed and `Locate ROM` auto-join).
    pub rom_sha256: &'a str,
    pub voice_enabled: bool,
    pub cheats_enabled: bool,
    pub in_match: bool,
    pub status: OpenRoomStatus,
    /// Opt-in local custom cover raster when the ROM is in the player's library.
    pub custom_cover: Option<ThumbnailImage<'a>>,
}

/// Per-feature honest availability gating for Video Enhancements so the UI
/// never exposes a no-op toggle when the backend lacks support or netplay
/// locks deterministic settings.
///
/// Defaults fail-closed to [`Self::Unavailable`] so an unpopulated
/// [`EnhancementsState::default`] never advertises an unshipped enhancement as
/// interactive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureAvailability<'a> {
    Available,
    Unavailable {
        reason: &'a str,
    },
    LockedInMatch {
        reason: &'a str,
    },
}

impl Default for FeatureAvailability<'_> {
    fn default() -> Self {
        Self::Unavailable {
            reason: "Not available in this build",
        }
    }
}

impl<'a> FeatureAvailability<'a> {
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }

    pub const fn is_unavailable(self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }

    pub const fn is_locked_in_match(self) -> bool {
        matches!(self, Self::LockedInMatch { .. })
    }

    pub const fn reason(self) -> Option<&'a str> {
        match self {
            Self::Available => None,
            Self::Unavailable { reason } | Self::LockedInMatch { reason } => Some(reason),
        }
    }
}

/// True Widescreen camera mode exposed in Video Enhancements (`#1258`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WidescreenMode {
    #[default]
    Classic4x3,
    Wide16x9,
    Ultra21x9,
}

impl WidescreenMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Classic4x3 => "4:3 Classic",
            Self::Wide16x9 => "16:9 Wide",
            Self::Ultra21x9 => "21:9 Ultra",
        }
    }

    pub const fn to_aspect(self) -> GameAspect {
        match self {
            Self::Classic4x3 => GameAspect::FourThree,
            Self::Wide16x9 => GameAspect::Wide16x9,
            Self::Ultra21x9 => GameAspect::Ultra21x9,
        }
    }

    pub const fn from_aspect(aspect: GameAspect) -> Self {
        match aspect {
            GameAspect::FourThree | GameAspect::Fill => Self::Classic4x3,
            GameAspect::Wide16x9 => Self::Wide16x9,
            GameAspect::Ultra21x9 => Self::Ultra21x9,
        }
    }
}

/// 2D HUD & sprite upscaling mode exposed in Video Enhancements (`#1270`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum HudUpscaleMode {
    #[default]
    Original,
    Sharp,
    Smart2D,
}

impl HudUpscaleMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Sharp => "Sharp",
            Self::Smart2D => "Smart 2D",
        }
    }
}

/// Per-feature state and honest availability gating for the Quick Drawer's
/// Video Enhancements sub-view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnhancementsState<'a> {
    pub widescreen_mode: WidescreenMode,
    pub solo_screen_crop_availability: FeatureAvailability<'a>,
    pub widescreen: FeatureAvailability<'a>,
    pub anisotropic_16x: bool,
    pub anisotropic_16x_availability: FeatureAvailability<'a>,
    pub deband_32bit: bool,
    pub deband_32bit_availability: FeatureAvailability<'a>,
    pub float_precision: bool,
    pub float_precision_availability: FeatureAvailability<'a>,
    pub remaster_lighting: bool,
    pub remaster_lighting_availability: FeatureAvailability<'a>,
    pub hud_upscale: HudUpscaleMode,
    pub hud_upscale_availability: FeatureAvailability<'a>,
    pub studio_monitor_crt: bool,
    pub studio_monitor_crt_availability: FeatureAvailability<'a>,
    pub smooth_motion_availability: FeatureAvailability<'a>,
}

impl<'a> EnhancementsState<'a> {
    /// Whether any enhancement toggle in this snapshot is currently interactive.
    pub const fn any_available(&self) -> bool {
        self.solo_screen_crop_availability.is_available()
            || self.widescreen.is_available()
            || self.anisotropic_16x_availability.is_available()
            || self.deband_32bit_availability.is_available()
            || self.float_precision_availability.is_available()
            || self.remaster_lighting_availability.is_available()
            || self.hud_upscale_availability.is_available()
            || self.studio_monitor_crt_availability.is_available()
            || self.smooth_motion_availability.is_available()
    }

    /// Return a copy with netplay-sensitive features locked during online matches.
    pub const fn locked_for_match(mut self, reason: &'a str) -> Self {
        if self.widescreen.is_available() {
            self.widescreen = FeatureAvailability::LockedInMatch { reason };
        }
        if self.smooth_motion_availability.is_available() {
            self.smooth_motion_availability = FeatureAvailability::LockedInMatch { reason };
        }
        self
    }
}

/// Active button-remap listening state with remaining countdown seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemapListeningState {
    pub button: crate::model::N64Button,
    pub remaining_secs: u8,
}

/// Guided octagonal stick calibration progress surfaced in the controller studio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StickCalibrationUiState {
    #[default]
    Idle,
    Sweeping {
        progress_percent: u8,
    },
}

/// Per-game cartridge save chip selection surfaced in Home and Drawer settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SaveChipChoice {
    #[default]
    Auto,
    Eeprom4k,
    Eeprom16k,
    Sram,
    FlashRam,
    None,
}

impl SaveChipChoice {
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::Eeprom4k,
        Self::Eeprom16k,
        Self::Sram,
        Self::FlashRam,
        Self::None,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Eeprom4k => "EEPROM 4k",
            Self::Eeprom16k => "EEPROM 16k",
            Self::Sram => "SRAM",
            Self::FlashRam => "FlashRAM",
            Self::None => "None",
        }
    }

    pub const fn toml_token(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Eeprom4k => Some("eeprom4k"),
            Self::Eeprom16k => Some("eeprom16k"),
            Self::Sram => Some("sram"),
            Self::FlashRam => Some("flash"),
            Self::None => Some("none"),
        }
    }

    pub fn from_toml_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "eeprom4k" | "eeprom-4k" => Some(Self::Eeprom4k),
            "eeprom16k" | "eeprom-16k" => Some(Self::Eeprom16k),
            "sram" => Some(Self::Sram),
            "flash" | "flashram" => Some(Self::FlashRam),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// One labeled GameShark cheat entry shown in the Offline Cheats panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheatRuleItem<'a> {
    pub label: &'a str,
    pub enabled: bool,
    pub line_count: usize,
}

/// Per-ROM offline GameShark cheats snapshot (strictly offline only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OfflineCheatsState<'a> {
    pub entries: &'a [CheatRuleItem<'a>],
    pub status: Option<&'a str>,
    pub status_is_error: bool,
    pub restart_required: bool,
    pub cheats_path: Option<&'a str>,
}

/// Per-game Saves, Save Chip, and Offline Cheats panel opened from Home
/// without forcing a full game boot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GameSettingsModalState<'a> {
    pub game_id: &'a str,
    pub title: &'a str,
    pub raw_title: Option<&'a str>,
    pub custom_title: Option<&'a str>,
    pub genre: Option<&'a str>,
    pub custom_genre: Option<&'a str>,
    pub rom_sha256: Option<&'a str>,
    pub save_chip: SaveChipChoice,
    pub detected_save_chip: Option<&'a str>,
    pub save_file_summary: &'a str,
    pub in_room: bool,
    pub cheats: Option<OfflineCheatsState<'a>>,
    pub notice: Option<&'a str>,
    /// Native AOT status for the tucked-away Advanced / Compatibility Fallback section.
    pub native: NativeStatus<'a>,
    /// Optional host note when the local native compiler is unavailable.
    pub engine_unavailable_note: Option<&'a str>,
}

/// Snapshot rendered by the Quick Drawer's Controllers & Paks studio panel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ControllerStudioState<'a> {
    /// Active 1-based controller port (`1..=4`; `0` defaults to `1`).
    pub selected_port: u8,
    pub pad_preview: LivePadPreview<'a>,
    pub active_preset: ControllerPreset,
    pub deadzone_percent: u8,
    pub calibration: StickCalibrationUiState,
    pub has_custom_calibration: bool,
    pub remap_listening: Option<RemapListeningState>,
    pub bindings: &'a [(crate::model::N64Button, &'a str)],
    pub rumble_enabled: bool,
    pub ptt_key_label: &'a str,
    pub ptt_gamepad_label: &'a str,
    pub ptt_listening_keyboard: bool,
    pub ptt_listening_gamepad: bool,
    pub glyph_set: InputGlyphSet,
}

impl ControllerStudioState<'_> {
    pub const fn active_port(&self) -> u8 {
        match self.selected_port {
            1..=4 => self.selected_port,
            _ => 1,
        }
    }
}

/// Per-entry install status in the Free Open-Source Games modal (`#1280`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HomebrewInstallStatus<'a> {
    #[default]
    Available,
    Downloading {
        received_bytes: u64,
        total_bytes: u64,
    },
    Verifying,
    Installed {
        shelf_game_id: &'a str,
    },
    Failed {
        reason: &'a str,
    },
}

/// One curated open-source game card shown in the Free Games shelf (`#1280`, `#1365`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomebrewGameItem<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub author: &'a str,
    pub genre: &'a str,
    pub license: &'a str,
    pub summary: Option<&'a str>,
    pub size_bytes: u64,
    pub format: &'a str,
    pub status: HomebrewInstallStatus<'a>,
    /// Optional decoded 10:7 cover art; falls back to deterministic procedural cover art.
    pub cover: Option<ThumbnailImage<'a>>,
}

/// Load state for the opt-in Free Open-Source Games catalog (`#1280`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HomebrewCatalogState<'a> {
    #[default]
    Idle,
    Loading,
    Ready,
    Error {
        message: &'a str,
    },
}

/// Host snapshot for the Free Open-Source Games drawer/modal (`#1280`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HomebrewShelfUi<'a> {
    pub open: bool,
    pub catalog: HomebrewCatalogState<'a>,
    pub entries: &'a [HomebrewGameItem<'a>],
    pub busy_id: Option<&'a str>,
    pub notice: Option<&'a str>,
}

/// Host-persisted global defaults surfaced in the Home Settings view (`#1365`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HomeSettingsUi<'a> {
    pub aspect: GameAspect,
    pub filter: ViewFilter,
    pub msaa: crate::MsaaMode,
    pub volume_percent: u8,
    pub muted: bool,
    pub mute_on_unfocus: bool,
    pub latency_preset: LatencyPresetChoice,
    pub controller_preset: ControllerPreset,
    pub deadzone_percent: u8,
    pub rumble_enabled: bool,
    pub default_roms_dir: &'a str,
    pub library_folders: &'a [&'a str],
    pub app_version: &'a str,
    pub engine_summary: &'a str,
}

/// Default production WebSocket relay URL shown in the Multiplayer relay switcher.
pub const PRODUCTION_RELAY_URL: &str = "wss://relay.fn64.app";
/// Default local/LAN WebSocket relay URL offered in the Multiplayer relay switcher.
pub const LOCAL_RELAY_URL: &str = "ws://127.0.0.1:8787";

/// Immutable host state rendered by [`super::CouchUi::run_home`].
#[derive(Debug, Clone, Default)]
pub struct CouchHomeSnapshot<'a> {
    pub profiles: &'a [super::profile_picker::UserProfile],
    pub active_player: Option<&'a str>,
    pub photos: &'a [(String, egui::TextureId)],
    pub auto_fetch_art: bool,
    pub games: &'a [CouchGame<'a>],
    /// Most recently played available game id driving the Continue Playing hero.
    pub continue_game_id: Option<&'a str>,
    /// First-Time User Experience state, when onboarding is active.
    pub ftue: Option<FtueState<'a>>,
    /// Whether the Frictionless Join Room modal is currently open.
    pub join_modal_open: bool,
    /// Opt-in Free Open-Source Games shelf modal (`#1280`).
    pub homebrew: Option<HomebrewShelfUi<'a>>,
    /// Public open rooms shown in the Online Lobby browser and Join Room modal.
    pub open_rooms: &'a [OpenRoomItem<'a>],
    pub open_rooms_status: Option<&'a str>,
    /// Measured single-hop RTT to the active relay (shown in the Online status strip).
    pub relay_rtt_ms: Option<u32>,
    /// Optional region label for the active relay strip (e.g. `US-East`).
    pub relay_region: Option<&'a str>,
    /// Non-default relay host awaiting explicit user confirmation before join.
    pub custom_relay_confirmation: Option<&'a str>,
    /// Single active input glyph family for home-view hints.
    pub glyph_set: InputGlyphSet,
    /// Effective keyboard Push-to-Talk keycap label for Room Staging, or `None`
    /// when PTT is disabled or bound to an N64 control.
    pub ptt_key_label: Option<&'a str>,
    /// Whether games are compiled without being asked for; `None` when this
    /// build cannot compile games.
    pub automatic_native: Option<bool>,
    /// Persistent opt-in play-now preference (`[native] play-while-building`);
    /// `None` when this build cannot compile games.
    pub play_while_building: Option<bool>,
    /// Native Build Center snapshot (queue, trials, cache footprint, engine requirements).
    pub build_center: Option<BuildCenterUi<'a>>,
    /// Ordered top-down Build Queue snapshot (active builds + waiting order + concurrency).
    pub build_queue: Option<BuildQueueUi<'a>>,
    /// Honest plain-English 1-line note when no native compiler is bundled/available.
    pub engine_unavailable_note: Option<&'a str>,
    /// True while the background library folder indexer is actively scanning.
    pub library_indexing: bool,
    /// Pre-join netplay invite preflight card shown in Multiplayer before joining.
    pub invite_preflight: Option<InvitePreflightUi<'a>>,
    /// Active WebSocket relay URL for hosting/joining rooms.
    pub relay_url: &'a str,
    /// Pre-launch mod profile preview & approval card (when a profile is staged for review).
    pub mod_profile_preview: Option<ModProfilePreviewUi<'a>>,
    /// Per-game Saves, Save Chip, and Offline Cheats panel opened from Home.
    pub game_settings: Option<GameSettingsModalState<'a>>,
    /// Global Display, Audio, Controller, Library Folder, and About state for Settings tab.
    pub home_settings: Option<HomeSettingsUi<'a>>,
    /// Full Comp B + Comp C Controls Inspector snapshot for the Couch Controls view.
    pub controls_inspector: Option<crate::controls::ControlsInspectorSnapshot<'a>>,
    /// Ports P1 through P4.
    pub ports: [CouchPort<'a>; 4],
    /// Connected controller name, if any.
    pub controller: Option<&'a str>,
    pub room: Option<RoomInfo<'a>>,
    /// Room chat, shown while in a room.
    pub chat: &'a [ChatLine<'a>],
    pub launch: Option<LaunchCard<'a>>,
    pub status: Option<&'a str>,
    pub error: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HomeTab {
    #[default]
    Library,
    Multiplayer,
    Settings,
    AddRom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DrawerTab {
    #[default]
    Couch,
    Saves,
    VisualsAndMods,
    Export,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InternalResolution {
    #[default]
    Original,
    Double,
    Quadruple,
    Auto,
}

/// Rolling HD presentation coverage over unique guest fields (never counting
/// repeated window redraws or holds as new guest motion).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HdCoverageStats {
    pub total_fields: u16,
    pub enhanced_fields: u16,
    pub refused_fields: u16,
    pub suppressed_fields: u16,
}

impl HdCoverageStats {
    pub const fn hd_share_percent(self) -> Option<u8> {
        if self.total_fields == 0 {
            None
        } else {
            Some(
                ((self.enhanced_fields as u32 * 100 + self.total_fields as u32 / 2)
                    / self.total_fields as u32) as u8,
            )
        }
    }
}

/// Host audio queue & display latency preset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LatencyPresetChoice {
    #[default]
    Safe,
    Low,
}

impl LatencyPresetChoice {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Safe => "Safe",
            Self::Low => "Low",
        }
    }
}

/// Concrete present mode preference exposed to the drawer. Only modes actually
/// reported by the active swapchain surface are offered (never VRR).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresentModeOption {
    #[default]
    Auto,
    Fifo,
    Mailbox,
    FifoRelaxed,
    Immediate,
}

impl PresentModeOption {
    pub(super) fn negotiated_label(mode: &str) -> &str {
        match mode {
            "Mailbox" => Self::Mailbox.label(),
            other => other,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Fifo => "FIFO",
            Self::Mailbox => "Low Latency",
            Self::FifoRelaxed => "FIFO Relaxed",
            Self::Immediate => "Immediate",
        }
    }
}

/// Live audio & display latency state shown in the drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencyState<'a> {
    pub preset: LatencyPresetChoice,
    pub audio_target_ms: u32,
    pub audio_available: bool,
    pub audio_underrun_delta: Option<u64>,
    pub negotiated_present_mode: &'a str,
    pub max_frame_latency: u32,
    pub selected_present_mode: PresentModeOption,
    pub supported_present_modes: &'a [PresentModeOption],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GameAspect {
    #[default]
    FourThree,
    Wide16x9,
    Ultra21x9,
    Fill,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewFilter {
    #[default]
    Clean,
    CrtScanlines,
    ApertureGrille,
    StudioMonitorCrt,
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
            Self::InstantPlay => "Compatibility Fallback",
            Self::LocalNativeAot => "Native AOT",
        }
    }

    /// Short mode label shown in the compact side-panel live stats readout.
    pub const fn stats_label(self) -> &'static str {
        self.label()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaleRecovery {
    pub consecutive: u16,
    pub required: u16,
    pub last_blocker: Option<&'static str>,
}

/// Live performance and presentation-scale readout rendered in the side panel
/// (never overlaid on the game viewport).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LiveStats<'a> {
    /// Presented host frames per second, if measured.
    pub present_fps: Option<f32>,
    /// Emulated VI fields per second (median-interval rate), if measured.
    pub vi_fps: Option<f32>,
    /// Median VI field frame time in milliseconds, if measured.
    pub frame_time_ms: Option<f32>,
    /// Requested presentation resolution scale factor (`1`, `2`, `4`).
    pub requested_scale: u32,
    /// Active presented resolution scale factor (`1`, `2`, `4`).
    pub actual_scale: u32,
    /// Short reason when `requested_scale > actual_scale` (for example
    /// `"unsupported scene"`, `"timed out"`, `"warming up"`).
    pub scale_fallback_reason: Option<&'a str>,
    pub recovery: Option<ScaleRecovery>,
    /// True when the player selected Auto display-fit resolution mode.
    pub auto_scale: bool,
    /// Predicted raster dimensions `(width, height)` for the active request.
    pub predicted_raster: Option<(u32, u32)>,
    /// True when Auto capped scale to stay within the 8,388,608-pixel raster limit.
    pub raster_budget_capped: bool,
    /// Rolling HD coverage over unique guest fields while >1× is requested.
    pub hd_coverage: Option<HdCoverageStats>,
    /// Negotiated swapchain present mode label (e.g. `"FIFO"`, `"Mailbox"`).
    pub negotiated_present_mode: Option<&'a str>,
    /// Negotiated swapchain `desired_maximum_frame_latency`.
    pub max_frame_latency: Option<u32>,
    /// Active latency preset label (`"Safe"` or `"Low"`).
    pub latency_preset_label: Option<&'a str>,
    /// Underrun callbacks observed since the active latency preset took effect.
    pub audio_underrun_delta: Option<u64>,
    /// Active graphics backend label (for example `"Metal"`, `"Vulkan"`, `"DX12"`).
    pub graphics_backend: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualPreset {
    Original,
    CrispHd,
    Remaster,
    Crt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureImportAction {
    ChooseSourceFolder,
    ChooseNrmArchive,
    ChooseManualPair,
    ToggleSubsetApproval(bool),
    PrevPage,
    NextPage,
    Confirm,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureAction {
    OpenFolder,
    CopyPath,
    ChooseFolder,
    AddPack,
    ResetFolder,
    Reload,
    Cancel,
    SetOverridesEnabled(bool),
    SetDump(bool),
    Import(TextureImportAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureImportRowItem<'a> {
    pub source_path: &'a str,
    pub category: &'a str,
    pub target_key: Option<&'a str>,
    pub detail: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureImportNrmInfo<'a> {
    pub id: &'a str,
    pub game_id: &'a str,
    pub version: &'a str,
    pub display_name: Option<&'a str>,
    pub authors: &'a str,
    pub dependencies: &'a str,
    pub unknown_fields: &'a str,
    pub metadata_only_reason: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextureImportPreview<'a> {
    pub job_id: u64,
    pub source_label: &'a str,
    pub is_nrm: bool,
    pub inspection_only: bool,
    pub nrm_info: Option<TextureImportNrmInfo<'a>>,
    pub proven_count: usize,
    pub manual_count: usize,
    pub unmatched_count: usize,
    pub ambiguous_count: usize,
    pub unsupported_count: usize,
    pub invalid_count: usize,
    pub unsafe_count: usize,
    pub coalesced_duplicates: usize,
    pub rows: &'a [TextureImportRowItem<'a>],
    pub total_rows: usize,
    pub displayed_cap: usize,
    pub page_index: usize,
    pub page_count: usize,
    pub requires_subset_approval: bool,
    pub subset_approved: bool,
    pub can_confirm: bool,
    pub confirm_blocked_reason: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureMatchedItem<'a> {
    pub hash: &'a str,
    pub file_name: &'a str,
    pub format: &'a str,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureInvalidItem<'a> {
    pub file_name: &'a str,
    pub category: &'a str,
    pub detail: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureConflictItem<'a> {
    pub hash: &'a str,
    pub winner_file: &'a str,
    pub shadowed_file: &'a str,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalTextures<'a> {
    pub folder: &'a str,
    pub pack_name: Option<&'a str>,
    pub pack_format: Option<&'a str>,
    pub default_folder: bool,
    pub dumps: &'a str,
    pub overrides_enabled: bool,
    pub indexed: Option<usize>,
    pub loaded_on_gpu: usize,
    pub generation: u64,
    pub dumping: bool,
    pub dumped_count: u64,
    pub skipped_existing_dumps: u64,
    pub dump_errors: u64,
    pub matched: &'a [TextureMatchedItem<'a>],
    pub matched_total: usize,
    pub invalid: &'a [TextureInvalidItem<'a>],
    pub invalid_total: usize,
    pub conflicts: &'a [TextureConflictItem<'a>],
    pub conflicts_total: usize,
    pub rejected_preview: bool,
    pub drop_hovered: bool,
    pub inactive_reason: Option<&'a str>,
    pub busy: bool,
    pub message: Option<&'a str>,
    pub message_is_error: bool,
    pub observed_tiles: usize,
    pub observations_invalidated: Option<&'a str>,
    pub last_import_tree_hash: Option<&'a str>,
    pub import_preview: Option<TextureImportPreview<'a>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VisualsState {
    pub solo_screen_crop: crate::settings::SoloScreenCrop,
    pub resolution: InternalResolution,
    /// Resolved scale factor (`1`, `2`, `4`) when `resolution == Auto`.
    pub resolved_scale: Option<u32>,
    /// Predicted host raster dimensions `(width, height)`.
    pub predicted_raster: Option<(u32, u32)>,
    /// True when Auto rejected a higher viewport-fitting scale due to the 8.4M px cap.
    pub raster_budget_capped: bool,
    pub aspect: GameAspect,
    /// A camera profile owns framing when present.
    pub camera: Option<&'static str>,
    pub filter: ViewFilter,
    pub msaa: crate::MsaaMode,
    pub instant_replay: bool,
    pub vsync: bool,
    pub vsync_locked: Option<&'static str>,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatLine<'a> {
    /// Empty for a notice from the app.
    pub author: &'a str,
    pub text: &'a str,
    /// Sender controller port `1..=4` for color-coded `P1`-`P4` chat tags.
    pub seat: Option<u8>,
    /// Local receipt UTC Unix timestamp in seconds (`0` if unavailable).
    pub received_at_unix_secs: u64,
}

/// One of the running game's four save-state slots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StateSlot {
    #[default]
    One,
    Two,
    Three,
    Four,
}

impl StateSlot {
    pub const ALL: [Self; 4] = [Self::One, Self::Two, Self::Three, Self::Four];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn label(self) -> &'static str {
        ["1", "2", "3", "4"][self.index()]
    }
}

pub use super::save_model::{
    SaveStateBindings, SaveStates, SaveStatesAvailability, SlotCardState, ThumbnailImage,
    UndoBanner,
};

/// A short message over the game. The host decides how long it stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Toast<'a> {
    pub text: &'a str,
    pub failed: bool,
}

/// Destination for opt-in relative mouse routing on Port 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MouseRouteMode {
    #[default]
    Off,
    CButtons,
    AnalogStick,
}

/// Selectable hold-to-fast-forward keyboard hotkey presets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FastForwardHotkey {
    #[default]
    Space,
    Backquote,
    F8,
    Disabled,
}

impl FastForwardHotkey {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Space => "Space",
            Self::Backquote => "`",
            Self::F8 => "F8",
            Self::Disabled => "Off",
        }
    }
}

/// Per-game input profile, right-stick tuning, mouse routing, and fast-forward
/// snapshot rendered in the Couch Drawer's Controls section.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ControlsState<'a> {
    pub per_game_profile: bool,
    pub can_use_per_game: bool,
    pub right_stick_threshold: f32,
    pub right_stick_hysteresis: f32,
    pub right_stick_invert_x: bool,
    pub right_stick_invert_y: bool,
    pub mouse_mode: MouseRouteMode,
    pub mouse_sensitivity: f32,
    pub mouse_invert_x: bool,
    pub mouse_invert_y: bool,
    pub mouse_captured: bool,
    pub fast_forward_hotkey: FastForwardHotkey,
    pub fast_forward_active: bool,
    pub fast_forward_blocked: Option<&'a str>,
    pub ptt_key_label: &'a str,
    pub ptt_gamepad_label: &'a str,
    pub ptt_listening_keyboard: bool,
    pub ptt_listening_gamepad: bool,
}

/// Honest host physical haptic support on one controller port, strictly
/// separate from guest N64 Rumble Pak motor state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PortHapticCapability {
    #[default]
    NoGamepad,
    Supported,
    Unsupported,
    Failed,
}

impl PortHapticCapability {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NoGamepad => "No haptic device",
            Self::Supported => "Host haptics ready",
            Self::Unsupported => "No host haptics",
            Self::Failed => "Host haptics failed",
        }
    }

    pub const fn can_test(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// Explicit per-port hardware & rumble status in the Accessories port map.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortAccessoryStatus<'a> {
    pub port: u8,
    pub device_name: Option<&'a str>,
    pub gamepad_connected: bool,
    pub guest_connected: bool,
    pub guest_motor_active: bool,
    pub host_haptics: PortHapticCapability,
    pub test_rumble_active: bool,
}

/// Restart-safe Port 1 accessory selection (Transfer Pak hot-swapping is not
/// exposed here).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum P1AccessoryChoice {
    #[default]
    RumblePak,
    ControllerPak,
    None,
}

impl P1AccessoryChoice {
    pub const fn label(self) -> &'static str {
        match self {
            Self::RumblePak => "Rumble Pak",
            Self::ControllerPak => "Controller Pak",
            Self::None => "None",
        }
    }
}

/// One P1 Controller Pak recovery copy shown in the backup browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PakBackupItem<'a> {
    pub file_name: &'a str,
    pub label: &'a str,
    pub size_kib: u32,
}

/// Explicit P1–P4 port map, P1 restart-safe accessory selector, and P1
/// Controller Pak backup browser snapshot.
#[derive(Debug, Clone, Default)]
pub struct AccessoriesState<'a> {
    pub ports: [PortAccessoryStatus<'a>; 4],
    pub active_p1: P1AccessoryChoice,
    pub saved_p1: P1AccessoryChoice,
    pub p1_restart_required: bool,
    pub p1_locked_reason: Option<&'a str>,
    pub pak_backups: &'a [PakBackupItem<'a>],
    pub pak_status: Option<&'a str>,
    pub pak_restore_busy: bool,
}

/// Truthful state of the opt-in "Smooth 3D motion" guarded 3D interpolation
/// toggle rendered in the Visuals & Mods drawer tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SmoothMotionState<'a> {
    pub enabled: bool,
    /// True ONLY when real interior subframes (`0 < alpha < 1`) are actively
    /// being submitted.
    pub active: bool,
    /// Honest explanation whenever `enabled` is true (or unsupported) and
    /// interpolation is currently inactive or suspended (never rewrites user
    /// settings).
    pub inactive_reason: Option<&'a str>,
    /// Distinct guest frames presented (never inflated by interpolated subframes).
    pub guest_frames: u64,
    /// Distinct interpolated subframes submitted (strictly separate from guest frames).
    pub interpolated_subframes: u64,
    /// Observed distinct 3D scene update rate in Hz, when locked.
    pub distinct_scene_hz: Option<u16>,
}

/// Game output is independent of the microphone and room voice controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameAudio {
    pub volume_percent: u8,
    pub muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameAudioChange {
    Volume { percent: u8, commit: bool },
    Mute(bool),
}

impl From<GameAudioChange> for crate::UiCommand {
    fn from(change: GameAudioChange) -> Self {
        match change {
            GameAudioChange::Volume { percent, commit } => Self::SetMasterVolume {
                volume: f32::from(percent.min(100)) / 100.0,
                commit,
            },
            GameAudioChange::Mute(muted) => Self::SetMuted(muted),
        }
    }
}

/// Immutable host state rendered by [`super::CouchUi::run_game`].
#[derive(Debug, Clone, Default)]
pub struct GameSnapshot<'a> {
    pub diagnostics: crate::model::DiagnosticStatus<'a>,
    /// Active game display title shown in the Floating `F1` Quick Drawer header.
    pub game_title: Option<&'a str>,
    pub ports: [CouchPort<'a>; 4],
    /// `None` when not in a room; chat and link sharing are then disabled.
    pub room: Option<RoomInfo<'a>>,
    pub chat: &'a [ChatLine<'a>],
    pub muted: bool,
    pub deafened: bool,
    pub save_chip: Option<&'a str>,
    pub fps: Option<f32>,
    pub engine: EngineMode,
    pub game_audio: Option<GameAudio>,
    pub visuals: VisualsState,
    pub latency: Option<LatencyState<'a>>,
    pub motion: Option<&'a str>,
    pub smooth_motion: Option<SmoothMotionState<'a>>,
    pub preset_message: Option<&'a str>,
    pub can_restore: bool,
    pub textures: Option<LocalTextures<'a>>,
    pub export: ExportStatus<'a>,
    /// The running game's native build. `engine` says what is running now.
    pub native: NativeStatus<'a>,
    /// Live elapsed duration when a background native build or trial is running.
    pub native_elapsed: Option<Duration>,
    /// Honest plain-English 1-line note when no native compiler is bundled/available.
    pub native_unavailable_note: Option<&'a str>,
    /// See [`CouchHomeSnapshot::automatic_native`].
    pub automatic_native: Option<bool>,
    /// An online match is on, with or without a room. A restart would end it.
    pub in_match: bool,
    /// `None` when this session cannot save its state.
    pub save_states: Option<SaveStates<'a>>,
    /// Stays over the game, above any toast, for as long as the host sets it.
    pub warning: Option<&'a str>,
    pub toast: Option<Toast<'a>>,
    /// Live performance & presentation-scale telemetry pinned in the side panel.
    /// When `None`, the Couch tab renders the legacy single-line telemetry pill.
    pub live_stats: Option<LiveStats<'a>>,
    /// Per-game controls, right-stick tuning, mouse routing, and fast-forward.
    pub controls: Option<ControlsState<'a>>,
    /// Explicit P1–P4 port map, rumble tests, P1 accessory choice, and pak backups.
    pub accessories: Option<AccessoriesState<'a>>,
    /// Per-feature Video Enhancements state and honest availability gating.
    pub enhancements: Option<EnhancementsState<'a>>,
    /// Interactive controller preset, remapper, and octagonal stick studio state.
    pub controller_studio: Option<ControllerStudioState<'a>>,
    /// Whether offline periodic + exit auto-save is enabled.
    pub auto_save_enabled: bool,
    /// Dedicated pinned Auto-Save slot card (strictly separate from manual Slots 1–4).
    pub auto_save_card: Option<SlotCardState<'a>>,
    /// Exact unloadable reason when `auto_save_card` is `Filled { loadable: false, .. }`.
    pub auto_save_unloadable_reason: Option<super::save_model::UnloadableReason>,
    /// Per-game Save Chip override selector for the running ROM.
    pub save_chip_choice: Option<SaveChipChoice>,
    /// True when a Save Chip override change requires a restart to take effect.
    pub save_chip_restart_required: bool,
    /// Per-ROM offline GameShark cheats panel (strictly hidden during online matches).
    pub offline_cheats: Option<OfflineCheatsState<'a>>,
    /// Single active input glyph family for in-game drawer hints.
    pub glyph_set: InputGlyphSet,
    /// True when launched via `--standalone`: shows an honest 1-line note in
    /// `Online Room` instead of dead hosting/joining buttons.
    pub standalone_mode: bool,
    /// Effective unbound keyboard Quick-Chat keycap label during play, or `None`
    /// when suppressed because the key is bound to an N64 control.
    pub quick_chat_key_label: Option<&'a str>,
    /// Current UTC Unix timestamp in seconds for deterministic chat-toast fading.
    /// `0` lets the UI fall back to wall-clock / unaged display.
    pub now_unix_secs: u64,
}

/// Typed user actions from either Couch view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CouchCommand {
    ExportDiagnosticZip,
    Profile(super::profile_picker::ProfilePickerAction),
    SetAutoFetchArt(bool),
    /// Show the host's native file picker for a ROM.
    OpenRomDialog,
    /// A `.z64`/`.n64`/`.v64`/`.zip` file was dropped. Content is not yet validated.
    RomDropped(PathBuf),
    /// Anything else dropped on the home view, such as a folder of ROMs. The
    /// host decides what it is.
    PathDropped(PathBuf),
    Play {
        id: String,
    },
    ColdBoot {
        id: String,
    },
    ManageSaves {
        id: String,
    },
    /// Start this shelf game immediately on the dynamic engine (`--no-build-first`)
    /// rather than waiting for its native build.
    PlayDynamic {
        id: String,
    },
    /// Open a local file picker to select a `fn64.mod-profile.v1` manifest for this ROM.
    ChooseModProfile {
        id: String,
    },
    /// Explicitly approve the previewed mod profile receipt (`R`) and launch it.
    ApproveAndLaunchModProfile,
    /// Launch the original base ROM unmodified instead of the previewed mod profile.
    LaunchUnmodifiedFromModPreview,
    /// Dismiss the mod profile preview without launching or taking locks.
    DismissModProfilePreview,
    /// Go back to the library instead of waiting for the [`LaunchCard`]'s game.
    CancelLaunch,
    /// Start its native build again.
    RetryLaunch,
    /// Start it on the dynamic engine now.
    PlayOnDynamic,
    /// Compile this game to native code in the background.
    CompileNative {
        id: String,
    },
    /// Stop compiling this game, or forget that it waits.
    StopNative {
        id: String,
    },
    /// Play this game, which has a native version, on this engine from now on.
    ChooseEngine {
        id: String,
        mode: EngineMode,
    },
    /// Compile every listed game that has no native code yet.
    CompileAllNative,
    /// Move a waiting native build to the top of the Build Queue.
    BuildQueueMoveTop {
        id: String,
    },
    /// Move a waiting native build up one position in the Build Queue.
    BuildQueueMoveUp {
        id: String,
    },
    /// Move a waiting native build down one position in the Build Queue.
    BuildQueueMoveDown {
        id: String,
    },
    /// Cancel all waiting builds and non-launch active background builds atomically.
    CancelAllNativeBuilds,
    /// Persist bounded native build queue concurrency (`Auto` / `1` / `2`).
    SetBuildConcurrency(BuildConcurrency),
    /// Compile games without being asked, or stop doing so.
    SetAutomaticNative(bool),
    /// Persist opt-in play-now preference (`[native] play-while-building`).
    SetPlayWhileBuilding(bool),
    /// Retry a failed or unbuilt native build from the Build Center.
    RetryNativeBuild {
        id: String,
    },
    /// Trigger explicit in-app layered Native Speed download and installation.
    StartNativeSpeedInstall,
    /// Cooperatively cancel an active Native Speed download.
    CancelNativeSpeedInstall,
    /// Launch macOS `xcode-select --install` for Apple Command Line Tools.
    InstallAppleCommandLineTools,
    /// Re-probe local native setup readiness without network I/O.
    RecheckNativeSetup,
    /// Star or unstar a game in the active profile's library.
    ToggleFavorite {
        id: String,
    },
    /// Open a local file dialog to bind an opt-in PNG cover to this game.
    ChooseCustomCover {
        id: String,
    },
    /// Clear a game's opt-in local PNG cover, reverting to procedural art.
    ClearCustomCover {
        id: String,
    },
    /// Locate a moved ROM file to repair/relink an unavailable shelf entry.
    RepairMissingRom {
        id: String,
    },
    /// Add a user-chosen ROM folder for asynchronous background indexing.
    AddLibraryFolder,
    /// Remove a previously added user ROM folder from the library list.
    RemoveLibraryFolder(PathBuf),
    /// Run pre-join netplay invite preflight without entering the room yet.
    RunInvitePreflight {
        code: String,
    },
    /// Enter the room after reviewing a passing invite preflight report.
    ConfirmJoinAfterPreflight {
        code: String,
    },
    /// Host a room for this game, or switch the hosted room to it.
    HostOnline {
        id: String,
        /// Admit only players with the room link.
        private: bool,
    },
    /// Explicit opt-in to list the selected game in the public directory.
    HostPublicRoom {
        id: String,
    },
    /// Join by room code or room link.
    JoinRoom {
        code: String,
    },
    /// Refresh the public Online Lobby directory from the active relay.
    RefreshOpenRooms,
    /// Open the ROM picker for a public room whose ROM is missing or a wrong version;
    /// auto-joins once the chosen file's SHA-256 matches `rom_sha256`.
    LocateRomForRoom {
        code: String,
        rom_sha256: String,
    },
    /// Toggle this seated player's Room Protocol v5 lobby readiness.
    SetReady(bool),
    LeaveRoom,
    SetPlayerName(String),
    /// Switch the active WebSocket relay URL (production or custom/local) without restarting.
    SetRelayUrl(String),
    SetHostCheats(bool),
    ConfirmRoomPolicy([u8; 32]),
    StartMatch,
    /// End the match (host), or leave it (guest).
    EndMatch,
    /// Take a free port `1..=4`, or watch.
    RequestSeat {
        seat: Option<u8>,
    },
    /// Host: move a member to a port, or make it watch.
    AssignSeat {
        member: u8,
        seat: Option<u8>,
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
    SetVoiceMode(VoiceModeChoice),
    SetPeerChatMuted {
        member: u8,
        muted: bool,
    },
    KickPeer {
        member: u8,
    },
    BanPeer {
        member: u8,
    },
    SetPeerVoiceMuted {
        member: u8,
        muted: bool,
    },
    /// Per-peer voice volume in percent (`0..=200`, `100` = `1.0x`).
    SetPeerVoiceVolumePercent {
        member: u8,
        volume_pct: u16,
    },
    /// Preferred microphone device name (`None` = system default).
    SetVoiceInputDevice(Option<String>),
    /// Explicitly refresh the available microphone device list off-thread.
    RefreshVoiceInputDevices,
    SendChat(String),
    SetResolution(InternalResolution),
    SetUiScaleMode(super::theme::UiScaleMode),
    SetAspect(GameAspect),
    SetFilter(ViewFilter),
    SetMsaa(crate::MsaaMode),
    SetSoloScreenCrop(crate::settings::SoloScreenCrop),
    ToggleSoloScreenCrop,
    SetInstantReplay(bool),
    SaveInstantReplay,
    SetVsync(bool),
    SetSmoothMotion(bool),
    SetLatencyPreset(LatencyPresetChoice),
    GameAudio(GameAudioChange),
    SetMuteOnUnfocus(bool),
    SetPresentMode(PresentModeOption),
    ApplyPreset(VisualPreset),
    RestorePreset,
    Texture(TextureAction),
    SetEngineMode(EngineMode),
    SelectStateSlot(StateSlot),
    SaveState(StateSlot),
    LoadState(StateSlot),
    UndoLoad,
    RedoLoad,
    ExportStandaloneApp,
    /// Recompute the game viewport.
    SetDrawerOpen(bool),
    /// Open the legacy full settings overlay (keybind capture, camera, audio, debug).
    OpenAdvancedSettings,
    /// Close the active game session and return to the Library home view.
    ReturnToLibrary,
    /// Enable (`true`) or reset-to-global (`false`) the active game's controller profile.
    SetPerGameInputProfile(bool),
    /// Right-stick C-button threshold as a percentage (`15..=90`).
    SetRightStickThresholdPercent(u8),
    /// Right-stick C-button release hysteresis as a percentage (`0..=40`).
    SetRightStickHysteresisPercent(u8),
    SetRightStickInvertX(bool),
    SetRightStickInvertY(bool),
    SetMouseRouteMode(MouseRouteMode),
    /// Mouse routing sensitivity as a percentage (`10..=500`, `100` = 1.0×).
    SetMouseSensitivityPercent(u16),
    SetMouseInvertX(bool),
    SetMouseInvertY(bool),
    SetFastForwardHotkey(FastForwardHotkey),
    /// Trigger a short host-only haptic test pulse on 1-based port `1..=4`.
    TestPortRumble {
        port: u8,
    },
    /// Persist restart-safe Port 1 accessory selection (`Rumble Pak` / `Controller Pak` / `None`).
    SetP1Accessory(P1AccessoryChoice),
    /// Restart the session to apply a pending Port 1 accessory or restored pak.
    RestartForAccessory,
    RefreshPakBackups,
    RestorePakBackup {
        file_name: String,
    },
    /// Finish the 3-step FTUE welcome flow and persist completion.
    CompleteFtue,
    /// Skip the 3-step FTUE flow directly to the Home library.
    SkipFtue,
    /// Open the Frictionless Join Room modal.
    OpenJoinModal,
    /// Close the Frictionless Join Room modal.
    CloseJoinModal,
    /// Open the Free Open-Source Games modal and fetch its catalog on demand.
    OpenFreeGames,
    /// Close the Free Open-Source Games modal.
    CloseFreeGames,
    /// Explicitly refresh the Free Open-Source Games catalog over HTTPS.
    RefreshFreeGames,
    /// Download, SHA-256 verify, and install a curated free open-source game.
    InstallFreeGame {
        id: String,
    },
    /// Cancel an active free-game catalog fetch or download.
    CancelFreeGame,
    /// Capture a clean game viewport screenshot immediately.
    CaptureScreenshot,
    /// Toggle offline periodic + exit auto-save.
    SetAutoSaveEnabled(bool),
    /// Load the dedicated offline Auto-Save slot without touching Slots 1–4.
    LoadAutoSave,
    /// Apply a non-destructive controller layout preset.
    SelectControllerPreset(ControllerPreset),
    /// Begin listening for a key or gamepad button to rebind `button`.
    BeginButtonRemap(crate::model::N64Button),
    /// Cancel an in-progress interactive button remap capture.
    CancelButtonRemap,
    /// Start guided 360-degree octagonal stick calibration.
    BeginStickCalibration,
    /// Reset stick calibration back to factory defaults.
    ResetStickCalibration,
    /// Set analog stick deadzone percentage (`5..=25`).
    SetStickDeadzonePercent(u8),
    /// Toggle host haptic rumble playback.
    SetRumbleEnabled(bool),
    /// Toggle 16x anisotropic texture filtering.
    SetAnisotropic16x(bool),
    /// Toggle 32-bit color debanding.
    SetDeband32Bit(bool),
    /// Toggle high-precision floating-point geometry / 32-bit depth.
    SetFloatPrecision(bool),
    /// Toggle Remaster Lighting (SSAO contact shadows and subtle bloom).
    SetRemasterLighting(bool),
    /// Select 2D HUD & sprite upscaling mode.
    SetHudSpriteUpscale(HudUpscaleMode),
    /// Explicitly confirm connecting to a non-default custom relay host.
    ConfirmCustomRelay(String),
    /// Select active controller port (`1..=4`) in the Controllers & Paks studio.
    SelectControllerPort(u8),
    /// Switch Controls Inspector editing scope (`All Games (Default)` vs `This Game`).
    SetControlScope(crate::controls::ControlScope),
    /// Set or clear (`None` = Auto) manual controller profile override for 1-based `port`.
    SetControllerProfileOverride {
        port: u8,
        profile: Option<crate::controls::ControllerProfile>,
    },
    /// Apply a built-in or user custom preset by stable string id.
    SelectControlPresetById(String),
    /// Physical-button-first One Pad swap/assign (`target: None` = unbind).
    SwapPhysicalPadButton {
        port: u8,
        physical: crate::controls::PhysicalButton,
        target: Option<crate::model::N64Button>,
    },
    /// Clear the current game's per-game override ("Same as other games").
    UseGlobalControlsForGame,
    /// Keep the active Controls draft strictly for the active game.
    KeepControlsForGameOnly,
    /// Promote the active Controls draft into global defaults for every game.
    KeepControlsForEveryGame,
    /// Undo unsaved Controls edits back to the pre-edit snapshot.
    UndoControlsDraft,
    /// Persist the active bindings as a new named custom user preset in `fn64.toml`.
    SaveCustomControlPreset {
        name: String,
    },
    /// Duplicate a built-in or custom preset into a new named custom preset.
    DuplicateControlPreset {
        source_id: String,
        new_name: String,
    },
    /// Rename an existing custom preset in `fn64.toml`.
    RenameCustomControlPreset {
        id: String,
        new_name: String,
    },
    /// Delete a custom preset from `fn64.toml`.
    DeleteCustomControlPreset {
        id: String,
    },
    /// Reset the active scope's controls back to defaults (clears per-game override when in `This Game`).
    ResetControlsToDefault,
    /// Clear a single N64 button binding on gamepad or keyboard.
    ClearButtonBinding {
        button: crate::model::N64Button,
        gamepad: bool,
    },
    /// Begin listening for a keyboard key to bind to an N64 button or stick
    /// direction (always captures keyboard keys even if a gamepad is connected).
    BeginKeyRemap(crate::model::BindTarget),
    /// Begin listening for a keyboard key to bind to an analog stick direction.
    BeginStickKeyRemap(crate::model::StickDir),
    /// Clear the keyboard binding for an analog stick direction.
    ClearStickKeyBinding(crate::model::StickDir),
    /// Begin listening for a Push-to-Talk keyboard key or gamepad button.
    BeginPttRemap {
        gamepad: bool,
    },
    /// Clear the Push-to-Talk keyboard key or gamepad button binding.
    ClearPttBinding {
        gamepad: bool,
    },
    /// Open the saves folder in the host OS file manager.
    ShowSaveFiles {
        id: Option<String>,
    },
    /// Export the active game's battery save file to a user-chosen path.
    ExportBatterySave,
    /// Close the per-game Saves, Save Chip, and Cheats panel in Home.
    CloseGameSettings,
    /// Explicitly launch the game directly into the in-game Save States manager.
    BootToSaveManager {
        id: String,
    },
    /// Persist a per-game cartridge Save Chip override in `fn64.toml`.
    SetGameSaveChip {
        id: Option<String>,
        chip: SaveChipChoice,
    },
    /// Persist (`Some`) or reset (`None`) a per-game display title override in `fn64.toml`.
    SetGameTitle {
        id: String,
        title: Option<String>,
    },
    /// Persist (`Some`) or reset (`None`) a per-game genre override in `fn64.toml`.
    SetGameGenre {
        id: String,
        genre: Option<String>,
    },
    /// Parse and append a GameShark `.gs` code block to the game's offline rules file.
    AddOfflineCheatBlock {
        id: Option<String>,
        source: String,
    },
    /// Toggle an individual labeled offline GameShark rule on or off.
    ToggleOfflineCheat {
        id: Option<String>,
        label: String,
        enabled: bool,
    },
    /// Remove an individual labeled offline GameShark rule.
    RemoveOfflineCheat {
        id: Option<String>,
        label: String,
    },
    /// Clear all offline GameShark rules for the selected or active game.
    ClearOfflineCheats {
        id: Option<String>,
    },
}

#[cfg(test)]
mod enhancements_gating_tests {
    use super::*;

    #[test]
    fn feature_availability_defaults_fail_closed_and_reports_honest_states() {
        let default_avail = FeatureAvailability::default();
        assert!(default_avail.is_unavailable());
        assert!(!default_avail.is_available());
        assert_eq!(default_avail.reason(), Some("Not available in this build"));
        assert!(!EnhancementsState::default().any_available());

        let avail = FeatureAvailability::Available;
        assert!(avail.is_available());
        assert!(!avail.is_unavailable());
        assert!(!avail.is_locked_in_match());
        assert_eq!(avail.reason(), None);

        let unavail = FeatureAvailability::Unavailable {
            reason: "Requires hardware geometry pipeline",
        };
        assert!(!unavail.is_available());
        assert!(unavail.is_unavailable());
        assert_eq!(unavail.reason(), Some("Requires hardware geometry pipeline"));

        let locked = FeatureAvailability::LockedInMatch {
            reason: "Locked during online matches",
        };
        assert!(!locked.is_available());
        assert!(locked.is_locked_in_match());
        assert_eq!(locked.reason(), Some("Locked during online matches"));
    }

    #[test]
    fn enhancements_locked_for_match_preserves_unavailable_reasons_and_locks_available_netplay_controls()
    {
        let base = EnhancementsState {
            widescreen: FeatureAvailability::Available,
            smooth_motion_availability: FeatureAvailability::Unavailable {
                reason: "Needs 120 Hz capable display",
            },
            anisotropic_16x_availability: FeatureAvailability::Available,
            ..EnhancementsState::default()
        };
        let in_match = base.locked_for_match("Locked during online matches");
        assert_eq!(
            in_match.widescreen,
            FeatureAvailability::LockedInMatch {
                reason: "Locked during online matches",
            }
        );
        // Unavailable stays Unavailable rather than being overwritten with LockedInMatch.
        assert_eq!(
            in_match.smooth_motion_availability,
            FeatureAvailability::Unavailable {
                reason: "Needs 120 Hz capable display",
            }
        );
        // Purely cosmetic client-side clarity stays available during matches.
        assert!(in_match.anisotropic_16x_availability.is_available());
        assert!(in_match.any_available());
    }

    #[test]
    fn enhancements_any_available_is_false_when_every_feature_is_gated() {
        let unavailable = FeatureAvailability::Unavailable {
            reason: "Not supported on current backend",
        };
        let state = EnhancementsState {
            widescreen: unavailable,
            anisotropic_16x_availability: unavailable,
            deband_32bit_availability: unavailable,
            float_precision_availability: unavailable,
            remaster_lighting_availability: unavailable,
            hud_upscale_availability: unavailable,
            studio_monitor_crt_availability: unavailable,
            smooth_motion_availability: unavailable,
            ..EnhancementsState::default()
        };
        assert!(!state.any_available());
    }

    #[test]
    fn widescreen_mode_round_trips_through_reused_game_aspect() {
        for mode in [
            WidescreenMode::Classic4x3,
            WidescreenMode::Wide16x9,
            WidescreenMode::Ultra21x9,
        ] {
            assert_eq!(WidescreenMode::from_aspect(mode.to_aspect()), mode);
        }
        assert_eq!(
            WidescreenMode::from_aspect(GameAspect::Fill),
            WidescreenMode::Classic4x3
        );
    }
}
