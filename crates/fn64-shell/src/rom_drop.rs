//! The window an unlinked build opens when no ROM was given, or when the given
//! one is to be compiled before it is played ([`crate::before_play`]).
//!
//! It shows `fn64-ui`'s Couch Console ([`CouchUi::run_home`]) and boots a ROM
//! dropped on it, picked in the file dialog, or played from the shelf.
//! `fn64-abi` state and winit's event loop are both once-per-process, so
//! booting is a [`crate::relaunch`] with `--rom <path>`, exactly like the ROM
//! linker. That relaunch enters the ROM's native build if one is cached. While
//! automatic builds are on, a game without one waits here until it has it, or
//! until the player starts it on the dynamic engine.
//! Several ROMs or a folder dropped at once are not a request to play: they
//! join the shelf, whose games are compiled in the background
//! ([`crate::aot_manager`]).
//! In an online room this window stays open instead: it owns the relay
//! connection and the chat, and runs each match as a child process
//! ([`crate::room_games`]), so a crashed game leaves the room intact.
//! A file to boot is vetted here first, on a worker thread, so a file that
//! cannot boot is reported in this window instead of killing the next process.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fn64_net::room::{
    GameRef, Invite, MatchPhase, MemberName, RomStatus, RoomClient, RoomCommand, RoomStatus,
    RoomTarget,
};
use fn64_ui::couch::profile_picker::ProfilePickerAction;
use fn64_ui::couch::{
    BuildCenterUi, BuildQueueActiveItem, BuildQueueRow, BuildQueueUi, BuildQueueWaitingItem,
    BuildTrialUi, ControllerFamily, CouchCommand, CouchGame, CouchHomeSnapshot, CouchPort,
    CouchUi, FtueState, GameAspect, GameAudioChange, HomeSettingsUi, HomeTab,
    HomebrewCatalogState, HomebrewGameItem, HomebrewInstallStatus, HomebrewShelfUi,
    InvitePreflightUi, LatencyPresetChoice, LivePadPreview, ModProfilePackageUi,
    ModProfilePreviewUi, NativeSetupState, NativeSetupUi, PortOccupant, PreflightCheckRow,
    PreflightCheckStatus, ThumbnailImage, ViewFilter,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::aot_manager::{
    AotManager, BuildCenterReport, BuildQueueSnapshot, Phase, TrialSummary,
};
use crate::aot_policy::{Pace, Play, Reason, Work};
use crate::before_play::{plan_launch_with_policy, LaunchPlan, VettedRom, Waiting};
use crate::box_art::{BoxArtSettings, CoverScan};
use crate::cli::{ConfigLocation, Knobs};
use crate::display_title::title_from_path;
use crate::game_identity::LocalCoverImage;
use crate::gamepad::Gamepads;
use crate::homebrew::{self, HomebrewEntry, InstalledHomebrew};
use crate::input_map::InputConfig;
use crate::present::Presenter;
use crate::profile_paths::ProfilePaths;
use crate::profile_state::ProfileState;
use crate::relaunch::StartedBy;
use crate::rom_shelf::{LibraryIndexer, ShelfRom};
use crate::room_games::{KnownGames, ShellGames};
use crate::room_ui::{
    evaluate_invite_preflight, fetch_all_public_rooms_with_rtt, local_library_games_from_shelf,
    parse_cli_or_deep_link_invite, preflight_from_room_view, private_room_target,
    public_room_target, room_command, BuildCompatInput, HostSavePolicyPreflight,
    InvitePreflightInput, InvitePreflightReport, LocalRomPreflight, ParsedInviteHandoff,
    PortAvailabilityPreflight, PreflightStatus, PublicLobbyEntry, RoomScreen,
    SimulationSettingsPreflight,
};
use crate::save_file::save_path_for_sha;
use crate::save_lock::{in_use, IN_USE};
use crate::user_profiles::UserProfileStore;

/// gilrs is not a winit event source, so an idle window wakes to poll it.
const GAMEPAD_POLL: Duration = Duration::from_millis(32);

/// Pre-launch identity preview for a soft-patched ROM image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchedLaunchPreview {
    /// Absolute path to the immutable original source ROM on disk.
    pub rom_path: PathBuf,
    /// Absolute path to the BPS/IPS patch file on disk.
    pub patch_path: PathBuf,
    /// Source -> patch -> derived provenance receipt.
    pub provenance: fn64_rom_intake::PatchProvenance,
    /// Decoded header title of the derived canonical `.z64` image.
    pub derived_header_title: String,
    /// Isolated cartridge save path for the derived image (`<saves>/<derived_sha>.sav`).
    pub derived_save_path: PathBuf,
    /// Cartridge save path of the unpatched source ROM (`<saves>/<source_sha>.sav`),
    /// kept completely separate and untouched.
    pub unpatched_save_path: PathBuf,
    /// Isolated save-states directory for the derived image (`<states>/<derived_sha>`).
    pub derived_states_dir: PathBuf,
}

impl PatchedLaunchPreview {
    /// Build a pre-launch identity preview from an already-applied
    /// [`fn64_rom_intake::PatchedRomImage`] and active [`ProfilePaths`].
    pub fn from_patched(
        rom_path: &Path,
        patch_path: &Path,
        patched: &fn64_rom_intake::PatchedRomImage,
        paths: &ProfilePaths,
    ) -> Self {
        let abs_rom = std::path::absolute(rom_path).unwrap_or_else(|_| rom_path.to_path_buf());
        let abs_patch =
            std::path::absolute(patch_path).unwrap_or_else(|_| patch_path.to_path_buf());
        let derived_save_path =
            save_path_for_sha(paths.saves_dir(), &patched.provenance.derived_sha256);
        let unpatched_save_path =
            save_path_for_sha(paths.saves_dir(), &patched.provenance.source_sha256);
        let derived_states_dir = paths
            .states_dir()
            .join(&patched.provenance.derived_sha256);
        Self {
            rom_path: abs_rom,
            patch_path: abs_patch,
            provenance: patched.provenance.clone(),
            derived_header_title: patched.image.header_title.clone(),
            derived_save_path,
            unpatched_save_path,
            derived_states_dir,
        }
    }

    /// Human-readable pre-launch identity preview (`source -> derived`) for CLI
    /// and home-window diagnostics.
    pub fn summary_line(&self) -> String {
        format!(
            "{} | save: {} | mode: isolated offline",
            self.provenance.identity_preview(),
            self.derived_save_path.display(),
        )
    }
}

/// A vetted soft-patched ROM ready for isolated offline dynamic launch.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VettedPatchedRom {
    pub preview: PatchedLaunchPreview,
    pub image: fn64_rom_intake::PatchedRomImage,
}

/// Vet a source ROM + BPS/IPS patch pair without modifying the source ROM on
/// disk: normalize source to canonical `.z64`, apply and validate the patch in
/// memory, prove the derived image bootable via `fn64_session::PreparedRom`,
/// and build the isolated pre-launch identity preview.
#[allow(dead_code)]
pub fn vet_patched_rom(
    rom_path: &Path,
    patch_path: &Path,
    paths: &ProfilePaths,
) -> Result<VettedPatchedRom, String> {
    let describe = |error: &dyn std::fmt::Display| {
        format!("{} + {}: {error}", rom_path.display(), patch_path.display())
    };
    let patch_bytes = fn64_rom_intake::read_patch_file(patch_path)
        .map_err(|error| describe(&error))?;
    if matches!(
        fn64_rom_intake::detect_patch_format(&patch_bytes),
        Ok(fn64_rom_intake::PatchFormat::Vcdiff)
    ) {
        return Err(describe(&fn64_rom_intake::PatchError::VcdiffRequiresProfile));
    }
    let source = fn64_rom_intake::ingest_rom_file(rom_path)
        .map_err(|error| describe(&error))?;
    let patched = fn64_rom_intake::apply_soft_patch_to_image(&source, &patch_bytes)
        .map_err(|error| describe(&error))?;
    fn64_session::PreparedRom::discover(&patched.image.bytes, Default::default())
        .map_err(|error| describe(&error))?;
    let preview = PatchedLaunchPreview::from_patched(rom_path, patch_path, &patched, paths);
    Ok(VettedPatchedRom {
        preview,
        image: patched,
    })
}

/// [`vet_patched_rom`], and verify no other window currently plays the derived
/// image (checked strictly against the derived save lock, never blocking on the
/// unpatched base ROM's save lock).
#[allow(dead_code)]
pub fn vet_patched_to_play(
    rom_path: &Path,
    patch_path: &Path,
    paths: &ProfilePaths,
) -> Result<VettedPatchedRom, String> {
    let vetted = vet_patched_rom(rom_path, patch_path, paths)?;
    if in_use(&vetted.preview.derived_save_path) {
        return Err(IN_USE.to_owned());
    }
    Ok(vetted)
}

pub const SOURCE_CHANGED: &str = "Game changed after validation. Open the updated copy again.";

pub fn verify_relaunch(path: &Path, expected: &str) -> Result<(), String> {
    let fp = fn64_rom_intake::fingerprint_rom_file(path, || false)
        .map_err(|error| {
            crate::runtime_log::warn(
                "intake",
                format!(
                    "ROM rejected (relaunch) kind={}",
                    crate::runtime_log::intake_error_kind(&error)
                ),
            );
            format!("{}: {error}", path.display())
        })?
        .expect("uncancelled");
    if fp.sha256 != expected {
        crate::runtime_log::warn("intake", "ROM rejected (relaunch) kind=source_changed");
        return Err(SOURCE_CHANGED.into());
    }
    Ok(())
}

/// Check that `path` holds a ROM this build can boot.
pub fn vet_rom(path: &Path) -> Result<VettedRom, String> {
    let describe = |stage: &str, kind: String, error: &dyn std::fmt::Display| {
        crate::diagnostics_export::record(crate::diagnostics_export::Event::RomRejected);
        crate::runtime_log::warn("intake", format!("ROM rejected stage={stage} kind={kind}"));
        format!("{}: {error}", path.display())
    };
    let image = fn64_rom_intake::ingest_rom_file(path).map_err(|error| {
        describe("intake", crate::runtime_log::intake_error_kind(&error), &error)
    })?;
    fn64_session::PreparedRom::discover(&image.bytes, Default::default()).map_err(|error| {
        describe(
            "discover",
            crate::runtime_log::session_error_kind(&error),
            &error,
        )
    })?;
    let path = std::path::absolute(path).map_err(|error| {
        describe("path", format!("io({:?})", error.kind()), &error)
    })?;
    Ok(VettedRom {
        path,
        sha256: image.sha256,
    })
}

/// [`vet_rom`], and that no other window plays it.
pub fn vet_to_play(path: &Path, saves: &Path) -> Result<VettedRom, String> {
    free_to_play(vet_rom(path)?, saves)
}

/// Vet a launch target (base ROM, soft-patched ROM, or approved mod profile)
/// for the build-first holding screen, checking single-instance save ownership
/// against the post-patch effective save path.
pub fn vet_held_launch(
    knobs: &Knobs,
    paths: &ProfilePaths,
) -> Result<crate::before_play::HeldLaunch, String> {
    let target = crate::aot_manager::EffectiveRomSource::from_knobs(knobs)
        .ok_or_else(|| "missing ROM path".to_owned())?;
    match &target {
        crate::aot_manager::EffectiveRomSource::BaseRom(rom) => {
            vet_to_play(rom, paths.saves_dir()).map(crate::before_play::HeldLaunch::base)
        }
        crate::aot_manager::EffectiveRomSource::SoftPatch { rom, patch } => {
            let vetted = vet_patched_to_play(rom, patch, paths)?;
            let rom_path = vetted.preview.rom_path.clone();
            let patch_path = vetted.preview.patch_path.clone();
            let source_sha256 = vetted.preview.provenance.source_sha256.clone();
            Ok(crate::before_play::HeldLaunch {
                rom: VettedRom {
                    path: rom_path.clone(),
                    sha256: source_sha256,
                },
                target: crate::aot_manager::EffectiveRomSource::SoftPatch {
                    rom: rom_path,
                    patch: patch_path,
                },
                save_path: Some(vetted.preview.derived_save_path),
            })
        }
        crate::aot_manager::EffectiveRomSource::ModProfile {
            rom,
            profile,
            approved_receipt,
            render_backend,
        } => {
            let resolved = crate::mod_profile::resolve_mod_profile(
                rom,
                profile,
                paths,
                *render_backend,
                None,
            )
            .map_err(|error| error.to_string())?;
            if let Some(reason) = resolved.native_aot_ineligible_reason() {
                return Err(reason.to_owned());
            }
            let actual_hex = resolved.receipt_sha256.to_hex();
            if let Some(pinned) = approved_receipt {
                if pinned != &actual_hex {
                    return Err(
                        crate::mod_profile::ModProfileError::ApprovedReceiptPinMismatch {
                            pinned: pinned.clone(),
                            actual: actual_hex,
                        }
                        .to_string(),
                    );
                }
            }
            let approved = crate::mod_profile::check_receipt_approved(
                paths,
                resolved.receipt_sha256,
                &resolved.canonical_receipt_bytes,
            )
            .map_err(|error| error.to_string())?;
            if !approved {
                return Err(crate::mod_profile::ModProfileError::ApprovalRequired {
                    receipt: actual_hex,
                }
                .to_string());
            }
            if in_use(&resolved.preview.isolated_save_path) {
                return Err(IN_USE.to_owned());
            }
            let rom_path = resolved.preview.rom_path.clone();
            let profile_path = resolved.preview.profile_path.clone();
            Ok(crate::before_play::HeldLaunch {
                rom: VettedRom {
                    path: rom_path.clone(),
                    sha256: resolved.source_sha256.to_hex(),
                },
                target: crate::aot_manager::EffectiveRomSource::ModProfile {
                    rom: rom_path,
                    profile: profile_path,
                    approved_receipt: Some(actual_hex),
                    render_backend: *render_backend,
                },
                save_path: Some(resolved.preview.isolated_save_path),
            })
        }
    }
}

