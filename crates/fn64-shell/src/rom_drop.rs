//! The window an unlinked build opens when no ROM was given.
//!
//! It shows `fn64-ui`'s Couch Console ([`CouchUi::run_home`]) and boots a ROM
//! dropped on it, picked in the file dialog, or played from the shelf.
//! `fn64-abi` state and winit's event loop are both once-per-process, so
//! booting is a [`crate::relaunch`] with `--rom <path>`, exactly like the ROM
//! linker. The file is vetted here first, on a worker thread, so a file that
//! cannot boot is reported in this window instead of killing the next process.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fn64_ui::couch::{
    CouchCommand, CouchGame, CouchHomeSnapshot, CouchPort, CouchUi, PortOccupant,
};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::gamepad::Gamepads;
use crate::present::Presenter;
use crate::profile_paths::ProfilePaths;
use crate::rom_shelf::ShelfRom;

/// gilrs is not a winit event source, so an idle window wakes to poll it.
const GAMEPAD_POLL: Duration = Duration::from_millis(32);

/// Check that `path` holds a ROM this build can boot, and return the absolute
/// path to relaunch with.
pub fn vet_rom(path: &Path) -> Result<PathBuf, String> {
    let describe = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
    let image = fn64_rom_intake::ingest_rom_file(path).map_err(|error| describe(&error))?;
    fn64_session::PreparedRom::discover(&image.bytes, Default::default())
        .map_err(|error| describe(&error))?;
    std::path::absolute(path).map_err(|error| describe(&error))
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
}

/// The platform's own file dialog, run off the event loop.
fn pick_rom() -> Result<Option<PathBuf>, String> {
    if !cfg!(target_os = "macos") {
        return Err("No file dialog on this platform: drop a ROM on the window.".to_owned());
    }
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
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("fn64-rom-vet".into())
            .spawn(move || {
                // Discovery must not strand the window in "Checking…" if an
                // unusual image trips one of its invariants.
                let result = std::panic::catch_unwind(|| vet_rom(&path))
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
            CouchCommand::RomDropped(path) => self.vet(path),
            CouchCommand::Play { id } => {
                let path = id
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| self.shelf.get(index))
                    .map(|rom| rom.path.clone());
                if let Some(path) = path {
                    self.vet(path);
                }
            }
            CouchCommand::OpenRomDialog => self.open_dialog(),
            CouchCommand::HostOnline { .. }
            | CouchCommand::JoinRoom { .. }
            | CouchCommand::CopyRoomLink
            | CouchCommand::InvitePort { .. } => {
                self.status = Some("Online play is not available yet.".to_owned());
            }
            // In-game drawer commands.
            _ => return,
        }
        self.request_redraw();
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
        let games: Vec<CouchGame<'_>> = self
            .shelf
            .iter()
            .zip(&self.shelf_ids)
            .map(|(rom, id)| CouchGame {
                id,
                title: &rom.title,
                detail: Some(rom.detail),
                content_hash: "",
            })
            .collect();
        let snapshot = CouchHomeSnapshot {
            games: &games,
            ports: std::array::from_fn(|port| {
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
            }),
            controller: controller.as_deref(),
            room: None,
            status: self.vetting.as_deref().or(self.status.as_deref()),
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
        for command in frame.commands {
            self.apply(command);
        }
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
            Wake::Vetted(Ok(path)) => self.finish(event_loop, Outcome::Boot(path)),
            Wake::Vetted(Err(error)) => {
                eprintln!("[fn64-shell] ROM rejected: {error}");
                self.vetting = None;
                self.error = Some(error);
                self.request_redraw();
            }
            Wake::Picked(picked) => {
                self.picking = false;
                match picked {
                    Ok(Some(path)) => self.vet(path),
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
            other => {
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
                if escape && !consumed {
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

/// Run the window, then relaunch into the chosen ROM or exit the process.
pub fn run(paths: ProfilePaths) -> ! {
    let shelf = crate::rom_shelf::discover(&paths);
    let shelf_ids = (0..shelf.len()).map(|index| index.to_string()).collect();
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .expect("fn64-shell: failed to build winit event loop");
    let mut app = RomDropApp {
        proxy: event_loop.create_proxy(),
        couch: CouchUi::new(),
        shelf,
        shelf_ids,
        status: None,
        picking: false,
        gamepads: Gamepads::new(),
        window: None,
        presenter: None,
        vetting: None,
        error: None,
        outcome: Outcome::Quit,
    };
    if let Err(error) = event_loop.run_app(&mut app) {
        app.outcome = Outcome::Failed(format!("event loop error: {error}"));
    }
    match app.outcome {
        Outcome::Quit => std::process::exit(0),
        Outcome::Boot(path) => {
            let error = crate::relaunch::relaunch_process(Some(&path));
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
