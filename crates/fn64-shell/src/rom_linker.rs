//! True pre-boot ROM Linker window (Opus F3).
//!
//! Runs BEFORE `boot_thread0`, `load_rom`, `set_cartridge_save`, or spawning
//! `fn64-emu` when a zero-ROM-byte linked build launches without `--rom` and
//! without a verified cached copy in `<roms_dir>/<sha256>.z64`.
//!
//! Once the player drops or enters a valid ROM, `fn64-rom-intake` normalizes,
//! verifies it against `TitleManifest::match_accepted_input`, and atomically
//! caches `<roms_dir>/<sha256>.z64` on a background worker thread so hashing
//! and fsyncing up to 64 MiB never blocks the UI event loop.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fn64_boot_harness::TitleManifest;
use fn64_rom_intake::{LinkedRomResult, RomIntakeError};
use fn64_ui::{RomLinker, RomLinkerCommand, RomLinkerSnapshot};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::present::Presenter;

/// Outcome of the pre-boot ROM Linker window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkerOutcome {
    /// ROM validated against the manifest and cached at this canonical `.z64` path.
    Linked(PathBuf),
    /// User closed the window or pressed Quit without linking.
    Quit,
    /// Unrecoverable presentation/setup failure (must exit non-zero).
    Failed(String),
}

enum LinkerEvent {
    IntakeFinished {
        source: PathBuf,
        result: Result<LinkedRomResult, RomIntakeError>,
    },
}

struct LinkerApp {
    manifest: &'static TitleManifest,
    roms_dir: PathBuf,
    proxy: EventLoopProxy<LinkerEvent>,
    linker: RomLinker,
    window: Option<Arc<Window>>,
    presenter: Option<Presenter>,
    in_flight: bool,
    status: Option<String>,
    error: Option<String>,
    outcome: LinkerOutcome,
}

impl LinkerApp {
    fn new(
        manifest: &'static TitleManifest,
        roms_dir: PathBuf,
        proxy: EventLoopProxy<LinkerEvent>,
    ) -> Self {
        Self {
            manifest,
            roms_dir,
            proxy,
            linker: RomLinker::new(),
            window: None,
            presenter: None,
            in_flight: false,
            status: None,
            error: None,
            outcome: LinkerOutcome::Quit,
        }
    }

    fn start_link(&mut self, path: PathBuf) {
        if self.in_flight {
            return;
        }
        self.in_flight = true;
        self.error = None;
        self.status = Some(format!("Checking {}…", path.display()));
        if let Some(win) = &self.window {
            win.request_redraw();
        }
        let manifest = self.manifest;
        let roms_dir = self.roms_dir.clone();
        let proxy = self.proxy.clone();
        let spawn_res = std::thread::Builder::new()
            .name("fn64-rom-intake".into())
            .spawn(move || {
                let result = fn64_rom_intake::ingest_rom_for_manifest(&path, &roms_dir, manifest);
                let _ = proxy.send_event(LinkerEvent::IntakeFinished {
                    source: path,
                    result,
                });
            });
        if let Err(err) = spawn_res {
            self.in_flight = false;
            self.status = None;
            self.error = Some(format!("failed to start ROM intake worker: {err}"));
            if let Some(win) = &self.window {
                win.request_redraw();
            }
        }
    }

    fn paint(&mut self, event_loop: &ActiveEventLoop) {
        let (Some(window), Some(presenter)) = (&self.window, &mut self.presenter) else {
            return;
        };
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        let scale = window.scale_factor() as f32;
        let snapshot = RomLinkerSnapshot {
            title: self.manifest.title,
            expected_sha256: self.manifest.normalized_rom_sha256,
            status: self.status.as_deref(),
            error: self.error.as_deref(),
        };
        let frame = self.linker.run_frame((w, h), scale, &snapshot);
        if frame.needs_immediate_repaint {
            window.request_redraw();
        }
        let prepared = self.linker.prepare_gpu_frame(
            presenter.device(),
            presenter.queue(),
            presenter.surface_texture_format(),
            frame.full_output,
            (w, h),
        );
        let linker = &mut self.linker;
        let render_res = presenter.render_with(|encoder, target, device, queue| {
            linker.encode_gpu_frame(device, queue, encoder, target, &prepared);
        });
        self.linker.finish_gpu_frame(prepared);
        if let Err(err) = render_res {
            let msg = format!("ROM linker render failed: {err}");
            eprintln!("[fn64-shell] {msg}");
            self.outcome = LinkerOutcome::Failed(msg);
            event_loop.exit();
            return;
        }
        for cmd in frame.commands {
            match cmd {
                RomLinkerCommand::LinkPath(path) => {
                    self.start_link(path);
                    return;
                }
                RomLinkerCommand::Quit => {
                    self.outcome = LinkerOutcome::Quit;
                    event_loop.exit();
                    return;
                }
            }
        }
    }
}

