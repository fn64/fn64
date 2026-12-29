//! Content-free demo mode: the real window, overlay, and input stack driven by
//! a synthetic RDRAM framebuffer instead of a booted game.
//!
//! Why this exists: the shell links its game at BUILD time from
//! `RECOMPILED_DIR`/`ROM` (see `build.rs`), so a checkout without a ROM could
//! not open the window at all — it printed intake instructions and exited. That
//! made every UI change unverifiable without game content, which
//! `AGENTS.md` keeps out of git by design.
//!
//! This module supplies the one thing the game supplied: bytes in RDRAM. It
//! writes N64-native RGBA5551 into a real `RdramViewMut` and hands it to the
//! same `framebuffer::rgba5551_to_rgba8888` the game path uses, so the
//! conversion, window, and overlay code under test are the production ones. It
//! is NOT an emulator, a stub renderer, or a second UI: everything below the
//! byte source is unchanged.
//!
//! What it therefore CANNOT tell you: whether a real game renders correctly.
//! It exercises the presentation path, not the runtime. A green demo is
//! evidence the UI stack works, never evidence a ROM boots.
//!
//! ponytail: synthetic pattern generator, not a recorded frame dump. A dump
//! would be more faithful but needs game content in git; swap the pattern for
//! a loaded capture if a real frame is ever needed and licensable.

use crate::framebuffer::{self, FB_HEIGHT, FB_WIDTH};
use crate::gamepad::Gamepads;
use crate::input_map::{InputConfig, PadState};
use crate::overlay::{
    ControllerVisualizerState, InputVisualizerPosition, InputVisualizerSnapshot, Overlay,
};
use std::sync::Arc;

use crate::present::Presenter;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::KeyCode;
use winit::window::{Window, WindowId};

/// One RGBA5551 pixel, N64 layout: `RRRRRGGG GGBBBBB1`.
fn rgba5551(r: u8, g: u8, b: u8) -> u16 {
    let r = (r >> 3) as u16;
    let g = (g >> 3) as u16;
    let b = (b >> 3) as u16;
    (r << 11) | (g << 6) | (b << 1) | 1
}

/// Paint one synthetic field into a guest-endian RDRAM framebuffer.
///
/// The pattern is chosen so a human can see at a glance whether the
/// presentation path is intact: colour bars prove channel order and the 5-bit
/// quantisation, the moving bar proves frames actually advance, and the corner
/// markers prove no row/column is being dropped by the stride math.
pub fn paint_field(rdram: &mut [u8], frame: u64) {
    let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
    // The framebuffer lives at RDRAM offset 0 for the demo; a real game's VI
    // origin is wherever it programmed, which is exactly what the game path
    // passes through instead.
    for y in 0..FB_HEIGHT {
        for x in 0..FB_WIDTH {
            // Eight vertical colour bars across the width.
            let bar = (x * 8) / FB_WIDTH;
            let (r, g, b) = match bar {
                0 => (255, 255, 255),
                1 => (255, 255, 0),
                2 => (0, 255, 255),
                3 => (0, 255, 0),
                4 => (255, 0, 255),
                5 => (255, 0, 0),
                6 => (0, 0, 255),
                _ => (0, 0, 0),
            };
            // A vertical bar sweeping left-to-right: motion, so a frozen frame
            // is visibly distinct from a live one.
            let sweep = ((frame as usize) * 2) % FB_WIDTH;
            let on_sweep = x.abs_diff(sweep) < 3;
            // Gradient down the field so vertical stride errors show up.
            let shade = ((y * 255) / FB_HEIGHT) as u8;
            let px = if on_sweep {
                rgba5551(255, 255, 255)
            } else {
                rgba5551(
                    r.min(shade.max(32)),
                    g.min(shade.max(32)),
                    b.min(shade.max(32)),
                )
            };
            // Corner markers: 4x4 red squares, one per corner.
            let corner = !(4..FB_WIDTH - 4).contains(&x) && !(4..FB_HEIGHT - 4).contains(&y);
            let px = if corner { rgba5551(255, 0, 0) } else { px };

            let offset = (y * FB_WIDTH + x) * 2;
            view.write_u16(fn64_runtime::RdramAddr::from_offset(offset as u32), px);
        }
    }
}

