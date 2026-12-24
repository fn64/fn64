//! The window an unlinked build opens when no ROM was given.
//!
//! It shows `fn64-ui`'s Couch Console ([`CouchUi::run_home`]) and boots a ROM
//! dropped on it, picked in the file dialog, or played from the shelf.
//! `fn64-abi` state and winit's event loop are both once-per-process, so
//! booting is a [`crate::relaunch`] with `--rom <path>`, exactly like the ROM
//! linker. That relaunch enters the ROM's native build if one is cached.
//! Several ROMs or a folder dropped at once are not a request to play: they
//! join the shelf, whose games are compiled in the background
//! ([`crate::aot_manager`]).
//! In an online room this window stays open instead: it owns the relay
//! connection and the chat, and runs each match as a child process
//! ([`crate::room_games`]), so a crashed game leaves the room intact.
//! A file to boot is vetted here first, on a worker thread, so a file that
//! cannot boot is reported in this window instead of killing the next process.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fn64_net::room::{
    GameRef, Invite, MatchPhase, MemberName, RomStatus, RoomClient, RoomCommand, RoomConfig,
    RoomStatus, RoomTarget,
};
use fn64_ui::couch::{
    CouchCommand, CouchGame, CouchHomeSnapshot, CouchPort, CouchUi, HomeTab, PortOccupant,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::aot_manager::{AotManager, Phase};
use crate::aot_policy::Play;
use crate::cli::Knobs;
use crate::gamepad::Gamepads;
use crate::present::Presenter;
use crate::cli::ConfigLocation;
use crate::profile_paths::ProfilePaths;
use crate::rom_shelf::ShelfRom;
use crate::room_games::{KnownGames, ShellGames};
use crate::room_ui::{RoomScreen, room_command};
use crate::save_file::save_path_for_sha;
use crate::save_lock::{in_use, IN_USE};

/// gilrs is not a winit event source, so an idle window wakes to poll it.
const GAMEPAD_POLL: Duration = Duration::from_millis(32);

/// Check that `path` holds a ROM this build can boot, and return the absolute
/// path to relaunch with and the game's SHA-256.
pub fn vet_rom(path: &Path) -> Result<(PathBuf, String), String> {
    let describe = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
    let image = fn64_rom_intake::ingest_rom_file(path).map_err(|error| describe(&error))?;
    fn64_session::PreparedRom::discover(&image.bytes, Default::default())
        .map_err(|error| describe(&error))?;
    let path = std::path::absolute(path).map_err(|error| describe(&error))?;
    Ok((path, image.sha256))
}

/// The ROM to start, unless another window plays it.
fn free_to_play(game: (PathBuf, String), saves: &Path) -> Result<PathBuf, String> {
    let (rom, sha256) = game;
    if in_use(&save_path_for_sha(saves, &sha256)) {
        return Err(IN_USE.to_owned());
    }
    Ok(rom)
}

enum Outcome {
    Quit,
    Boot(PathBuf),
    Failed(String),
}

enum Wake {
    Vetted(Result<PathBuf, String>),
    /// The file dialog closed; `None` is a cancel.
    Picked(Result<Option<PathBuf>, String>),
    /// A native build moved on.
    NativePhase,
    /// The room changed, or closed.
    Room,
    /// A game to host was hashed.
    Identified {
        game: Result<GameRef, String>,
        private: bool,
    },
    /// The library search for the room's game finished.
    Searched {
        rom_sha256: [u8; 32],
        status: RomStatus,
    },
}

const LEAVE_THE_ROOM: &str = "Leave the room to play on your own.";

/// What a solo game that passed its check does now, or why it does not start.
///
/// The interleaving closed here: the player starts a game, joins a room while
/// a large ROM is still being checked, and the check ends during the match.
/// Booting would drop the room and stop its game.
fn vetted(rom: PathBuf, in_room: bool) -> Result<Outcome, &'static str> {
    if in_room {
        return Err(LEAVE_THE_ROOM);
    }
    Ok(Outcome::Boot(rom))
}

/// The room this window is in, and what it did about the room's game.
struct Room {
    client: RoomClient,
    /// The game last searched for, so each is searched for once.
    searched: Option<[u8; 32]>,
}