/// The ROM to start, unless another window plays it.
fn free_to_play(rom: VettedRom, saves: &Path) -> Result<VettedRom, String> {
    if in_use(&save_path_for_sha(saves, &rom.sha256)) {
        return Err(IN_USE.to_owned());
    }
    Ok(rom)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Boot {
    rom: PathBuf,
    source_sha256: String,
    patch: Option<PathBuf>,
    mod_profile: Option<(PathBuf, String)>,
    started_by: StartedBy,
    /// The next process may hold the game back, should its build be gone.
    build_first: bool,
}

/// How this window ended. The first way counts.
///
/// The interleaving closed here: the player closes the window and, before the
/// event loop ends, a build finishes and its game would start after all.
fn end(ended: &mut Option<Outcome>, how: Outcome) {
    ended.get_or_insert(how);
}

enum Outcome {
    Quit,
    SwitchPlayer,
    Boot(Boot),
    Failed(String),
}

#[derive(Debug, Clone)]
enum PickerPurpose {
    OpenRom,
    AddFolder,
    ChooseCover { id: String },
    ChoosePhoto(u64),
    RepairMissing { id: String },
    ChooseModProfile { rom: PathBuf },
    LocateRomForRoom { code: String, rom_sha256: String },
}

struct PendingModProfile {
    preview: crate::mod_profile::ModProfilePreview,
    canonical_receipt_bytes: Vec<u8>,
    source_summary: String,
    derived_summary: String,
    receipt_prefix: String,
    sim_policy_prefix: String,
    effects_summary: String,
    permissions_summary: String,
    conflicts_summary: Option<String>,
    save_location: String,
    packages: Vec<(String, String, String, String)>,
}

impl PendingModProfile {
    fn from_resolved(resolved: crate::mod_profile::ResolvedModProfile) -> Self {
        let p = resolved.preview;
        let source_summary = format!(
            "{} ({})",
            p.source_sha256.short_prefix(),
            p.rom_path.display()
        );
        let derived_summary = format!(
            "{} ({})",
            p.derived_sha256.short_prefix(),
            p.derived_header_title
        );
        let receipt_prefix = p.receipt_sha256.short_prefix();
        let sim_policy_prefix = p.sim_policy_sha256.short_prefix();
        let effects_summary = if p.effect_classes.is_empty() {
            "none".to_owned()
        } else {
            p.effect_classes.join(", ")
        };
        let permissions_summary = p
            .permissions
            .iter()
            .map(|perm| perm.token())
            .collect::<Vec<_>>()
            .join(", ");
        let conflicts_summary =
            (!p.conflicts.is_empty()).then(|| p.conflicts.join("; "));
        let save_location = p.isolated_save_path.display().to_string();
        let packages = p
            .packages
            .iter()
            .map(|pkg| {
                let summary = format!(
                    "patches={}, settings={}, rules={}, pack={}",
                    pkg.patch_count,
                    pkg.setting_count,
                    pkg.rule_file_count,
                    if pkg.has_texture_pack { "yes" } else { "no" }
                );
                let perms = pkg
                    .permissions
                    .iter()
                    .map(|perm| perm.token())
                    .collect::<Vec<_>>()
                    .join(", ");
                (pkg.id.clone(), pkg.version.clone(), summary, perms)
            })
            .collect();
        Self {
            preview: p,
            canonical_receipt_bytes: resolved.canonical_receipt_bytes,
            source_summary,
            derived_summary,
            receipt_prefix,
            sim_policy_prefix,
            effects_summary,
            permissions_summary,
            conflicts_summary,
            save_location,
            packages,
        }
    }
}

enum PreflightUiState {
    Checking {
        invite_code: String,
        relay_url: String,
    },
    Ready {
        raw_code: String,
        report: InvitePreflightReport,
    },
}

enum HomebrewCatalogStatus {
    Idle,
    Loading,
    Ready(Vec<HomebrewEntry>),
    Error(String),
}

struct ActiveHomebrewDownload {
    seq: u64,
    id: String,
    received_bytes: u64,
    total_bytes: u64,
    verifying: bool,
    cancel: Arc<AtomicBool>,
    done: std::sync::mpsc::Receiver<()>,
}

struct ActiveNativeInstall {
    seq: u64,
    cancel: Arc<AtomicBool>,
    cancelling: bool,
    progress: crate::aot_manager::installer::InstallProgress,
    done: std::sync::mpsc::Receiver<()>,
}

/// Signal completion on `Drop` so shutdown always unblocks even if a worker
/// returns early or unwinds.
struct SignalOnDrop(Option<std::sync::mpsc::Sender<()>>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// Bounded shutdown grace wait for cancelled free-game install threads so their
/// staging files are cleanly unlinked before `process::exit(0)` or relaunch.
const HOMEBREW_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

fn wait_for_draining_downloads(
    draining: &mut Vec<std::sync::mpsc::Receiver<()>>,
    grace: Duration,
) -> usize {
    let deadline = Instant::now() + grace;
    let mut completed = 0usize;
    for rx in draining.drain(..) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                completed += 1;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    completed
}

enum Wake {
    Vetted(Result<VettedRom, String>),
    /// The file/folder dialog closed; `None` is a cancel.
    Picked {
        purpose: PickerPurpose,
        result: Result<Option<PathBuf>, String>,
    },
    /// Background library folder index pass finished.
    LibraryIndexed,
    Art(u64, String, LocalCoverImage),
    Photo(u64, std::io::Result<(Vec<u8>, egui::ColorImage)>),
    OpenRooms {
        seq: u64,
        result: Result<(Vec<PublicLobbyEntry>, u32), String>,
    },
    /// Off-thread SHA-256 check after `Locate ROM` on a public lobby room card.
    RoomRomLocated {
        code: String,
        expected_sha256: String,
        path: PathBuf,
        result: Result<String, String>,
    },
    /// Off-thread local custom cover PNG validation/decode completed.
    CoverUpdated {
        pref_key: String,
        title: String,
        result: Result<LocalCoverImage, String>,
    },
    /// Off-thread missing-ROM identity-checked relink completed.
    RomRelinked {
        title: String,
        result: Result<String, String>,
    },
    /// Pre-join invite preflight completed off the UI thread (versioned by `seq`
    /// so stale responses never reopen a dismissed card or overwrite a newer check).
    PreflightDone {
        seq: u64,
        raw_code: String,
        report: InvitePreflightReport,
    },
    /// Off-thread M2 mod-profile resolution for home preview completed.
    ModProfileVetted(Result<Box<PendingModProfile>, String>),
    /// A native build moved on.
    NativePhase,
    /// The room changed, or closed.
    Room,
    /// A game to host was hashed.
    Identified {
        game: Result<GameRef, String>,
        target: RoomTarget,
    },
    /// The library search for the room's game finished.
    Searched {
        rom_sha256: [u8; 32],
        status: RomStatus,
        cold_aot: Option<[u8; 32]>,
    },
    /// An OS `fn64://room/...` deep-link arrived (e.g. macOS GURL AppleEvent).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    DeepLink(String),
    /// Opt-in Free Open-Source Games catalog load completed off-thread.
    HomebrewCatalogLoaded {
        seq: u64,
        result: Result<Vec<HomebrewEntry>, String>,
    },
    /// Verified Free Open-Source Game cover art decoded off-thread.
    HomebrewCoverLoaded {
        seq: u64,
        rom_sha256: String,
        title: String,
        genre: String,
        cover_sha256: String,
        image: LocalCoverImage,
    },
    /// Streaming download / verification progress for one free open-source game.
    HomebrewDownloadProgress {
        seq: u64,
        id: String,
        received: u64,
        total: u64,
        verifying: bool,
    },
    /// Offline local native toolchain/linker probe completed off-thread (zero network).
    NativeSetupProbed {
        seq: u64,
        plan: crate::aot_manager::setup_plan::NativeSetupPlan,
    },
    /// Live layered Native Speed installer progress.
    NativeSpeedProgress {
        seq: u64,
        progress: crate::aot_manager::installer::InstallProgress,
    },
    /// Layered Native Speed installer completed or failed.
    NativeSpeedFinished {
        seq: u64,
        result: Result<crate::aot_manager::installer::InstallOutcome, String>,
    },
    /// macOS `xcode-select --install` launcher returned.
    AppleCltLaunched(Result<String, String>),
    /// Verified free open-source game install completed off-thread.
    HomebrewInstalled {
        seq: u64,
        id: String,
        cover_sha256: Option<String>,
        result: Result<InstalledHomebrew, String>,
    },
}

const LEAVE_THE_ROOM: &str = "Leave the room to play on your own.";

/// The solo game that passed its check, unless it cannot start any more.
///
/// The interleaving closed here: the player starts a game, joins a room while
/// a large ROM is still being checked, and the check ends during the match.
/// Booting would drop the room and stop its game.
fn vetted(rom: VettedRom, in_room: bool) -> Result<VettedRom, &'static str> {
    if in_room {
        return Err(LEAVE_THE_ROOM);
    }
    Ok(rom)
}

/// What the game `waiting` holds back does now: `None` while it waits. An
/// error ends the wait.
///
/// The interleaving closed here: another window starts the same game during
/// the minutes its build takes. Both would write its save.
fn follow(
    waiting: &mut Waiting,
    native: &AotManager,
    saves: &Path,
) -> Option<Result<Boot, String>> {
    waiting.follow(native).then(|| boot(waiting, saves, true))
}

/// Whether approving a mod profile from Home should preserve Build-First
/// Native AOT (`true`) rather than injecting `--no-build-first` (`false`).
fn mod_profile_boot_build_first(play_while_building: Option<bool>) -> bool {
    play_while_building != Some(true)
}

fn boot(waiting: &Waiting, saves: &Path, build_first: bool) -> Result<Boot, String> {
    let rom = match &waiting.save_path {
        Some(save_path) => {
            if in_use(save_path) {
                return Err(IN_USE.to_owned());
            }
            waiting.rom.clone()
        }
        None => free_to_play(waiting.rom.clone(), saves)?,
    };
    let (patch, mod_profile) = match &waiting.target {
        crate::aot_manager::EffectiveRomSource::BaseRom(_) => (None, None),
        crate::aot_manager::EffectiveRomSource::SoftPatch { patch, .. } => {
            (Some(patch.clone()), None)
        }
        crate::aot_manager::EffectiveRomSource::ModProfile {
            profile,
            approved_receipt,
            ..
        } => {
            let receipt = approved_receipt.clone().ok_or_else(|| {
                "mod profile build-first launch is missing an approved receipt".to_owned()
            })?;
            (None, Some((profile.clone(), receipt)))
        }
    };
    Ok(Boot {
        source_sha256: rom.sha256,
        rom: rom.path,
        patch,
        mod_profile,
        started_by: waiting.started_by,
        build_first,
    })
}

/// The room this window is in, and what it did about the room's game.
struct Room {
    client: RoomClient,
    host_cheats: Option<Result<fn64_net::room::HostSyncedCheats, String>>,
    /// The game last searched for, so each is searched for once.
    searched: Option<[u8; 32]>,
    relay_host: String,
    logged_connected: bool,
}

#[cfg(any(test, windows))]
mod windows_picker;
#[cfg(windows)]
use windows_picker::pick_rom;

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_rom() -> Result<Option<PathBuf>, String> {
    Err("No file dialog on this platform: drop a ROM on the window.".to_owned())
}

#[cfg(not(target_os = "macos"))]
fn pick_folder() -> Result<Option<PathBuf>, String> {
    Err("No folder dialog on this platform: drop a folder onto the window.".to_owned())
}

#[cfg(windows)]
use windows_picker::pick_image;
#[cfg(not(any(windows, target_os = "macos")))]
fn pick_image() -> Result<Option<PathBuf>, String> {
    Err(
        "No image dialog on this platform: place <sha256>.png in the profile covers folder."
            .to_owned(),
    )
}

#[cfg(not(target_os = "macos"))]
fn pick_mod_profile() -> Result<Option<PathBuf>, String> {
    Err("No file dialog on this platform: pass --mod-profile <PATH> on the command line.".to_owned())
}

/// The platform's own file dialog, run off the event loop.
#[cfg(target_os = "macos")]
fn pick_rom() -> Result<Option<PathBuf>, String> {
    run_osascript_picker("POSIX path of (choose file with prompt \"Choose a Nintendo 64 ROM\")")
}

#[cfg(target_os = "macos")]
fn pick_folder() -> Result<Option<PathBuf>, String> {
    run_osascript_picker("POSIX path of (choose folder with prompt \"Choose a ROM folder\")")
}

#[cfg(target_os = "macos")]
fn pick_image() -> Result<Option<PathBuf>, String> {
    run_osascript_picker(
        "POSIX path of (choose file of type {\"public.png\", \"public.jpeg\", \"org.webmproject.webp\", \"public.heic\"} with prompt \"Choose an image\")",
    )
}

#[cfg(target_os = "macos")]
fn pick_mod_profile() -> Result<Option<PathBuf>, String> {
    run_osascript_picker(
        "POSIX path of (choose file with prompt \"Choose a mod profile (.toml)\")",
    )
}

#[cfg(target_os = "macos")]
fn run_osascript_picker(script: &str) -> Result<Option<PathBuf>, String> {
    let output = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .output()
        .map_err(|error| format!("cannot open the file dialog: {error}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "the chosen path is not UTF-8: drop the file instead".to_owned())?;
    let path = path.trim_end_matches('\n');
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

struct HomeGameSettings {
    game_id: String,
    title: String,
    raw_title: String,
    custom_title: Option<String>,
    genre: Option<String>,
    custom_genre: Option<String>,
    rom_sha256: Option<String>,
    save_chip: fn64_ui::couch::SaveChipChoice,
    detected_save_chip: Option<String>,
    save_file_summary: String,
    cheats: crate::memory_rules::GameSharkCheatSheet,
    cheats_status: Option<(String, bool)>,
    notice: Option<String>,
}

struct Vetting {
    message: String,
    build_first: bool,
}

/// Combined keyboard + gamepad (`L3`) Push-to-Talk state while in Room Staging.
/// Keeps keyboard and gamepad holds orthogonal so releasing one does not cut off
/// the other, and guarantees a clean `SetPushToTalk(false)` on focus loss,
/// leaving staging, or typing in a text field.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct StagingPttState {
    key_held: bool,
    pad_held: bool,
    sent_active: bool,
}

impl StagingPttState {
    fn sync(&mut self) -> Option<bool> {
        let active = self.key_held || self.pad_held;
        if active == self.sent_active {
            None
        } else {
            self.sent_active = active;
            Some(active)
        }
    }

    fn clear(&mut self) -> Option<bool> {
        self.key_held = false;
        self.pad_held = false;
        self.sync()
    }

    fn sync_gamepad(&mut self, in_staging: bool, l3_held: bool) -> Option<bool> {
        if !in_staging {
            return self.clear();
        }
        self.pad_held = l3_held;
        self.sync()
    }

    fn on_key_event(
        &mut self,
        config: &InputConfig,
        code: KeyCode,
        pressed: bool,
        in_staging: bool,
        typing: bool,
        modifiers_active: bool,
    ) -> (bool, Option<bool>) {
        if !pressed {
            if self.key_held
                && (config.effective_ptt_key() == Some(code) || config.ptt_key == Some(code))
            {
                self.key_held = false;
                return (true, self.sync());
            }
            return (false, None);
        }
        if in_staging
            && !typing
            && !modifiers_active
            && config.effective_ptt_key() == Some(code)
        {
            self.key_held = true;
            return (true, self.sync());
        }
        (false, None)
    }
}

struct RomDropApp {
    paths: ProfilePaths,
    profile_state: ProfileState,
    native: AotManager,
    indexer: LibraryIndexer,
    proxy: EventLoopProxy<Wake>,
    couch: CouchUi,
    shelf: Vec<ShelfRom>,
    shelf_ids: Vec<String>,
    user_added_folders: Vec<String>,
    continue_game_id: Option<String>,
    ftue_visible: bool,
    ftue_completed: bool,
    auto_save_on_exit: bool,
    join_modal_open: bool,
    homebrew_open: bool,
    homebrew_catalog_url: String,
    homebrew_catalog: HomebrewCatalogStatus,
    homebrew_catalog_seq: u64,
    homebrew_catalog_cancel: Option<Arc<AtomicBool>>,
    homebrew_covers: HashMap<String, LocalCoverImage>,
    homebrew_cover_seq: u64,
    homebrew_cover_cancel: Option<Arc<AtomicBool>>,
    homebrew_download: Option<ActiveHomebrewDownload>,
    homebrew_download_seq: u64,
    homebrew_draining: Vec<std::sync::mpsc::Receiver<()>>,
    homebrew_errors: HashMap<String, String>,
    homebrew_notice: Option<String>,
    native_setup_plan: Option<crate::aot_manager::setup_plan::NativeSetupPlan>,
    native_setup_probe_seq: u64,
    native_install: Option<ActiveNativeInstall>,
    native_install_seq: u64,
    native_install_error: Option<String>,
    native_install_failed_clt: bool,
    pending_select_sha: Option<String>,
    lobby_seq: u64,
    open_rooms: Vec<PublicLobbyEntry>,
    open_rooms_status: Option<String>,
    relay_rtt_ms: Option<u32>,
    last_home_tab: HomeTab,
    staging_ptt: StagingPttState,
    room_y_copy_held: bool,
    any_modifier_held: bool,
    confirmed_custom_relays: HashSet<String>,
    pending_custom_relay_confirmation: Option<String>,
    pad_preview_config: InputConfig,
    selected_control_port: usize,
    home_p1_accessory: fn64_ui::couch::P1AccessoryChoice,
    controls_draft_snapshot: Option<InputConfig>,
    video_config: crate::video_config::VideoConfig,
    audio_config: crate::audio_config::AudioConfig,
    preview_keys: HashSet<KeyCode>,
    input_device: crate::game::ActiveInputDeviceTracker,
    covers: HashMap<String, LocalCoverImage>,
    library_indexing: bool,
    /// Shallow folder/file signature from the last started index pass so
    /// `Focused(true)` never cancels an unchanged in-progress scan.
    last_index_signature: crate::rom_shelf::FolderSignature,
    status: Option<String>,
    picking: bool,
    gamepads: Gamepads,
    window: Option<Arc<Window>>,
    presenter: Option<Presenter>,
    vetting: Option<Vetting>,
    launch_target: Option<(PathBuf, crate::cli::HomeAction)>,
    /// The game that starts once its native build is ready.
    waiting: Option<Waiting>,
    /// Pre-join netplay invite preflight card state.
    invite_preflight: Option<PreflightUiState>,
    /// Resolved M2 mod-profile preview waiting for explicit user approval.
    mod_profile_preview: Option<PendingModProfile>,
    /// Per-game Saves, Save Chip, and Offline Cheats panel opened from Home.
    game_settings: Option<HomeGameSettings>,
    /// Configured renderer backend for mod-profile texture pack admission.
    render_backend: crate::cli::RenderBackendKind,
    /// Monotonic generation for invite preflight requests (discards stale replies).
    preflight_seq: u64,
    /// Earliest scheduled delayed UI repaint deadline (for live build queue timers).
    next_repaint_at: Option<Instant>,
    error: Option<String>,
    /// Set once this window is to close.
    outcome: Option<Outcome>,
    relay_url: String,
    config: ConfigLocation,
    local_patch_active: bool,
    local_memory_rules_active: bool,
    room: Option<Room>,
    known: KnownGames,
    players: UserProfileStore,
    photos: HashMap<String, egui::TextureHandle>,
    pending_photo: Option<Vec<u8>>,
    photo_generation: u64,
    art_settings: BoxArtSettings,
    art: std::sync::mpsc::Sender<CoverScan>,
    art_generation: u64,
    /// Command (macOS) or Control is down.
    shortcut_held: bool,
}

impl RomDropApp {
    fn finish(&mut self, event_loop: &ActiveEventLoop, outcome: Outcome) {
        if let Outcome::Boot(ref boot) = outcome {
            self.record_continue_playing(&boot.rom, &boot.source_sha256);
        }
        end(&mut self.outcome, outcome);
        event_loop.exit();
    }

    fn shelf_title_for_path(&self, rom_path: &Path) -> String {
        self.shelf
            .iter()
            .find(|rom| {
                rom.path == rom_path || rom.duplicate_paths.iter().any(|dup| dup == rom_path)
            })
            .map(|rom| rom.title.clone())
            .unwrap_or_else(|| title_from_path(rom_path))
    }

    fn record_continue_playing(&self, rom_path: &Path, sha: &str) {
        let title = self
            .shelf
            .iter()
            .find(|rom| {
                rom.path == rom_path
                    || rom.duplicate_paths.iter().any(|dup| dup == rom_path)
                    || rom.canonical_sha256.as_deref() == Some(sha)
            })
            .map(|rom| rom.title.clone())
            .or_else(|| crate::rom_shelf::curated_title_for_sha(&self.paths, sha))
            .unwrap_or_else(|| title_from_path(rom_path));
        if let Err(error) = self.profile_state.record_game_played(
            rom_path,
            Some(sha),
            &title,
            self.auto_save_on_exit,
        ) {
            eprintln!("[fn64-shell] cannot record continue-playing recent: {error}");
        }
    }

    fn refresh_continue_playing(&mut self) {
        self.continue_game_id =
            resolve_continue_game_id(&self.profile_state, &self.shelf, &self.shelf_ids);
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Start a game that passed its check, once it has its native build.
    fn start(&mut self, event_loop: &ActiveEventLoop, rom: VettedRom) {
        let play_now = self.native.play_while_building() == Some(true);
        let ready = self.native.phase(&rom.path) == Some(Phase::Ready)
            && !self.native.crashed_early(&rom.path);
        if self.native.automatic() != Some(true) || (play_now && !ready) {
            // When play-while-building is opted in and no cached ready build
            // exists yet, launch immediately on Dynamic (`build_first = false`)
            // so time-to-input is immediate while compilation runs beside play.
            let boot = Boot {
                source_sha256: rom.sha256,
                rom: rom.path,
                patch: None,
                mod_profile: None,
                started_by: StartedBy::Player,
                build_first: !play_now,
            };
            self.finish(event_loop, Outcome::Boot(boot));
            return;
        }
        if (self.waiting.as_ref()).is_some_and(|waiting| waiting.rom != rom) {
            self.cancel_launch();
        }
        self.waiting = Some(Waiting::begin(&self.native, rom, StartedBy::Player));
        self.follow_launch(event_loop);
    }

    fn follow_launch(&mut self, event_loop: &ActiveEventLoop) {
        let saves = self.paths.saves_dir();
        let next = (self.waiting.as_mut()).and_then(|waiting| follow(waiting, &self.native, saves));
        if let Some(boot) = next {
            self.leave_for(event_loop, boot);
        }
        self.request_redraw();
    }

    fn leave_for(&mut self, event_loop: &ActiveEventLoop, boot: Result<Boot, String>) {
        match boot {
            Ok(boot) => self.finish(event_loop, Outcome::Boot(boot)),
            Err(error) => {
                self.waiting = None;
                self.error = Some(error);
            }
        }
    }

    fn cancel_launch(&mut self) {
        if let Some(waiting) = self.waiting.take() {
            waiting.cancel(&self.native);
        }
    }

    fn vet(&mut self, path: PathBuf, build_first: bool) {
        if self.vetting.is_some() {
            return;
        }
        self.error = None;
        self.status = None;
        self.launch_target = None;
        let display_title = self.shelf_title_for_path(&path);
        self.vetting = Some(Vetting {
            message: format!("Checking {display_title}\u{2026}"),
            build_first,
        });
        let (proxy, saves) = (self.proxy.clone(), self.paths.saves_dir().to_owned());
        let spawned = std::thread::Builder::new()
            .name("fn64-rom-vet".into())
            .spawn(move || {
                // Discovery must not strand the window in "Checking…" if an
                // unusual image trips one of its invariants.
                let result = std::panic::catch_unwind(|| vet_to_play(&path, &saves))
                    .unwrap_or_else(|_| Err(format!("{}: ROM discovery failed", path.display())));
                // A closed loop has nobody left to tell.
                let _ = proxy.send_event(Wake::Vetted(result));
            });
        if let Err(error) = spawned {
            self.vetting = None;
            self.error = Some(format!("cannot start the ROM check: {error}"));
        }
        self.request_redraw();
    }

    /// Act on everything dropped since the last frame.
    fn take_drops(&mut self, drops: Vec<PathBuf>) {
        let mut roms: Vec<PathBuf> = drops
            .iter()
            .flat_map(|path| crate::rom_shelf::roms_at(path))
            .collect();
        match (drops.as_slice(), roms.len()) {
            ([], _) => return,
            ([only], 1) if *only == roms[0] && self.room.is_none() => {
                self.vet(roms.remove(0), true);
                return;
            }
            ([only], 0) if only.is_dir() => {
                self.error = Some(format!("No ROMs in {}.", only.display()));
            }
            ([only], 0)
                if only
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("7z")) =>
            {
                self.error = Some(
                    "Extract the .7z first, then open the ROM or a single-game ZIP.".to_owned(),
                );
            }
            (_, 0) => {
                self.error = Some("Open a .z64, .n64, .v64, or single-game ZIP file.".to_owned());
            }
            (_, count) => {
                self.error = crate::rom_shelf::add(&self.paths, &drops)
                    .err()
                    .map(|error| format!("cannot remember the added ROMs: {error}"));
                self.refresh_shelf();
                self.native.prewarm_batch(roms.clone());
                self.status = Some(if roms.iter().any(|p| crate::rom_shelf::is_zip(p)) {
                    "Checking archives\u{2026}".into()
                } else if self.native.may_build_automatically() {
                    format!("Added {count} ROMs. Preparing native builds in the background.")
                } else {
                    format!("Added {count} ROMs.")
                });
            }
        }
        self.request_redraw();
    }

    fn scan_art(&mut self) {
        self.art_generation = self.art_generation.wrapping_add(1);
        let games = self
            .shelf
            .iter()
            .filter(|r| {
                r.available
                    && r.custom_cover_path.is_none()
                    && !r
                        .canonical_sha256
                        .as_deref()
                        .is_some_and(|sha| self.covers.contains_key(sha))
            })
            .filter_map(|r| Some((r.canonical_sha256.clone()?, r.path.clone())))
            .collect();
        if self
            .art
            .send(CoverScan {
                generation: self.art_generation,
                games,
            })
            .is_err()
        {
            self.error = Some("Cover worker stopped".into());
        }
    }

    fn refresh_shelf(&mut self) {
        self.refresh_shelf_with_removed(Vec::new());
    }

    fn refresh_shelf_with_removed(&mut self, removed: Vec<PathBuf>) {
        self.art_generation = self.art_generation.wrapping_add(1);
        self.last_index_signature = crate::rom_shelf::shallow_folder_signature(&self.paths);
        self.user_added_folders = crate::rom_shelf::user_added_folders(&self.paths)
            .into_iter()
            .map(|p| p.display().to_string())
            .collect();
        self.shelf = crate::rom_shelf::discover(&self.paths);
        self.shelf_ids = shelf_ids(&self.shelf);
        self.select_pending_installed_game();
        self.refresh_continue_playing();
        let candidates = crate::rom_shelf::build_candidates(&self.paths);
        if removed.is_empty() {
            self.native.shelve(candidates);
        } else {
            self.native.cancel_prewarm_and_shelve(removed, candidates);
        }
        self.native.recheck_ready_soon();
        self.library_indexing = true;
        let proxy = std::sync::Mutex::new(self.proxy.clone());
        let _ = self.indexer.refresh(move || {
            let _ = proxy
                .lock()
                .expect("event-loop proxy poisoned")
                .send_event(Wake::LibraryIndexed);
        });
        if let Some(room) = &mut self.room {
            room.searched = None;
        }
        self.follow_room();
    }

    /// On window focus regain, avoid cancelling an in-progress library index
    /// pass when the watched folder/file set has not changed.
    fn refresh_shelf_on_focus(&mut self) {
        self.native.recheck_ready_soon();
        let current_sig = crate::rom_shelf::shallow_folder_signature(&self.paths);
        if current_sig != self.last_index_signature {
            self.refresh_shelf();
        }
    }

    fn apply_indexed_library(&mut self) {
        let snapshot = self.indexer.snapshot();
        if !self.library_indexing || snapshot.indexing {
            return;
        }
        // A ZIP may have been replaced while the worker decoded a cover.
        if self.last_index_signature != crate::rom_shelf::shallow_folder_signature(&self.paths)
            && snapshot.auto_relinked == 0
        {
            self.refresh_shelf();
            return;
        }
        self.library_indexing = false;
        self.shelf = snapshot.shelf;
        if self.join_modal_open {
            self.refresh_open_rooms();
        }
        self.shelf_ids = shelf_ids(&self.shelf);
        self.select_pending_installed_game();
        self.covers = snapshot.covers;
        self.scan_art();
        self.refresh_continue_playing();
        if snapshot.rejected_archives > 0 {
            self.status = Some(format!(
                "Skipped {} ZIP file(s). {}",
                snapshot.rejected_archives,
                snapshot.archive_examples.join(" / ")
            ));
        } else if self.status.as_deref() == Some("Checking archives\u{2026}") {
            self.status = Some(format!(
                "{} games available.",
                self.shelf.iter().filter(|r| r.available).count()
            ));
        } else if snapshot.auto_relinked > 0 {
            self.status = Some(format!(
                "Relinked {} moved ROM(s) automatically.",
                snapshot.auto_relinked
            ));
        }
        self.native
            .shelve(crate::rom_shelf::build_candidates(&self.paths));
        if let Some(room) = &mut self.room {
            room.searched = None;
        }
        self.follow_room();
    }

    fn open_game_settings(&mut self, id: &str) {
        let Some(rom) = self.shelf_entry(id).cloned() else {
            return;
        };
        let sha = rom.canonical_sha256.clone();
        let save_chip = sha
            .as_deref()
            .map(|s| crate::video_config::load_game_save_type(self.paths.config_dir(), s))
            .unwrap_or_default();
        let saves_dir = self.paths.saves_dir();
        let save_file_summary = match sha.as_deref() {
            Some(s) => {
                let sav_path = crate::save_file::save_path_for_sha(saves_dir, s);
                let states_dir = self.paths.states_dir().join(s);
                let has_sav = sav_path.is_file();
                let has_states = states_dir.is_dir();
                match (has_sav, has_states) {
                    (true, true) => format!(
                        "In-game save and save states stored in {}",
                        saves_dir.display()
                    ),
                    (true, false) => format!("In-game save stored at {}", sav_path.display()),
                    (false, true) => format!(
                        "Save states stored in {}",
                        states_dir.display()
                    ),
                    (false, false) => format!(
                        "No save files yet. New saves will be stored in {}",
                        saves_dir.display()
                    ),
                }
            }
            None => format!("Saves folder: {}", saves_dir.display()),
        };
        let cheats = sha
            .as_deref()
            .filter(|_| self.room.is_none())
            .map(|s| {
                let path = self.paths.offline_cheats_file(s);
                crate::memory_rules::GameSharkCheatSheet::load_from_file(&path).unwrap_or_default()
            })
            .unwrap_or_default();
        let detail = rom.detail();
        let detected_save_chip = detail
            .split(" / ")
            .last()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.game_settings = Some(HomeGameSettings {
            game_id: id.to_owned(),
            title: rom.title,
            raw_title: rom.raw_title,
            custom_title: rom.custom_title,
            genre: rom.genre,
            custom_genre: rom.custom_genre,
            rom_sha256: sha,
            save_chip,
            detected_save_chip,
            save_file_summary,
            cheats,
            cheats_status: None,
            notice: None,
        });
    }

    fn set_play_while_building(&mut self, on: bool) {
        if let Err(error) = self.native.set_play_while_building(on) {
            self.error = Some(format!("Cannot save play-while-building setting: {error}"));
        }
    }

    fn refresh_open_rooms(&mut self) {
        self.lobby_seq = self.lobby_seq.wrapping_add(1);
        let seq = self.lobby_seq;
        let games = local_library_games_from_shelf(&self.shelf);
        let relay = self.relay_url.clone();
        self.open_rooms_status = Some("Loading public rooms...".into());
        self.spawn("fn64-public-rooms", move || Wake::OpenRooms {
            seq,
            result: fetch_all_public_rooms_with_rtt(&relay, &games, None)
                .map_err(|error| format!("Cannot load open rooms: {error}")),
        });
    }

    fn close_join_modal(&mut self) {
        self.join_modal_open = false;
        self.preflight_seq = self.preflight_seq.wrapping_add(1);
        self.invite_preflight = None;
        self.pending_custom_relay_confirmation = None;
    }

    fn select_pending_installed_game(&mut self) {
        let Some(target_sha) = self.pending_select_sha.as_deref() else {
            return;
        };
        if let Some((id, _)) = self
            .shelf_ids
            .iter()
            .zip(&self.shelf)
            .find(|(_, rom)| rom.available && rom.canonical_sha256.as_deref() == Some(target_sha))
        {
            if self.couch.select_game(id) {
                self.pending_select_sha = None;
            }
        }
    }

    fn open_free_games(&mut self) {
        self.homebrew_open = true;
        self.homebrew_notice = None;
        if matches!(
            self.homebrew_catalog,
            HomebrewCatalogStatus::Idle | HomebrewCatalogStatus::Error(_)
        ) {
            self.refresh_free_games();
        } else {
            self.start_homebrew_cover_fetches();
        }
    }

    fn close_free_games(&mut self) {
        self.homebrew_open = false;
        self.cancel_homebrew_cover_fetches();
    }

    fn cancel_homebrew_cover_fetches(&mut self) {
        if let Some(cancel) = self.homebrew_cover_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.homebrew_cover_seq = self.homebrew_cover_seq.wrapping_add(1);
    }

    fn start_homebrew_cover_fetches(&mut self) {
        if !self.homebrew_open {
            return;
        }
        let HomebrewCatalogStatus::Ready(entries) = &self.homebrew_catalog else {
            return;
        };
        let mut jobs = std::collections::VecDeque::new();
        let mut seen_cover_shas = HashSet::new();
        for entry in entries {
            let Some((cover_url, cover_sha)) = entry.validated_cover() else {
                continue;
            };
            if self.homebrew_covers.contains_key(cover_sha)
                || !seen_cover_shas.insert(cover_sha.to_owned())
            {
                continue;
            }
            jobs.push_back((
                entry.expected_rom_sha256().to_owned(),
                entry.title.clone(),
                entry.genre.clone(),
                cover_url.to_owned(),
                cover_sha.to_owned(),
            ));
        }
        if jobs.is_empty() {
            return;
        }

        self.cancel_homebrew_cover_fetches();
        let seq = self.homebrew_cover_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        self.homebrew_cover_cancel = Some(Arc::clone(&cancel));
        let worker_count = jobs.len().min(4);
        let queue = Arc::new(std::sync::Mutex::new(jobs));
        let cache_dir = homebrew::homebrew_covers_cache_dir(&self.paths);

        for worker_idx in 0..worker_count {
            let queue = Arc::clone(&queue);
            let cancel = Arc::clone(&cancel);
            let cache_dir = cache_dir.clone();
            let proxy = self.proxy.clone();
            let _ = std::thread::Builder::new()
                .name(format!("fn64-homebrew-cover-{worker_idx}"))
                .spawn(move || {
                    if worker_idx == 0 {
                        homebrew::sweep_stale_cover_staging_files(&cache_dir);
                    }
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let next = {
                            let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                            guard.pop_front()
                        };
                        let Some((rom_sha256, title, genre, cover_url, cover_sha256)) = next else {
                            break;
                        };
                        match homebrew::fetch_or_load_cover(
                            &cache_dir,
                            &cover_url,
                            &cover_sha256,
                            homebrew::production_cover_policy(),
                            Arc::clone(&cancel),
                        ) {
                            Ok(image) => {
                                if proxy
                                    .send_event(Wake::HomebrewCoverLoaded {
                                        seq,
                                        rom_sha256,
                                        title,
                                        genre,
                                        cover_sha256,
                                        image,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(homebrew::HomebrewError::Cancelled) => break,
                            Err(err) => {
                                let sha8 = &cover_sha256[..8.min(cover_sha256.len())];
                                crate::runtime_log::warn(
                                    "homebrew",
                                    format!(
                                        "cover_fetch_failed sha8={sha8} {}",
                                        homebrew::format_error_chain(&err)
                                    ),
                                );
                            }
                        }
                    }
                });
        }
    }

    fn refresh_free_games(&mut self) {
        self.cancel_homebrew_cover_fetches();
        if let Some(cancel) = self.homebrew_catalog_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.homebrew_catalog_seq = self.homebrew_catalog_seq.wrapping_add(1);
        let seq = self.homebrew_catalog_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        self.homebrew_catalog_cancel = Some(Arc::clone(&cancel));
        self.homebrew_catalog = HomebrewCatalogStatus::Loading;
        self.homebrew_notice = None;
        let url = self.homebrew_catalog_url.clone();
        self.spawn("fn64-homebrew-catalog", move || {
            let result = homebrew::fetch_catalog(
                &url,
                homebrew::production_catalog_policy(),
                homebrew::production_download_policy(),
                cancel,
            )
            .map_err(|err| format!("Cannot load free games catalog: {err}"));
            Wake::HomebrewCatalogLoaded { seq, result }
        });
    }

    fn install_free_game(&mut self, id: String) {
        if self.homebrew_download.is_some() {
            return;
        }
        let entry = match &self.homebrew_catalog {
            HomebrewCatalogStatus::Ready(entries) => {
                entries.iter().find(|item| item.id == id).cloned()
            }
            _ => None,
        };
        let Some(entry) = entry else {
            return;
        };
        self.homebrew_errors.remove(&id);
        self.homebrew_notice = None;
        self.homebrew_download_seq = self.homebrew_download_seq.wrapping_add(1);
        let seq = self.homebrew_download_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let total_bytes = entry.bytes;
        self.homebrew_download = Some(ActiveHomebrewDownload {
            seq,
            id: id.clone(),
            received_bytes: 0,
            total_bytes,
            verifying: false,
            cancel: Arc::clone(&cancel),
            done: done_rx,
        });
        let roms_dir = self.paths.roms_dir().to_path_buf();
        let covers_cache_dir = homebrew::homebrew_covers_cache_dir(&self.paths);
        let cover_meta = entry
            .validated_cover()
            .map(|(url, sha)| (url.to_owned(), sha.to_owned()));
        let proxy_progress = self.proxy.clone();
        let proxy_verify = self.proxy.clone();
        let id_progress = id.clone();
        let id_verify = id.clone();
        let cancel_for_cover = Arc::clone(&cancel);
        self.spawn("fn64-homebrew-install", move || {
            let _done_guard = SignalOnDrop(Some(done_tx));
            let mut last_reported = 0u64;
            let result = homebrew::install_entry(
                &entry,
                &roms_dir,
                homebrew::production_download_policy(),
                cancel,
                move |received, total| {
                    if received >= total || received.saturating_sub(last_reported) >= 64 * 1024 {
                        last_reported = received;
                        let _ = proxy_progress.send_event(Wake::HomebrewDownloadProgress {
                            seq,
                            id: id_progress.clone(),
                            received,
                            total,
                            verifying: false,
                        });
                    }
                },
                move || {
                    let _ = proxy_verify.send_event(Wake::HomebrewDownloadProgress {
                        seq,
                        id: id_verify.clone(),
                        received: total_bytes,
                        total: total_bytes,
                        verifying: true,
                    });
                },
            )
            .map_err(|err| err.to_string());
            if result.is_ok() {
                if let Some((cover_url, cover_sha)) = cover_meta.as_ref() {
                    if !cancel_for_cover.load(Ordering::Relaxed) {
                        let _ = homebrew::fetch_or_load_cover(
                            &covers_cache_dir,
                            cover_url,
                            cover_sha,
                            homebrew::production_cover_policy(),
                            cancel_for_cover,
                        );
                    }
                }
            }
            Wake::HomebrewInstalled {
                seq,
                id,
                cover_sha256: cover_meta.map(|(_, sha)| sha),
                result,
            }
        });
    }

    fn prune_draining_downloads(&mut self) {
        self.homebrew_draining.retain(|rx| {
            matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty))
        });
    }

    fn cancel_free_game(&mut self) {
        self.prune_draining_downloads();
        if let Some(active) = self.homebrew_download.take() {
            active.cancel.store(true, Ordering::Relaxed);
            self.homebrew_draining.push(active.done);
            self.homebrew_download_seq = self.homebrew_download_seq.wrapping_add(1);
            self.homebrew_notice = Some("Download cancelled.".to_owned());
            return;
        }
        if let Some(cancel) = self.homebrew_catalog_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
            self.homebrew_catalog_seq = self.homebrew_catalog_seq.wrapping_add(1);
            self.homebrew_catalog = HomebrewCatalogStatus::Idle;
        }
    }

    /// Cancel any active free-game catalog/download and Native Speed installer,
    /// waiting up to `grace` for in-flight workers to clean up staging files
    /// before process exit or relaunch.
    fn shutdown_free_game(&mut self, grace: Duration) {
        self.cancel_homebrew_cover_fetches();
        if let Some(cancel) = self.homebrew_catalog_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
            self.homebrew_catalog_seq = self.homebrew_catalog_seq.wrapping_add(1);
        }
        if let Some(active) = self.homebrew_download.take() {
            active.cancel.store(true, Ordering::Relaxed);
            self.homebrew_draining.push(active.done);
            self.homebrew_download_seq = self.homebrew_download_seq.wrapping_add(1);
        }
        if let Some(active) = self.native_install.take() {
            active.cancel.store(true, Ordering::Relaxed);
            self.homebrew_draining.push(active.done);
            self.native_install_seq = self.native_install_seq.wrapping_add(1);
        }
        let _ = wait_for_draining_downloads(&mut self.homebrew_draining, grace);
    }

    fn probe_native_setup_async(&mut self) {
        self.native_setup_probe_seq = self.native_setup_probe_seq.wrapping_add(1);
        let seq = self.native_setup_probe_seq;
        let paths = self.paths.clone();
        self.spawn("fn64-native-setup-probe", move || {
            let data_dir = paths
                .aot_engine_dir()
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| paths.aot_engine_dir());
            let _ = crate::aot_manager::installer::sweep_stale_staging_dirs(&data_dir);
            let sibling_engine_dir = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf));
            let plan = crate::aot_manager::setup_plan::probe_native_setup_with(
                &crate::aot_manager::setup_plan::SystemProbe,
                &data_dir,
                sibling_engine_dir.as_deref(),
                crate::aot_manager::installer::authoritative_engine_revision(),
            );
            Wake::NativeSetupProbed { seq, plan }
        });
    }

    fn start_native_speed_install(&mut self) {
        // Never allow overlapping installer workers (including while a previous
        // cancelled worker is still draining/cleaning up staging).
        if self.native_install.is_some() {
            return;
        }
        let expected_rev = crate::aot_manager::installer::authoritative_engine_revision();
        let needs_clt = self.native_install_failed_clt
            || self.native_setup_plan.as_ref().is_some_and(|plan| {
                matches!(
                    crate::aot_manager::installer::plan_install_delta(plan, expected_rev),
                    crate::aot_manager::installer::InstallAction::InstallAppleClt
                )
            });
        if needs_clt {
            self.launch_apple_clt_install();
            return;
        }
        self.native_install_error = None;
        self.native_install_failed_clt = false;
        self.native_install_seq = self.native_install_seq.wrapping_add(1);
        let seq = self.native_install_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        self.native_install = Some(ActiveNativeInstall {
            seq,
            cancel: Arc::clone(&cancel),
            cancelling: false,
            progress: crate::aot_manager::installer::InstallProgress {
                phase: crate::aot_manager::installer::InstallPhase::CheckingManifest,
                received_bytes: 0,
                total_bytes: 0,
                step_index: 1,
                step_count: 1,
            },
            done: done_rx,
        });
        let paths = self.paths.clone();
        let proxy = self.proxy.clone();
        self.spawn("fn64-native-speed-install", move || {
            let _signal = SignalOnDrop(Some(done_tx));
            let data_dir = paths
                .aot_engine_dir()
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| paths.aot_engine_dir());
            let sibling_engine_dir = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf));
            let expected_rev = crate::aot_manager::installer::authoritative_engine_revision();
            // Always re-probe fresh local state before computing the delta so
            // Retry skips any layer that already succeeded in an earlier attempt.
            let plan = crate::aot_manager::setup_plan::probe_native_setup_with(
                &crate::aot_manager::setup_plan::SystemProbe,
                &data_dir,
                sibling_engine_dir.as_deref(),
                expected_rev,
            );
            let result = crate::aot_manager::installer::install_native_speed(
                &plan,
                &data_dir,
                expected_rev,
                cancel,
                move |progress| {
                    let _ = proxy.send_event(Wake::NativeSpeedProgress { seq, progress });
                },
            )
            .map_err(|err| err.user_message());
            Wake::NativeSpeedFinished { seq, result }
        });
    }

    fn cancel_native_speed_install(&mut self) {
        if let Some(active) = self.native_install.as_mut() {
            // Keep the active worker registered in `Cancelling` state until its
            // thread finishes and sends `Wake::NativeSpeedFinished`, preventing
            // overlapping Retry workers or late publication races.
            active.cancel.store(true, Ordering::Release);
            active.cancelling = true;
            self.status = Some("Cancelling Native Speed setup...".to_owned());
        }
    }

    fn launch_apple_clt_install(&mut self) {
        self.native_install_error = None;
        self.native_install_failed_clt = false;
        self.spawn("fn64-apple-clt-install", move || {
            use crate::aot_manager::installer::CltLauncher as _;
            let result = crate::aot_manager::installer::SystemCltLauncher.launch_install();
            Wake::AppleCltLaunched(result)
        });
    }

    fn run_invite_preflight(&mut self, raw_code: String) {
        self.error = None;
        self.status = None;
        let handoff = match parse_cli_or_deep_link_invite(&raw_code, &self.relay_url) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        self.pending_custom_relay_confirmation =
            custom_relay_gate(&handoff, &self.confirmed_custom_relays);
        let invite = handoff.invite;
        let relay_url = handoff.relay_url;
        self.preflight_seq = self.preflight_seq.wrapping_add(1);
        let seq = self.preflight_seq;
        let invite_code = invite.code.clone();
        self.invite_preflight = Some(PreflightUiState::Checking {
            invite_code: invite_code.clone(),
            relay_url: relay_url.clone(),
        });
        // Count actual physical gamepads (never the always-set P1 keyboard bit).
        let local_gamepads = self
            .gamepads
            .port_hardware_reports(Instant::now())
            .iter()
            .filter(|report| report.gamepad_connected)
            .count() as u8;
        let local_patch_active = self.local_patch_active;
        let local_memory_rules_active = self.local_memory_rules_active;
        let requires_join_key = invite.join_key.is_some();
        let active_room_view = self
            .room
            .as_ref()
            .map(|room| room.client.view())
            .filter(|view| view.is_open() && view.code == invite_code);
        let configured_relay_url = self.relay_url.clone();
        self.spawn("fn64-invite-preflight", move || {
            let report = if let Some(view) = active_room_view {
                preflight_from_room_view(&view, &relay_url, local_gamepads)
            } else {
                let relay = preflight_relay_status(
                    &configured_relay_url,
                    &relay_url,
                    Duration::from_millis(1500),
                );
                let input = InvitePreflightInput {
                    invite_code,
                    relay_url,
                    requires_join_key,
                    build: BuildCompatInput::default(),
                    rom: LocalRomPreflight::PendingHostSelection,
                    settings: SimulationSettingsPreflight {
                        local_patch_active,
                        local_memory_rules_active,
                        ..SimulationSettingsPreflight::default()
                    },
                    ports: PortAvailabilityPreflight {
                        local_gamepads,
                        ..PortAvailabilityPreflight::default()
                    },
                    host_save: HostSavePolicyPreflight::default(),
                    relay,
                };
                evaluate_invite_preflight(&input)
            };
            Wake::PreflightDone {
                seq,
                raw_code,
                report,
            }
        });
    }

    fn compile(&mut self, roms: Vec<PathBuf>) {
        if let Some(reason) = self.native.unavailable() {
            self.status = Some(format!("Cannot compile natively: {reason}."));
        }
        self.native.request(roms);
    }

    fn set_automatic_native(&mut self, on: bool) {
        if let Err(error) = self.native.set_automatic(on) {
            self.error = Some(format!("Cannot save this setting: {error}"));
        }
    }

    fn shelf_entry(&self, id: &str) -> Option<&ShelfRom> {
        let index = self.shelf_ids.iter().position(|known| known == id)?;
        self.shelf.get(index)
    }

    fn available_shelf_path(&mut self, id: &str) -> Option<PathBuf> {
        let rom = self.shelf_entry(id)?;
        if !rom.available {
            self.error = Some(format!(
                "Path unavailable: {} (reconnect the drive or re-add the ROM).",
                rom.path.display()
            ));
            return None;
        }
        Some(rom.path.clone())
    }

    fn open_picker(&mut self, purpose: PickerPurpose) {
        if self.picking {
            return;
        }
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("fn64-rom-pick".into())
            .spawn(move || {
                let result = match &purpose {
                    PickerPurpose::OpenRom
                    | PickerPurpose::RepairMissing { .. }
                    | PickerPurpose::LocateRomForRoom { .. } => pick_rom(),
                    PickerPurpose::AddFolder => pick_folder(),
                    PickerPurpose::ChooseCover { .. } | PickerPurpose::ChoosePhoto(_) => {
                        pick_image()
                    }
                    PickerPurpose::ChooseModProfile { .. } => pick_mod_profile(),
                };
                let _ = proxy.send_event(Wake::Picked { purpose, result });
            });
        match spawned {
            Ok(_) => self.picking = true,
            Err(error) => self.error = Some(format!("cannot open the file dialog: {error}")),
        }
    }

    fn edit_player(
        &mut self,
        event_loop: &ActiveEventLoop,
        action: ProfilePickerAction,
    ) -> std::io::Result<()> {
        use ProfilePickerAction::*;
        self.photo_generation = self.photo_generation.wrapping_add(1);
        if action == PickCustomAvatar {
            self.open_picker(PickerPurpose::ChoosePhoto(self.photo_generation));
            return Ok(());
        }
        self.photos.remove("");
        let photo = self.pending_photo.take();
        let id = match action {
            PickCustomAvatar => unreachable!(),
            Close | DiscardPhoto => return Ok(()),
            DeleteProfile(id) => {
                self.players.delete_profile(&id)?;
                self.photos.remove(&id);
                return Ok(());
            }
            CreateProfile {
                name,
                avatar,
                accent,
            } => self
                .players
                .create_player(&name, avatar, accent, photo.as_deref())?,
            UpdateProfile {
                id,
                name,
                avatar,
                accent,
            } => {
                self.players
                    .update_player(&id, &name, avatar, accent, photo.as_deref())?;
                id
            }
        };
        if self.players.active_profile().id != id {
            self.players.switch_profile(&id)?;
            self.finish(event_loop, Outcome::SwitchPlayer);
        } else {
            self.couch
                .set_player_name(self.players.room_name().as_str());
            self.photos.remove(&id);
            if let Some(image) = self.players.custom_avatar(&id)? {
                self.photos.insert(
                    id.clone(),
                    self.couch
                        .context()
                        .load_texture(id, image, Default::default()),
                );
            }
        }
        Ok(())
    }

    fn apply(&mut self, event_loop: &ActiveEventLoop, command: CouchCommand) {
        match command {
            CouchCommand::Profile(action) => {
                if let Err(e) = self.edit_player(event_loop, action) {
                    self.error = Some(format!("Cannot update player: {e}"));
                }
            }
            CouchCommand::SetAutoFetchArt(auto_fetch) => {
                let settings = BoxArtSettings {
                    auto_fetch,
                    ..self.art_settings.clone()
                };
                match settings
                    .save(&self.paths)
                    .and_then(|_| start_art(&self.paths, settings.clone(), &self.proxy))
                {
                    Ok(worker) => {
                        self.art_settings = settings;
                        self.art = worker;
                        self.scan_art();
                    }
                    Err(error) => {
                        self.error = Some(format!("Cannot change cover settings: {error}"))
                    }
                }
            }
            CouchCommand::CancelLaunch => self.cancel_launch(),
            CouchCommand::RetryLaunch => {
                if let Some(waiting) = &mut self.waiting {
                    waiting.retry(&self.native);
                }
            }
            CouchCommand::PlayOnDynamic => {
                let saves = self.paths.saves_dir();
                if let Some(boot) = self.waiting.as_ref().map(|game| boot(game, saves, false)) {
                    self.leave_for(event_loop, boot);
                }
            }
            CouchCommand::CompileNative { id } => {
                let rom = self.available_shelf_path(&id);
                if let Some(rom) = rom {
                    self.compile(vec![rom]);
                }
            }
            CouchCommand::StopNative { id } => {
                let rom = self
                    .shelf_entry(&id)
                    .map(|rom| rom.path.clone())
                    .unwrap_or_else(|| PathBuf::from(&id));
                self.native.stop(&rom);
            }
            CouchCommand::ChooseEngine { id, mode } => {
                if let Some(rom) = self.available_shelf_path(&id) {
                    if let Err(error) = self.native.prefer(&rom, mode) {
                        self.error = Some(error);
                    }
                }
            }
            CouchCommand::CompileAllNative => {
                let roms = self
                    .shelf
                    .iter()
                    .filter(|rom| rom.available)
                    .map(|rom| rom.path.clone())
                    .filter(|rom| {
                        self.native
                            .phase(rom)
                            .is_some_and(|phase| phase.to_ui().can_compile())
                    })
                    .collect();
                self.compile(roms);
            }
            CouchCommand::BuildQueueMoveTop { id } => {
                let rom = self
                    .shelf_entry(&id)
                    .map(|rom| rom.path.clone())
                    .unwrap_or_else(|| PathBuf::from(&id));
                self.native.move_rom_to_top(&rom);
            }
            CouchCommand::BuildQueueMoveUp { id } => {
                let rom = self
                    .shelf_entry(&id)
                    .map(|rom| rom.path.clone())
                    .unwrap_or_else(|| PathBuf::from(&id));
                self.native.move_rom_up(&rom);
            }
            CouchCommand::BuildQueueMoveDown { id } => {
                let rom = self
                    .shelf_entry(&id)
                    .map(|rom| rom.path.clone())
                    .unwrap_or_else(|| PathBuf::from(&id));
                self.native.move_rom_down(&rom);
            }
            CouchCommand::CancelAllNativeBuilds => {
                let cancelled = self.native.cancel_all();
                if cancelled > 0 {
                    self.status = Some(format!("Cancelled {cancelled} native build(s)."));
                }
            }
            CouchCommand::SetBuildConcurrency(concurrency) => {
                if let Err(error) = self.native.set_concurrency(concurrency) {
                    self.error = Some(format!("Cannot save build concurrency: {error}"));
                }
            }
            CouchCommand::SetAutomaticNative(on) => self.set_automatic_native(on),
            CouchCommand::SetPlayWhileBuilding(on) => self.set_play_while_building(on),
            CouchCommand::RetryNativeBuild { id } => {
                if let Some(rom) = self.available_shelf_path(&id) {
                    self.native.retry(rom);
                }
            }
            CouchCommand::StartNativeSpeedInstall => {
                self.start_native_speed_install();
            }
            CouchCommand::CancelNativeSpeedInstall => {
                self.cancel_native_speed_install();
            }
            CouchCommand::InstallAppleCommandLineTools => {
                self.launch_apple_clt_install();
            }
            CouchCommand::RecheckNativeSetup => {
                self.native_install_error = None;
                self.native_install_failed_clt = false;
                let _ = self.native.reprobe_engine();
                self.probe_native_setup_async();
                self.refresh_shelf();
            }
            CouchCommand::ToggleFavorite { id } => {
                if let Some(rom) = self.shelf_entry(&id).cloned() {
                    match crate::rom_shelf::toggle_favorite(&self.paths, &rom) {
                        Ok(now_fav) => {
                            self.status = Some(if now_fav {
                                format!("Added {} to Favorites.", rom.title)
                            } else {
                                format!("Removed {} from Favorites.", rom.title)
                            });
                            self.refresh_shelf();
                        }
                        Err(error) => {
                            self.error = Some(format!("Cannot update favorite: {error}"));
                        }
                    }
                }
            }
            CouchCommand::ChooseCustomCover { id } => {
                self.open_picker(PickerPurpose::ChooseCover { id });
            }
            CouchCommand::ClearCustomCover { id } => {
                if let Some(rom) = self.shelf_entry(&id).cloned() {
                    match crate::rom_shelf::clear_custom_cover(&self.paths, &rom) {
                        Ok(()) => {
                            self.covers.remove(&rom.preference_key());
                            self.status = Some(format!("Reset cover for {}.", rom.title));
                            self.refresh_shelf();
                        }
                        Err(error) => {
                            self.error = Some(format!("Cannot reset cover: {error}"));
                        }
                    }
                }
            }
            CouchCommand::RepairMissingRom { id } => {
                self.open_picker(PickerPurpose::RepairMissing { id });
            }
            CouchCommand::AddLibraryFolder => {
                self.open_picker(PickerPurpose::AddFolder);
            }
            CouchCommand::RemoveLibraryFolder(path) => {
                match crate::rom_shelf::remove_added(&self.paths, &path) {
                    Ok(()) => {
                        let removed = crate::rom_shelf::roms_at(&path);
                        self.status = Some(format!("Removed folder {}.", path.display()));
                        self.refresh_shelf_with_removed(removed);
                    }
                    Err(error) => {
                        self.error = Some(format!("Cannot remove folder: {error}"));
                    }
                }
            }
            CouchCommand::SetUiScaleMode(mode) => {
                self.couch.set_ui_scale_mode(mode);
                self.video_config.ui_scale = mode;
                self.video_config.save();
            }
            CouchCommand::SetAspect(aspect) => {
                use crate::video_config::WidescreenMode;
                match aspect {
                    GameAspect::FourThree => {
                        self.video_config.zoom_fill = false;
                        self.video_config.set_widescreen_mode(WidescreenMode::Classic);
                    }
                    GameAspect::Wide16x9 => {
                        self.video_config.zoom_fill = false;
                        self.video_config.set_widescreen_mode(WidescreenMode::Wide16x9);
                    }
                    GameAspect::Ultra21x9 => {
                        self.video_config.zoom_fill = false;
                        self.video_config.set_widescreen_mode(WidescreenMode::Ultra21x9);
                    }
                    GameAspect::Fill => {
                        self.video_config.zoom_fill = true;
                        self.video_config.set_widescreen_mode(WidescreenMode::Classic);
                    }
                }
                self.video_config.save();
            }
            CouchCommand::SetFilter(filter) => {
                crate::couch_dock::apply_filter(&mut self.video_config, filter);
                self.video_config.save();
            }
            CouchCommand::SetMsaa(mode) => {
                let msaa = match mode {
                    fn64_ui::MsaaMode::Off => crate::video_config::MsaaMode::Off,
                    fn64_ui::MsaaMode::X4 => crate::video_config::MsaaMode::X4,
                };
                self.video_config.set_msaa(msaa);
                self.video_config.save();
            }
            CouchCommand::GameAudio(change) => {
                match change {
                    GameAudioChange::Volume { percent, commit } => {
                        self.audio_config.master_volume = f32::from(percent.min(100)) / 100.0;
                        if commit {
                            self.audio_config.save();
                        }
                    }
                    GameAudioChange::Mute(muted) => {
                        self.audio_config.muted = muted;
                        self.audio_config.save();
                    }
                }
            }
            CouchCommand::SetMuteOnUnfocus(on) => {
                self.audio_config.mute_on_unfocus = on;
                self.audio_config.save();
            }
            CouchCommand::SetLatencyPreset(preset) => {
                self.audio_config.latency_preset = match preset {
                    LatencyPresetChoice::Safe => crate::audio_config::LatencyPreset::Safe,
                    LatencyPresetChoice::Low => crate::audio_config::LatencyPreset::Low,
                };
                self.audio_config.save();
            }
            CouchCommand::SetStickDeadzonePercent(pct) => {
                self.pad_preview_config.deadzone = f32::from(pct.clamp(5, 25)) / 100.0;
                self.pad_preview_config.save();
            }
            CouchCommand::SetRumbleEnabled(on) => {
                self.pad_preview_config.set_rumble_enabled(on);
                self.pad_preview_config.save();
            }
            CouchCommand::Play { .. }
            | CouchCommand::ColdBoot { .. }
            | CouchCommand::BootToSaveManager { .. }
            | CouchCommand::PlayDynamic { .. }
            | CouchCommand::ChooseModProfile { .. }
            | CouchCommand::ApproveAndLaunchModProfile
                if self.room.is_some() =>
            {
                self.status = Some(LEAVE_THE_ROOM.to_owned());
            }
            CouchCommand::ShowSaveFiles { .. } => {
                match crate::save_file::open_folder_in_os(self.paths.saves_dir()) {
                    Ok(_) => self.status = Some("Opened save files folder.".to_owned()),
                    Err(err) => self.error = Some(err),
                }
            }
            CouchCommand::ManageSaves { id } => {
                self.open_game_settings(&id);
            }
            CouchCommand::CloseGameSettings => {
                self.game_settings = None;
            }
            CouchCommand::SetGameSaveChip { id, chip } => {
                if self.room.is_some() {
                    self.status = Some(LEAVE_THE_ROOM.to_owned());
                    return;
                }
                let target_sha = id
                    .as_deref()
                    .and_then(|game_id| self.shelf_entry(game_id))
                    .and_then(|rom| rom.canonical_sha256.clone())
                    .or_else(|| {
                        self.game_settings
                            .as_ref()
                            .and_then(|s| s.rom_sha256.clone())
                    });
                let Some(sha) = target_sha else {
                    self.error = Some(
                        "Cannot save chip override before this ROM is indexed.".to_owned(),
                    );
                    return;
                };
                match crate::video_config::save_game_save_type(
                    self.paths.config_dir(),
                    &sha,
                    chip,
                ) {
                    Ok(()) => {
                        if let Some(panel) = &mut self.game_settings {
                            if panel.rom_sha256.as_deref() == Some(sha.as_str()) {
                                panel.save_chip = chip;
                                panel.notice = Some(format!(
                                    "Save chip set to {}. Takes effect on next launch.",
                                    chip.label()
                                ));
                            }
                        }
                        self.status = Some(format!("Saved save chip ({}).", chip.label()));
                    }
                    Err(err) => {
                        self.error = Some(format!("Cannot save chip setting: {err}"));
                    }
                }
            }
            CouchCommand::SetGameTitle { id, title } => {
                let target_sha = self
                    .shelf_entry(&id)
                    .and_then(|rom| rom.canonical_sha256.clone())
                    .or_else(|| {
                        self.game_settings
                            .as_ref()
                            .filter(|s| s.game_id == id)
                            .and_then(|s| s.rom_sha256.clone())
                    });
                let Some(sha) = target_sha else {
                    self.error = Some(
                        "Cannot rename this game before library indexing finishes.".to_owned(),
                    );
                    return;
                };
                match crate::video_config::save_game_title(
                    self.paths.config_dir(),
                    &sha,
                    title.as_deref(),
                ) {
                    Ok(()) => {
                        let cleaned = title
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        self.refresh_shelf();
                        let updated_title = self.shelf_entry(&id).map(|u| u.title.clone());
                        if let Some(panel) = &mut self.game_settings {
                            if panel.rom_sha256.as_deref() == Some(sha.as_str()) {
                                panel.custom_title = cleaned.clone();
                                if let Some(new_title) = updated_title {
                                    panel.title = new_title;
                                }
                                panel.notice = Some(if cleaned.is_some() {
                                    "Saved custom display title.".to_owned()
                                } else {
                                    "Reset display title to default.".to_owned()
                                });
                            }
                        }
                        self.status = Some(if cleaned.is_some() {
                            "Saved custom display title.".to_owned()
                        } else {
                            "Reset display title to default.".to_owned()
                        });
                    }
                    Err(err) => {
                        self.error = Some(format!("Cannot save display title: {err}"));
                    }
                }
            }
            CouchCommand::SetGameGenre { id, genre } => {
                let target_sha = self
                    .shelf_entry(&id)
                    .and_then(|rom| rom.canonical_sha256.clone())
                    .or_else(|| {
                        self.game_settings
                            .as_ref()
                            .filter(|s| s.game_id == id)
                            .and_then(|s| s.rom_sha256.clone())
                    });
                let Some(sha) = target_sha else {
                    self.error = Some(
                        "Cannot update genre before library indexing finishes.".to_owned(),
                    );
                    return;
                };
                match crate::video_config::save_game_genre(
                    self.paths.config_dir(),
                    &sha,
                    genre.as_deref(),
                ) {
                    Ok(()) => {
                        let cleaned = genre
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        self.refresh_shelf();
                        let updated_genre = self.shelf_entry(&id).and_then(|u| u.genre.clone());
                        if let Some(panel) = &mut self.game_settings {
                            if panel.rom_sha256.as_deref() == Some(sha.as_str()) {
                                panel.custom_genre = cleaned.clone();
                                panel.genre = updated_genre;
                                panel.notice = Some(if cleaned.is_some() {
                                    "Saved custom genre.".to_owned()
                                } else {
                                    "Reset genre to default.".to_owned()
                                });
                            }
                        }
                        self.status = Some(if cleaned.is_some() {
                            "Saved custom genre.".to_owned()
                        } else {
                            "Reset genre to default.".to_owned()
                        });
                    }
                    Err(err) => {
                        self.error = Some(format!("Cannot save genre: {err}"));
                    }
                }
            }
            CouchCommand::AddOfflineCheatBlock { source, .. } => {
                if self.room.is_some() {
                    self.status = Some("Offline cheats are disabled in online rooms.".to_owned());
                    return;
                }
                let Some(panel) = &mut self.game_settings else {
                    return;
                };
                let Some(sha) = panel.rom_sha256.clone() else {
                    panel.cheats_status = Some((
                        "Index or launch this game once before adding offline cheats.".to_owned(),
                        true,
                    ));
                    return;
                };
                match panel.cheats.add_block(&source) {
                    Ok(added) => match panel
                        .cheats
                        .save_to_file(&self.paths.offline_cheats_file(&sha))
                    {
                        Ok(()) => {
                            panel.cheats_status = Some((
                                format!(
                                    "Saved {added} offline cheat{}.",
                                    if added == 1 { "" } else { "s" }
                                ),
                                false,
                            ));
                        }
                        Err(err) => {
                            panel.cheats_status =
                                Some((format!("Cannot write offline cheats: {err}"), true));
                        }
                    },
                    Err(err) => {
                        panel.cheats_status =
                            Some((format!("Invalid GameShark code: {err}"), true));
                    }
                }
            }
            CouchCommand::ToggleOfflineCheat { label, enabled, .. } => {
                if self.room.is_some() {
                    return;
                }
                let Some(panel) = &mut self.game_settings else {
                    return;
                };
                let Some(sha) = panel.rom_sha256.clone() else {
                    return;
                };
                match panel.cheats.set_enabled(&label, enabled) {
                    Ok(true) => match panel
                        .cheats
                        .save_to_file(&self.paths.offline_cheats_file(&sha))
                    {
                        Ok(()) => {
                            panel.cheats_status = Some((
                                format!(
                                    "{} '{}'.",
                                    if enabled { "Enabled" } else { "Disabled" },
                                    label
                                ),
                                false,
                            ));
                        }
                        Err(err) => {
                            panel.cheats_status =
                                Some((format!("Cannot write offline cheats: {err}"), true));
                        }
                    },
                    Ok(false) => {}
                    Err(err) => {
                        panel.cheats_status =
                            Some((format!("Invalid GameShark code: {err}"), true));
                    }
                }
            }
            CouchCommand::RemoveOfflineCheat { label, .. } => {
                if self.room.is_some() {
                    return;
                }
                let Some(panel) = &mut self.game_settings else {
                    return;
                };
                let Some(sha) = panel.rom_sha256.clone() else {
                    return;
                };
                if panel.cheats.remove(&label) {
                    match panel
                        .cheats
                        .save_to_file(&self.paths.offline_cheats_file(&sha))
                    {
                        Ok(()) => {
                            panel.cheats_status = Some((format!("Removed '{label}'."), false));
                        }
                        Err(err) => {
                            panel.cheats_status =
                                Some((format!("Cannot write offline cheats: {err}"), true));
                        }
                    }
                }
            }
            CouchCommand::ClearOfflineCheats { .. } => {
                if self.room.is_some() {
                    return;
                }
                let Some(panel) = &mut self.game_settings else {
                    return;
                };
                let Some(sha) = panel.rom_sha256.clone() else {
                    return;
                };
                panel.cheats.clear();
                match panel
                    .cheats
                    .save_to_file(&self.paths.offline_cheats_file(&sha))
                {
                    Ok(()) => {
                        panel.cheats_status = Some(("Cleared offline cheats.".to_owned(), false));
                    }
                    Err(err) => {
                        panel.cheats_status =
                            Some((format!("Cannot clear offline cheats: {err}"), true));
                    }
                }
            }
            CouchCommand::ChooseModProfile { id } => {
                if let Some(rom) = self.available_shelf_path(&id) {
                    self.open_picker(PickerPurpose::ChooseModProfile { rom });
                }
            }
            CouchCommand::ApproveAndLaunchModProfile => {
                if let Some(pending) = self.mod_profile_preview.take() {
                    if in_use(&pending.preview.isolated_save_path) {
                        self.error = Some(IN_USE.to_owned());
                        self.mod_profile_preview = Some(pending);
                        return;
                    }
                    match crate::mod_profile::record_receipt_approval(
                        &self.paths,
                        pending.preview.receipt_sha256,
                        &pending.canonical_receipt_bytes,
                    ) {
                        Ok(_) => {
                            let build_first =
                                mod_profile_boot_build_first(self.native.play_while_building());
                            let boot = Boot {
                                source_sha256: pending.preview.source_sha256.to_hex(),
                                rom: pending.preview.rom_path,
                                patch: None,
                                mod_profile: Some((
                                    pending.preview.profile_path,
                                    pending.preview.receipt_sha256.to_hex(),
                                )),
                                started_by: StartedBy::Player,
                                build_first,
                            };
                            self.finish(event_loop, Outcome::Boot(boot));
                        }
                        Err(err) => {
                            self.error = Some(format!("Cannot save mod profile approval: {err}"));
                            self.mod_profile_preview = Some(pending);
                        }
                    }
                }
            }
            CouchCommand::LaunchUnmodifiedFromModPreview => {
                if let Some(pending) = self.mod_profile_preview.take() {
                    self.vet(pending.preview.rom_path, true);
                }
            }
            CouchCommand::DismissModProfilePreview => {
                self.mod_profile_preview = None;
                self.status = Some("Mod profile preview canceled.".to_owned());
            }
            CouchCommand::Play { ref id }
            | CouchCommand::ColdBoot { ref id }
            | CouchCommand::BootToSaveManager { ref id } => {
                use crate::cli::HomeAction;
                if self.vetting.is_none() && self.waiting.is_none() {
                    if let Some(path) = self.available_shelf_path(id) {
                        self.game_settings = None;
                        let action = match command {
                            CouchCommand::Play { .. } => HomeAction::QuickLaunch,
                            CouchCommand::BootToSaveManager { .. } => HomeAction::ManageSaves,
                            _ => HomeAction::ColdBoot,
                        };
                        self.vet(path.clone(), true);
                        self.launch_target =
                            Some((std::path::absolute(&path).unwrap_or(path), action));
                    }
                }
            }
            CouchCommand::PlayDynamic { id } => {
                if let Some(path) = self.available_shelf_path(&id) {
                    self.vet(path, false);
                }
            }
            CouchCommand::OpenRomDialog => self.open_picker(PickerPurpose::OpenRom),
            CouchCommand::HostOnline { id, private } => {
                if let Some(path) = self.available_shelf_path(&id) {
                    let target = if private {
                        private_room_target()
                    } else {
                        RoomTarget::Create {
                            private: false,
                            public_listing: None,
                        }
                    };
                    self.identify(path, target);
                }
            }
            CouchCommand::SetHostCheats(enabled) => {
                use fn64_net::room::OnlineCheatsPolicy;
                let Some(room) = &self.room else { return };
                let view = room.client.view();
                let Some(game) = &view.game else { return };
                if !view.is_host() || room.searched != Some(game.rom_sha256.0) {
                    return;
                }
                let policy = if enabled {
                    let Some(Ok(cheats)) = &room.host_cheats else {
                        return;
                    };
                    OnlineCheatsPolicy::HostSynced(cheats.clone())
                } else {
                    OnlineCheatsPolicy::Disallowed
                };
                room.client.command(RoomCommand::SetCheats {
                    rom: game.rom_sha256,
                    policy,
                });
            }
            CouchCommand::ConfirmRoomPolicy(binding) => {
                let Some(room) = &self.room else { return };
                let view = room.client.view();
                if view.review_policy.map(|b| b.0) == Some(binding)
                    && view
                        .cheats
                        .synced()
                        .is_none_or(|c| crate::memory_rules::verify_host_cheats(c).is_ok())
                {
                    room.client
                        .command(RoomCommand::ConfirmPolicy(fn64_net::room::Hex(binding)));
                }
            }
            CouchCommand::HostPublicRoom { id } => {
                if let Some(path) = self.available_shelf_path(&id) {
                    self.identify(path, public_room_target(None, "", 4, false));
                }
            }
            CouchCommand::RefreshOpenRooms => self.refresh_open_rooms(),
            CouchCommand::LocateRomForRoom { code, rom_sha256 } => {
                self.open_picker(PickerPurpose::LocateRomForRoom { code, rom_sha256 });
            }
            CouchCommand::RunInvitePreflight { code } | CouchCommand::JoinRoom { code } => {
                let raw = match &self.invite_preflight {
                    Some(PreflightUiState::Ready { raw_code, report })
                        if report.invite_code == code =>
                    {
                        raw_code.clone()
                    }
                    _ => code,
                };
                self.run_invite_preflight(raw);
            }
            CouchCommand::CompleteFtue | CouchCommand::SkipFtue => {
                self.ftue_visible = false;
                self.ftue_completed = true;
                if let Err(error) = self.profile_state.set_ftue_completed(true) {
                    self.error = Some(format!("Cannot save onboarding state: {error}"));
                }
            }
            CouchCommand::SetAutoSaveEnabled(on) => {
                self.auto_save_on_exit = on;
                if let Err(error) = self.profile_state.set_auto_save_on_exit(on) {
                    self.error = Some(format!("Cannot save auto-save preference: {error}"));
                }
            }
            CouchCommand::SelectControllerPreset(preset) => {
                crate::input_presets::apply_controller_preset(&mut self.pad_preview_config, preset);
                self.pad_preview_config.save();
            }
            CouchCommand::SelectControllerPort(port) => {
                if (1..=4).contains(&port) {
                    self.selected_control_port = usize::from(port - 1);
                }
            }
            CouchCommand::SetControlScope(scope) => {
                // Non-destructive: switching to Global never deletes a saved per-game profile.
                if matches!(scope, fn64_ui::ControlScope::PerGame) {
                    let _ = self.pad_preview_config.enable_active_game_profile();
                    self.pad_preview_config.save();
                }
            }
            CouchCommand::UseGlobalControlsForGame => {
                if self.pad_preview_config.reset_active_game_profile() {
                    self.pad_preview_config.save();
                }
                self.controls_draft_snapshot = None;
            }
            CouchCommand::KeepControlsForGameOnly => {
                let _ = self.pad_preview_config.enable_active_game_profile();
                self.pad_preview_config.save();
                self.controls_draft_snapshot = None;
                self.status = Some("Saved layout for this game.".to_owned());
            }
            CouchCommand::KeepControlsForEveryGame => {
                self.pad_preview_config
                    .promote_port_controls_to_global(self.selected_control_port);
                self.pad_preview_config.save();
                self.controls_draft_snapshot = None;
                self.status = Some("Saved layout for every game.".to_owned());
            }
            CouchCommand::UndoControlsDraft => {
                if let Some(prev) = self.controls_draft_snapshot.take() {
                    self.pad_preview_config.restore_bindings_from_snapshot(&prev);
                    self.pad_preview_config.save();
                    self.status = Some("Undid layout changes.".to_owned());
                }
            }
            CouchCommand::SwapPhysicalPadButton {
                port,
                physical,
                target,
            } => {
                let port_idx = usize::from(port.clamp(1, 4) - 1);
                if let Some(gilrs_btn) = crate::gamepad::gilrs_button_from_physical(physical) {
                    self.controls_draft_snapshot
                        .get_or_insert_with(|| self.pad_preview_config.clone());
                    self.pad_preview_config.swap_pad_button_for_port(
                        port_idx,
                        self.gamepads.uses_n64_map(port_idx),
                        gilrs_btn,
                        target.map(crate::input_map::N64Button::from_ui),
                    );
                    self.pad_preview_config.save();
                }
            }
            CouchCommand::BeginButtonRemap(button) => {
                self.couch
                    .set_controls_capture(Some(fn64_ui::Capture::Pad(button)));
            }
            CouchCommand::BeginKeyRemap(target) => {
                self.couch
                    .set_controls_capture(Some(fn64_ui::Capture::Key(target)));
            }
            CouchCommand::BeginStickKeyRemap(dir) => {
                self.couch.set_controls_capture(Some(fn64_ui::Capture::Key(
                    fn64_ui::BindTarget::Stick(dir),
                )));
            }
            CouchCommand::CancelButtonRemap => {
                self.couch.set_controls_capture(None);
            }
            CouchCommand::SetP1Accessory(choice) => {
                let Some(sha) = self.pad_preview_config.active_game_id().map(str::to_owned) else {
                    // Pak choice is strictly per-game; never report success without a game identity.
                    return;
                };
                self.home_p1_accessory = choice;
                let accessory = match choice {
                    fn64_ui::couch::P1AccessoryChoice::RumblePak => {
                        crate::cartridge_accessories::PortOneAccessory::RumblePak
                    }
                    fn64_ui::couch::P1AccessoryChoice::ControllerPak => {
                        crate::cartridge_accessories::PortOneAccessory::ControllerPak
                    }
                    fn64_ui::couch::P1AccessoryChoice::None => {
                        crate::cartridge_accessories::PortOneAccessory::None
                    }
                };
                if let Err(err) = crate::cartridge_accessories::save_p1_accessory(
                    self.paths.config_dir(),
                    &sha,
                    accessory,
                ) {
                    self.error = Some(format!("Cannot save Port 1 accessory: {err}"));
                } else {
                    self.status = Some(format!("Port 1 accessory set to {}.", accessory.label()));
                }
            }
            CouchCommand::SetControllerProfileOverride { port, profile } => {
                self.pad_preview_config.set_profile_override(port, profile);
                self.pad_preview_config.save();
            }
            CouchCommand::SelectControlPresetById(id) => {
                self.controls_draft_snapshot
                    .get_or_insert_with(|| self.pad_preview_config.clone());
                if crate::input_presets::apply_preset_by_id(
                    &mut self.pad_preview_config,
                    self.selected_control_port,
                    &id,
                ) {
                    self.pad_preview_config.save();
                }
            }
            CouchCommand::SaveCustomControlPreset { name } => {
                let _ = self
                    .pad_preview_config
                    .save_custom_preset(&name, self.selected_control_port);
                self.pad_preview_config.save();
                self.controls_draft_snapshot = None;
                self.status = Some(format!("Saved preset \"{name}\"."));
            }
            CouchCommand::DuplicateControlPreset {
                source_id,
                new_name,
            } => {
                if let Some(created) = self.pad_preview_config.duplicate_preset(
                    &source_id,
                    &new_name,
                    self.selected_control_port,
                ) {
                    let _ = crate::input_presets::apply_preset_by_id(
                        &mut self.pad_preview_config,
                        self.selected_control_port,
                        &created.id,
                    );
                    self.pad_preview_config.save();
                    self.status = Some(format!("Duplicated preset \"{}\".", created.name));
                }
            }
            CouchCommand::RenameCustomControlPreset { id, new_name } => {
                if self.pad_preview_config.rename_custom_preset(&id, &new_name) {
                    self.pad_preview_config.save();
                }
            }
            CouchCommand::DeleteCustomControlPreset { id } => {
                if self.pad_preview_config.delete_custom_preset(&id) {
                    self.pad_preview_config.save();
                    self.controls_draft_snapshot = None;
                    self.status = Some("Deleted custom preset.".to_owned());
                }
            }
            CouchCommand::ResetControlsToDefault => {
                self.pad_preview_config.restore_defaults();
                self.pad_preview_config.save();
                self.controls_draft_snapshot = None;
                self.status = Some("Reset controls to default.".to_owned());
            }
            CouchCommand::ClearButtonBinding { button, gamepad } => {
                let btn = crate::input_map::N64Button::from_ui(button);
                if gamepad {
                    self.pad_preview_config
                        .unbind_pad_for_port(self.selected_control_port, btn);
                } else {
                    self.pad_preview_config
                        .unbind_key(crate::input_map::BindTarget::Button(btn));
                }
                self.pad_preview_config.save();
            }
            CouchCommand::ClearStickKeyBinding(dir) => {
                let sdir = match dir {
                    fn64_ui::StickDir::Up => crate::input_map::StickDir::Up,
                    fn64_ui::StickDir::Down => crate::input_map::StickDir::Down,
                    fn64_ui::StickDir::Left => crate::input_map::StickDir::Left,
                    fn64_ui::StickDir::Right => crate::input_map::StickDir::Right,
                };
                self.pad_preview_config
                    .unbind_key(crate::input_map::BindTarget::Stick(sdir));
                self.pad_preview_config.save();
            }
            CouchCommand::TestPortRumble { port } => {
                let idx = usize::from(port.clamp(1, 4) - 1);
                let outcome = self.gamepads.trigger_rumble_test(idx, Instant::now());
                self.status = Some(outcome.message(port));
            }
            CouchCommand::BeginStickCalibration => {
                if !self.gamepads.sticks.begin_studio_sweep() {
                    self.status = Some(
                        "Connect a controller and center the stick to calibrate.".to_owned(),
                    );
                }
            }
            CouchCommand::ResetStickCalibration => {
                self.gamepads
                    .sticks
                    .reset_active_device(&mut self.pad_preview_config);
            }
            CouchCommand::OpenJoinModal => {
                self.join_modal_open = true;
                self.error = None;
                self.refresh_open_rooms();
            }
            CouchCommand::CloseJoinModal => self.close_join_modal(),
            CouchCommand::OpenFreeGames => self.open_free_games(),
            CouchCommand::CloseFreeGames => self.close_free_games(),
            CouchCommand::RefreshFreeGames => self.refresh_free_games(),
            CouchCommand::InstallFreeGame { id } => self.install_free_game(id),
            CouchCommand::CancelFreeGame => self.cancel_free_game(),
            CouchCommand::ConfirmCustomRelay(host) => {
                let normalized = host.trim().to_ascii_lowercase();
                if !normalized.is_empty() {
                    self.confirmed_custom_relays.insert(normalized.clone());
                    if self
                        .pending_custom_relay_confirmation
                        .as_deref()
                        .is_some_and(|pending| pending.eq_ignore_ascii_case(&normalized))
                    {
                        self.pending_custom_relay_confirmation = None;
                    }
                    self.error = None;
                    self.status = Some(format!("Confirmed custom relay {host}."));
                }
            }
            CouchCommand::ConfirmJoinAfterPreflight { code } => {
                let raw = match &self.invite_preflight {
                    Some(PreflightUiState::Ready { raw_code, report })
                        if report.invite_code == code =>
                    {
                        raw_code.clone()
                    }
                    _ => code,
                };
                match should_allow_confirmed_join(
                    &raw,
                    &self.relay_url,
                    &self.confirmed_custom_relays,
                ) {
                    Ok(handoff) => {
                        self.close_join_modal();
                        self.enter_room(RoomTarget::Preview(handoff.invite));
                    }
                    Err(CustomRelayJoinError::UnconfirmedCustomRelay { host }) => {
                        self.pending_custom_relay_confirmation = Some(host.clone());
                        self.error = Some(format!(
                            "Confirm custom relay {host} before joining this room."
                        ));
                    }
                    Err(CustomRelayJoinError::InvalidInvite(error)) => {
                        self.error = Some(error);
                    }
                }
            }
            CouchCommand::CopyRoomLink | CouchCommand::InvitePort { .. } => self.copy_invite(),
            CouchCommand::SetPlayerName(name) => {
                if let Some(name) = MemberName::new(&name) {
                    let player = self.players.active_profile().clone();
                    if let Err(e) =
                        self.players
                            .update_profile(&player.id, name.as_str(), player.avatar)
                    {
                        self.error = Some(format!("Cannot save display name: {e}"));
                    }
                }
            }
            CouchCommand::SetRelayUrl(url) => {
                let trimmed = url.trim();
                if !trimmed.is_empty() {
                    self.lobby_seq = self.lobby_seq.wrapping_add(1);
                    self.open_rooms.clear();
                    self.relay_url = trimmed.to_owned();
                    self.couch.set_relay_url(&self.relay_url);
                    self.error = None;
                }
            }
            command => match (&self.room, room_command(&command)) {
                (Some(room), Some(command)) => room.client.command(command),
                // In-game drawer commands.
                _ => return,
            },
        }
        self.request_redraw();
    }

    fn handle_room_deep_link(&mut self, raw: String) {
        let trimmed = raw.trim();
        let Some(target) = accept_room_deep_link(trimmed) else {
            self.error = Some(
                "Only fn64://join/, https://fn64.app/join/, or fn64://room/ invite links can be opened here."
                    .to_owned(),
            );
            return;
        };
        if self.room.is_some() {
            self.status = Some(
                "Leave the current room before opening another room link.".to_owned(),
            );
            return;
        }
        self.ftue_visible = false;
        self.join_modal_open = true;
        self.couch.select_home_tab(HomeTab::Multiplayer);
        let display_link = parse_cli_or_deep_link_invite(&target, &self.relay_url)
            .map(|handoff| handoff.canonical_link)
            .unwrap_or_else(|_| target.clone());
        self.couch.set_join_code(&display_link);
        self.run_invite_preflight(target);
    }

    fn identify(&mut self, rom: PathBuf, target: RoomTarget) {
        if self.vetting.is_some() {
            return;
        }
        let view = self.room.as_ref().map(|room| room.client.view());
        if view.is_some_and(|view| !view.is_host()) {
            self.error = Some("Only the host picks the game.".to_owned());
            return;
        }
        self.error = None;
        self.status = None;
        let title = self.shelf_title_for_path(&rom);
        self.vetting = Some(Vetting {
            message: format!("Checking {title}\u{2026}"),
            build_first: true,
        });
        let known = self.known.clone();
        self.spawn("fn64-rom-identify", move || {
            let game = std::panic::catch_unwind(|| vet_rom(&rom))
                .unwrap_or_else(|_| Err(format!("{}: ROM discovery failed", rom.display())))
                .and_then(|vetted| {
                    crate::room_games::identify(&vetted.path, &title, &known)
                        .map_err(|error| format!("{}: {error}", rom.display()))
                });
            Wake::Identified { game, target }
        });
    }

    /// Run `work` off the event loop and wake the loop with its result.
    fn spawn(&mut self, name: &str, work: impl FnOnce() -> Wake + Send + 'static) {
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                // A closed loop has nobody left to tell.
                let _ = proxy.send_event(work());
            });
        if let Err(error) = spawned {
            self.vetting = None;
            self.error = Some(format!("cannot start a background task: {error}"));
        }
    }

    /// Host this game: in the current room, or in a new one.
    fn host(&mut self, game: GameRef, target: RoomTarget) {
        if self.room.is_none() {
            self.enter_room(target);
        }
        let Some(room) = &mut self.room else {
            return;
        };
        let rom_sha256 = game.rom_sha256.0;
        let cold_aot = crate::room_games::cold_aot_key(&self.paths, &rom_sha256);
        let path = self.paths.offline_cheats_file(&fn64_net::hex(&rom_sha256));
        room.host_cheats = Some(crate::memory_rules::host_cheats(&path));
        room.searched = Some(rom_sha256);
        room.client.command(RoomCommand::SelectGame(game));
        room.client
            .set_rom_status_with_cold_aot(rom_sha256, RomStatus::HasGame, cold_aot);
        self.couch.select_home_tab(HomeTab::Multiplayer);
    }

    fn enter_room(&mut self, target: RoomTarget) {
        self.error = None;
        self.status = None;
        let action = match &target {
            RoomTarget::Create { .. } => "host",
            RoomTarget::Join(_) => "join",
            RoomTarget::Preview(_) => "preview",
        };
        let relay_host = crate::runtime_log::sanitize_relay_host(&self.relay_url);
        crate::runtime_log::info(
            "multiplayer",
            format!("room_connect_start action={action} relay_host={relay_host}"),
        );
        let config =
            crate::room_ui::player_room_config(self.relay_url.clone(), target, &self.players);
        let games = match ShellGames::new(&self.players, self.config.clone(), self.known.clone()) {
            Ok(games) => games,
            Err(error) => {
                crate::runtime_log::error(
                    "multiplayer",
                    format!("room_connect_failed action={action} relay_host={relay_host} error={error}"),
                );
                self.error = Some(format!("Cannot open player saves: {error}"));
                return;
            }
        };
        let voice = crate::room_voice::ShellVoiceHost::new();
        let proxy = std::sync::Mutex::new(self.proxy.clone());
        let changed = move || {
            let _ = proxy
                .lock()
                .expect("event-loop proxy poisoned")
                .send_event(Wake::Room);
        };
        match RoomClient::open_with_voice(config, Box::new(games), Box::new(voice), changed) {
            Ok(client) => {
                self.room = Some(Room {
                    client,
                    searched: None,
                    host_cheats: None,
                    relay_host,
                    logged_connected: false,
                });
                self.couch.select_home_tab(HomeTab::Multiplayer);
            }
            Err(error) => {
                crate::runtime_log::error(
                    "multiplayer",
                    format!("room_connect_failed action={action} relay_host={relay_host} error={error}"),
                );
                self.error = Some(format!("cannot open a room: {error}"));
            }
        }
    }

    fn copy_invite(&mut self) {
        let view = self.room.as_ref().map(|room| room.client.view());
        let Some(view) = view.filter(|view| view.is_open()) else {
            self.status = Some("Host a room first, then invite people to it.".to_owned());
            return;
        };
        match crate::clipboard::copy(&view.invite) {
            Ok(()) => self.status = Some("Room link copied.".to_owned()),
            Err(error) => self.error = Some(format!("Cannot copy the room link: {error}")),
        }
    }

    fn is_in_room_staging(&self, window_focused: bool) -> bool {
        window_focused
            && self.room.is_some()
            && self.couch.home_tab() == HomeTab::Multiplayer
            && !self.join_modal_open
            && !self.homebrew_open
            && !self.ftue_visible
            && self.game_settings.is_none()
            && self.mod_profile_preview.is_none()
            && self.invite_preflight.is_none()
    }

    fn send_staging_ptt(&self, active: bool) {
        if let Some(room) = &self.room {
            room.client.command(RoomCommand::Voice(
                fn64_net::room::VoiceCommand::SetPushToTalk(active),
            ));
        }
    }

    /// Catch up with the room: its closing, its game, and its matches.
    fn follow_room(&mut self) {
        let Some(room) = &mut self.room else {
            return;
        };
        let view = room.client.view();
        if view.status == RoomStatus::Open && !room.logged_connected {
            room.logged_connected = true;
            crate::runtime_log::info(
                "multiplayer",
                format!(
                    "room_connected relay_host={} members={}",
                    room.relay_host,
                    view.members.len()
                ),
            );
        }
        if let RoomStatus::Closed(reason) = &view.status {
            crate::runtime_log::warn(
                "multiplayer",
                format!(
                    "room_disconnected relay_host={} reason={reason}",
                    room.relay_host
                ),
            );
            self.error = Some(reason.clone());
            self.room = None;
            let _ = self.staging_ptt.clear();
            self.set_match_running(false);
            return;
        }
        if view.review_policy.is_some() {
            self.couch.select_home_tab(HomeTab::Multiplayer);
            return;
        }
        if let Some(game) = view.game.clone() {
            let rom_sha256 = game.rom_sha256.0;
            if room.searched.replace(rom_sha256) != Some(rom_sha256) {
                let roms: Vec<PathBuf> = self
                    .shelf
                    .iter()
                    .filter(|rom| rom.available)
                    .map(|rom| rom.path.clone())
                    .collect();
                let known = self.known.clone();
                let paths = self.paths.clone();
                self.spawn("fn64-rom-search", move || {
                    let status = crate::room_games::find(&game, &roms, &known);
                    let cold_aot = (status == RomStatus::HasGame)
                        .then(|| crate::room_games::cold_aot_key(&paths, &rom_sha256))
                        .flatten();
                    Wake::Searched {
                        rom_sha256,
                        status,
                        cold_aot,
                    }
                });
            }
        }
        self.set_match_running(matches!(
            view.phase,
            MatchPhase::Preparing | MatchPhase::Playing
        ));
        // The game's own window replaces this one while it plays.
        if let Some(window) = &self.window {
            window.set_visible(view.phase != MatchPhase::Playing);
        }
    }

    /// A match gets the CPU that native builds would use.
    fn set_match_running(&mut self, running: bool) {
        self.native.set_play(if running { Play::Match } else { Play::Nothing });
        if let Some(window) = self.window.as_ref().filter(|_| !running) {
            window.set_visible(true);
        }
    }

    fn paint(&mut self, event_loop: &ActiveEventLoop) {
        let (Some(window), Some(presenter)) = (&self.window, &mut self.presenter) else {
            return;
        };
        let size = window.inner_size();
        let extent = (size.width.max(1), size.height.max(1));
        let controller = self.gamepads.active_name();
        let mask = self.gamepads.connected_port_mask();
        let names = ["You", "Player 2", "Player 3", "Player 4"];
        let phases: Vec<Option<Phase>> = self
            .shelf
            .iter()
            .map(|rom| rom.available.then(|| self.native.phase(&rom.path)).flatten())
            .collect();
        let elapsed_times: Vec<Option<Duration>> = self
            .shelf
            .iter()
            .map(|rom| {
                rom.available
                    .then(|| self.native.active_elapsed(&rom.path))
                    .flatten()
            })
            .collect();
        let details: Vec<std::borrow::Cow<'static, str>> =
            self.shelf.iter().map(ShelfRom::detail).collect();
        let automatic = self.native.automatic();
        let play_while_building = self.native.play_while_building();
        let play_now = play_while_building == Some(true);
        let unavailable = self.native.unavailable();
        let engine_unavailable_note = self.native.unavailable_player_note();
        let in_room = self.room.is_some();
        let routes: Vec<LaunchPlan> = self
            .shelf
            .iter()
            .zip(&phases)
            .map(|(rom, phase)| {
                let crashed_early = rom.available && self.native.crashed_early(&rom.path);
                plan_launch_with_policy(
                    phase.as_ref(),
                    crashed_early,
                    automatic,
                    play_now,
                    unavailable.as_deref(),
                    in_room,
                    rom.available,
                )
            })
            .collect();
        let pref_keys: Vec<String> = self.shelf.iter().map(ShelfRom::preference_key).collect();
        let games: Vec<CouchGame<'_>> = self
            .shelf
            .iter()
            .zip(&self.shelf_ids)
            .zip(&phases)
            .zip(&elapsed_times)
            .zip(&details)
            .zip(&routes)
            .zip(&pref_keys)
            .map(|((((((rom, id), phase), elapsed), detail), route), pref_key)| {
                let custom_cover = self.covers.get(pref_key).map(|img| ThumbnailImage {
                    id: img.id,
                    width: img.width,
                    height: img.height,
                    rgba: &img.rgba,
                });
                CouchGame {
                    id,
                    title: &rom.title,
                    raw_title: Some(&rom.raw_title),
                    genre: rom.genre.as_deref(),
                    year: rom.year,
                    developer: rom.developer.as_deref(),
                    players: rom.players.as_deref(),
                    summary: rom.summary.as_deref(),
                    detail: Some(detail.as_ref()),
                    disambiguator: rom.disambiguator.as_deref(),
                    content_hash: rom.canonical_sha256.as_deref().unwrap_or(""),
                    native: phase.as_ref().map(Phase::to_ui).unwrap_or_default(),
                    native_elapsed: *elapsed,
                    recent: rom.is_recent(),
                    available: rom.available,
                    launch_route: route.as_ui(),
                    favorite: rom.favorite,
                    duplicate_count: rom.duplicate_paths.len(),
                    custom_cover,
                    has_custom_cover: rom.custom_cover_path.is_some(),
                }
            })
            .collect();
        let center_report = self.native.build_center_report();
        let queue_snapshot = self.native.build_queue_snapshot();
        let (owned_queue_active, owned_queue_waiting) =
            build_queue_items(&queue_snapshot, &self.shelf);
        let ui_queue_active: Vec<BuildQueueActiveItem<'_>> = owned_queue_active
            .iter()
            .map(OwnedQueueActive::as_ui)
            .collect();
        let ui_queue_waiting: Vec<BuildQueueWaitingItem<'_>> = owned_queue_waiting
            .iter()
            .map(OwnedQueueWaiting::as_ui)
            .collect();
        let build_queue = (self.native.unavailable().is_none()
            || !ui_queue_active.is_empty()
            || !ui_queue_waiting.is_empty())
        .then_some(BuildQueueUi {
            active: &ui_queue_active,
            waiting: &ui_queue_waiting,
            concurrency: queue_snapshot.concurrency,
            effective_slots: queue_snapshot.effective_slots,
            total_core_budget: queue_snapshot.total_core_budget,
            per_slot_core_budget: queue_snapshot.per_slot_core_budget,
        });
        let owned_rows = build_center_rows(&center_report, &self.shelf);
        let ui_rows: Vec<BuildQueueRow<'_>> = owned_rows
            .iter()
            .map(|row| row.as_ui())
            .collect();
        let play_state_label = match center_report.profile_play {
            Play::Nothing => "Idle — full speed builds permitted",
            Play::Solo => "Solo game active — builds use background pace or hold",
            Play::Match => "Online match active — native builds paused",
        };
        let expected_rev = crate::aot_manager::installer::authoritative_engine_revision();
        let native_setup_copy = self.native_setup_plan.as_ref().map(|plan| {
            crate::aot_manager::installer::describe_setup_plan(plan, expected_rev)
        });
        let native_setup_action = self.native_setup_plan.as_ref().map(|plan| {
            crate::aot_manager::installer::plan_install_delta(plan, expected_rev)
        });
        let native_setup = match (&native_setup_copy, &native_setup_action) {
            (Some(copy), Some(action)) => {
                let state = if let Some(ref active) = self.native_install {
                    NativeSetupState::Installing {
                        phase_label: active.progress.phase.label(),
                        received_bytes: active.progress.received_bytes,
                        total_bytes: active.progress.total_bytes,
                        step_index: active.progress.step_index,
                        step_count: active.progress.step_count,
                        cancelling: active.cancelling,
                    }
                } else if let Some(ref err) = self.native_install_error {
                    let retry_launches_clt = self.native_install_failed_clt
                        || matches!(
                            action,
                            crate::aot_manager::installer::InstallAction::InstallAppleClt
                        );
                    NativeSetupState::Failed {
                        error: err,
                        retry_label: if retry_launches_clt {
                            "Retry Command Line Tools"
                        } else {
                            "Retry"
                        },
                        retry_launches_clt,
                    }
                } else {
                    match action {
                        crate::aot_manager::installer::InstallAction::AlreadyReady => {
                            NativeSetupState::Ready
                        }
                        crate::aot_manager::installer::InstallAction::InstallAppleClt => {
                            NativeSetupState::NeedsAppleClt {
                                action_label: "Install Command Line Tools",
                                recheck_label: "Re-check",
                            }
                        }
                        crate::aot_manager::installer::InstallAction::DownloadLayers {
                            estimated_bytes,
                            ..
                        } => NativeSetupState::NeedsInstall {
                            action_label: "Enable Native Speed",
                            download_bytes: *estimated_bytes,
                        },
                        crate::aot_manager::installer::InstallAction::ManualRequired {
                            command_hint,
                            ..
                        } => NativeSetupState::ManualRequired {
                            command_hint: command_hint.as_deref(),
                        },
                    }
                };
                Some(NativeSetupUi {
                    summary: &copy.summary,
                    detail: copy.detail.as_deref(),
                    state,
                })
            }
            _ => None,
        };
        let build_center = Some(BuildCenterUi {
            automatic: center_report.automatic,
            play_while_building: center_report.play_while_building,
            engine_ready: center_report.engine.available,
            engine_requirement: &center_report.engine.requirement_note,
            play_state_label,
            cache_total_bytes: center_report.cache_total_bytes,
            cache_entry_count: center_report.cache_entry_count,
            active_count: center_report.queue.len(),
            rows: &ui_rows,
            native_setup,
        });
        let preflight_rows: Vec<PreflightCheckRow<'_>> = match &self.invite_preflight {
            Some(PreflightUiState::Ready { report, .. }) => report
                .checks
                .iter()
                .map(|check| PreflightCheckRow {
                    kind: check.kind,
                    status: match check.status {
                        PreflightStatus::Pass => PreflightCheckStatus::Pass,
                        PreflightStatus::Pending => PreflightCheckStatus::Pending,
                        PreflightStatus::Warning => PreflightCheckStatus::Warning,
                        PreflightStatus::Fail => PreflightCheckStatus::Fail,
                    },
                    summary: &check.summary,
                    remedy: check.remedy.as_deref(),
                })
                .collect(),
            _ => Vec::new(),
        };
        let invite_preflight = match &self.invite_preflight {
            Some(PreflightUiState::Checking {
                invite_code,
                relay_url,
                ..
            }) => Some(InvitePreflightUi {
                invite_code,
                relay_url,
                busy: true,
                ready_to_join: false,
                host_save_disclosure: "Checking your invite…",
                checks: &[],
            }),
            Some(PreflightUiState::Ready { report, .. }) => Some(InvitePreflightUi {
                invite_code: &report.invite_code,
                relay_url: &report.relay_url,
                busy: false,
                ready_to_join: report.ready_to_join(),
                host_save_disclosure: &report.host_save_disclosure,
                checks: &preflight_rows,
            }),
            None => None,
        };
        let view = self.room.as_ref().map(|room| room.client.view());
        let connecting = view
            .as_ref()
            .is_some_and(|view| view.status == RoomStatus::Connecting);
        let screen = view.filter(|view| view.is_open()).map(RoomScreen::new);
        let members = screen.as_ref().map(RoomScreen::members).unwrap_or_default();
        let input_devices = screen
            .as_ref()
            .map(RoomScreen::input_devices)
            .unwrap_or_default();
        let chat = screen.as_ref().map(RoomScreen::chat).unwrap_or_default();
        let local = || {
            std::array::from_fn(|port| {
                if mask & (1 << port) == 0 {
                    CouchPort::default()
                } else {
                    CouchPort {
                        occupant: PortOccupant::Local,
                        name: names[port],
                        ready: true,
                        ..CouchPort::default()
                    }
                }
            })
        };
        let launching =
            (self.waiting.as_ref()).map(|game| (game, self.native.phase_target(&game.target)));
        let mod_profile_pkg_rows: Vec<ModProfilePackageUi<'_>> = self
            .mod_profile_preview
            .as_ref()
            .map(|pending| {
                pending
                    .packages
                    .iter()
                    .map(|(id, version, summary, permissions)| ModProfilePackageUi {
                        id,
                        version,
                        summary,
                        permissions,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mod_profile_preview =
            self.mod_profile_preview
                .as_ref()
                .map(|pending| ModProfilePreviewUi {
                    profile_id: &pending.preview.profile_id,
                    source_summary: &pending.source_summary,
                    derived_summary: &pending.derived_summary,
                    receipt_prefix: &pending.receipt_prefix,
                    sim_policy_prefix: &pending.sim_policy_prefix,
                    effects_summary: &pending.effects_summary,
                    permissions_summary: &pending.permissions_summary,
                    conflicts_summary: pending.conflicts_summary.as_deref(),
                    save_location: &pending.save_location,
                    packages: &mod_profile_pkg_rows,
                    already_approved: pending.preview.already_approved,
                });
        let (raw_stick_x, raw_stick_y) = self.gamepads.raw_stick();

        let detected_family = crate::gamepad::database::detect_p1_family(&self.gamepads);
        self.input_device.sync_p1_family(detected_family);
        let (pad_connected, pad_family) =
            resolve_home_pad_family(detected_family, controller.is_some());
        let glyph_set = self.input_device.active_glyph_set();
        let (buttons_mask, n64_stick_x, n64_stick_y) = if pad_connected && glyph_set.is_gamepad() {
            self.gamepads.resolve(&self.pad_preview_config)
        } else {
            keyboard_preview(&self.preview_keys, &self.pad_preview_config)
        };
        let pad_preview = LivePadPreview {
            device_name: controller.as_deref().unwrap_or("Keyboard"),
            family: pad_family,
            connected: pad_connected,
            preset: if pad_connected {
                self.pad_preview_config.effective_controller_preset()
            } else {
                crate::input_presets::preset_for_family(pad_family)
            },
            raw_stick_x,
            raw_stick_y,
            n64_stick_x,
            n64_stick_y,
            buttons_mask,
        };
        let ftue = Some(FtueState {
            has_analog_stick: self.gamepads.has_analog_stick(),
            auto_fetch_art: self.art_settings.auto_fetch,
            visible: self.ftue_visible,
            completed: self.ftue_completed,
            indexed_game_count: self.shelf.iter().filter(|rom| rom.available).count(),
            pad_preview: Some(pad_preview),
            auto_save_on_exit: self.auto_save_on_exit,
            glyph_set,
        });
        let open_rooms: Vec<_> = self
            .open_rooms
            .iter()
            .map(|entry| {
                let mut item = entry.item();
                item.custom_cover = self.covers.get(&entry.listing.rom_sha256).map(|img| {
                    fn64_ui::couch::ThumbnailImage {
                        id: img.id,
                        width: img.width,
                        height: img.height,
                        rgba: &img.rgba,
                    }
                });
                item
            })
            .collect();
        let homebrew_items: Vec<HomebrewGameItem<'_>> = match &self.homebrew_catalog {
            HomebrewCatalogStatus::Ready(entries) => entries
                .iter()
                .map(|entry| {
                    let expected_sha = entry.expected_rom_sha256();
                    let installed_id = self
                        .shelf_ids
                        .iter()
                        .zip(&self.shelf)
                        .find(|(_, rom)| {
                            rom.available && rom.canonical_sha256.as_deref() == Some(expected_sha)
                        })
                        .map(|(id, _)| id.as_str());
                    let status = if let Some(shelf_game_id) = installed_id {
                        HomebrewInstallStatus::Installed { shelf_game_id }
                    } else if let Some(dl) = self
                        .homebrew_download
                        .as_ref()
                        .filter(|dl| dl.id == entry.id)
                    {
                        if dl.verifying {
                            HomebrewInstallStatus::Verifying
                        } else {
                            HomebrewInstallStatus::Downloading {
                                received_bytes: dl.received_bytes,
                                total_bytes: dl.total_bytes,
                            }
                        }
                    } else if let Some(reason) = self.homebrew_errors.get(&entry.id) {
                        HomebrewInstallStatus::Failed {
                            reason: reason.as_str(),
                        }
                    } else {
                        HomebrewInstallStatus::Available
                    };
                    let cover = entry
                        .validated_cover()
                        .and_then(|(_, cover_sha)| self.homebrew_covers.get(cover_sha))
                        .or_else(|| self.covers.get(expected_sha))
                        .map(|img| ThumbnailImage {
                            id: img.id,
                            width: img.width,
                            height: img.height,
                            rgba: &img.rgba,
                        });
                    HomebrewGameItem {
                        id: &entry.id,
                        title: &entry.title,
                        author: &entry.author,
                        genre: &entry.genre,
                        license: &entry.license,
                        summary: entry.summary.as_deref(),
                        size_bytes: entry.bytes,
                        format: entry.format.as_str(),
                        status,
                        cover,
                    }
                })
                .collect(),
            _ => Vec::new(),
        };
        let homebrew_catalog_state = match &self.homebrew_catalog {
            HomebrewCatalogStatus::Idle => HomebrewCatalogState::Idle,
            HomebrewCatalogStatus::Loading => HomebrewCatalogState::Loading,
            HomebrewCatalogStatus::Ready(_) => HomebrewCatalogState::Ready,
            HomebrewCatalogStatus::Error(message) => HomebrewCatalogState::Error {
                message: message.as_str(),
            },
        };
        let homebrew_ui = Some(HomebrewShelfUi {
            open: self.homebrew_open,
            catalog: homebrew_catalog_state,
            entries: &homebrew_items,
            busy_id: self
                .homebrew_download
                .as_ref()
                .map(|dl| dl.id.as_str()),
            notice: self.homebrew_notice.as_deref(),
        });
        let photos: Vec<_> = self
            .photos
            .iter()
            .map(|(id, t)| (id.clone(), t.id()))
            .collect();
        let game_settings_cheats: Vec<fn64_ui::couch::CheatRuleItem<'_>> = self
            .game_settings
            .as_ref()
            .map(|panel| {
                panel
                    .cheats
                    .entries
                    .iter()
                    .map(|entry| fn64_ui::couch::CheatRuleItem {
                        label: entry.label.as_str(),
                        enabled: entry.enabled,
                        line_count: entry.lines.len(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let game_settings_phase = self.game_settings.as_ref().and_then(|panel| {
            self.shelf_ids
                .iter()
                .zip(&phases)
                .find_map(|(id, phase)| (id == &panel.game_id).then_some(phase.as_ref()))
                .flatten()
        });
        let game_settings_ui = self.game_settings.as_ref().map(|panel| {
            let in_room = self.room.is_some();
            let cheats = (!in_room && panel.rom_sha256.is_some()).then(|| {
                fn64_ui::couch::OfflineCheatsState {
                    entries: &game_settings_cheats,
                    status: panel.cheats_status.as_ref().map(|(s, _)| s.as_str()),
                    status_is_error: panel.cheats_status.as_ref().is_some_and(|(_, err)| *err),
                    restart_required: false,
                    cheats_path: None,
                }
            });
            fn64_ui::couch::GameSettingsModalState {
                game_id: panel.game_id.as_str(),
                title: panel.title.as_str(),
                raw_title: Some(panel.raw_title.as_str()),
                custom_title: panel.custom_title.as_deref(),
                genre: panel.genre.as_deref(),
                custom_genre: panel.custom_genre.as_deref(),
                rom_sha256: panel.rom_sha256.as_deref(),
                save_chip: panel.save_chip,
                detected_save_chip: panel.detected_save_chip.as_deref(),
                save_file_summary: panel.save_file_summary.as_str(),
                in_room,
                cheats,
                notice: panel.notice.as_deref(),
                native: game_settings_phase
                    .map(Phase::to_ui)
                    .unwrap_or_default(),
                engine_unavailable_note,
            }
        });
        let default_roms_dir = self.paths.roms_dir().display().to_string();
        let added_folder_refs: Vec<&str> = self
            .user_added_folders
            .iter()
            .map(String::as_str)
            .collect();
        let home_settings_ui = Some(HomeSettingsUi {
            aspect: match self.video_config.effective_widescreen_mode() {
                crate::video_config::WidescreenMode::Wide16x9 => GameAspect::Wide16x9,
                crate::video_config::WidescreenMode::Ultra21x9 => GameAspect::Ultra21x9,
                crate::video_config::WidescreenMode::Classic => GameAspect::FourThree,
            },
            filter: match self.video_config.effective_crt() {
                crate::video_config::CrtMode::StudioMonitor => ViewFilter::StudioMonitorCrt,
                crate::video_config::CrtMode::ApertureGrille => ViewFilter::ApertureGrille,
                crate::video_config::CrtMode::Scanlines => ViewFilter::CrtScanlines,
                crate::video_config::CrtMode::Off
                    if self.video_config.display_filter
                        == crate::video_config::DisplayFilter::Smooth =>
                {
                    ViewFilter::N64Blur
                }
                crate::video_config::CrtMode::Off => ViewFilter::Clean,
            },
            msaa: match self.video_config.effective_msaa() {
                crate::video_config::MsaaMode::Off => fn64_ui::MsaaMode::Off,
                crate::video_config::MsaaMode::X4 => fn64_ui::MsaaMode::X4,
            },
            volume_percent: (self.audio_config.master_volume.clamp(0.0, 1.0) * 100.0).round() as u8,
            muted: self.audio_config.muted,
            mute_on_unfocus: self.audio_config.mute_on_unfocus,
            latency_preset: match self.audio_config.latency_preset {
                crate::audio_config::LatencyPreset::Safe => LatencyPresetChoice::Safe,
                crate::audio_config::LatencyPreset::Low => LatencyPresetChoice::Low,
            },
            controller_preset: self.pad_preview_config.effective_controller_preset(),
            deadzone_percent: (self.pad_preview_config.effective_deadzone().clamp(0.05, 0.25)
                * 100.0)
                .round() as u8,
            rumble_enabled: self.pad_preview_config.effective_rumble_enabled(),
            default_roms_dir: &default_roms_dir,
            library_folders: &added_folder_refs,
            app_version: env!("CARGO_PKG_VERSION"),
            engine_summary: if automatic.is_some() {
                "Native AOT"
            } else {
                "Needs Native Setup"
            },
        });
        let ptt_key_label = self
            .pad_preview_config
            .effective_ptt_key()
            .map(crate::input_map::format_key_code_label);
        let controls_inspector_owned = crate::input_presets::build_controls_inspector(
            &self.pad_preview_config,
            &self.gamepads,
            self.selected_control_port,
            None,
            self.home_p1_accessory,
            self.home_p1_accessory,
            None,
            self.status.as_deref(),
        );
        let mut custom_preset_buf = Vec::new();
        let controls_inspector_ui =
            Some(controls_inspector_owned.as_snapshot(&mut custom_preset_buf));
        let snapshot = CouchHomeSnapshot {
            profiles: self.players.profiles(),
            active_player: Some(&self.players.active_profile().id),
            photos: &photos,
            auto_fetch_art: self.art_settings.auto_fetch,
            open_rooms: &open_rooms,
            open_rooms_status: self.open_rooms_status.as_deref(),
            relay_rtt_ms: self.relay_rtt_ms,
            relay_region: None,
            launch: launching
                .as_ref()
                .map(|(game, phase)| game.card(phase.as_ref(), Instant::now())),
            games: &games,
            continue_game_id: self.continue_game_id.as_deref(),
            ftue,
            join_modal_open: self.join_modal_open,
            homebrew: homebrew_ui,
            custom_relay_confirmation: self.pending_custom_relay_confirmation.as_deref(),
            glyph_set,
            ptt_key_label: ptt_key_label.as_deref(),
            automatic_native: automatic,
            play_while_building,
            build_center,
            build_queue,
            engine_unavailable_note,
            library_indexing: self.library_indexing,
            invite_preflight,
            relay_url: &self.relay_url,
            mod_profile_preview,
            game_settings: game_settings_ui,
            home_settings: home_settings_ui,
            controls_inspector: controls_inspector_ui,
            ports: screen.as_ref().map_or_else(local, RoomScreen::ports),
            controller: controller.as_deref(),
            room: screen
                .as_ref()
                .map(|screen| {
                    let mut info = screen.info(&members, &input_devices);
                    info.host_cheats = self.room.as_ref().and_then(|room| room.host_cheats.as_ref())
                        .map(|result| result.as_ref().map(|c| c.labels()).map_err(String::as_str));
                    info
                }),
            chat: &chat,
            status: self
                .vetting
                .as_ref()
                .map(|vetting| vetting.message.as_str())
                .or(connecting.then_some("Connecting to the relay…"))
                .or(self.status.as_deref()),
            error: self.error.as_deref(),
            ..CouchHomeSnapshot::default()
        };
        let frame = self
            .couch
            .run_home(extent, window.scale_factor() as f32, &snapshot);
        if schedule_frame_repaint(
            &mut self.next_repaint_at,
            Instant::now(),
            frame.needs_immediate_repaint,
            frame.repaint_after,
        ) {
            window.request_redraw();
        }
        let prepared = self.couch.prepare_gpu_frame(
            presenter.device(),
            presenter.queue(),
            presenter.surface_texture_format(),
            frame.full_output,
            extent,
        );
        let couch = &mut self.couch;
        let rendered = presenter.render_with(|encoder, target, device, queue| {
            couch.encode_gpu_frame(device, queue, encoder, target, &prepared);
        });
        self.couch.finish_gpu_frame(prepared);
        if let Err(error) = rendered {
            self.finish(
                event_loop,
                Outcome::Failed(format!("home render failed: {error}")),
            );
            return;
        }
        self.select_pending_installed_game();
        let mut drops = Vec::new();
        for command in frame.commands {
            match command {
                CouchCommand::RomDropped(path) | CouchCommand::PathDropped(path) => {
                    drops.push(path);
                }
                command => self.apply(event_loop, command),
            }
        }
        self.take_drops(drops);
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let attributes = Window::default_attributes()
            .with_title("fn64")
            .with_window_icon(Some(crate::app_identity::window_icon()))
            .with_inner_size(LogicalSize::new(1280.0, 720.0))
            .with_min_inner_size(LogicalSize::new(640.0, 480.0));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|error| format!("cannot create the window: {error}"))?,
        );
        crate::app_identity::install_platform_application_icon();
        let presenter = Presenter::new(Arc::clone(&window), 320, 240)
            .map_err(|error| format!("cannot create the presentation surface: {error}"))?;
        let win_size = window.inner_size();
        let info = presenter.adapter_info();
        crate::runtime_log::info(
            "video",
            format!(
                "home_window_open adapter={:?} device_type={:?} backend={:?} size={}x{}",
                info.name, info.device_type, info.backend, win_size.width, win_size.height
            ),
        );
        window.request_redraw();
        match &self.waiting {
            Some(waiting) => println!(
                "[fn64-shell] compiling {} before it starts (--no-build-first plays at once)",
                waiting.rom.path.display()
            ),
            None => {
                println!("[fn64-shell] no ROM given -- drop a .z64, .n64, .v64 or single-game ZIP on the window")
            }
        }
        self.window = Some(window);
        self.presenter = Some(presenter);
        Ok(())
    }
}

impl ApplicationHandler<Wake> for RomDropApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            if let Err(error) = self.open_window(event_loop) {
                crate::runtime_log::error("video", format!("home_window_open_failed: {error}"));
                self.finish(event_loop, Outcome::Failed(error));
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, wake: Wake) {
        match wake {
            Wake::Vetted(Ok(rom)) => {
                let build_first = self
                    .vetting
                    .take()
                    .is_none_or(|vetting| vetting.build_first);
                match vetted(rom, self.room.is_some()) {
                    Ok(rom) if !build_first => {
                        let boot = Boot {
                            source_sha256: rom.sha256,
                            rom: rom.path,
                            patch: None,
                            mod_profile: None,
                            started_by: StartedBy::Player,
                            build_first: false,
                        };
                        self.finish(event_loop, Outcome::Boot(boot));
                    }
                    Ok(rom) => self.start(event_loop, rom),
                    Err(status) => {
                        self.status = Some(status.to_owned());
                        self.request_redraw();
                    }
                }
            }
            Wake::Vetted(Err(error)) => {
                eprintln!("[fn64-shell] ROM rejected: {error}");
                self.vetting = None;
                self.error = Some(error);
                self.request_redraw();
            }
            Wake::NativePhase => self.follow_launch(event_loop),
            Wake::Room => {
                self.follow_room();
                self.request_redraw();
            }
            Wake::Identified { game, target } => {
                self.vetting = None;
                match game {
                    Ok(game) => self.host(game, target),
                    Err(error) => self.error = Some(error),
                }
                self.request_redraw();
            }
            Wake::Searched {
                rom_sha256,
                status,
                cold_aot,
            } => {
                if let Some(room) = &self.room {
                    room.client
                        .set_rom_status_with_cold_aot(rom_sha256, status, cold_aot);
                }
            }
            Wake::DeepLink(url) => {
                self.handle_room_deep_link(url);
                self.request_redraw();
            }
            Wake::HomebrewCatalogLoaded { seq, result } => {
                if seq == self.homebrew_catalog_seq {
                    self.homebrew_catalog_cancel = None;
                    self.homebrew_catalog = match result {
                        Ok(entries) => HomebrewCatalogStatus::Ready(entries),
                        Err(error) => HomebrewCatalogStatus::Error(error),
                    };
                    if self.homebrew_open {
                        self.start_homebrew_cover_fetches();
                    }
                    self.request_redraw();
                }
            }
            Wake::HomebrewCoverLoaded {
                seq,
                rom_sha256,
                title,
                genre,
                cover_sha256,
                image,
            } => {
                if seq == self.homebrew_cover_seq {
                    self.homebrew_covers.insert(cover_sha256.clone(), image.clone());
                    let matching_shelf: Vec<(String, bool)> = self
                        .shelf
                        .iter()
                        .filter(|rom| rom.canonical_sha256.as_deref() == Some(rom_sha256.as_str()))
                        .map(|rom| (rom.preference_key(), rom.custom_cover_path.is_some()))
                        .collect();
                    if !matching_shelf.is_empty() {
                        let _ = crate::rom_shelf::record_homebrew_cover_sha(
                            &self.paths,
                            &rom_sha256,
                            &title,
                            &genre,
                            &cover_sha256,
                        );
                        for (pref_key, has_custom) in matching_shelf {
                            if !has_custom {
                                self.covers.insert(pref_key, image.clone());
                            }
                        }
                    }
                    self.request_redraw();
                }
            }
            Wake::HomebrewDownloadProgress {
                seq,
                id,
                received,
                total,
                verifying,
            } => {
                if let Some(active) = self
                    .homebrew_download
                    .as_mut()
                    .filter(|dl| dl.seq == seq && dl.id == id)
                {
                    active.received_bytes = received;
                    active.total_bytes = total;
                    active.verifying = verifying;
                    self.request_redraw();
                }
            }
            Wake::HomebrewInstalled {
                seq,
                id,
                cover_sha256,
                result,
            } => {
                if seq == self.homebrew_download_seq {
                    self.homebrew_download = None;
                    match result {
                        Ok(installed) => {
                            if let Err(err) = crate::rom_shelf::record_indexed_homebrew_with_cover(
                                &self.paths,
                                &installed.path,
                                &installed.rom_sha256,
                                &installed.title,
                                &installed.genre,
                                cover_sha256.as_deref(),
                            ) {
                                crate::runtime_log::warn(
                                    "homebrew",
                                    format!("install_index_failed id={id} error={err}"),
                                );
                                eprintln!(
                                    "[fn64-shell] cannot pre-index installed free game {}: {err}",
                                    installed.path.display()
                                );
                            }
                            self.homebrew_errors.remove(&id);
                            self.pending_select_sha = Some(installed.rom_sha256.clone());
                            self.refresh_shelf();
                            self.native.prewarm(installed.path.clone());
                            self.homebrew_notice = Some(if self.native.may_build_automatically() {
                                format!(
                                    "Installed {}. Preparing native build in the background.",
                                    installed.title
                                )
                            } else {
                                format!("Installed {}. Ready to play.", installed.title)
                            });
                            self.status =
                                Some(format!("Installed {} to your library.", installed.title));
                        }
                        Err(error) => {
                            self.homebrew_errors.insert(id, error);
                        }
                    }
                    self.request_redraw();
                }
            }
            Wake::NativeSetupProbed { seq, plan } => {
                if seq == self.native_setup_probe_seq {
                    self.native_setup_plan = Some(plan);
                    self.request_redraw();
                }
            }
            Wake::NativeSpeedProgress { seq, progress } => {
                if let Some(active) = self.native_install.as_mut().filter(|a| a.seq == seq) {
                    active.progress = progress;
                    self.request_redraw();
                }
            }
            Wake::NativeSpeedFinished { seq, result } => {
                if seq == self.native_install_seq {
                    self.native_install = None;
                    match result {
                        Ok(outcome) => {
                            self.native_install_error = None;
                            self.native_install_failed_clt = false;
                            match self.native.reprobe_engine() {
                                Ok(()) => {
                                    // Defer stale revision pruning strictly until AFTER
                                    // hot activation succeeds (B5).
                                    if let Some(active_rev) = outcome.installed_revision.as_deref()
                                    {
                                        let data_dir = self
                                            .paths
                                            .aot_engine_dir()
                                            .parent()
                                            .map(Path::to_path_buf)
                                            .unwrap_or_else(|| self.paths.aot_engine_dir());
                                        let _ = crate::aot_manager::installer::prune_stale_engine_revisions(
                                            &data_dir,
                                            active_rev,
                                        );
                                    }
                                    self.status = Some(
                                        "Native Speed enabled! Ready to compile games on this machine."
                                            .to_owned(),
                                    );
                                }
                                Err(err) => {
                                    self.native_install_error = Some(format!(
                                        "Installed Native Speed files, but engine activation failed: {err}"
                                    ));
                                }
                            }
                            self.probe_native_setup_async();
                            self.refresh_shelf();
                        }
                        Err(err) => {
                            self.native_install_error = Some(err);
                            // Re-probe fresh state so Retry immediately reflects any
                            // layer (e.g. Layer 2) that already succeeded.
                            self.probe_native_setup_async();
                        }
                    }
                    self.request_redraw();
                }
            }
            Wake::AppleCltLaunched(result) => {
                match result {
                    Ok(msg) => {
                        self.native_install_error = None;
                        self.native_install_failed_clt = false;
                        self.status = Some(msg);
                    }
                    Err(err) => {
                        self.native_install_error = Some(err);
                        self.native_install_failed_clt = true;
                    }
                }
                self.probe_native_setup_async();
                self.request_redraw();
            }
            Wake::OpenRooms { seq, result } => {
                if seq == self.lobby_seq {
                    match result {
                        Ok((rooms, rtt_ms)) => {
                            self.open_rooms = rooms;
                            self.relay_rtt_ms = Some(rtt_ms);
                            self.open_rooms_status = None;
                        }
                        Err(error) => {
                            let relay_host = crate::runtime_log::sanitize_relay_host(&self.relay_url);
                            crate::runtime_log::warn(
                                "multiplayer",
                                format!("relay_lobby_failed relay_host={relay_host} error={error}"),
                            );
                            self.open_rooms_status = Some(error);
                        }
                    }
                    self.request_redraw();
                }
            }
            Wake::RoomRomLocated {
                code,
                expected_sha256,
                path,
                result,
            } => {
                match result {
                    Ok(actual_sha) => {
                        let _ = crate::rom_shelf::remember(&self.paths, &path);
                        self.refresh_shelf();
                        self.native.prewarm(path);
                        if expected_sha256.is_empty()
                            || actual_sha.eq_ignore_ascii_case(&expected_sha256)
                        {
                            self.error = None;
                            self.status = Some("ROM matched. Joining room...".to_owned());
                            self.run_invite_preflight(code);
                        } else {
                            self.error = Some(
                                "That ROM is a different version than the room host's copy."
                                    .to_owned(),
                            );
                        }
                    }
                    Err(error) => {
                        self.error = Some(format!("Cannot inspect selected ROM: {error}"));
                    }
                }
                self.request_redraw();
            }
            Wake::Photo(generation, result) => {
                if self.photo_generation == generation {
                    match result {
                        Ok((bytes, image)) => {
                            self.pending_photo = Some(bytes);
                            self.photos.insert(
                                String::new(),
                                self.couch.context().load_texture(
                                    "photo-preview",
                                    image,
                                    Default::default(),
                                ),
                            );
                            self.couch.preview_photo();
                        }
                        Err(e) => self.error = Some(format!("Cannot open photo: {e}")),
                    }
                    self.request_redraw();
                }
            }
            Wake::Art(generation, sha, image) => {
                if generation == self.art_generation {
                    self.covers.insert(sha, image);
                    let index = crate::rom_shelf::load_index(&self.paths);
                    crate::rom_shelf::apply_library_metadata(&self.paths, &mut self.shelf, &index);
                    self.request_redraw();
                }
            }
            Wake::LibraryIndexed => {
                self.apply_indexed_library();
                self.request_redraw();
            }
            Wake::CoverUpdated {
                pref_key,
                title,
                result,
            } => {
                match result {
                    Ok(image) => {
                        self.covers.insert(pref_key, image);
                        self.status = Some(format!("Updated local cover for {title}."));
                        self.refresh_shelf();
                    }
                    Err(error) => self.error = Some(error),
                }
                self.request_redraw();
            }
            Wake::RomRelinked { title, result } => {
                match result {
                    Ok(_) => {
                        self.status = Some(format!("Relinked {title}."));
                        self.refresh_shelf();
                    }
                    Err(error) => self.error = Some(error),
                }
                self.request_redraw();
            }
            Wake::PreflightDone {
                seq,
                raw_code,
                report,
            } => {
                if accept_preflight_completion(
                    seq,
                    self.preflight_seq,
                    self.invite_preflight.is_some(),
                ) {
                    crate::room_ui::log_preflight_failures(&report);
                    self.invite_preflight = Some(PreflightUiState::Ready { raw_code, report });
                    self.request_redraw();
                }
            }
            Wake::ModProfileVetted(result) => {
                self.vetting = None;
                match result {
                    Ok(pending) => {
                        self.error = None;
                        self.status = None;
                        self.mod_profile_preview = Some(*pending);
                    }
                    Err(error) => {
                        self.error = Some(error);
                    }
                }
                self.request_redraw();
            }
            Wake::Picked { purpose, result } => {
                self.picking = false;
                match (purpose, result) {
                    (PickerPurpose::ChoosePhoto(generation), Ok(Some(path))) => {
                        let paths = self.paths.clone();
                        self.spawn("fn64-player-photo", move || {
                            Wake::Photo(generation, UserProfileStore::prepare_photo(&paths, &path))
                        });
                    }
                    (PickerPurpose::LocateRomForRoom { code, rom_sha256 }, Ok(Some(path))) => {
                        self.status = Some("Checking selected ROM against room...".to_owned());
                        let check_path = path.clone();
                        self.spawn("fn64-room-rom-locate", move || Wake::RoomRomLocated {
                            code,
                            expected_sha256: rom_sha256,
                            path,
                            result: fn64_rom_intake::fingerprint_rom_file(&check_path, || false)
                                .map_err(|err| err.to_string())
                                .and_then(|opt| {
                                    opt.map(|fp| fp.sha256)
                                        .ok_or_else(|| "cancelled".to_owned())
                                }),
                        });
                    }
                    (PickerPurpose::OpenRom, Ok(Some(path))) => self.take_drops(vec![path]),
                    (PickerPurpose::AddFolder, Ok(Some(folder))) => self.take_drops(vec![folder]),
                    (PickerPurpose::ChooseCover { id }, Ok(Some(png_path))) => {
                        if let Some(rom) = self.shelf_entry(&id).cloned() {
                            let paths = self.paths.clone();
                            let pref_key = rom.preference_key();
                            let title = rom.title.clone();
                            self.status = Some(format!("Decoding local cover for {title}…"));
                            self.spawn("fn64-cover-decode", move || Wake::CoverUpdated {
                                pref_key,
                                title,
                                result: crate::rom_shelf::set_custom_cover(&paths, &rom, &png_path),
                            });
                        }
                    }
                    (PickerPurpose::RepairMissing { id }, Ok(Some(replacement))) => {
                        if let Some(rom) = self.shelf_entry(&id).cloned() {
                            let paths = self.paths.clone();
                            let title = rom.title.clone();
                            self.status = Some(format!("Verifying moved ROM for {title}…"));
                            self.spawn("fn64-rom-relink", move || Wake::RomRelinked {
                                title,
                                result: crate::rom_shelf::relink_missing_rom(
                                    &paths,
                                    &rom.path,
                                    &replacement,
                                ),
                            });
                        }
                    }
                    (PickerPurpose::ChooseModProfile { rom }, Ok(Some(profile_path))) => {
                        self.error = None;
                        self.status = None;
                        self.vetting = Some(Vetting {
                            message: format!(
                                "Validating mod profile {}…",
                                profile_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("profile.toml")
                            ),
                            build_first: false,
                        });
                        let outer_paths = self.paths.clone();
                        let render_backend = self.render_backend;
                        self.spawn("fn64-mod-profile-vet", move || {
                            let res = crate::mod_profile::resolve_mod_profile(
                                &rom,
                                &profile_path,
                                &outer_paths,
                                render_backend,
                                None,
                            )
                            .map(|resolved| Box::new(PendingModProfile::from_resolved(resolved)))
                            .map_err(|err| format!("Mod profile rejected: {err}"));
                            Wake::ModProfileVetted(res)
                        });
                    }
                    (_, Ok(None)) => {}
                    (_, Err(error)) => self.error = Some(error),
                }
                self.request_redraw();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match &event {
            WindowEvent::KeyboardInput { event: key, .. } => {
                let pressed = key.state == ElementState::Pressed;
                if pressed {
                    self.input_device.on_keyboard_or_pointer();
                }
                if let PhysicalKey::Code(code) = key.physical_key {
                    if pressed && self.ftue_visible {
                        self.preview_keys.insert(code);
                    } else {
                        self.preview_keys.remove(&code);
                    }
                }
            }
            WindowEvent::Focused(false) => {
                self.preview_keys.clear();
                self.any_modifier_held = false;
                if let Some(active) = self.staging_ptt.clear() {
                    self.send_staging_ptt(active);
                }
            }
            WindowEvent::ModifiersChanged(m) if !m.state().shift_key() => {
                self.preview_keys.remove(&KeyCode::ShiftLeft);
                self.preview_keys.remove(&KeyCode::ShiftRight);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            }
            | WindowEvent::MouseWheel { .. } => {
                self.input_device.on_keyboard_or_pointer();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let _ = self.input_device.on_cursor_moved(position.x, position.y);
            }
            _ => {}
        }
        match event {
            WindowEvent::CloseRequested => self.finish(event_loop, Outcome::Quit),
            WindowEvent::Resized(size) => {
                if let Some(presenter) = &mut self.presenter {
                    presenter.resize_surface(size.width.max(1), size.height.max(1));
                }
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => self.paint(event_loop),
            WindowEvent::ModifiersChanged(modifiers) => {
                let state = modifiers.state();
                self.shortcut_held = if cfg!(target_os = "macos") {
                    state.super_key()
                } else {
                    state.control_key()
                };
                self.any_modifier_held =
                    state.shift_key() || state.control_key() || state.alt_key() || state.super_key();
                if let Some(window) = &self.window {
                    if self.ftue_visible {
                        window.request_redraw();
                    }
                    let scale = window.scale_factor() as f32;
                    let event = WindowEvent::ModifiersChanged(modifiers);
                    self.couch.on_window_event(&event, scale);
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(KeyCode::KeyV),
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } if self.shortcut_held
                && (self.couch.wants_keyboard_input()
                    || (self.couch.home_tab() == HomeTab::Multiplayer && self.room.is_none())) =>
            {
                match crate::clipboard::paste() {
                    Ok(text) => self.couch.push_event(egui::Event::Paste(text)),
                    Err(error) => eprintln!("[fn64-shell] cannot paste: {error}"),
                }
                self.request_redraw();
            }
            other => {
                if let WindowEvent::KeyboardInput { event: ref key, .. } = other {
                    if let PhysicalKey::Code(code) = key.physical_key {
                        if key.state == ElementState::Pressed && self.couch.controls_open() {
                            if let Some(cap) = self.couch.controls_capture() {
                                if code == KeyCode::Escape {
                                    self.couch.set_controls_capture(None);
                                } else if matches!(code, KeyCode::Delete | KeyCode::Backspace) {
                                    match cap {
                                        fn64_ui::Capture::Key(fn64_ui::BindTarget::Button(btn)) => {
                                            self.pad_preview_config.unbind_key(
                                                crate::input_map::BindTarget::Button(
                                                    crate::input_map::N64Button::from_ui(btn),
                                                ),
                                            );
                                        }
                                        fn64_ui::Capture::Key(fn64_ui::BindTarget::Stick(dir)) => {
                                            let sdir = match dir {
                                                fn64_ui::StickDir::Up => {
                                                    crate::input_map::StickDir::Up
                                                }
                                                fn64_ui::StickDir::Down => {
                                                    crate::input_map::StickDir::Down
                                                }
                                                fn64_ui::StickDir::Left => {
                                                    crate::input_map::StickDir::Left
                                                }
                                                fn64_ui::StickDir::Right => {
                                                    crate::input_map::StickDir::Right
                                                }
                                            };
                                            self.pad_preview_config.unbind_key(
                                                crate::input_map::BindTarget::Stick(sdir),
                                            );
                                        }
                                        fn64_ui::Capture::Pad(btn) => {
                                            self.pad_preview_config.unbind_pad_for_port(
                                                self.selected_control_port,
                                                crate::input_map::N64Button::from_ui(btn),
                                            );
                                        }
                                    }
                                    self.pad_preview_config.save();
                                    self.couch.set_controls_capture(None);
                                } else if let fn64_ui::Capture::Key(target) = cap {
                                    let mapped = match target {
                                        fn64_ui::BindTarget::Button(btn) => {
                                            crate::input_map::BindTarget::Button(
                                                crate::input_map::N64Button::from_ui(btn),
                                            )
                                        }
                                        fn64_ui::BindTarget::Stick(dir) => {
                                            let sdir = match dir {
                                                fn64_ui::StickDir::Up => {
                                                    crate::input_map::StickDir::Up
                                                }
                                                fn64_ui::StickDir::Down => {
                                                    crate::input_map::StickDir::Down
                                                }
                                                fn64_ui::StickDir::Left => {
                                                    crate::input_map::StickDir::Left
                                                }
                                                fn64_ui::StickDir::Right => {
                                                    crate::input_map::StickDir::Right
                                                }
                                            };
                                            crate::input_map::BindTarget::Stick(sdir)
                                        }
                                    };
                                    self.controls_draft_snapshot
                                        .get_or_insert_with(|| self.pad_preview_config.clone());
                                    self.pad_preview_config.bind_key(mapped, code);
                                    self.pad_preview_config.save();
                                    self.couch.set_controls_capture(None);
                                }
                                self.request_redraw();
                                return;
                            }
                        }
                        let window_focused = self
                            .window
                            .as_ref()
                            .is_some_and(|window| window.has_focus());
                        let in_staging = self.is_in_room_staging(window_focused);
                        let (consumed, ptt_change) = self.staging_ptt.on_key_event(
                            &self.pad_preview_config,
                            code,
                            key.state == ElementState::Pressed,
                            in_staging,
                            self.couch.wants_keyboard_input(),
                            self.any_modifier_held,
                        );
                        if let Some(active) = ptt_change {
                            self.send_staging_ptt(active);
                        }
                        if consumed {
                            self.request_redraw();
                            return;
                        }
                    }
                }
                if other == WindowEvent::Focused(true) {
                    // Check for updated builds without cancelling an unchanged
                    // in-progress library folder index pass.
                    self.refresh_shelf_on_focus();
                }
                let Some(window) = &self.window else { return };
                let consumed = self
                    .couch
                    .on_window_event(&other, window.scale_factor() as f32);
                let escape = matches!(
                    other,
                    WindowEvent::KeyboardInput {
                        event: KeyEvent {
                            physical_key: PhysicalKey::Code(KeyCode::Escape),
                            state: ElementState::Pressed,
                            ..
                        },
                        ..
                    }
                );
                // Escape closes an open modal or Controls screen first;
                // otherwise one stray key must not end an active online room.
                if escape && !consumed && self.couch.controls_open() {
                    let _ = self.couch.handle_gamepad_nav(fn64_ui::GamepadNavEvent::Back);
                    self.request_redraw();
                    return;
                }
                if escape && !consumed && self.homebrew_open {
                    self.close_free_games();
                    self.request_redraw();
                    return;
                }
                if escape && !consumed && self.join_modal_open {
                    self.close_join_modal();
                    self.request_redraw();
                    return;
                }
                if escape && !consumed && self.room.is_none() {
                    self.finish(event_loop, Outcome::Quit);
                    return;
                }
                window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.gamepads.poll();
        let p1_family = crate::gamepad::database::detect_p1_family(&self.gamepads);
        let prev_glyph = self.input_device.active_glyph_set();
        self.input_device.sync_p1_family(p1_family);
        let pad_press = self.gamepads.take_pressed();
        let (raw_sx, raw_sy) = self.gamepads.raw_stick();
        let stick_active = raw_sx.abs() > 0.20 || raw_sy.abs() > 0.20;
        if pad_press.is_some() || stick_active {
            self.input_device.on_gamepad_activity(p1_family);
        }
        if matches!(
            self.gamepads.sticks.status(),
            fn64_ui::StickCalibration::Measuring { ready: true }
        ) {
            self.gamepads
                .sticks
                .command(&fn64_ui::UiCommand::SaveStick, &mut self.pad_preview_config);
        }
        let window_focused = self
            .window
            .as_ref()
            .is_some_and(|window| window.has_focus());
        // Auto-refresh public rooms when switching onto the Online tab.
        let current_tab = self.couch.home_tab();
        if current_tab != self.last_home_tab {
            self.last_home_tab = current_tab;
            if current_tab == HomeTab::Multiplayer && self.room.is_none() {
                self.refresh_open_rooms();
            }
        }
        // Pure-gamepad Couch TV + keyboard staging bindings: L3 / effective PTT key and Y Copy Link.
        let in_staging = self.is_in_room_staging(window_focused);
        let l3_now = in_staging && self.gamepads.is_pressed(gilrs::Button::LeftThumb);
        if let Some(active) = self.staging_ptt.sync_gamepad(in_staging, l3_now) {
            self.send_staging_ptt(active);
        }
        let y_now = in_staging && self.gamepads.is_pressed(gilrs::Button::North);
        if y_now && !self.room_y_copy_held {
            self.copy_invite();
        }
        self.room_y_copy_held = y_now;

        if !self.couch.controls_open() {
            self.controls_draft_snapshot = None;
        }
        let mut consumed = self.couch.sync_gamepad_ptt(
            window_focused && self.gamepads.is_pressed(gilrs::Button::South),
        );
        if self.couch.controls_wants_raw_input() {
            if let Some(button) = pad_press {
                let back = self.gamepads.last_press_is_back();
                if press_controls_pick(&mut self.couch, button, back) {
                    consumed = true;
                } else if crate::gamepad::physical_button_from_gilrs(button).is_some() {
                    if let Some(fn64_ui::Capture::Pad(target)) = self.couch.controls_capture() {
                        self.controls_draft_snapshot
                            .get_or_insert_with(|| self.pad_preview_config.clone());
                        self.pad_preview_config.remap_pad_swap_for_port(
                            self.selected_control_port,
                            crate::input_map::N64Button::from_ui(target),
                            button,
                        );
                        self.pad_preview_config.save();
                        self.couch.set_controls_capture(None);
                        consumed = true;
                    }
                }
            }
            // Drain/suppress UI nav events while awaiting raw physical input so
            // pressing A/B/D-pad never drives Home menus behind capture.
            let _ = self.gamepads.poll_ui_nav(Instant::now(), false);
        } else {
            for event in self.gamepads.poll_ui_nav(Instant::now(), true) {
                self.input_device.on_gamepad_activity(p1_family);
                consumed |= self.couch.handle_gamepad_nav(event);
            }
        }
        let now = Instant::now();
        let glyph_changed = self.input_device.active_glyph_set() != prev_glyph;
        let ftue_live = self.ftue_visible && self.input_device.active_glyph_set().is_gamepad();
        let ticked = (self.waiting.as_mut()).is_some_and(|game| game.take_tick(now));
        let repaint_due = take_due_repaint(&mut self.next_repaint_at, now);
        if consumed || ticked || glyph_changed || ftue_live || repaint_due {
            self.request_redraw();
        }
        let next_wake = self
            .next_repaint_at
            .map_or(now + GAMEPAD_POLL, |deadline| deadline.min(now + GAMEPAD_POLL));
        event_loop.set_control_flow(ControlFlow::WaitUntil(next_wake));
    }
}

/// Feed a pad press to "Change a button" while it waits for one. `back` marks
/// the pad's own Back button, which obeys the `Cancel` legend. Returns `false`
/// when the screen was not waiting.
fn press_controls_pick(couch: &mut CouchUi, button: gilrs::Button, back: bool) -> bool {
    if back && couch.cancel_controls_physical_pick() {
        return true;
    }
    crate::gamepad::physical_button_from_gilrs(button)
        .is_some_and(|physical| couch.select_controls_physical_button(physical))
}

/// Update `next_repaint_at` from a rendered [`fn64_ui::couch::CouchFrame`].
/// Returns `true` when the caller should request an immediate redraw.
fn schedule_frame_repaint(
    next_repaint_at: &mut Option<Instant>,
    now: Instant,
    immediate: bool,
    repaint_after: Option<Duration>,
) -> bool {
    if immediate {
        *next_repaint_at = None;
        return true;
    }
    *next_repaint_at = repaint_after.map(|delay| now + delay);
    false
}

/// Consume a due scheduled repaint deadline so `about_to_wait` triggers a redraw.
fn take_due_repaint(next_repaint_at: &mut Option<Instant>, now: Instant) -> bool {
    if next_repaint_at.is_some_and(|deadline| now >= deadline) {
        *next_repaint_at = None;
        true
    } else {
        false
    }
}

fn keyboard_preview(held: &HashSet<KeyCode>, config: &InputConfig) -> (u16, i8, i8) {
    use crate::input_map::{N64Button, STICK_FULL};
    use KeyCode::*;
    let mut pad = crate::input_map::PadState::default();
    for &key in held {
        pad.apply(config, key, true);
    }
    let (mut buttons, x, y) = pad.resolve();
    let down = |k| {
        held.contains(&k) && config.button_for_key(k).is_none() && config.stick_axis(k).is_none()
    };
    if down(Space) {
        buttons |= N64Button::A.bit();
    }
    if down(ShiftRight) {
        buttons |= N64Button::Z.bit();
    }
    let axis = |v: i8, positive, negative| {
        v.saturating_add((i8::from(down(positive)) - i8::from(down(negative))) * STICK_FULL)
            .clamp(-STICK_FULL, STICK_FULL)
    };
    (
        buttons,
        axis(x, ArrowRight, ArrowLeft),
        axis(y, ArrowUp, ArrowDown),
    )
}

/// Convert live `detect_p1_family(...)` into `(connected, ui_family)` for Home,
/// FTUE, and Join Modal snapshots.
fn resolve_home_pad_family(
    detected: Option<crate::gamepad::database::ControllerFamily>,
    has_active_controller_name: bool,
) -> (bool, ControllerFamily) {
    match detected {
        Some(family) => (true, family.to_ui()),
        None if has_active_controller_name => (true, ControllerFamily::Generic),
        None => (false, ControllerFamily::Unknown),
    }
}

/// Whether an off-thread `PreflightDone` result belongs to the active
/// preflight request (discards completions after Dismiss or a newer request).
fn accept_preflight_completion(response_seq: u64, active_seq: u64, panel_open: bool) -> bool {
    panel_open && response_seq == active_seq
}

/// Paths, so a game keeps its identity and selection when the shelf reorders.
fn shelf_ids(shelf: &[ShelfRom]) -> Vec<String> {
    shelf
        .iter()
        .map(|rom| rom.path.to_string_lossy().into_owned())
        .collect()
}

struct OwnedBuildRow {
    id: String,
    title: String,
    phase: Phase,
    work_label: &'static str,
    pace_label: Option<&'static str>,
    trial: TrialSummary,
    failure_reason: Option<String>,
    time_to_input_label: String,
    native_readiness_label: String,
    cache_bytes: u64,
    can_retry: bool,
    can_stop: bool,
}

impl OwnedBuildRow {
    fn as_ui(&self) -> BuildQueueRow<'_> {
        let trial = match &self.trial {
            TrialSummary::NotTested => BuildTrialUi::NotTested,
            TrialSummary::Passed { fields, flat } => BuildTrialUi::Passed {
                fields: *fields,
                flat: *flat,
            },
            TrialSummary::Undecided {
                attempts,
                max_attempts,
            } => BuildTrialUi::Undecided {
                attempts: *attempts,
                max_attempts: *max_attempts,
            },
            TrialSummary::Refused { reason, attempts } => BuildTrialUi::Refused {
                reason: reason.as_str(),
                attempts: *attempts,
            },
        };
        BuildQueueRow {
            id: &self.id,
            title: &self.title,
            status: self.phase.to_ui(),
            work_label: self.work_label,
            pace_label: self.pace_label,
            trial,
            failure_reason: self.failure_reason.as_deref(),
            time_to_input_label: &self.time_to_input_label,
            native_readiness_label: &self.native_readiness_label,
            cache_bytes: self.cache_bytes,
            can_retry: self.can_retry,
            can_stop: self.can_stop,
        }
    }
}

fn build_center_rows(report: &BuildCenterReport, shelf: &[ShelfRom]) -> Vec<OwnedBuildRow> {
    let play_now = report.play_while_building == Some(true);
    let auto_on = report.automatic == Some(true);
    report
        .games
        .iter()
        .map(|game| {
            let queue_entry = report.queue.iter().find(|entry| entry.path == game.path);
            let work_label = match queue_entry.map(|q| q.work) {
                Some(Work::Trial) => "Trial",
                Some(Work::Build) => "Build",
                None => match game.phase {
                    Phase::Untried | Phase::TrialQueued | Phase::Trying => "Trial",
                    _ => "Build",
                },
            };
            let pace_label = queue_entry.map(|q| match (q.running, q.pace) {
                (true, Some(Pace::Full)) => "Full pace",
                (true, Some(Pace::Background)) => "Background",
                (true, None) => "Running",
                (false, _) => "Queued",
            });
            let time_to_input_label = match &game.phase {
                Phase::Ready if !game.crashed_early => "Immediate (Cached Native)".to_owned(),
                Phase::Ready => "Immediate (Compatibility Fallback after early crash)".to_owned(),
                Phase::Declined => "Immediate (Compatibility Fallback)".to_owned(),
                Phase::Failed(_) => "Immediate (Compatibility Fallback)".to_owned(),
                Phase::Queued
                | Phase::Discovering
                | Phase::Compiling
                | Phase::Linking
                | Phase::Untried
                | Phase::TrialQueued
                | Phase::Trying
                | Phase::InstantReady => {
                    if !report.engine.available || !auto_on || play_now {
                        "Immediate (Compatibility Fallback)".to_owned()
                    } else if let Some(elapsed) = game.active_elapsed {
                        let secs = elapsed.as_secs();
                        format!("Waiting ({}:{:02})", secs / 60, secs % 60)
                    } else {
                        "Waits for native build".to_owned()
                    }
                }
            };
            let native_readiness_label = match &game.phase {
                Phase::Ready | Phase::Declined => match game.build_secs {
                    Some(secs) => format!("Ready ({secs:.1}s build)"),
                    None => "Ready (cached)".to_owned(),
                },
                Phase::Queued => "Queued".to_owned(),
                Phase::Discovering | Phase::Compiling | Phase::Linking => match game.active_elapsed {
                    Some(elapsed) => {
                        let secs = elapsed.as_secs();
                        format!("Building {}:{:02}", secs / 60, secs % 60)
                    }
                    None => "Building...".to_owned(),
                },
                Phase::Untried | Phase::TrialQueued => "Awaiting trial (after play)".to_owned(),
                Phase::Trying => match game.active_elapsed {
                    Some(elapsed) => {
                        let secs = elapsed.as_secs();
                        format!("Testing {}:{:02}", secs / 60, secs % 60)
                    }
                    None => "Testing…".to_owned(),
                },
                Phase::InstantReady => "Not built yet".to_owned(),
                Phase::Failed(_) => "Failed".to_owned(),
            };
            let ui_status = game.phase.to_ui();
            OwnedBuildRow {
                id: game.path.to_string_lossy().into_owned(),
                title: shelf
                    .iter()
                    .find(|rom| {
                        rom.path == game.path
                            || rom.duplicate_paths.iter().any(|dup| dup == &game.path)
                    })
                    .map(|rom| rom.title.clone())
                    .unwrap_or_else(|| title_from_path(&game.path)),
                phase: game.phase.clone(),
                work_label,
                pace_label,
                trial: game.trial.clone(),
                failure_reason: game.failure_reason.clone(),
                time_to_input_label,
                native_readiness_label,
                cache_bytes: game.cache_bytes,
                can_retry: report.engine.available && ui_status.can_compile(),
                can_stop: ui_status.in_progress(),
            }
        })
        .collect()
}

struct OwnedQueueActive {
    id: String,
    title: String,
    stage: fn64_ui::couch::BuildQueueStage,
    progress_percent: u8,
    elapsed: Duration,
    foreground: bool,
    compiler_jobs: usize,
}

impl OwnedQueueActive {
    fn as_ui(&self) -> BuildQueueActiveItem<'_> {
        BuildQueueActiveItem {
            id: &self.id,
            title: &self.title,
            stage: self.stage,
            progress_percent: self.progress_percent,
            elapsed: self.elapsed,
            foreground: self.foreground,
            compiler_jobs: self.compiler_jobs,
        }
    }
}

struct OwnedQueueWaiting {
    id: String,
    title: String,
    position: usize,
    work_label: &'static str,
    can_reorder: bool,
}

impl OwnedQueueWaiting {
    fn as_ui(&self) -> BuildQueueWaitingItem<'_> {
        BuildQueueWaitingItem {
            id: &self.id,
            title: &self.title,
            position: self.position,
            work_label: self.work_label,
            can_reorder: self.can_reorder,
        }
    }
}

fn shelf_title_for_path(shelf: &[ShelfRom], path: &Path) -> String {
    shelf
        .iter()
        .find(|rom| rom.path == path || rom.duplicate_paths.iter().any(|dup| dup == path))
        .map(|rom| rom.title.clone())
        .unwrap_or_else(|| title_from_path(path))
}

fn build_queue_items(
    snapshot: &BuildQueueSnapshot,
    shelf: &[ShelfRom],
) -> (Vec<OwnedQueueActive>, Vec<OwnedQueueWaiting>) {
    let active = snapshot
        .active
        .iter()
        .map(|item| OwnedQueueActive {
            id: item.path.to_string_lossy().into_owned(),
            title: shelf_title_for_path(shelf, &item.path),
            stage: item.stage,
            progress_percent: item.progress_percent,
            elapsed: item.elapsed,
            foreground: matches!(item.reason, Reason::Launch { .. }),
            compiler_jobs: item.compiler_jobs,
        })
        .collect();
    let waiting = snapshot
        .waiting
        .iter()
        .map(|item| OwnedQueueWaiting {
            id: item.path.to_string_lossy().into_owned(),
            title: shelf_title_for_path(shelf, &item.path),
            position: item.position,
            work_label: match item.work {
                Work::Build => "Build",
                Work::Trial => "Verify",
            },
            can_reorder: item.can_reorder,
        })
        .collect();
    (active, waiting)
}

fn native_builds(
    paths: &ProfilePaths,
    knobs: &Knobs,
    proxy: &EventLoopProxy<Wake>,
) -> AotManager {
    let proxy = std::sync::Mutex::new(proxy.clone());
    let config_file = knobs.config_file();
    let beside_game = knobs.native.beside_game;
    AotManager::new(paths, config_file, beside_game, Play::Nothing, move || {
        // A closed loop has nobody left to tell.
        let _ = proxy
            .lock()
            .expect("event-loop proxy poisoned")
            .send_event(Wake::NativePhase);
    })
}

fn start_art(
    paths: &ProfilePaths,
    settings: BoxArtSettings,
    proxy: &EventLoopProxy<Wake>,
) -> Result<std::sync::mpsc::Sender<CoverScan>, crate::box_art::BoxArtError> {
    let proxy = proxy.clone();
    crate::box_art::library_worker(paths, settings, move |generation, sha, image| {
        let _ = proxy.send_event(Wake::Art(generation, sha, image));
    })
}

/// The player's profile, set up before a game can be picked from it.
pub(crate) fn open_profile(knobs: &Knobs) -> ProfilePaths {
    let paths = knobs.profile_paths();
    if let Err(error) = paths.create_saves_dir() {
        eprintln!("[fn64-shell] cannot make the saves folder: {error}");
    }
    paths
}

/// Go on with the builds the player asked for before fn64 last ended. The list
/// stays until this process ends in order, so it may be read many times.
pub(crate) fn resume_unfinished_builds(native: &AotManager, paths: &ProfilePaths) {
    let mut unfinished = crate::rom_shelf::load_unfinished_builds(paths);
    unfinished.retain(|rom| rom.is_file());
    native.resume(unfinished);
}

/// Whether invite preflight may open a TCP reachability probe to `target_relay_url`.
///
/// Only probes the already-configured relay so opening an untrusted `fn64://room/...`
/// link with a custom `relay=` host never initiates unsolicited network traffic
/// before the user explicitly confirms joining.
fn should_probe_preflight_relay(configured_relay_url: &str, target_relay_url: &str) -> bool {
    configured_relay_url.trim().trim_end_matches('/')
        == target_relay_url.trim().trim_end_matches('/')
}

fn preflight_relay_status(
    configured_relay_url: &str,
    target_relay_url: &str,
    timeout: Duration,
) -> crate::room_ui::RelayLatencyPreflight {
    if should_probe_preflight_relay(configured_relay_url, target_relay_url) {
        return crate::room_games::probe_relay_endpoint(target_relay_url, timeout);
    }
    match crate::room_games::parse_relay_host_port(target_relay_url) {
        Ok((host, port)) => crate::room_ui::RelayLatencyPreflight::UnconfirmedCustomRelay {
            endpoint: format!("{host}:{port}"),
        },
        Err(error) => crate::room_ui::RelayLatencyPreflight::InvalidUrl {
            raw: target_relay_url.to_owned(),
            error,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CustomRelayJoinError {
    InvalidInvite(String),
    UnconfirmedCustomRelay { host: String },
}

/// Return the custom relay host awaiting confirmation, or `None` when the
/// target uses the default relay or has already been explicitly confirmed.
fn custom_relay_gate(
    handoff: &ParsedInviteHandoff,
    confirmed_hosts: &HashSet<String>,
) -> Option<String> {
    if !handoff.is_custom_relay || !handoff.requires_custom_relay_confirmation {
        return None;
    }
    let host = handoff
        .relay_host
        .as_deref()
        .unwrap_or(&handoff.relay_url)
        .to_ascii_lowercase();
    (!confirmed_hosts.contains(&host)).then_some(host)
}

/// Enforce hardened invite parsing and shell-side custom-relay confirmation
/// before opening a relay connection via `enter_room`.
fn should_allow_confirmed_join(
    raw: &str,
    default_relay_url: &str,
    confirmed_hosts: &HashSet<String>,
) -> Result<ParsedInviteHandoff, CustomRelayJoinError> {
    let handoff = parse_cli_or_deep_link_invite(raw, default_relay_url)
        .map_err(CustomRelayJoinError::InvalidInvite)?;
    if let Some(host) = custom_relay_gate(&handoff, confirmed_hosts) {
        return Err(CustomRelayJoinError::UnconfirmedCustomRelay { host });
    }
    Ok(handoff)
}

/// Resolve the Continue Playing hero game id (`#1257`) from persisted recents
/// against currently available shelf entries.
fn resolve_continue_game_id(
    profile: &ProfileState,
    shelf: &[ShelfRom],
    shelf_ids: &[String],
) -> Option<String> {
    profile
        .continue_playing_recents()
        .ok()?
        .into_iter()
        .find_map(|candidate| {
            shelf_ids
                .iter()
                .zip(shelf)
                .find(|(id, rom)| {
                    rom.available
                        && match &candidate.canonical_sha256 {
                            Some(sha) => rom.canonical_sha256.as_ref() == Some(sha),
                            None => {
                                rom.path == candidate.rom_path
                                    || rom.duplicate_paths.contains(&candidate.rom_path)
                                    || id.as_str() == candidate.game_id
                            }
                        }
                        && rom.path.is_file()
                })
                .map(|(id, _)| id.clone())
        })
}

/// Whether cold launch should open the 3-step FTUE welcome flow (`#1272`).
fn initial_ftue_visible(
    profile: &ProfileState,
    indexed_game_count: usize,
    has_explicit_launch_or_invite: bool,
) -> bool {
    !has_explicit_launch_or_invite
        && profile
            .should_show_ftue(indexed_game_count)
            .unwrap_or(false)
}

/// Accept a room invite link (`fn64://join/...`, `https://fn64.app/join/...`,
/// legacy `fn64://room/...`) or 6-character room code for Invite Preflight
/// confirmation; reject unrelated URL schemes cleanly.
fn accept_room_deep_link(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.contains("://") {
        let prefix = crate::cli::room_link_prefix(trimmed)?;
        format!("{prefix}{}", &trimmed[prefix.len()..])
    } else {
        trimmed.to_owned()
    };
    Invite::parse(&normalized)?;
    Some(normalized)
}

#[cfg(target_os = "macos")]
mod macos_deep_link {
    use super::Wake;
    use objc2::declare::ClassBuilder;
    use objc2::runtime::{AnyClass, AnyObject, NSObject, Sel};
    use objc2::{class, msg_send, sel, ClassType};
    use std::ffi::CStr;
    use std::sync::{Mutex, OnceLock};
    use winit::event_loop::EventLoopProxy;

    const K_INTERNET_EVENT_CLASS: u32 = u32::from_be_bytes(*b"GURL");
    const K_AE_GET_URL: u32 = u32::from_be_bytes(*b"GURL");
    const KEY_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

    static PROXY: OnceLock<Mutex<Option<EventLoopProxy<Wake>>>> = OnceLock::new();
    static HANDLER_CLASS: OnceLock<usize> = OnceLock::new();

    extern "C" fn handle_get_url(
        _this: *mut AnyObject,
        _cmd: Sel,
        event: *mut AnyObject,
        _reply: *mut AnyObject,
    ) {
        if event.is_null() {
            return;
        }
        // SAFETY: `event` is an NSAppleEventDescriptor delivered by AppKit on
        // the main thread. We extract its UTF-8 URL string without retaining
        // Objective-C objects past this callback.
        let url = unsafe {
            let desc: *mut AnyObject =
                msg_send![event, paramDescriptorForKeyword: KEY_DIRECT_OBJECT];
            if desc.is_null() {
                return;
            }
            let ns_str: *mut AnyObject = msg_send![desc, stringValue];
            if ns_str.is_null() {
                return;
            }
            let utf8: *const std::ffi::c_char = msg_send![ns_str, UTF8String];
            if utf8.is_null() {
                return;
            }
            CStr::from_ptr(utf8).to_string_lossy().into_owned()
        };
        if let Some(slot) = PROXY.get() {
            if let Ok(guard) = slot.lock() {
                if let Some(proxy) = guard.as_ref() {
                    let _ = proxy.send_event(Wake::DeepLink(url));
                }
            }
        }
    }

    pub(super) struct Guard {
        handler: *mut AnyObject,
    }

    pub(super) fn install(proxy: EventLoopProxy<Wake>) -> Option<Guard> {
        let slot = PROXY.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(proxy);
        }
        let cls_ptr = *HANDLER_CLASS.get_or_init(|| {
            if let Some(existing) = AnyClass::get("Fn64RoomUrlHandler") {
                return existing as *const AnyClass as usize;
            }
            let Some(mut builder) =
                ClassBuilder::new("Fn64RoomUrlHandler", NSObject::class())
            else {
                return 0;
            };
            // SAFETY: selector signature matches `handleGetURLEvent:withReplyEvent:`.
            unsafe {
                builder.add_method(
                    sel!(handleGetURLEvent:withReplyEvent:),
                    handle_get_url
                        as extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject),
                );
            }
            let cls = builder.register();
            cls as *const AnyClass as usize
        });
        if cls_ptr == 0 {
            return None;
        }
        // SAFETY: Registers our singleton-lifetime handler with
        // NSAppleEventManager on the main thread and releases it in `Drop`.
        let handler = unsafe {
            let cls = &*(cls_ptr as *const AnyClass);
            let obj: *mut AnyObject = msg_send![cls, alloc];
            let obj: *mut AnyObject = msg_send![obj, init];
            if obj.is_null() {
                return None;
            }
            let manager: *mut AnyObject =
                msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
            if manager.is_null() {
                let _: () = msg_send![obj, release];
                return None;
            }
            let _: () = msg_send![
                manager,
                setEventHandler: obj,
                andSelector: sel!(handleGetURLEvent:withReplyEvent:),
                forEventClass: K_INTERNET_EVENT_CLASS,
                andEventID: K_AE_GET_URL
            ];
            obj
        };
        Some(Guard { handler })
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(slot) = PROXY.get() {
                if let Ok(mut guard) = slot.lock() {
                    *guard = None;
                }
            }
            // SAFETY: Unregisters the event class/ID and balances `alloc`/`init`.
            unsafe {
                let manager: *mut AnyObject =
                    msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
                if !manager.is_null() {
                    let _: () = msg_send![
                        manager,
                        removeEventHandlerForEventClass: K_INTERNET_EVENT_CLASS,
                        andEventID: K_AE_GET_URL
                    ];
                }
                if !self.handler.is_null() {
                    let _: () = msg_send![self.handler, release];
                }
            }
        }
    }
}

/// Restore an explicit `--player-id` passed back into Home (e.g. from Quit to
/// Library) when the household's persisted active player differs.
fn apply_requested_home_player(players: &mut UserProfileStore, requested: Option<&str>) {
    let Some(id) = requested else {
        return;
    };
    if players.active_profile().id == id {
        return;
    }
    if let Err(error) = players.switch_profile(id) {
        eprintln!("[fn64-shell] cannot restore player {id:?} in Home: {error}");
    }
}

/// Run the window, then relaunch into the chosen ROM or exit the process.
/// `given` is the launch target of the command line, to be compiled first.
pub fn run(
    knobs: &Knobs,
    given: Option<crate::before_play::HeldLaunch>,
    launch_error: Option<String>,
) -> ! {
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .expect("fn64-shell: failed to build winit event loop");
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "macos")]
    let _deep_link_guard = macos_deep_link::install(proxy.clone());
    let mut players =
        UserProfileStore::load(&knobs.profile_paths().household()).unwrap_or_else(|e| {
            eprintln!("[fn64-shell] cannot load players: {e}");
            std::process::exit(1);
        });
    if given.is_none() {
        apply_requested_home_player(&mut players, knobs.player_id.as_deref());
    }
    let mut scoped = knobs.clone();
    if given.is_none() && players.active_profile().id != crate::user_profiles::DEFAULT_PROFILE_ID {
        let paths = players.active_paths().expect("validated active player");
        scoped.profile_dir = paths.saves_dir().parent().map(Path::to_owned);
        scoped.config_source_path = paths.fn64_toml_path();
        scoped.player_paths = Some(paths);
    }
    let knobs = &scoped;
    let paths = open_profile(knobs);
    let mut art_settings = BoxArtSettings::load(&paths).unwrap_or_else(|e| {
        eprintln!("[fn64-shell] invalid cover settings, fetching disabled: {e}");
        BoxArtSettings {
            auto_fetch: false,
            ..Default::default()
        }
    });
    if let Some(on) = knobs.auto_fetch_box_art {
        art_settings.auto_fetch = on;
    }
    if let Some(url) = &knobs.box_art_index_url {
        art_settings.manifest_url.clone_from(url);
    }
    let art = start_art(&paths, art_settings.clone(), &proxy).expect("start cover worker");
    let profile_state = ProfileState::new(&paths, knobs.config_file());
    let onboarding = profile_state.onboarding_state().unwrap_or_default();
    let mut couch = CouchUi::new();
    couch.set_player_name(players.room_name().as_str());
    let mut photos = HashMap::new();
    for player in players.profiles() {
        match players.custom_avatar(&player.id) {
            Ok(Some(image)) => {
                photos.insert(
                    player.id.clone(),
                    couch
                        .context()
                        .load_texture(&player.id, image, Default::default()),
                );
            }
            Ok(None) => {}
            Err(e) => eprintln!("[fn64-shell] cannot read avatar: {e}"),
        }
    }
    couch.set_relay_url(&knobs.netplay_relay_url);
    let mut gamepads = Gamepads::new();
    let pad_preview_config = InputConfig::load_in(paths.config_dir());
    let video_config = crate::video_config::VideoConfig::load_in(paths.config_dir(), None);
    couch.set_ui_scale_mode(video_config.ui_scale);
    let audio_config = crate::audio_config::AudioConfig::load_in(paths.config_dir());
    gamepads.sticks.start(&pad_preview_config, true);
    let mut input_device = crate::game::ActiveInputDeviceTracker::default();
    input_device.sync_p1_family(crate::gamepad::database::detect_p1_family(&gamepads));
    let mut app = RomDropApp {
        native: native_builds(&paths, knobs, &proxy),
        indexer: LibraryIndexer::new(paths.clone()),
        profile_state,
        paths,
        proxy,
        couch,
        shelf: Vec::new(),
        shelf_ids: Vec::new(),
        user_added_folders: Vec::new(),
        continue_game_id: None,
        ftue_visible: false,
        ftue_completed: onboarding.ftue_completed,
        auto_save_on_exit: onboarding.auto_save_on_exit,
        join_modal_open: false,
        homebrew_open: false,
        homebrew_catalog_url: homebrew::DEFAULT_CATALOG_URL.to_owned(),
        homebrew_catalog: HomebrewCatalogStatus::Idle,
        homebrew_catalog_seq: 0,
        homebrew_catalog_cancel: None,
        homebrew_covers: HashMap::new(),
        homebrew_cover_seq: 0,
        homebrew_cover_cancel: None,
        homebrew_download: None,
        homebrew_download_seq: 0,
        homebrew_draining: Vec::new(),
        homebrew_errors: HashMap::new(),
        homebrew_notice: None,
        native_setup_plan: None,
        native_setup_probe_seq: 0,
        native_install: None,
        native_install_seq: 0,
        native_install_error: None,
        native_install_failed_clt: false,
        pending_select_sha: None,
        lobby_seq: 0,
        open_rooms: Vec::new(),
        open_rooms_status: None,
        relay_rtt_ms: None,
        last_home_tab: HomeTab::Library,
        staging_ptt: StagingPttState::default(),
        room_y_copy_held: false,
        any_modifier_held: false,
        confirmed_custom_relays: HashSet::new(),
        pending_custom_relay_confirmation: None,
        pad_preview_config,
        selected_control_port: 0,
        home_p1_accessory: fn64_ui::couch::P1AccessoryChoice::RumblePak,
        controls_draft_snapshot: None,
        video_config,
        audio_config,
        preview_keys: HashSet::new(),
        input_device,
        covers: HashMap::new(),
        library_indexing: false,
        last_index_signature: Vec::new(),
        status: None,
        picking: false,
        gamepads,
        window: None,
        presenter: None,
        vetting: None,
        launch_target: None,
        waiting: None,
        invite_preflight: None,
        mod_profile_preview: None,
        game_settings: None,
        render_backend: knobs.render.backend,
        preflight_seq: 0,
        next_repaint_at: None,
        error: launch_error,
        outcome: None,
        relay_url: knobs.netplay_relay_url.clone(),
        config: knobs.config_location(),
        local_patch_active: knobs.patch.is_some(),
        local_memory_rules_active: knobs.memory_rules.is_some(),
        room: None,
        known: KnownGames::default(),
        players,
        photos,
        pending_photo: None,
        photo_generation: 0,
        art_settings,
        art,
        art_generation: 0,
        shortcut_held: false,
    };
    let has_explicit_launch = given.is_some() || knobs.room_invite.is_some() || app.error.is_some();
    app.waiting = given.map(|held| Waiting::begin_held(&app.native, held, StartedBy::CommandLine));
    app.refresh_shelf();
    app.probe_native_setup_async();
    app.ftue_visible = initial_ftue_visible(
        &app.profile_state,
        app.shelf.iter().filter(|rom| rom.available).count(),
        has_explicit_launch,
    );
    resume_unfinished_builds(&app.native, &app.paths);
    if let Some(invite) = knobs.room_invite.clone() {
        app.handle_room_deep_link(invite);
    }
    if let Err(error) = event_loop.run_app(&mut app) {
        app.outcome = Some(Outcome::Failed(format!("event loop error: {error}")));
    }
    // Cooperatively cancel any in-flight free-game transfer and wait a bounded
    // grace for its staging file unlink before exiting or relaunching.
    app.shutdown_free_game(HOMEBREW_SHUTDOWN_GRACE);
    app.indexer.cancel();
    // Leaves the room and stops a running match; `process::exit` would not.
    app.room = None;
    // The game about to start gets the CPU. Automatic builds need no record:
    // whichever process next hosts builds finds them again.
    let unfinished = app.native.shutdown();
    if let Err(error) = crate::rom_shelf::save_unfinished_builds(&app.paths, &unfinished) {
        eprintln!("[fn64-shell] cannot record unfinished native builds: {error}");
    }
    match app.outcome.unwrap_or(Outcome::Quit) {
        Outcome::Quit => std::process::exit(0),
        Outcome::SwitchPlayer => {
            let e = crate::relaunch::switch_home_player();
            eprintln!("[fn64-shell] cannot switch player: {e}");
        }
        Outcome::Boot(boot) => {
            let player = (boot.started_by == StartedBy::Player)
                .then_some(app.players.active_profile().id.as_str());
            let path = &boot.rom;
            let error = match (&boot.mod_profile, &boot.patch) {
                (Some((profile, receipt)), _) => crate::relaunch::start_mod_profile_from_home(
                    path,
                    profile,
                    receipt,
                    boot.started_by,
                    boot.build_first,
                    player,
                ),
                (None, Some(patch)) => crate::relaunch::start_patched_from_home(
                    path,
                    patch,
                    boot.started_by,
                    boot.build_first,
                    player,
                ),
                (None, None) => crate::relaunch::start_from_home(
                    path,
                    &boot.source_sha256,
                    boot.started_by,
                    boot.build_first,
                    player,
                    match boot.started_by {
                        StartedBy::CommandLine => knobs.home_action,
                        StartedBy::Player => app
                            .launch_target
                            .filter(|(target, _)| target == path)
                            .map(|(_, action)| action)
                            .unwrap_or_default(),
                    },
                ),
            };
            eprintln!(
                "[fn64-shell] FATAL: cannot relaunch into {}: {error}",
                path.display()
            );
        }
        Outcome::Failed(error) => eprintln!("[fn64-shell] FATAL: {error}"),
    }
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(path: &str, digit: &str) -> VettedRom {
        VettedRom {
            path: path.into(),
            sha256: digit.repeat(64),
        }
    }

    #[test]
    fn the_pads_own_back_button_cancels_change_a_button() {
        use crate::gamepad::n64_pads::N64PadModel;
        use fn64_ui::controls::OnePadScreen;
        use fn64_ui::PhysicalButton as P;
        use gilrs::Button;

        let n64 = Some(N64PadModel::SwitchOnline);
        for (model, button, picked) in [
            (n64, Button::West, None),
            (n64, Button::East, Some(P::East)),
            (None, Button::East, None),
            (None, Button::West, Some(P::West)),
        ] {
            let mut couch = CouchUi::new();
            couch.select_home_tab(HomeTab::Settings);
            couch.set_controls_open(true);
            couch.controls_state_mut().screen = OnePadScreen::ChangeButton;
            let mut gamepads = Gamepads::without_hardware();
            gamepads.press(model, button);
            let pressed = gamepads.take_pressed().unwrap();
            let back = gamepads.last_press_is_back();

            assert!(press_controls_pick(&mut couch, pressed, back));
            let state = couch.controls_state_mut();
            assert_eq!(state.selected_physical, picked, "{model:?} {button:?}");
            let screen = match picked {
                None => OnePadScreen::Main,
                Some(_) => OnePadScreen::ChangeButton,
            };
            assert_eq!(state.screen, screen, "{model:?} {button:?}");
            // The screen no longer waits, so the press is not taken twice.
            assert!(!press_controls_pick(&mut couch, pressed, back));
        }
    }

    /// Joining is possible during the check, and the check ends in a message
    /// that is handled later. Only what holds then may decide.
    #[test]
    fn a_solo_game_checked_before_joining_a_room_does_not_leave_it() {
        let rom = game("game.z64", "a");
        assert_eq!(vetted(rom.clone(), false), Ok(rom.clone()));
        assert_eq!(vetted(rom, true), Err(LEAVE_THE_ROOM));
    }

    #[test]
    fn room_deep_link_accepts_room_invites_and_rejects_other_schemes() {
        let link = "fn64://room/ABC234?key=secret&relay=wss://relay.fn64.app";
        assert_eq!(accept_room_deep_link(link).as_deref(), Some(link));
        assert_eq!(
            accept_room_deep_link("FN64://ROOM/ABC234?key=secret&relay=wss://relay.fn64.app")
                .as_deref(),
            Some(link)
        );
        // Modern fn64://join/ and https://fn64.app/join/ deep links with fragment #key=.
        let join_link = "fn64://join/K7M4P2#key=9f2a";
        assert_eq!(accept_room_deep_link(join_link).as_deref(), Some(join_link));
        assert_eq!(
            accept_room_deep_link("FN64://JOIN/K7M4P2#key=9f2a").as_deref(),
            Some(join_link)
        );
        let web_link = "https://fn64.app/join/K7M4P2#key=9f2a";
        assert_eq!(accept_room_deep_link(web_link).as_deref(), Some(web_link));
        assert_eq!(
            accept_room_deep_link("HTTPS://FN64.APP/JOIN/K7M4P2#key=9f2a").as_deref(),
            Some(web_link)
        );
        // Fragment-only privacy enforced on join links; bare codes accepted; unrelated schemes rejected.
        assert_eq!(accept_room_deep_link("fn64://join/K7M4P2?key=9f2a"), None);
        assert_eq!(accept_room_deep_link("https://fn64.app/join/K7M4P2?key=9f2a"), None);
        assert_eq!(accept_room_deep_link("ABC234").as_deref(), Some("ABC234"));
        assert_eq!(accept_room_deep_link("thanks!"), None);
        assert_eq!(accept_room_deep_link("fn64://session/status"), None);
        assert_eq!(accept_room_deep_link("https://example.com/room/ABC234"), None);
        assert_eq!(accept_room_deep_link("http://fn64.app/join/K7M4P2"), None);
        assert_eq!(accept_room_deep_link("fn64://room/BAD01O"), None);
        assert_eq!(accept_room_deep_link(""), None);
    }

    #[test]
    fn bare_cli_invite_cannot_join_an_unconfirmed_relay() {
        use clap::Parser as _;
        let url = "fn64://join/K7M9P2#relay=wss%3A%2F%2Fcustom.example";
        let argv = crate::cli::normalize_deep_link_argv(["fn64", url].map(std::ffi::OsString::from));
        let cli = crate::cli::Cli::try_parse_from(argv).unwrap();
        let target = accept_room_deep_link(cli.room_invite.as_deref().unwrap()).unwrap();
        assert_eq!(
            should_allow_confirmed_join(&target, crate::cli::DEFAULT_RELAY_URL, &HashSet::new()),
            Err(CustomRelayJoinError::UnconfirmedCustomRelay {
                host: "custom.example".into(),
            })
        );
    }

    #[test]
    fn shell_custom_relay_gate_blocks_confirmed_join_until_explicit_confirmation() {
        let default_relay = "wss://relay.fn64.app";
        let custom_link = "fn64://join/K7M4P2#key=9f2a&relay=wss%3A%2F%2Fcustom.example.com";
        let mut confirmed = HashSet::new();

        // Default relay join passes immediately with no extra confirmation.
        let default_ok = should_allow_confirmed_join(
            "https://fn64.app/join/K7M4P2#key=9f2a",
            default_relay,
            &confirmed,
        )
        .unwrap();
        assert_eq!(default_ok.invite.code, "K7M4P2");
        assert!(!default_ok.requires_custom_relay_confirmation);

        // Custom relay is blocked on the shell side until ConfirmCustomRelay records its host.
        assert_eq!(
            should_allow_confirmed_join(custom_link, default_relay, &confirmed),
            Err(CustomRelayJoinError::UnconfirmedCustomRelay {
                host: "custom.example.com".into(),
            })
        );

        // After ConfirmCustomRelay("custom.example.com"), join is allowed.
        confirmed.insert("custom.example.com".to_owned());
        let custom_ok =
            should_allow_confirmed_join(custom_link, default_relay, &confirmed).unwrap();
        assert_eq!(custom_ok.invite.code, "K7M4P2");
        assert_eq!(custom_ok.relay_host.as_deref(), Some("custom.example.com"));
    }

    #[test]
    fn ftue_visibility_and_continue_playing_resolution_wire_through_profile_state() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let profile = ProfileState::new(&paths, None);

        // Fresh empty profile opens FTUE unless an explicit launch/deep-link was given.
        assert!(initial_ftue_visible(&profile, 0, false));
        assert!(!initial_ftue_visible(&profile, 0, true));
        assert!(!initial_ftue_visible(&profile, 1, false));

        profile.set_ftue_completed(true).unwrap();
        assert!(!initial_ftue_visible(&profile, 0, false));

        // Continue Playing resolves to the most recently played available shelf entry.
        let rom_a = dir.path().join("alpenglow.z64");
        let rom_b = dir.path().join("starlight.z64");
        std::fs::write(&rom_a, b"rom-a").unwrap();
        std::fs::write(&rom_b, b"rom-b").unwrap();
        profile
            .record_game_played_at(&rom_a, None, "Alpenglow GP", true, 100)
            .unwrap();
        profile
            .record_game_played_at(&rom_b, None, "Starlight Harbor", true, 200)
            .unwrap();

        let make_shelf = |path: &Path, title: &str, available: bool| ShelfRom {
            path: path.to_path_buf(),
            title: title.to_owned(),
            raw_title: title.to_owned(),
            custom_title: None,
            genre: None,
            custom_genre: None,
            year: None,
            developer: None,
            players: None,
            summary: None,
            source: crate::aot_policy::Source::Played,
            disambiguator: None,
            available,
            favorite: false,
            canonical_sha256: None,
            canonical_sha1: None,
            duplicate_paths: Vec::new(),
            custom_cover_path: None,
        };
        let shelf = vec![
            make_shelf(&rom_a, "Alpenglow GP", true),
            make_shelf(&rom_b, "Starlight Harbor", true),
        ];
        let ids = shelf_ids(&shelf);
        assert_eq!(
            resolve_continue_game_id(&profile, &shelf, &ids),
            Some(ids[1].clone())
        );

        // If the most recent ROM disappears from disk, falls back to the next available recent.
        std::fs::remove_file(&rom_b).unwrap();
        assert_eq!(
            resolve_continue_game_id(&profile, &shelf, &ids),
            Some(ids[0].clone())
        );
    }

    #[test]
    fn invite_preflight_does_not_probe_unconfirmed_custom_relay_host() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let custom_url = format!("ws://{addr}");

        // Different from configured relay -> validated offline, zero TCP connection opened.
        let status = preflight_relay_status(
            "wss://relay.fn64.app",
            &custom_url,
            Duration::from_millis(500),
        );
        assert_eq!(
            status,
            crate::room_ui::RelayLatencyPreflight::UnconfirmedCustomRelay {
                endpoint: addr.to_string(),
            }
        );
        assert!(
            matches!(listener.accept(), Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock),
            "unconfirmed custom relay must not receive a TCP probe"
        );

        // Matching configured relay -> allowed to probe reachability.
        let same_status = preflight_relay_status(
            &custom_url,
            &custom_url,
            Duration::from_millis(500),
        );
        assert!(matches!(
            same_status,
            crate::room_ui::RelayLatencyPreflight::Reachable { .. }
        ));
    }

    #[test]
    fn a_build_that_finishes_while_the_window_closes_starts_nothing() {
        let boot = || {
            Outcome::Boot(Boot {
                source_sha256: "a".repeat(64),
                rom: "game.z64".into(),
                patch: None,
                mod_profile: None,
                started_by: StartedBy::Player,
                build_first: true,
            })
        };
        let mut ended = None;
        end(&mut ended, Outcome::Quit);
        end(&mut ended, boot());
        assert!(matches!(ended, Some(Outcome::Quit)));
        let mut ended = None;
        end(&mut ended, boot());
        end(&mut ended, Outcome::Quit);
        assert!(matches!(ended, Some(Outcome::Boot(_))));
    }

    #[test]
    fn a_game_that_another_window_plays_does_not_start_from_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let saves = dir.path().join("saves");
        let [played, another] = ["a", "b"].map(|digit| game("game.z64", digit));
        let start = |game: &VettedRom| free_to_play(game.clone(), &saves);
        assert_eq!(start(&played), Ok(played.clone()));
        assert!(!saves.exists(), "asking makes no folder");
        let save = save_path_for_sha(&saves, &played.sha256);
        let _lock = crate::save_lock::SaveLock::acquire(&save).unwrap();
        assert_eq!(start(&played), Err(IN_USE.to_owned()));
        assert_eq!(start(&another), Ok(another.clone()));
    }

    /// Another window may start the game during the minutes its build takes.
    #[cfg(unix)]
    #[test]
    fn a_built_game_starts_natively_unless_another_window_plays_it_by_then() {
        use crate::aot_manager::tests::{until, Bench, BUILT};
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let saves = rom.with_file_name("saves");
        let native = bench.without_a_game();
        let rom = VettedRom {
            sha256: crate::aot_manager::rom_sha256(&rom).unwrap(),
            path: rom,
        };
        for started_by in [StartedBy::Player, StartedBy::CommandLine] {
            let mut waiting = Waiting::begin(&native, rom.clone(), started_by);
            let mut next = None;
            until("over", || {
                next = follow(&mut waiting, &native, &saves);
                next.is_some()
            });
            let started = |build_first| {
                Ok(Boot {
                    source_sha256: rom.sha256.clone(),
                    rom: rom.path.clone(),
                    patch: None,
                    mod_profile: None,
                    started_by,
                    build_first,
                })
            };
            assert_eq!(next, Some(started(true)));
            assert_eq!(boot(&waiting, &saves, false), started(false));
        }
        let save = save_path_for_sha(&saves, &rom.sha256);
        let _lock = crate::save_lock::SaveLock::acquire(&save).unwrap();
        let mut waiting = Waiting::begin(&native, rom, StartedBy::Player);
        let refused = Err(IN_USE.to_owned());
        assert_eq!(follow(&mut waiting, &native, &saves), Some(refused.clone()));
        assert_eq!(boot(&waiting, &saves, false), refused);
    }

    #[test]
    fn vetting_names_the_file_and_why_it_cannot_boot() {
        let dir = tempfile::tempdir().unwrap();
        let missing = vet_rom(&dir.path().join("missing.z64")).unwrap_err();
        assert!(missing.contains("missing.z64"), "{missing}");

        let text = dir.path().join("notes.z64");
        std::fs::write(&text, [b'x'; 256]).unwrap();
        assert!(vet_rom(&text).unwrap_err().contains("notes.z64"));

        let mut image = vec![0u8; 0x10_1000];
        image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        let unknown_boot_code = dir.path().join("homebrew.z64");
        std::fs::write(&unknown_boot_code, image).unwrap();
        let error = vet_rom(&unknown_boot_code).unwrap_err();
        assert!(error.contains("boot bank open"), "{error}");
    }

    fn bootable_image() -> Vec<u8> {
        // Minimal synthetic ELF-bootable N64 ROM (so PreparedRom::discover passes
        // without needing any retail IPL3 bytes).
        let mut z64 = vec![0u8; 0x4000];
        z64[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        z64[0x20..0x34].fill(b' ');
        z64[0x20..0x29].copy_from_slice(b"BASE ELF ");
        z64[0x3b..0x3f].copy_from_slice(b"NTSE");
        // Embed a tiny valid 32-bit big-endian MIPS ELF at offset 0x1000.
        let elf_off = 0x1000usize;
        z64[elf_off..elf_off + 4].copy_from_slice(b"\x7fELF");
        z64[elf_off + 4] = 1; // ELFCLASS32
        z64[elf_off + 5] = 2; // ELFDATA2MSB
        z64[elf_off + 6] = 1; // EV_CURRENT
        z64[elf_off + 16..elf_off + 18].copy_from_slice(&2u16.to_be_bytes()); // ET_EXEC
        z64[elf_off + 18..elf_off + 20].copy_from_slice(&8u16.to_be_bytes()); // EM_MIPS
        z64[elf_off + 20..elf_off + 24].copy_from_slice(&1u32.to_be_bytes()); // version
        z64[elf_off + 24..elf_off + 28].copy_from_slice(&0x8000_0400u32.to_be_bytes()); // e_entry
        z64[elf_off + 28..elf_off + 32].copy_from_slice(&52u32.to_be_bytes()); // e_phoff
        z64[elf_off + 42..elf_off + 44].copy_from_slice(&32u16.to_be_bytes()); // e_phentsize
        z64[elf_off + 44..elf_off + 46].copy_from_slice(&1u16.to_be_bytes()); // e_phnum
        // Program header at elf_off + 52 (PT_LOAD)
        let ph = elf_off + 52;
        z64[ph..ph + 4].copy_from_slice(&1u32.to_be_bytes()); // PT_LOAD
        z64[ph + 4..ph + 8].copy_from_slice(&0x100u32.to_be_bytes()); // p_offset
        z64[ph + 8..ph + 12].copy_from_slice(&0x8000_0400u32.to_be_bytes()); // p_vaddr
        z64[ph + 12..ph + 16].copy_from_slice(&0x8000_0400u32.to_be_bytes()); // p_paddr
        z64[ph + 16..ph + 20].copy_from_slice(&0x100u32.to_be_bytes()); // p_filesz
        z64[ph + 20..ph + 24].copy_from_slice(&0x100u32.to_be_bytes()); // p_memsz
        z64[ph + 24..ph + 28].copy_from_slice(&0x5u32.to_be_bytes()); // p_flags = PF_R | PF_X

        z64
    }

    #[test]
    fn zip_orders_share_vetting_saves_room_art_native_and_continue_playing() {
        use crate::{box_art::RomArtKey, rom_shelf, room_games};
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let profile = ProfileState::new(&paths, None);
        let raw = dir.path().join("sample.z64");
        let image = bootable_image();
        std::fs::write(&raw, &image).unwrap();
        let expected = vet_rom(&raw).unwrap();
        let key = RomArtKey::from_path(&raw).unwrap();
        let known = KnownGames::default();
        let game = room_games::identify(&raw, "Sample", &known).unwrap();
        let source = dir.path().join("Sample (USA).ZIP");
        let save = save_path_for_sha(paths.saves_dir(), &expected.sha256);
        let _lock = crate::save_lock::SaveLock::acquire(&save).unwrap();
        for (name, width) in [("copy.z64", 1), ("copy.v64", 2), ("copy.n64", 4)] {
            let mut data = image.clone();
            data.chunks_exact_mut(width).for_each(<[u8]>::reverse);
            for method in [0, 8] {
                let bytes = crate::zip_fixture::build_zip(&[(name, &data, method)]);
                std::fs::write(&source, &bytes).unwrap();
                let vetted = vet_rom(&source).unwrap();
                assert_eq!(vetted.path, source);
                assert_eq!(vetted.sha256, expected.sha256);
                assert_eq!(vet_to_play(&source, paths.saves_dir()).unwrap_err(), IN_USE);
                assert_eq!(
                    crate::aot_manager::rom_sha256(&source).unwrap(),
                    expected.sha256
                );
                assert_eq!(RomArtKey::from_path(&source).unwrap(), key);
                assert_eq!(
                    room_games::identify(&source, "Sample", &known).unwrap(),
                    game
                );
                assert_eq!(
                    room_games::find(&game, std::slice::from_ref(&source), &known),
                    RomStatus::HasGame
                );
                assert_eq!(std::fs::read(&source).unwrap(), bytes);
            }
        }
        verify_relaunch(&source, &expected.sha256).unwrap();
        let mut changed = image.clone();
        changed[64] ^= 1;
        std::fs::write(
            &source,
            crate::zip_fixture::build_zip(&[("copy.z64", &changed, 0)]),
        )
        .unwrap();
        assert_eq!(
            verify_relaunch(&source, &expected.sha256).unwrap_err(),
            SOURCE_CHANGED
        );
        assert_ne!(
            room_games::find(&game, std::slice::from_ref(&source), &known),
            RomStatus::HasGame
        );
        profile
            .record_game_played(&source, Some(&expected.sha256), "Sample", true)
            .unwrap();
        std::fs::remove_file(&source).unwrap();
        rom_shelf::remember(&paths, &raw).unwrap();
        let mut shelf = rom_shelf::discover(&paths);
        shelf[0].canonical_sha256 = Some(expected.sha256);
        let ids = shelf_ids(&shelf);
        assert_eq!(
            resolve_continue_game_id(&profile, &shelf, &ids),
            Some(ids[0].clone())
        );
        shelf[0].canonical_sha256 = Some("b".repeat(64));
        assert_eq!(resolve_continue_game_id(&profile, &shelf, &ids), None);
    }

    #[test]
    fn vet_patched_rom_reports_patch_errors_and_isolates_save_lock_from_base_rom() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));

        let z64 = bootable_image();
        // Store source as byte-swapped .v64 to prove normalization before patching.
        let mut v64 = z64.clone();
        for pair in v64.as_chunks_mut::<2>().0 {
            pair.swap(0, 1);
        }
        let rom_path = dir.path().join("base.v64");
        std::fs::write(&rom_path, &v64).unwrap();

        // IPS patch updating header title to "PATCHED ELF".
        let mut ips = Vec::from(&b"PATCH"[..]);
        ips.extend_from_slice(&[0x00, 0x00, 0x20, 0x00, 0x0B]);
        ips.extend_from_slice(b"PATCHED ELF");
        ips.extend_from_slice(b"EOF");
        let patch_path = dir.path().join("mod.ips");
        std::fs::write(&patch_path, &ips).unwrap();

        let bad_patch = dir.path().join("bad.patch");
        std::fs::write(&bad_patch, b"GARBAGE").unwrap();
        let err = vet_patched_rom(&rom_path, &bad_patch, &paths).unwrap_err();
        assert!(err.contains("unsupported patch format"), "{err}");

        // VCDIFF is profile-only at the shell boundary, even under a `.bps` filename.
        let vcdiff_patch = dir.path().join("disguised.bps");
        std::fs::write(&vcdiff_patch, [0xD6, 0xC3, 0xC4, 0x00, 0x00]).unwrap();
        let vcdiff_err = vet_patched_rom(&rom_path, &vcdiff_patch, &paths).unwrap_err();
        assert!(
            vcdiff_err.contains("mod profile"),
            "expected profile-only VCDIFF refusal, got: {vcdiff_err}"
        );

        // Identity-preserving (no-op) patch must be refused before any save path opens.
        let noop_patch = dir.path().join("noop.ips");
        std::fs::write(&noop_patch, b"PATCHEOF").unwrap();
        let noop_err = vet_patched_to_play(&rom_path, &noop_patch, &paths).unwrap_err();
        assert!(
            noop_err.contains("identical to the unpatched source"),
            "{noop_err}"
        );

        let vetted = vet_patched_to_play(&rom_path, &patch_path, &paths).unwrap();
        assert_eq!(vetted.preview.derived_header_title, "PATCHED ELF");
        assert!(vetted.preview.provenance.is_identity_changed());
        assert_ne!(
            vetted.preview.derived_save_path,
            vetted.preview.unpatched_save_path
        );
        let summary = vetted.preview.summary_line();
        assert!(summary.contains(&vetted.preview.provenance.source_sha256), "{summary}");
        assert!(summary.contains(&vetted.preview.provenance.derived_sha256), "{summary}");
        assert!(summary.contains("mode: isolated offline"), "{summary}");
        // Original byte-swapped ROM file on disk stays untouched.
        assert_eq!(std::fs::read(&rom_path).unwrap(), v64);

        // Locking the UNPATCHED base save must NOT block launching the patched derived image!
        let _base_lock =
            crate::save_lock::SaveLock::acquire(&vetted.preview.unpatched_save_path).unwrap();
        assert!(vet_patched_to_play(&rom_path, &patch_path, &paths).is_ok());

        // Locking the DERIVED save DOES block a second launch of the same derived image.
        let _derived_lock =
            crate::save_lock::SaveLock::acquire(&vetted.preview.derived_save_path).unwrap();
        assert_eq!(
            vet_patched_to_play(&rom_path, &patch_path, &paths).unwrap_err(),
            IN_USE
        );
    }

    #[cfg(unix)]
    #[test]
    fn boot_fails_closed_if_mod_profile_waiting_target_lacks_approved_receipt() {
        let bench = crate::aot_manager::tests::Bench::new("");
        let rom = bench.rom("a.z64", 1);
        let native = bench.without_a_game();
        let held = crate::before_play::HeldLaunch {
            rom: VettedRom {
                path: rom.clone(),
                sha256: "a".repeat(64),
            },
            target: crate::aot_manager::EffectiveRomSource::ModProfile {
                rom,
                profile: PathBuf::from("/tmp/profile.toml"),
                approved_receipt: None,
                render_backend: crate::cli::RenderBackendKind::Reference,
            },
            save_path: None,
        };
        let waiting = Waiting::begin_held(&native, held, StartedBy::CommandLine);
        let dir = tempfile::tempdir().unwrap();
        let err = boot(&waiting, dir.path(), false).unwrap_err();
        assert!(err.contains("approved receipt"), "{err}");
    }

    #[test]
    fn f9_stale_preflight_completion_is_discarded_after_dismiss_or_recheck() {
        assert!(accept_preflight_completion(3, 3, true));
        assert!(
            !accept_preflight_completion(2, 3, true),
            "stale completion from an earlier request must be discarded"
        );
        assert!(
            !accept_preflight_completion(3, 3, false),
            "completion arriving after Dismiss must not reopen the preflight panel"
        );
    }

    #[test]
    fn keyboard_preview_tracks_bindings_aliases_diagonals_and_releases() {
        use KeyCode::*;
        let cfg = InputConfig::default();
        let mut keys = HashSet::new();
        for key in [
            KeyW, KeyA, KeyS, KeyD, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, KeyZ, KeyX, KeyK,
            KeyJ, Enter, Space, ShiftLeft, ShiftRight,
        ] {
            keys.insert(key);
            assert_ne!(keyboard_preview(&keys, &cfg), (0, 0, 0), "{key:?}");
            keys.remove(&key);
            assert_eq!(keyboard_preview(&keys, &cfg), (0, 0, 0));
        }
        keys.extend([KeyW, ArrowRight, KeyZ, ShiftLeft]);
        assert_eq!(keyboard_preview(&keys, &cfg), (0x6000, 80, 80));
    }

    #[test]
    fn home_pad_family_and_input_tracker_drive_dynamic_glyph_sets() {
        use crate::gamepad::database::ControllerFamily as DbFamily;
        use fn64_ui::couch::InputGlyphSet;

        assert_eq!(
            resolve_home_pad_family(Some(DbFamily::ClassicSixButton), true),
            (true, ControllerFamily::ClassicSixButton)
        );
        assert_eq!(
            resolve_home_pad_family(Some(DbFamily::ShapeButtons), true),
            (true, ControllerFamily::ShapeButtons)
        );
        assert_eq!(
            resolve_home_pad_family(Some(DbFamily::StandardAbxy), true),
            (true, ControllerFamily::StandardAbxy)
        );
        assert_eq!(
            resolve_home_pad_family(Some(DbFamily::DualStickInvertedAbxy), true),
            (true, ControllerFamily::InvertedAbxy)
        );
        assert_eq!(
            resolve_home_pad_family(None, false),
            (false, ControllerFamily::Unknown)
        );

        let mut tracker = crate::game::ActiveInputDeviceTracker::default();
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);
        tracker.on_gamepad_activity(Some(DbFamily::ShapeButtons));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::ShapeButtons);
        tracker.on_keyboard_or_pointer();
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);
        tracker.on_gamepad_activity(Some(DbFamily::ClassicSixButton));
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::ClassicSixButton);
        tracker.sync_p1_family(None);
        assert_eq!(tracker.active_glyph_set(), InputGlyphSet::KeyboardMouse);
    }

    #[test]
    fn shutdown_grace_waits_for_draining_homebrew_downloads() {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _guard = SignalOnDrop(Some(tx));
            std::thread::sleep(Duration::from_millis(20));
        });
        let mut draining = vec![rx];
        let done = wait_for_draining_downloads(&mut draining, HOMEBREW_SHUTDOWN_GRACE);
        worker.join().unwrap();
        assert_eq!(done, 1);
        assert!(draining.is_empty());

        // Bounded grace never hangs if a worker does not finish in time.
        let (_held_tx, stuck_rx) = std::sync::mpsc::channel();
        let mut draining = vec![stuck_rx];
        let started = Instant::now();
        let done = wait_for_draining_downloads(&mut draining, Duration::from_millis(25));
        assert_eq!(done, 0);
        assert!(draining.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn staging_keyboard_ptt_handles_press_release_focus_loss_typing_and_l3_overlap() {
        let mut cfg = InputConfig::default();
        assert_eq!(cfg.effective_ptt_key(), Some(KeyCode::KeyV));
        let mut ptt = StagingPttState::default();

        // Suppressed when not in staging or when typing in Room Chat.
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, false, false, false),
            (false, None)
        );
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, true, false),
            (false, None)
        );
        // Suppressed when a modifier (e.g. Ctrl/Cmd+V paste) is held.
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, false, true),
            (false, None)
        );

        // Press & release in Room Staging emits true -> false cleanly.
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, false, false),
            (true, Some(true))
        );
        // Key repeat stays consumed without re-emitting.
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, false, false),
            (true, None)
        );
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, false, true, false, false),
            (true, Some(false))
        );

        // Window focus loss releases held keyboard PTT immediately.
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, false, false),
            (true, Some(true))
        );
        assert_eq!(ptt.clear(), Some(false));
        assert_eq!(ptt.clear(), None);

        // Leaving staging releases held keyboard PTT via sync_gamepad(false, _).
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, false, false),
            (true, Some(true))
        );
        assert_eq!(ptt.sync_gamepad(false, false), Some(false));

        // Simultaneous keyboard + L3 hold does not cut off until BOTH release.
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, false, false),
            (true, Some(true))
        );
        assert_eq!(ptt.sync_gamepad(true, true), None);
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, false, true, false, false),
            (true, None)
        );
        assert_eq!(ptt.sync_gamepad(true, false), Some(false));

        // Binding PTT key to an N64 control suppresses staging keyboard PTT.
        cfg.bind_key(
            crate::input_map::BindTarget::Button(crate::input_map::N64Button::A),
            KeyCode::KeyV,
        );
        assert_eq!(cfg.effective_ptt_key(), None);
        assert_eq!(
            ptt.on_key_event(&cfg, KeyCode::KeyV, true, true, false, false),
            (false, None)
        );
    }

    #[test]
    fn mod_profile_approval_honors_build_first_default_and_play_while_building_opt_in() {
        // Fresh default profile (`play_while_building = Some(false)`) and engine-unavailable
        // (`None`) both keep `build_first = true` (no forced `--no-build-first`).
        assert!(mod_profile_boot_build_first(Some(false)));
        assert!(mod_profile_boot_build_first(None));
        // Explicit opt-in `[native] play-while-building = true` skips build-first.
        assert!(!mod_profile_boot_build_first(Some(true)));
    }

    #[test]
    fn return_to_home_restores_explicit_player_id_even_if_household_active_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let household = crate::profile_paths::ProfilePaths::resolve(Some(dir.path()));
        let mut store = UserProfileStore::load(&household).expect("load household store");
        let second_id = store
            .create_profile("Player 2", crate::user_profiles::ProfileAvatar::default())
            .expect("create second player");
        assert_eq!(
            store.active_profile().id,
            crate::user_profiles::DEFAULT_PROFILE_ID
        );

        // Returning from a game pinned to `second_id` restores that player as active in Home.
        apply_requested_home_player(&mut store, Some(&second_id));
        assert_eq!(store.active_profile().id, second_id);

        // Reloading from disk reflects the restored player, and switching back to default works.
        let mut reloaded = UserProfileStore::load(&household).expect("reload store");
        assert_eq!(reloaded.active_profile().id, second_id);
        apply_requested_home_player(&mut reloaded, Some(crate::user_profiles::DEFAULT_PROFILE_ID));
        assert_eq!(
            reloaded.active_profile().id,
            crate::user_profiles::DEFAULT_PROFILE_ID
        );
    }

    #[test]
    fn scheduled_repaint_deadline_fires_when_due() {
        let base = Instant::now();
        let mut next = None;

        // Delayed repaint arms `next_repaint_at` without triggering immediate redraw.
        assert!(!schedule_frame_repaint(
            &mut next,
            base,
            false,
            Some(Duration::from_millis(250)),
        ));
        assert_eq!(next, Some(base + Duration::from_millis(250)));
        assert!(!take_due_repaint(&mut next, base + Duration::from_millis(100)));
        assert!(next.is_some());

        // Reaching deadline fires once and clears the armed timer.
        assert!(take_due_repaint(&mut next, base + Duration::from_millis(250)));
        assert!(next.is_none());
        assert!(!take_due_repaint(&mut next, base + Duration::from_millis(300)));

        // Immediate repaint clears any stale deadline and signals immediate redraw.
        assert!(!schedule_frame_repaint(
            &mut next,
            base,
            false,
            Some(Duration::from_millis(250)),
        ));
        assert!(schedule_frame_repaint(&mut next, base, true, None));
        assert!(next.is_none());
    }
}