struct Demo {
    window: Option<Arc<Window>>,
    presenter: Option<Presenter>,
    frame_presenter: Option<crate::zoom_fill::FramePresenter>,
    overlay: Overlay,
    settings_only: bool,
    /// The settings the overlay edits. Real `InputConfig`, so the demo
    /// exercises the production settings UI rather than a mock panel.
    config: InputConfig,
    /// Live keyboard N64 pad state so `--demo --input-overlay true` animates
    /// real key presses alongside connected gamepads.
    pad: PadState,
    /// Standalone settings load the saved preferences. Demo preferences are transient.
    video: crate::video_config::VideoConfig,
    audio: crate::audio_config::AudioConfig,
    /// The overlay's rebind UI reads live pad state; empty without a
    /// controller, which is a valid state rather than a special demo case.
    gamepads: Gamepads,
    /// Opt-in Flight Recorder session when `--debug-ui` or `--record-flight` is active.
    flight_recorder: Option<crate::flight_recorder::FlightRecorderSession>,
    rdram: Vec<u8>,
    rgba: Vec<u8>,
    frame: u64,
    /// Exit after this many frames when set, so the demo is runnable headlessly
    /// in CI as well as interactively.
    max_frames: Option<u64>,
}

impl ApplicationHandler for Demo {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Same 2x as the game path, deliberately: the demo mirrors production
        // window geometry so a layout problem seen here is a real one there.
        let size = LogicalSize::new((FB_WIDTH * 2) as f64, (FB_HEIGHT * 2) as f64);
        let attrs = Window::default_attributes()
            .with_title(if self.settings_only {
                "fn64 Settings"
            } else {
                "fn64 -- UI demo (no game linked)"
            })
            .with_window_icon(Some(crate::app_identity::window_icon()))
            .with_inner_size(size)
            .with_min_inner_size(LogicalSize::new(FB_WIDTH as f64, FB_HEIGHT as f64));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("[fn64-demo] failed to create window: {e}");
                event_loop.exit();
                return;
            }
        };
        crate::app_identity::install_platform_application_icon();
        let win_size = window.inner_size();
        match Presenter::new(Arc::clone(&window), FB_WIDTH as u32, FB_HEIGHT as u32) {
            Ok(px) => {
                self.overlay.prepare(&px);
                self.presenter = Some(px);
                window.request_redraw();
                self.window = Some(window);
                println!(
                    "[fn64-demo] window opened ({}x{})",
                    win_size.width, win_size.height
                );
            }
            Err(e) => {
                eprintln!("[fn64-demo] failed to create the presentation surface: {e}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let Some(window) = self.window.as_ref() {
            self.overlay
                .on_window_event(&event, window.scale_factor() as f32, false);
        }
        match event {
            WindowEvent::CloseRequested => {
                println!("[fn64-demo] window close requested -- exiting");
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                if let Some(px) = self.presenter.as_mut() {
                    px.resize_surface(new_size.width, new_size.height);
                }
            }
            WindowEvent::Focused(false) => {
                self.pad.clear();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.pad.sync_modifiers(&self.config, modifiers.into());
            }
            // F1 opens/closes the settings overlay, Escape closes it --
            // the same bindings as the game path (`main.rs`), so the demo
            // teaches the real shortcuts rather than demo-only ones.
            WindowEvent::KeyboardInput { event, .. } => {
                if event.repeat {
                    return;
                }
                let pressed = event.state == ElementState::Pressed;
                let Some(code) =
                    crate::overlay::resolve_shell_key(event.physical_key, &event.logical_key)
                else {
                    return;
                };
                if !pressed {
                    if !self.overlay.open {
                        self.pad.apply(&self.config, code, false);
                    }
                    return;
                }
                if self.settings_only && self.overlay.open {
                    let tab = match code {
                        KeyCode::F1 => Some(crate::overlay::Tab::Input),
                        KeyCode::F2 => Some(crate::overlay::Tab::Video),
                        KeyCode::F3 => Some(crate::overlay::Tab::Audio),
                        _ => None,
                    };
                    if let Some(tab) = tab {
                        self.overlay.select_tab(tab);
                        return;
                    }
                }
                if code == KeyCode::F1 {
                    self.overlay.toggle();
                    if self.overlay.open {
                        self.pad.clear();
                    }
                    println!(
                        "[fn64-demo] settings overlay {}",
                        if self.overlay.open {
                            "opened"
                        } else {
                            "closed"
                        }
                    );
                    return;
                }
                if self.overlay.open {
                    if code == KeyCode::Escape {
                        // Armed capture? Cancel it. Otherwise close. Same
                        // precedence as the game path, or Escape would abandon
                        // a rebind AND shut the panel in one press.
                        if self.overlay.capture.is_some() {
                            self.overlay.capture = None;
                        } else {
                            self.overlay.toggle();
                            println!("[fn64-demo] settings overlay closed");
                        }
                        return;
                    }
                    // Feed the armed rebind. Without this the panel advertises
                    // "press a key to bind" and silently ignores every press.
                    self.overlay.apply_key_capture(&mut self.config, code);
                } else {
                    self.pad.apply(&self.config, code, true);
                }
            }
            WindowEvent::RedrawRequested => {
                paint_field(&mut self.rdram, self.frame);
                framebuffer::rgba5551_to_rgba8888(
                    fn64_runtime::RdramView::from_storage(&self.rdram),
                    fn64_runtime::RdramAddr::from_offset(0),
                    FB_WIDTH,
                    FB_WIDTH,
                    FB_HEIGHT,
                    &mut self.rgba,
                );
                if let Some(px) = self.presenter.as_mut() {
                    px.frame_mut().copy_from_slice(&self.rgba);
                }
                // Same branch the game path takes: the overlay composites over
                // the presented field, so an open overlay renders through
                // egui instead of the plain blit.
                let frame_presenter = self.frame_presenter.get_or_insert_with(|| {
                    crate::zoom_fill::FramePresenter::new(
                        self.presenter.as_ref().expect("checked above"),
                    )
                });
                let render_result = if self.overlay.open || self.video.input_overlay_visible() {
                    let window = self
                        .window
                        .as_ref()
                        .expect("window exists with a presenter");
                    let debug = self
                        .flight_recorder
                        .as_ref()
                        .map(|fr| fr.debug_snapshot("demo-synthetic"));
                    let input_visualizer = self.video.input_overlay_visible().then(|| {
                        let (kb_buttons, kb_x, kb_y) = self.pad.resolve();
                        let (gp_buttons, gp_x, gp_y) = self.gamepads.resolve(&self.config);
                        let (sx, sy) = if gp_x != 0 || gp_y != 0 {
                            (gp_x, gp_y)
                        } else {
                            (kb_x, kb_y)
                        };
                        InputVisualizerSnapshot {
                            position: InputVisualizerPosition::BottomLeft,
                            state: ControllerVisualizerState::from_raw(
                                kb_buttons | gp_buttons,
                                sx,
                                sy,
                            ),
                        }
                    });
                    let res = self.overlay.render_over(
                        self.presenter.as_mut().expect("checked above"),
                        window,
                        &mut self.config,
                        &mut self.video,
                        &mut self.audio,
                        None,
                        true,
                        &mut self.gamepads,
                        // The demo drives a synthetic field with no render
                        // backend and no pump, so it has no stack to report
                        // and no framerate that would mean anything.
                        None,
                        input_visualizer,
                        None,
                        debug,
                        frame_presenter,
                    );
                    if let Some(fr) = self.flight_recorder.as_mut() {
                        for cmd in self.overlay.take_debug_commands() {
                            match cmd {
                                crate::overlay::DebugCommand::ToggleFlightRecording => {
                                    fr.toggle_recording();
                                }
                                crate::overlay::DebugCommand::CaptureStateDigest => {
                                    fr.set_status_message(
                                        "Demo mode has no live N64 guest runtime for state digests.",
                                    );
                                }
                                crate::overlay::DebugCommand::ExportBugReportBundle => {
                                    if let Err(err) = fr.export_bundle() {
                                        fr.set_status_message(format!("Export failed: {err}"));
                                    }
                                }
                                crate::overlay::DebugCommand::ToggleTextureDump => {
                                    fr.set_status_message(
                                        "Demo mode has no live TMEM textures to dump.",
                                    );
                                }
                            }
                        }
                    }
                    res
                } else {
                    let window = self
                        .window
                        .as_ref()
                        .expect("window exists with a presenter");
                    let size = window.inner_size();
                    frame_presenter.render(
                        self.presenter.as_mut().expect("checked above"),
                        (size.width.max(1), size.height.max(1)),
                        &self.video,
                    )
                };
                let outcome = match render_result {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        eprintln!("[fn64-demo] render error: {error}");
                        event_loop.exit();
                        return;
                    }
                };
                self.frame += 1;
                // Periodic proof-of-life: a window that opens but never
                // presents is the exact failure this demo exists to catch.
                if outcome.submitted() && (self.frame == 1 || self.frame.is_multiple_of(60)) {
                    println!("[fn64-demo] presented frame {}", self.frame);
                }
                if let Some(max) = self.max_frames {
                    if self.frame >= max {
                        println!("[fn64-demo] reached {max} frames -- exiting");
                        event_loop.exit();
                    }
                }
            }
            _ => {}
        }
    }

    /// Drive redraws from here, matching the game path (`main.rs`'s
    /// `about_to_wait`). Re-requesting from inside `RedrawRequested` alone
    /// never starts: nothing asks for the FIRST frame, so the window opens and
    /// stays blank.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.settings_only && !self.overlay.open {
            event_loop.exit();
            return;
        }
        // gilrs only advances its state when its queue is drained, so the
        // overlay's pad-rebind capture needs this even with no pad attached.
        self.overlay.poll_gamepads(&mut self.gamepads);
        // Drain the press and feed an armed pad capture, as the game path
        // does. Polling without draining leaves pad rebinding permanently
        // inert while the UI says it is listening.
        let pad_capture_active =
            matches!(self.overlay.capture, Some(crate::overlay::Capture::Pad(_)));
        let pad_press = self.gamepads.take_pressed();
        if pad_capture_active {
            if let Some(button) = pad_press {
                self.overlay.apply_pad_capture(&mut self.config, button);
            }
            let _ = self.gamepads.poll_ui_nav(std::time::Instant::now(), false);
        } else {
            for ev in self
                .gamepads
                .poll_ui_nav(std::time::Instant::now(), self.overlay.open)
            {
                let _ = self.overlay.handle_gamepad_nav(ev);
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }
}