#[cfg(any(test, windows))]
mod windows_picker;
#[cfg(windows)]
use windows_picker::pick_rom;

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_rom() -> Result<Option<PathBuf>, String> {
    Err("No file dialog on this platform: drop a ROM on the window.".to_owned())
}

/// The platform's own file dialog, run off the event loop.
#[cfg(target_os = "macos")]
fn pick_rom() -> Result<Option<PathBuf>, String> {
    let output = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "POSIX path of (choose file with prompt \"Choose a Nintendo 64 ROM\")",
        ])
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

struct RomDropApp {
    paths: ProfilePaths,
    native: AotManager,
    proxy: EventLoopProxy<Wake>,
    couch: CouchUi,
    shelf: Vec<ShelfRom>,
    shelf_ids: Vec<String>,
    status: Option<String>,
    picking: bool,
    gamepads: Gamepads,
    window: Option<Arc<Window>>,
    presenter: Option<Presenter>,
    vetting: Option<String>,
    error: Option<String>,
    outcome: Outcome,
    relay_url: String,
    config: ConfigLocation,
    room: Option<Room>,
    known: KnownGames,
    player_name: Option<MemberName>,
    /// Command (macOS) or Control is down.
    shortcut_held: bool,
}

impl RomDropApp {
    fn finish(&mut self, event_loop: &ActiveEventLoop, outcome: Outcome) {
        self.outcome = outcome;
        event_loop.exit();
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn vet(&mut self, path: PathBuf) {
        if self.vetting.is_some() {
            return;
        }
        self.error = None;
        self.status = None;
        self.vetting = Some(format!("Checking {}…", path.display()));
        let (proxy, saves) = (self.proxy.clone(), self.paths.saves_dir().to_owned());
        let spawned = std::thread::Builder::new()
            .name("fn64-rom-vet".into())
            .spawn(move || {
                // Discovery must not strand the window in "Checking…" if an
                // unusual image trips one of its invariants.
                let result = std::panic::catch_unwind(|| vet_rom(&path))
                    .unwrap_or_else(|_| Err(format!("{}: ROM discovery failed", path.display())))
                    .and_then(|game| free_to_play(game, &saves));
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
                self.vet(roms.remove(0));
                return;
            }
            ([only], 0) if only.is_dir() => {
                self.error = Some(format!("No ROMs in {}.", only.display()));
            }
            (_, 0) => {
                self.error = Some("Not a ROM: use a .z64, .n64, or .v64 file.".to_owned());
            }
            (_, count) => {
                self.error = crate::rom_shelf::add(&self.paths, &drops)
                    .err()
                    .map(|error| format!("cannot remember the added ROMs: {error}"));
                self.refresh_shelf();
                self.status = Some(if self.native.may_build_automatically() {
                    format!("Added {count} ROMs. Building their native versions in the background.")
                } else {
                    format!("Added {count} ROMs.")
                });
            }
        }
        self.request_redraw();
    }

    fn refresh_shelf(&mut self) {
        self.shelf = crate::rom_shelf::discover(&self.paths);
        self.shelf_ids = shelf_ids(&self.shelf);
        self.native.shelve(crate::rom_shelf::build_candidates(&self.paths));
        if let Some(room) = &mut self.room {
            room.searched = None;
        }
        self.follow_room();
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

    fn shelf_path(&self, id: &str) -> Option<PathBuf> {
        let index = self.shelf_ids.iter().position(|known| known == id)?;
        Some(self.shelf[index].path.clone())
    }

    fn open_dialog(&mut self) {
        if self.picking {
            return;
        }
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("fn64-rom-pick".into())
            .spawn(move || {
                let _ = proxy.send_event(Wake::Picked(pick_rom()));
            });
        match spawned {
            Ok(_) => self.picking = true,
            Err(error) => self.error = Some(format!("cannot open the file dialog: {error}")),
        }
    }

    fn apply(&mut self, command: CouchCommand) {
        match command {
            CouchCommand::CompileNative { id } => {
                let rom = self.shelf_path(&id);
                self.compile(rom.into_iter().collect());
            }
            CouchCommand::StopNative { id } => {
                if let Some(rom) = self.shelf_path(&id) {
                    self.native.stop(&rom);
                }
            }
            CouchCommand::ChooseEngine { id, mode } => {
                if let Some(rom) = self.shelf_path(&id) {
                    if let Err(error) = self.native.prefer(&rom, mode) {
                        self.error = Some(error);
                    }
                }
            }
            CouchCommand::CompileAllNative => {
                let roms = self
                    .shelf
                    .iter()
                    .map(|rom| rom.path.clone())
                    .filter(|rom| self.native.phase(rom) == Some(Phase::InstantReady))
                    .collect();
                self.compile(roms);
            }
            CouchCommand::SetAutomaticNative(on) => self.set_automatic_native(on),
            CouchCommand::Play { .. } if self.room.is_some() => {
                self.status = Some(LEAVE_THE_ROOM.to_owned());
            }
            CouchCommand::Play { id } => {
                if let Some(path) = self.shelf_path(&id) {
                    self.vet(path);
                }
            }
            CouchCommand::OpenRomDialog => self.open_dialog(),
            CouchCommand::HostOnline { id, private } => {
                if let Some(path) = self.shelf_path(&id) {
                    self.identify(path, private);
                }
            }
            CouchCommand::JoinRoom { code } => match Invite::parse(&code) {
                Some(invite) => self.enter_room(RoomTarget::Join(invite)),
                None => self.error = Some("That is not a room code or room link.".to_owned()),
            },
            CouchCommand::CopyRoomLink | CouchCommand::InvitePort { .. } => self.copy_invite(),
            CouchCommand::SetPlayerName(name) => {
                self.player_name = MemberName::new(&name);
                if let Err(error) = save_player_name(&self.paths, self.player_name.as_ref()) {
                    eprintln!("[fn64-shell] cannot remember your name: {error}");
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

    fn identify(&mut self, rom: PathBuf, private: bool) {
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
        self.vetting = Some(format!("Checking {}…", rom.display()));
        let title = rom
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let known = self.known.clone();
        self.spawn("fn64-rom-identify", move || {
            let game = std::panic::catch_unwind(|| vet_rom(&rom))
                .unwrap_or_else(|_| Err(format!("{}: ROM discovery failed", rom.display())))
                .and_then(|(rom, _)| {
                    crate::room_games::identify(&rom, &title, &known)
                        .map_err(|error| format!("{}: {error}", rom.display()))
                });
            Wake::Identified { game, private }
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
    fn host(&mut self, game: GameRef, private: bool) {
        if self.room.is_none() {
            self.enter_room(RoomTarget::Create { private });
        }
        let Some(room) = &mut self.room else {
            return;
        };
        let rom_sha256 = game.rom_sha256.0;
        room.searched = Some(rom_sha256);
        room.client.command(RoomCommand::SelectGame(game));
        room.client.set_rom_status(rom_sha256, RomStatus::HasGame);
        self.couch.select_home_tab(HomeTab::Multiplayer);
    }

    fn enter_room(&mut self, target: RoomTarget) {
        self.error = None;
        self.status = None;
        let config = RoomConfig {
            relay_url: self.relay_url.clone(),
            target,
            name: self.player_name.clone(),
        };
        let games = ShellGames::new(self.paths.clone(), self.config.clone(), self.known.clone());
        let proxy = std::sync::Mutex::new(self.proxy.clone());
        let changed = move || {
            let _ = proxy
                .lock()
                .expect("event-loop proxy poisoned")
                .send_event(Wake::Room);
        };
        match RoomClient::open(config, Box::new(games), changed) {
            Ok(client) => {
                self.room = Some(Room {
                    client,
                    searched: None,
                });
                self.couch.select_home_tab(HomeTab::Multiplayer);
            }
            Err(error) => self.error = Some(format!("cannot open a room: {error}")),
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

    /// Catch up with the room: its closing, its game, and its matches.
    fn follow_room(&mut self) {
        let Some(room) = &mut self.room else {
            return;
        };
        let view = room.client.view();
        if let RoomStatus::Closed(reason) = &view.status {
            self.error = Some(reason.clone());
            self.room = None;
            self.set_match_running(false);
            return;
        }
        if let Some(game) = view.game.clone() {
            let rom_sha256 = game.rom_sha256.0;
            if room.searched.replace(rom_sha256) != Some(rom_sha256) {
                let roms: Vec<PathBuf> = self.shelf.iter().map(|rom| rom.path.clone()).collect();
                let known = self.known.clone();
                self.spawn("fn64-rom-search", move || Wake::Searched {
                    rom_sha256,
                    status: crate::room_games::find(&game, &roms, &known),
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
            .map(|rom| self.native.phase(&rom.path))
            .collect();
        let games: Vec<CouchGame<'_>> = self
            .shelf
            .iter()
            .zip(&self.shelf_ids)
            .zip(&phases)
            .map(|((rom, id), phase)| CouchGame {
                id,
                title: &rom.title,
                detail: Some(rom.detail()),
                content_hash: "",
                native: phase.as_ref().map(Phase::to_ui).unwrap_or_default(),
            })
            .collect();
        let view = self.room.as_ref().map(|room| room.client.view());
        let connecting = view
            .as_ref()
            .is_some_and(|view| view.status == RoomStatus::Connecting);
        let screen = view.filter(|view| view.is_open()).map(RoomScreen::new);
        let members = screen.as_ref().map(RoomScreen::members).unwrap_or_default();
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
        let snapshot = CouchHomeSnapshot {
            games: &games,
            automatic_native: self.native.automatic(),
            ports: screen.as_ref().map_or_else(local, RoomScreen::ports),
            controller: controller.as_deref(),
            room: screen.as_ref().map(|screen| screen.info(&members)),
            chat: &chat,
            status: self
                .vetting
                .as_deref()
                .or(connecting.then_some("Connecting to the relay…"))
                .or(self.status.as_deref()),
            error: self.error.as_deref(),
        };
        let frame = self
            .couch
            .run_home(extent, window.scale_factor() as f32, &snapshot);
        if frame.needs_immediate_repaint {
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
        let mut drops = Vec::new();
        for command in frame.commands {
            match command {
                CouchCommand::RomDropped(path) | CouchCommand::PathDropped(path) => {
                    drops.push(path);
                }
                command => self.apply(command),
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
        window.request_redraw();
        println!("[fn64-shell] no ROM given -- drop a .z64, .n64 or .v64 ROM on the window");
        self.window = Some(window);
        self.presenter = Some(presenter);
        Ok(())
    }
}

impl ApplicationHandler<Wake> for RomDropApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            if let Err(error) = self.open_window(event_loop) {
                self.finish(event_loop, Outcome::Failed(error));
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, wake: Wake) {
        match wake {
            Wake::Vetted(Ok(path)) => {
                self.vetting = None;
                match vetted(path, self.room.is_some()) {
                    Ok(outcome) => self.finish(event_loop, outcome),
                    Err(status) => {
                        self.status = Some(status.to_owned());
                        self.request_redraw();
                    }
                }
            }
            Wake::Vetted(Err(error)) => {
                #[cfg(windows)]
                crate::windows_startup::rom_rejected();
                eprintln!("[fn64-shell] ROM rejected: {error}");
                self.vetting = None;
                self.error = Some(error);
                self.request_redraw();
            }
            Wake::NativePhase => self.request_redraw(),
            Wake::Room => {
                self.follow_room();
                self.request_redraw();
            }
            Wake::Identified { game, private } => {
                self.vetting = None;
                match game {
                    Ok(game) => self.host(game, private),
                    Err(error) => self.error = Some(error),
                }
                self.request_redraw();
            }
            Wake::Searched { rom_sha256, status } => {
                if let Some(room) = &self.room {
                    room.client.set_rom_status(rom_sha256, status);
                }
            }
            Wake::Picked(picked) => {
                self.picking = false;
                match picked {
                    // `take_drops` boots a lone ROM, or shelves it in a room.
                    Ok(Some(path)) => self.take_drops(vec![path]),
                    Ok(None) => {}
                    Err(error) => self.error = Some(error),
                }
                self.request_redraw();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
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
                if let Some(window) = &self.window {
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
            } if self.shortcut_held && self.couch.wants_keyboard_input() => {
                match crate::clipboard::paste() {
                    Ok(text) => self.couch.push_event(egui::Event::Paste(text)),
                    Err(error) => eprintln!("[fn64-shell] cannot paste: {error}"),
                }
                self.request_redraw();
            }
            other => {
                if other == WindowEvent::Focused(true) {
                    // A game started elsewhere may have been played and be
                    // building since.
                    self.refresh_shelf();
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
                // One stray key must not end the room for everyone in it.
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
        let mut consumed = false;
        for event in self.gamepads.poll_ui_nav(Instant::now(), true) {
            consumed |= self.couch.handle_gamepad_nav(event);
        }
        if consumed {
            self.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + GAMEPAD_POLL));
    }
}

/// Paths, so a game keeps its identity and selection when the shelf reorders.
fn shelf_ids(shelf: &[ShelfRom]) -> Vec<String> {
    shelf
        .iter()
        .map(|rom| rom.path.to_string_lossy().into_owned())
        .collect()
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

fn player_name_file(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("player-name.txt")
}

fn load_player_name(paths: &ProfilePaths) -> Option<MemberName> {
    MemberName::new(&std::fs::read_to_string(player_name_file(paths)).ok()?)
}

fn save_player_name(paths: &ProfilePaths, name: Option<&MemberName>) -> std::io::Result<()> {
    let file = player_name_file(paths);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(file, name.map_or("", MemberName::as_str))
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

/// Run the window, then relaunch into the chosen ROM or exit the process.
pub fn run(knobs: &Knobs) -> ! {
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .expect("fn64-shell: failed to build winit event loop");
    let proxy = event_loop.create_proxy();
    let paths = open_profile(knobs);
    let player_name = load_player_name(&paths);
    let mut couch = CouchUi::new();
    couch.set_player_name(player_name.as_ref().map_or("", MemberName::as_str));
    let mut app = RomDropApp {
        native: native_builds(&paths, knobs, &proxy),
        paths,
        proxy,
        couch,
        shelf: Vec::new(),
        shelf_ids: Vec::new(),
        status: None,
        picking: false,
        gamepads: Gamepads::new(),
        window: None,
        presenter: None,
        vetting: None,
        error: None,
        outcome: Outcome::Quit,
        relay_url: knobs.netplay_relay_url.clone(),
        config: knobs.config_location(),
        room: None,
        known: KnownGames::default(),
        player_name,
        shortcut_held: false,
    };
    app.refresh_shelf();
    resume_unfinished_builds(&app.native, &app.paths);
    if let Err(error) = event_loop.run_app(&mut app) {
        app.outcome = Outcome::Failed(format!("event loop error: {error}"));
    }
    // Leaves the room and stops a running match; `process::exit` would not.
    app.room = None;
    // The game about to start gets the CPU. Automatic builds need no record:
    // whichever process next hosts builds finds them again.
    let unfinished = app.native.shutdown();
    if let Err(error) = crate::rom_shelf::save_unfinished_builds(&app.paths, &unfinished) {
        eprintln!("[fn64-shell] cannot record unfinished native builds: {error}");
    }
    match app.outcome {
        Outcome::Quit => std::process::exit(0),
        Outcome::Boot(path) => {
            let error = crate::relaunch::start_players_game(&path);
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

    /// Joining is possible during the check, and the check ends in a message
    /// that is handled later. Only what holds then may decide.
    #[test]
    fn a_solo_game_checked_before_joining_a_room_does_not_leave_it() {
        let rom = || PathBuf::from("game.z64");
        assert!(matches!(vetted(rom(), false), Ok(Outcome::Boot(path)) if path == rom()));
        assert_eq!(vetted(rom(), true).err(), Some(LEAVE_THE_ROOM));
    }

    #[test]
    fn a_game_that_another_window_plays_does_not_start_from_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let saves = dir.path().join("saves");
        let [played, another] = ["a", "b"].map(|digit| digit.repeat(64));
        let start = |game: &String| free_to_play(("game.z64".into(), game.clone()), &saves);
        assert_eq!(start(&played), Ok("game.z64".into()));
        assert!(!saves.exists(), "asking makes no folder");
        let save = save_path_for_sha(&saves, &played);
        let _lock = crate::save_lock::SaveLock::acquire(&save).unwrap();
        assert_eq!(start(&played), Err(IN_USE.to_owned()));
        assert_eq!(start(&another), Ok("game.z64".into()));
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
}
