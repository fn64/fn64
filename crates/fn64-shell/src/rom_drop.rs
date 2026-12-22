//! The window an unlinked build opens when no ROM was given.
//!
//! It shows `fn64-ui`'s [`Library`] and boots whatever ROM is dropped on it.
//! `fn64-abi` state and winit's event loop are both once-per-process, so
//! booting is a [`crate::relaunch`] with `--rom <path>`, exactly like the ROM
//! linker. The file is vetted here first, on a worker thread, so a file that
//! cannot boot is reported in this window instead of killing the next process.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fn64_ui::winit_input::WinitInputTranslator;
use fn64_ui::{Library, LibraryCommand, LibrarySnapshot};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::gamepad::Gamepads;
use crate::present::Presenter;

const DROP_PROMPT: &str = "Drop a .z64, .n64 or .v64 ROM on this window to play it.";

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

struct Vetted(Result<PathBuf, String>);

struct RomDropApp {
    proxy: EventLoopProxy<Vetted>,
    library: Library,
    input: WinitInputTranslator,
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
                let _ = proxy.send_event(Vetted(result));
            });
        if let Err(error) = spawned {
            self.vetting = None;
            self.error = Some(format!("cannot start the ROM check: {error}"));
        }
        self.request_redraw();
    }

    fn paint(&mut self, event_loop: &ActiveEventLoop) {
        let (Some(window), Some(presenter)) = (&self.window, &mut self.presenter) else {
            return;
        };
        let size = window.inner_size();
        let extent = (size.width.max(1), size.height.max(1));
        let snapshot = LibrarySnapshot {
            status: Some(self.vetting.as_deref().unwrap_or(DROP_PROMPT)),
            error: self.error.as_deref(),
            ..Default::default()
        };
        let frame = self
            .library
            .run_frame(extent, window.scale_factor() as f32, &snapshot);
        if frame.needs_immediate_repaint {
            window.request_redraw();
        }
        let prepared = self.library.prepare_gpu_frame(
            presenter.device(),
            presenter.queue(),
            presenter.surface_texture_format(),
            frame.full_output,
            extent,
        );
        let library = &mut self.library;
        let rendered = presenter.render_with(|encoder, target, device, queue| {
            library.encode_gpu_frame(device, queue, encoder, target, &prepared);
        });
        self.library.finish_gpu_frame(prepared);
        if let Err(error) = rendered {
            self.finish(
                event_loop,
                Outcome::Failed(format!("library render failed: {error}")),
            );
            return;
        }
        if frame.commands.contains(&LibraryCommand::Quit) {
            self.finish(event_loop, Outcome::Quit);
        }
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let attributes = Window::default_attributes()
            .with_title("fn64")
            .with_window_icon(Some(crate::app_identity::window_icon()))
            .with_inner_size(LogicalSize::new(960.0, 720.0))
            .with_min_inner_size(LogicalSize::new(480.0, 340.0));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|error| format!("cannot create the window: {error}"))?,
        );
        crate::app_identity::install_platform_application_icon();
        let presenter = Presenter::new(Arc::clone(&window), 320, 240)
            .map_err(|error| format!("cannot create the presentation surface: {error}"))?;
        self.library
            .prepare_wgpu(presenter.device(), presenter.surface_texture_format());
        window.request_redraw();
        println!("[fn64-shell] no ROM given -- {DROP_PROMPT}");
        self.window = Some(window);
        self.presenter = Some(presenter);
        Ok(())
    }
}

impl ApplicationHandler<Vetted> for RomDropApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            if let Err(error) = self.open_window(event_loop) {
                self.finish(event_loop, Outcome::Failed(error));
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, Vetted(result): Vetted) {
        self.vetting = None;
        match result {
            Ok(path) => self.finish(event_loop, Outcome::Boot(path)),
            Err(error) => {
                eprintln!("[fn64-shell] dropped file rejected: {error}");
                self.error = Some(error);
                self.request_redraw();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested
            | WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(KeyCode::Escape),
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } => self.finish(event_loop, Outcome::Quit),
            WindowEvent::DroppedFile(path) => self.vet(path),
            WindowEvent::Resized(size) => {
                if let Some(presenter) = &mut self.presenter {
                    presenter.resize_surface(size.width.max(1), size.height.max(1));
                }
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => self.paint(event_loop),
            other => {
                let Some(window) = &self.window else { return };
                let mut events = Vec::new();
                self.input
                    .translate(&other, window.scale_factor() as f32, true, &mut events);
                if !events.is_empty() {
                    for event in events {
                        self.library.push_event(event);
                    }
                    window.request_redraw();
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.gamepads.poll();
        let mut consumed = false;
        for event in self.gamepads.poll_ui_nav(Instant::now(), true) {
            consumed |= self.library.handle_gamepad_nav(event);
        }
        if consumed {
            self.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + GAMEPAD_POLL));
    }
}

/// Run the window, then relaunch into the chosen ROM or exit the process.
pub fn run() -> ! {
    let event_loop = EventLoop::<Vetted>::with_user_event()
        .build()
        .expect("fn64-shell: failed to build winit event loop");
    let mut app = RomDropApp {
        proxy: event_loop.create_proxy(),
        library: Library::new(),
        input: WinitInputTranslator::new(),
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