impl ApplicationHandler<LinkerEvent> for LinkerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(format!("{} — Link ROM", self.manifest.title))
            .with_inner_size(LogicalSize::new(680.0, 440.0))
            .with_min_inner_size(LogicalSize::new(480.0, 340.0));
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("fn64-shell: failed to create ROM linker window"),
        );
        if let Ok(identity) = crate::app_identity::linked_identity_from_manifest(self.manifest) {
            let rgba = identity.icon_rgba(crate::app_identity::ICON_SIZE);
            window.set_window_icon(Some(crate::app_identity::window_icon_from_rgba(&rgba)));
            crate::app_identity::install_platform_icon_from_rgba(&rgba);
        }
        let presenter = match Presenter::new(Arc::clone(&window), 320, 240) {
            Ok(presenter) => presenter,
            Err(err) => {
                let msg = format!("ROM linker wgpu setup failed: {err}");
                eprintln!("[fn64-shell] {msg}");
                self.outcome = LinkerOutcome::Failed(msg);
                event_loop.exit();
                return;
            }
        };
        self.linker
            .prepare_wgpu(presenter.device(), presenter.surface_texture_format());
        window.request_redraw();
        self.window = Some(window);
        self.presenter = Some(presenter);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: LinkerEvent) {
        match event {
            LinkerEvent::IntakeFinished { source, result } => {
                self.in_flight = false;
                match result {
                    Ok(linked) => {
                        println!(
                            "[fn64-shell] linked {} ({}) -> {}",
                            source.display(),
                            linked.source_order,
                            linked.cached_path.display()
                        );
                        self.outcome = LinkerOutcome::Linked(linked.cached_path);
                        event_loop.exit();
                    }
                    Err(err) => {
                        self.status = None;
                        self.error = Some(err.to_string());
                        eprintln!("[fn64-shell] ROM linker rejected {}: {err}", source.display());
                        if let Some(win) = &self.window {
                            win.request_redraw();
                        }
                    }
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let WindowEvent::ModifiersChanged(mods) = &event {
            self.linker.on_modifiers_changed(mods);
        }
        match event {
            WindowEvent::CloseRequested => {
                self.outcome = LinkerOutcome::Quit;
                event_loop.exit();
            }
            WindowEvent::DroppedFile(path) => {
                if !self.in_flight {
                    self.linker.path_input = path.display().to_string();
                    self.start_link(path);
                }
            }
            WindowEvent::Resized(size) => {
                if let Some(presenter) = &mut self.presenter {
                    presenter.resize_surface(size.width.max(1), size.height.max(1));
                }
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(KeyCode::Escape),
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } if !self.linker.wants_keyboard_input() => {
                self.outcome = LinkerOutcome::Quit;
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => {
                self.paint(event_loop);
            }
            other => {
                if let Some(win) = &self.window {
                    let scale = win.scale_factor() as f32;
                    if self.linker.on_window_event(&other, scale) {
                        win.request_redraw();
                    }
                }
            }
        }
    }
}

/// Open the pre-boot ROM Linker window and wait until the user links a
/// manifest-verified ROM or exits.
pub fn run_preboot_linker(manifest: &'static TitleManifest, roms_dir: &Path) -> LinkerOutcome {
    let event_loop = EventLoop::<LinkerEvent>::with_user_event()
        .build()
        .expect("fn64-shell: failed to create ROM linker event loop");
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut app = LinkerApp::new(manifest, roms_dir.to_path_buf(), proxy);
    if let Err(err) = event_loop.run_app(&mut app) {
        return LinkerOutcome::Failed(format!("ROM linker event loop failed: {err}"));
    }
    app.outcome
}