/// Run the demo window. `--demo-frames N` exits after N frames;
/// `--demo-zoom-fill` starts on the custom presenter so validation can
/// exercise shader creation without UI automation. Both also reachable from
/// `fn64.toml`'s `[diagnostics]` and from the legacy `FN64_DEMO_*` variables;
/// `cli.rs` has already resolved which one won.
pub fn run(knobs: &crate::cli::Knobs) {
    let max_frames = knobs.diagnostics.demo_frames;
    let zoom_fill = knobs.diagnostics.demo_zoom_fill;

    if knobs.settings {
        println!("[fn64-shell] settings editor");
    } else {
        println!(
            "[fn64-demo] content-free UI demo: synthetic framebuffer, no ROM, no recompilation."
        );
        println!("[fn64-demo] F1 = settings overlay, Escape = close it, window close = quit.");
    }
    if let Some(n) = max_frames {
        println!("[fn64-demo] will exit after {n} frames (FN64_DEMO_FRAMES)");
    }
    if zoom_fill {
        println!("[fn64-demo] FN64_DEMO_ZOOM_FILL=1: custom fullscreen presenter starts active");
    }

    let event_loop = match EventLoop::new() {
        Ok(el) => el,
        Err(e) => {
            eprintln!("[fn64-demo] no display available: {e}");
            std::process::exit(1);
        }
    };
    event_loop.set_control_flow(ControlFlow::Poll);

    let mut demo = Demo {
        window: None,
        presenter: None,
        frame_presenter: None,
        settings_only: knobs.settings,
        overlay: {
            let mut overlay = Overlay::with_relay_url(knobs.netplay_relay_url.clone());
            if knobs.settings {
                overlay.open = true;
                overlay.select_tab(crate::overlay::Tab::Video);
            }
            overlay
        },
        config: if knobs.settings {
            let profile = knobs.profile_paths();
            InputConfig::load_in(profile.is_isolated().then(|| profile.config_dir()).flatten())
        } else {
            InputConfig {
                persist: false,
                ..InputConfig::default()
            }
        },
        pad: PadState::new(),
        video: if knobs.settings {
            let profile = knobs.profile_paths();
            let mut video = crate::video_config::VideoConfig::load_in(
                profile.is_isolated().then(|| profile.config_dir()).flatten(),
                None,
            );
            video.solo_screen_crop_override = knobs.video.solo_screen_crop;
            video.crop_inset_px_override = knobs.video.crop_inset_px;
            video.hud_override = knobs.video.hud;
            video.input_overlay_override = knobs.video.input_overlay;
            video
        } else {
            crate::video_config::VideoConfig {
                zoom_fill,
                input_overlay_override: knobs.video.input_overlay,
                anisotropic_filtering_override: knobs.video.anisotropic_filtering,
                texture_filter_override: knobs.video.texture_filter,
                color_32bit_override: knobs.video.color_32bit,
                geometry_precision_override: knobs.video.geometry_precision,
                msaa_override: knobs.video.msaa,
                anti_aliasing_override: knobs.video.anti_aliasing,
                vi_deblur_override: knobs.video.vi_deblur,
                crt_override: knobs.video.crt,
                solo_screen_crop_override: knobs.video.solo_screen_crop,
                crop_inset_px_override: knobs.video.crop_inset_px,
                integer_scale_override: knobs.video.integer_scale,
                hdr_override: knobs.video.hdr,
                remaster_lighting_override: knobs.video.remaster_lighting,
                persist: false,
                ..crate::video_config::VideoConfig::default()
            }
        },
        audio: if knobs.settings {
            let profile = knobs.profile_paths();
            crate::audio_config::AudioConfig::load_in(
                profile.is_isolated().then(|| profile.config_dir()).flatten(),
            )
        } else {
            crate::audio_config::AudioConfig {
                persist: false,
                ..crate::audio_config::AudioConfig::default()
            }
        },
        gamepads: Gamepads::new(),
        flight_recorder: if knobs.debug.ui || knobs.debug.record_flight.is_some() {
            let profile = knobs.profile_paths();
            let export_dir = profile.bug_reports_dir();
            Some(crate::flight_recorder::FlightRecorderSession::new(
                crate::flight_recorder::FlightManifest {
                    title_id: "fn64-demo".to_owned(),
                    normalized_rom_sha256: "0".repeat(64),
                    boot_context_sha256: None,
                    save_type: "none".to_owned(),
                    tv_type: "ntsc".to_owned(),
                },
                crate::flight_recorder::FlightPolicyIds {
                    rdp_retirement_policy: "demo-synthetic".to_owned(),
                    audio_policy: "disabled".to_owned(),
                    simulation_settings_digest_sha256: "0".repeat(64),
                    widescreen_profile_id: None,
                    memory_rules_digest_sha256: None,
                },
                None,
                fn64_runtime::NetplaySessionId::from_bytes(*b"FN64DEMOFLIGHT01"),
                fn64_runtime::ControllerPortSet::from_ports([fn64_runtime::ControllerPort::PORT_1]),
                export_dir,
                knobs.debug.record_flight.clone(),
                knobs.debug.record_flight.is_some(),
            ))
        } else {
            None
        },
        rdram: vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE],
        rgba: vec![0; FB_WIDTH * FB_HEIGHT * 4],
        frame: 0,
        max_frames,
    };
    demo.gamepads.sticks.start(&demo.config, demo.settings_only);
    if let Err(e) = event_loop.run_app(&mut demo) {
        eprintln!("[fn64-demo] event loop error: {e}");
        std::process::exit(1);
    }
    demo.gamepads.sticks.finish(&mut demo.config);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one check that fails if the demo stops exercising the real
    /// presentation path: synthetic RDRAM must survive the production
    /// RGBA5551->RGBA8888 conversion as a non-uniform, changing image.
    #[test]
    fn synthetic_field_converts_to_a_live_changing_image() {
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        let mut rgba = vec![0u8; FB_WIDTH * FB_HEIGHT * 4];

        paint_field(&mut rdram, 0);
        framebuffer::rgba5551_to_rgba8888(
            fn64_runtime::RdramView::from_storage(&rdram),
            fn64_runtime::RdramAddr::from_offset(0),
            FB_WIDTH,
            FB_WIDTH,
            FB_HEIGHT,
            &mut rgba,
        );
        assert!(
            !framebuffer::is_uniform(&rgba),
            "a colour-bar field must not convert to a flat image"
        );
        let first = framebuffer::rgba_hash(&rgba);

        // A later frame must differ, or the window would show a frozen image
        // and still look 'working'.
        paint_field(&mut rdram, 30);
        framebuffer::rgba5551_to_rgba8888(
            fn64_runtime::RdramView::from_storage(&rdram),
            fn64_runtime::RdramAddr::from_offset(0),
            FB_WIDTH,
            FB_WIDTH,
            FB_HEIGHT,
            &mut rgba,
        );
        assert_ne!(
            first,
            framebuffer::rgba_hash(&rgba),
            "the sweep must advance between frames"
        );
    }

    /// Pins CHANNEL ORDER and ROW STRIDE at exact coordinates.
    ///
    /// The liveness test above passes even with R/B swapped or the row stride
    /// off by one -- both produce a non-uniform, animating image. Only exact
    /// pixels catch those, and they are the two failures `paint_field`'s doc
    /// comment claims the pattern proves.
    #[test]
    fn corner_markers_are_red_at_exact_coordinates() {
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        let mut rgba = vec![0u8; FB_WIDTH * FB_HEIGHT * 4];
        paint_field(&mut rdram, 0);
        framebuffer::rgba5551_to_rgba8888(
            fn64_runtime::RdramView::from_storage(&rdram),
            fn64_runtime::RdramAddr::from_offset(0),
            FB_WIDTH,
            FB_WIDTH,
            FB_HEIGHT,
            &mut rgba,
        );
        let px = |x: usize, y: usize| {
            let i = (y * FB_WIDTH + x) * 4;
            (rgba[i], rgba[i + 1], rgba[i + 2])
        };

        // Red corner markers: pure red pins channel order (a R/B swap makes
        // these blue), and checking all four corners pins the row stride (an
        // off-by-one walks the bottom row off its column).
        for (x, y) in [
            (0, 0),
            (FB_WIDTH - 1, 0),
            (0, FB_HEIGHT - 1),
            (FB_WIDTH - 1, FB_HEIGHT - 1),
        ] {
            assert_eq!(
                px(x, y),
                (255, 0, 0),
                "corner marker at ({x},{y}) must be pure red"
            );
        }
        // Just inside the marker is NOT red, so the markers are 4px and the
        // whole field did not simply come out red.
        assert_ne!(px(4, 4), (255, 0, 0), "the marker must stop at 4px");
    }
}
