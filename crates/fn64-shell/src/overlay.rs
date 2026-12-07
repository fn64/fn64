//! The in-game input settings overlay (issue #5): an egui panel over the
//! paused-input framebuffer, toggled with F1. Press-to-bind remapping for
//! keyboard and gamepad, a deadzone slider with a live analog-stick scope,
//! auto-saved to the `InputConfig` TOML.
//!
//! ## Why no egui-winit / egui-winit-free event feed
//!
//! The overlay only needs mouse events (no text fields), so the translation
//! layer egui-winit would provide is ~40 lines here: cursor position,
//! clicks, scroll. Keyboard goes straight from the winit handler in
//! `main.rs` to the capture flow, never through egui. Taking egui-winit
//! would add a second winit-version constraint on the shell's window for a
//! feed this size.

use crate::gamepad::{apply_deadzone_f, Gamepads};
use crate::input_map::{BindTarget, InputConfig, N64Button, StickDir};
use crate::present::{PresentError, PresentOutcome, Presenter};
use crate::video_config::VideoConfig;
use egui::{Align2, Color32, CornerRadius, Pos2, Rect, RichText, Stroke, Vec2};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::keyboard::KeyCode;

// The N64's own hardware palette carries the accents; everything else stays
// quiet (frontend-design brief: spend the boldness in one place).
const SMOKE: Color32 = Color32::from_rgb(0x14, 0x14, 0x17);
const INK: Color32 = Color32::from_rgb(0xE8, 0xE6, 0xE1);
const A_BLUE: Color32 = Color32::from_rgb(0x2E, 0x64, 0xFE);
const B_GREEN: Color32 = Color32::from_rgb(0x00, 0xA6, 0x51);
const START_RED: Color32 = Color32::from_rgb(0xE6, 0x00, 0x12);
const C_YELLOW: Color32 = Color32::from_rgb(0xF5, 0xB3, 0x01);
const MUTED: Color32 = Color32::from_rgb(0x8A, 0x88, 0x83);

/// What the next input event will be bound to, once armed by clicking a
/// binding slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    Key(BindTarget),
    Pad(N64Button),
}

/// Which settings tab the overlay is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Input,
    Video,
    Audio,
}

pub struct Overlay {
    pub open: bool,
    pub before_game: bool,
    /// The selected settings tab, persisted across redraws (not to disk).
    tab: Tab,
    pub capture: Option<Capture>,
    ctx: egui::Context,
    renderer: Option<egui_wgpu::Renderer>,
    /// Pending egui events translated from winit, drained each frame.
    events: Vec<egui::Event>,
    /// Last cursor position in egui points.
    cursor: Pos2,
    started: std::time::Instant,
    /// Reset is deliberately two-step: a stray click must not replace every
    /// binding in a persistent user config.
    reset_armed: bool,
}

impl Overlay {
    pub fn new() -> Self {
        let ctx = egui::Context::default();
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = SMOKE;
        visuals.window_fill = SMOKE;
        visuals.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x2A, 0x2A, 0x2F));
        visuals.window_corner_radius = CornerRadius::same(6);
        visuals.override_text_color = Some(INK);
        ctx.set_visuals(visuals);
        ctx.all_styles_mut(|style| {
            use egui::{FontFamily, FontId, TextStyle};
            style.text_styles.insert(
                TextStyle::Small,
                FontId::new(13.0, FontFamily::Proportional),
            );
            style
                .text_styles
                .insert(TextStyle::Body, FontId::new(16.0, FontFamily::Proportional));
            style.text_styles.insert(
                TextStyle::Button,
                FontId::new(16.0, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Monospace,
                FontId::new(15.5, FontFamily::Monospace),
            );
            style.text_styles.insert(
                TextStyle::Heading,
                FontId::new(22.0, FontFamily::Proportional),
            );
            style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        });
        Overlay {
            open: false,
            before_game: false,
            tab: Tab::default(),
            capture: None,
            ctx,
            renderer: None,
            events: Vec::new(),
            cursor: Pos2::ZERO,
            started: std::time::Instant::now(),
            reset_armed: false,
        }
    }

    /// Create the egui GPU pipeline while the window is still being set up.
    /// `Renderer::new` is a one-time host cost; deferring it until F1 makes
    /// opening settings the frame that pays for shader/pipeline creation.
    pub fn prepare(&mut self, presenter: &Presenter) {
        self.renderer.get_or_insert_with(|| {
            egui_wgpu::Renderer::new(
                presenter.device(),
                presenter.surface_texture_format(),
                egui_wgpu::RendererOptions {
                    msaa_samples: 1,
                    depth_stencil_format: None,
                    ..Default::default()
                },
            )
        });
    }

    /// Whether anything at all needs the egui pass this frame. `present()`
    /// takes the plain blit path when this is false, so a run with both
    /// surfaces closed pays exactly what it paid before.
    pub fn active(&self, video: &VideoConfig) -> bool {
        self.open || video.hud_visible()
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.capture = None;
        self.reset_armed = false;
        // Undrained mouse events from the closing frame would replay into
        // the next open.
        self.events.clear();
    }

    /// Translate the few winit window events egui needs. Call for every
    /// window event while the overlay is open; cheap no-ops otherwise.
    pub fn on_window_event(&mut self, event: &WindowEvent, scale_factor: f32, hud_visible: bool) {
        if !self.open && !hud_visible {
            self.events.clear();
            return;
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Pos2::new(
                    position.x as f32 / scale_factor,
                    position.y as f32 / scale_factor,
                );
                self.events.push(egui::Event::PointerMoved(self.cursor));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => egui::PointerButton::Primary,
                    MouseButton::Right => egui::PointerButton::Secondary,
                    MouseButton::Middle => egui::PointerButton::Middle,
                    _ => return,
                };
                self.events.push(egui::Event::PointerButton {
                    pos: self.cursor,
                    button,
                    pressed: *state == ElementState::Pressed,
                    modifiers: egui::Modifiers::default(),
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let points = match delta {
                    MouseScrollDelta::LineDelta(x, y) => Vec2::new(x * 20.0, y * 20.0),
                    MouseScrollDelta::PixelDelta(p) => {
                        Vec2::new(p.x as f32, p.y as f32) / scale_factor
                    }
                };
                self.events.push(egui::Event::MouseWheel {
                    // winit's line/pixel deltas arrive without trackpad
                    // phase information here, and the overlay has no
                    // momentum-scroll behaviour to distinguish. `Move` is
                    // what egui documents for the unknown case.
                    phase: egui::TouchPhase::Move,
                    unit: egui::MouseWheelUnit::Point,
                    delta: points,
                    modifiers: egui::Modifiers::default(),
                });
            }
            _ => {}
        }
    }

    /// A keyboard key arrived while a capture was armed. Delete/Backspace
    /// clears either kind of slot; any other key binds a keyboard slot.
    /// Returns true when the event changed the active capture.
    /// Jump to a tab (F1/F2/F3 while the panel is open). A pending key capture
    /// is dropped -- switching tabs abandons an armed rebind.
    pub fn select_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.capture = None;
    }

    pub fn apply_key_capture(&mut self, config: &mut InputConfig, key: KeyCode) -> bool {
        let clear = matches!(key, KeyCode::Delete | KeyCode::Backspace);
        match self.capture {
            Some(Capture::Key(target)) if clear => config.unbind_key(target),
            Some(Capture::Pad(target)) if clear => config.unbind_pad(target),
            Some(Capture::Key(target)) => config.bind_key(target, key),
            Some(Capture::Pad(_)) | None => return false,
        }
        config.save();
        self.capture = None;
        if clear {
            println!("[fn64-shell] input: cleared binding via settings overlay");
        } else {
            println!("[fn64-shell] input: bound {key:?} via settings overlay");
        }
        true
    }

    /// A gamepad button arrived while a gamepad capture was armed.
    pub fn apply_pad_capture(&mut self, config: &mut InputConfig, button: gilrs::Button) {
        let Some(Capture::Pad(target)) = self.capture else {
            return;
        };
        config.bind_pad(target, button);
        config.save();
        self.capture = None;
        println!("[fn64-shell] input: bound gamepad {button:?} via settings overlay");
    }

    /// Run the UI and paint it over the just-blitted framebuffer. Call from
    /// `Shell::present` INSTEAD of the plain blit path when open.
    pub fn render_over(
        &mut self,
        presenter: &mut Presenter,
        window: &winit::window::Window,
        config: &mut InputConfig,
        video: &mut VideoConfig,
        gamepads: &Gamepads,
        hud: Option<&HudReadout>,
        frame_presenter: &mut crate::zoom_fill::FramePresenter,
    ) -> Result<PresentOutcome, PresentError> {
        let size = window.inner_size();
        let was_wide = crate::widescreen::enabled();
        let (width, height) = (size.width.max(1), size.height.max(1));
        let scale_factor = window.scale_factor() as f32;
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(width as f32, height as f32) / scale_factor,
            )),
            time: Some(self.started.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(scale_factor);

        let mut capture = self.capture;
        let mut reset_armed = self.reset_armed;
        let mut tab = self.tab;
        let mut dirty = false;
        let mut video_dirty = false;
        let mut close_requested = false;
        let settings_open = self.open;
        let full_output = self.ctx.clone().run_ui(raw, |ui| {
            let ctx = ui.ctx();
            if let Some(readout) = hud {
                draw_hud(ctx, readout, video, !settings_open, &mut video_dirty);
            }
            if settings_open {
                draw_ui(
                    ctx,
                    config,
                    video,
                    gamepads,
                    &mut tab,
                    &mut capture,
                    &mut reset_armed,
                    &mut dirty,
                    &mut video_dirty,
                    &mut close_requested,
                    self.before_game,
                );
            }
        });
        self.capture = capture;
        self.reset_armed = reset_armed;
        self.tab = tab;
        if close_requested {
            self.open = false;
            self.capture = None;
            self.reset_armed = false;
        }
        if dirty {
            config.save();
        }
        if video_dirty {
            video.save();
        }

        // Before Play no VI fields drive redraws. egui asks for a second
        // pass after measuring the panel on its first (invisible) pass.
        if self.before_game
            && self.open
            && full_output.viewport_output[&egui::ViewportId::ROOT]
                .repaint_delay
                .is_zero()
        {
            window.request_redraw();
        }

        let pixels_per_point = full_output.pixels_per_point;
        let primitives = self.ctx.tessellate(full_output.shapes, pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [width, height],
            pixels_per_point,
        };
        let mut textures_delta = full_output.textures_delta;
        frame_presenter.prepare(presenter);
        if was_wide != crate::widescreen::enabled()
            && window.fullscreen().is_none()
            && !window.is_maximized()
        {
            let aspect = if crate::widescreen::enabled() {
                crate::video_config::CameraAspect::Widescreen
            } else {
                crate::video_config::CameraAspect::Original
            };
            let limit = window
                .current_monitor()
                .map_or(u32::MAX, |m| m.size().width);
            let (target_width, target_height) = aspect.window_size(height, limit);
            let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(
                target_width.max(1),
                target_height.max(1),
            ));
        }
        let viewport =
            crate::zoom_fill::presentation_viewport((width, height), video.frame_shape());
        let renderer = self.renderer.get_or_insert_with(|| {
            egui_wgpu::Renderer::new(
                presenter.device(),
                presenter.surface_texture_format(),
                egui_wgpu::RendererOptions {
                    msaa_samples: 1,
                    depth_stencil_format: None,
                    ..Default::default()
                },
            )
        });
        // egui emits each font atlas update once, even if this window has no drawable.
        for (id, deltas) in textures_delta.set.drain() {
            for delta in deltas {
                renderer.update_texture(presenter.device(), presenter.queue(), id, &delta);
            }
        }
        let outcome = presenter.render_with(|encoder, target, device, queue| {
            frame_presenter.encode_styled(
                encoder,
                target,
                viewport,
                video.display_filter,
                video.effective_anti_aliasing(),
            );
            let user_buffers =
                renderer.update_buffers(device, queue, encoder, &primitives, &screen);
            debug_assert!(user_buffers.is_empty(), "no egui paint callbacks in use");
            {
                let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("fn64 overlay"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                renderer.render(&mut pass.forget_lifetime(), &primitives, &screen);
            }
        });
        for id in textures_delta.free.drain() {
            renderer.free_texture(&id);
        }
        outcome
    }
}

/// Identity, staged image, and timing for the field being presented.
pub struct HudReadout {
    /// `(label, value)` identity rows -- see `stack::hud_identity`.
    pub identity: [(&'static str, String); 2],
    /// The live timing line, or `None` before the first heartbeat window has
    /// enough samples. Shown as "measuring" rather than as a fabricated zero:
    /// a HUD that displays 0.0 fps for the first second teaches the reader to
    /// distrust it.
    pub live: Option<String>,
    pub geometry: String,
    pub camera: String,
    pub profile: Option<&'static str>,
    pub geometry_supported: bool,
    pub scale_shortcut: bool,
    /// True when the renderer is a silent fallback, so the panel can carry the
    /// alarm colour rather than only the text.
    pub alarm: bool,
}

pub fn geometry_readout(
    selected: Option<crate::video_config::RenderResolution>,
    staged_scale: u32,
    width: u32,
    height: u32,
) -> String {
    let setting = selected.map_or_else(
        || "upscaling unavailable".to_owned(),
        |scale| format!("{}× selected", scale.factor()),
    );
    if staged_scale == 1 {
        format!("Native (1×) · {width}×{height} · {setting}")
    } else {
        format!("{staged_scale}× active · {width}×{height} · {setting}")
    }
}

pub fn camera_readout(
    field: crate::video_config::CameraAspect,
    selected: Option<crate::video_config::CameraAspect>,
) -> String {
    use crate::video_config::CameraAspect::{Original, Widescreen};
    let active = match field {
        Original => "4:3",
        Widescreen => "16:9",
    };
    let setting = match selected {
        None => "widescreen unavailable",
        Some(Original) => "4:3 selected",
        Some(Widescreen) => "16:9 selected",
    };
    format!("{active} active · {setting}")
}

/// The HUD accepts pointer input in game. Settings takes over when its modal is open.
fn draw_hud(
    ctx: &egui::Context,
    readout: &HudReadout,
    video: &mut VideoConfig,
    interactive: bool,
    video_dirty: &mut bool,
) {
    let frame = egui::Frame::new()
        .fill(Color32::from_black_alpha(205))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .stroke(Stroke::new(
            1.0,
            if readout.alarm {
                START_RED
            } else {
                Color32::from_rgb(0x2A, 0x2A, 0x2F)
            },
        ));
    egui::Area::new(egui::Id::new("fn64-hud"))
        .order(egui::Order::Foreground)
        // Offset from the corner so it clears a window manager's rounding and
        // stays readable in borderless fullscreen.
        .fixed_pos(Pos2::new(12.0, 12.0))
        .movable(false)
        .interactable(interactive)
        .show(ctx, |ui| {
            frame.show(ui, |ui| {
                for (label, value) in readout
                    .identity
                    .iter()
                    .map(|(label, value)| (*label, value))
                    .chain([("3D", &readout.geometry), ("Camera", &readout.camera)])
                {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(label).color(MUTED).strong());
                        ui.label(
                            RichText::new(value)
                                .color(if readout.alarm && label == "GPU" {
                                    START_RED
                                } else {
                                    INK
                                })
                                .monospace(),
                        );
                    });
                }
                if let Some(id) = readout.profile.filter(|_| interactive) {
                    camera_selector(ui, video, id, video_dirty);
                    if readout.geometry_supported {
                        let label = if readout.scale_shortcut {
                            "3D resolution  F4"
                        } else {
                            "3D resolution"
                        };
                        resolution_selector(ui, video, id, video_dirty, label);
                    }
                }
                ui.label(
                    RichText::new(readout.live.as_deref().unwrap_or("measuring…"))
                        .color(if readout.live.is_some() { INK } else { MUTED })
                        .monospace(),
                );
            });
        });
}

fn accent(button: N64Button) -> Color32 {
    match button {
        N64Button::A => A_BLUE,
        N64Button::B => B_GREEN,
        N64Button::Start => START_RED,
        N64Button::CUp | N64Button::CDown | N64Button::CLeft | N64Button::CRight => C_YELLOW,
        _ => MUTED,
    }
}

/// Compact display of a keyboard binding ("KeyX" -> "X", "Digit4" -> "4").
fn key_label(key: KeyCode) -> String {
    let name = format!("{key:?}");
    name.strip_prefix("Key")
        .or_else(|| name.strip_prefix("Digit"))
        .unwrap_or(&name)
        .to_string()
}

#[allow(clippy::too_many_arguments)]
fn draw_ui(
    ctx: &egui::Context,
    config: &mut InputConfig,
    video: &mut VideoConfig,
    gamepads: &Gamepads,
    tab: &mut Tab,
    capture: &mut Option<Capture>,
    reset_armed: &mut bool,
    dirty: &mut bool,
    video_dirty: &mut bool,
    close_requested: &mut bool,
    before_game: bool,
) {
    // Dim the game underneath so the panel reads as a modal layer.
    egui::Area::new(egui::Id::new("fn64-dim"))
        .order(egui::Order::Background)
        .fixed_pos(Pos2::ZERO)
        .show(ctx, |ui| {
            ui.painter().rect_filled(
                ctx.content_rect(),
                CornerRadius::ZERO,
                Color32::from_black_alpha(140),
            );
        });

    // The bindings list grows with the binding count while the viewport does
    // not, so the panel must be BOUNDED by the screen rather than sized by its
    // content: an unbounded CENTER_CENTER window overflows symmetrically and
    // clips its own title off the top edge (measured 752.5px of content in a
    // 720px viewport, panel top at y=-16.5). Reserve room for the title bar,
    // hint row, and frame padding, then let the body scroll inside what is
    // left.
    let screen = ctx.content_rect();
    // Room for the title bar, the hint row, and the window frame's padding.
    let chrome = 142.0;
    // NO lower floor here: a `.max(160.0)` would win whenever the viewport is
    // under 256px tall and hand the ScrollArea more height than the screen
    // has, reintroducing the clipped-title bug it exists to fix. Both the game
    // path and the demo set a 320x240 minimum inner size, so that range is
    // reachable by dragging the window down. Clamp to something still usable
    // instead, and let the ScrollArea scroll.
    let body_max_height = (screen.height() - chrome).clamp(48.0, screen.height());
    egui::Window::new(RichText::new("SETTINGS").strong().color(INK))
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .max_height(screen.height() - 24.0)
        .max_width(screen.width() - 24.0)
        .show(ctx, |ui| {
            // Tab bar: Input / Video / Audio. Selection lives in `tab`, owned
            // by the Overlay so it survives redraws. The F-key affordance
            // matches the shortcuts wired in main.rs (F1/F2/F3 while open).
            ui.horizontal(|ui| {
                if ui
                    .selectable_label(*tab == Tab::Input, RichText::new("Input  F1").strong())
                    .clicked()
                {
                    *tab = Tab::Input;
                    *capture = None;
                }
                if ui
                    .selectable_label(*tab == Tab::Video, RichText::new("Video  F2").strong())
                    .clicked()
                {
                    *tab = Tab::Video;
                    *capture = None;
                }
                if ui
                    .selectable_label(*tab == Tab::Audio, RichText::new("Audio  F3").strong())
                    .clicked()
                {
                    *tab = Tab::Audio;
                    *capture = None;
                }
            });
            ui.separator();
            ui.add_space(4.0);

            match *tab {
                Tab::Input => draw_input_tab(
                    ui,
                    config,
                    gamepads,
                    capture,
                    reset_armed,
                    dirty,
                    body_max_height,
                ),
                Tab::Video => {
                    egui::ScrollArea::vertical()
                        .max_height(body_max_height)
                        .show(ui, |ui| {
                            draw_video_tab(ui, video, video_dirty);
                        });
                }
                Tab::Audio => draw_audio_tab(ui),
            }

            ui.add_space(6.0);
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let action = if before_game { "Play" } else { "Done" };
                if ui.button(RichText::new(action).strong()).clicked() {
                    *close_requested = true;
                }
                ui.label(
                    RichText::new("Changes save automatically")
                        .color(MUTED)
                        .small(),
                );
            });
            ui.add_space(3.0);
            let hint = match capture {
                Some(Capture::Key(_)) => "press a key to bind · Delete clears · Esc cancels",
                Some(Capture::Pad(_)) => "press a controller button · Delete clears · Esc cancels",
                None => "F1/F2/F3 switch tabs · Esc closes · F11 fullscreen",
            };
            ui.label(RichText::new(hint).color(MUTED).small());
        });
}

/// The Input tab: the existing bindings + analog-stick UI, unchanged, hosted
/// under the tab bar.
fn draw_input_tab(
    ui: &mut egui::Ui,
    config: &mut InputConfig,
    gamepads: &Gamepads,
    capture: &mut Option<Capture>,
    reset_armed: &mut bool,
    dirty: &mut bool,
    body_max_height: f32,
) {
    {
        ui.horizontal(|ui| {
            ui.label(RichText::new("PLAYER 1").color(MUTED).small().strong());
            ui.separator();
            match gamepads.active_name() {
                Some(name) => {
                    ui.label(RichText::new("CONNECTED").color(B_GREEN).small().strong());
                    ui.label(RichText::new(name).color(INK).small())
                }
                None => ui.label(
                    RichText::new("Keyboard only — connect a controller at any time")
                        .color(MUTED)
                        .small(),
                ),
            };
        });
        ui.label(
            RichText::new("Select a slot, then press the key or controller button you want.")
                .color(MUTED)
                .small(),
        );
        ui.add_space(6.0);

        // ONE scroll area around BOTH columns, bounded by the viewport.
        // Previously each column sized itself freely and the window grew to
        // fit their max, so the panel could exceed the screen height and
        // clip its own title bar off the top.
        egui::ScrollArea::vertical()
            .max_height(body_max_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    // Left: bindings, grouped by the controller's physical
                    // regions (structure = the real hardware, not a flat list).
                    ui.vertical(|ui| {
                        bindings_grid(ui, config, capture);
                    });
                    ui.separator();
                    // Right: the analog column — deadzone + live scope.
                    ui.vertical(|ui| {
                        stick_scope(ui, config, gamepads, dirty);
                    });
                });
            });

        ui.add_space(6.0);
        ui.separator();
        ui.horizontal(|ui| {
            if *reset_armed {
                ui.label(
                    RichText::new("Replace every binding?")
                        .color(START_RED)
                        .small(),
                );
                if ui
                    .button(RichText::new("Confirm reset").color(START_RED))
                    .clicked()
                {
                    config.restore_defaults();
                    *capture = None;
                    *reset_armed = false;
                    *dirty = true;
                }
                if ui.button("Cancel").clicked() {
                    *reset_armed = false;
                }
            } else if ui.button("Restore defaults").clicked() {
                *capture = None;
                *reset_armed = true;
            }
        });
    }
}

/// Player-facing composition and scaling of the final field.
fn camera_selector(ui: &mut egui::Ui, video: &mut VideoConfig, id: &str, video_dirty: &mut bool) {
    use crate::video_config::CameraAspect::{Original, Widescreen};
    ui.horizontal(|ui| {
        ui.label("Game camera");
        let mut selected = if crate::widescreen::enabled() {
            Widescreen
        } else {
            Original
        };
        for (aspect, label) in [(Original, "Original 4:3"), (Widescreen, "Widescreen 16:9")] {
            if ui.selectable_value(&mut selected, aspect, label).changed() {
                video.game_cameras.insert(id.to_owned(), aspect);
                crate::widescreen::request(aspect);
                *video_dirty = true;
            }
        }
    });
}

pub fn scale_shortcut_unbound(config: &InputConfig) -> bool {
    config.button_for_key(KeyCode::F4).is_none() && config.stick_axis(KeyCode::F4).is_none()
}

fn resolution_selector(
    ui: &mut egui::Ui,
    video: &mut VideoConfig,
    id: &str,
    video_dirty: &mut bool,
    label: &str,
) {
    use crate::video_config::RenderResolution::{Double, Native, Octuple, Quadruple};
    use crate::video_config::UpscaleStyle::{CrispHd, NativeMatch};
    ui.horizontal(|ui| {
        ui.label(label);
        let mut resolution = video.game_resolution();
        for (scale, name) in [
            (Native, "Native"),
            (Double, "2×"),
            (Quadruple, "4×"),
            (Octuple, "8×"),
        ] {
            if ui.selectable_value(&mut resolution, scale, name).changed() {
                video.set_game_resolution(id, scale);
                *video_dirty = true;
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label("Upscale style");
        let mut style = video.effective_upscale_style();
        for (value, name) in [(CrispHd, "Crisp HD"), (NativeMatch, "Native Match")] {
            if ui.selectable_value(&mut style, value, name).changed() {
                video.set_upscale_style(value);
                *video_dirty = true;
            }
        }
    });
    if let Some(note) = upscale_style_note(video.game_resolution(), video.effective_upscale_style())
    {
        ui.label(RichText::new(note).color(MUTED).small());
    }
    ui.horizontal(|ui| {
        use crate::video_config::SpriteFilter::{EdgeSmooth, Off, Smooth};
        ui.label("2D HUD filter");
        let mut filter = video.effective_sprite_filter();
        for (value, name) in [
            (Off, "Off"),
            (Smooth, "Smooth"),
            (EdgeSmooth, "Edge Smooth"),
        ] {
            if ui.selectable_value(&mut filter, value, name).changed() {
                video.set_sprite_filter(value);
                *video_dirty = true;
            }
        }
    });
    if video.game_resolution() == crate::video_config::RenderResolution::Native {
        ui.label(
            RichText::new("The 2D HUD filter applies at 2×, 4× and 8×.")
                .color(MUTED)
                .small(),
        );
    }
}

/// Why the selected combination presents differently than its name suggests.
pub fn upscale_style_note(
    resolution: crate::video_config::RenderResolution,
    style: crate::video_config::UpscaleStyle,
) -> Option<&'static str> {
    use crate::video_config::{RenderResolution::Octuple, UpscaleStyle::NativeMatch};
    (resolution == Octuple && style == NativeMatch)
        .then_some("Native Match supports 2× and 4×. At 8× the game shows its native image.")
}

fn draw_video_tab(ui: &mut egui::Ui, video: &mut VideoConfig, video_dirty: &mut bool) {
    use crate::video_config::DisplayFilter;
    ui.label(RichText::new("DISPLAY").color(MUTED).small().strong());
    let mut hud = video.hud_visible();
    if ui
        .checkbox(&mut hud, "Show fn64 HUD (F3 in game)")
        .changed()
    {
        video.set_hud(hud);
        *video_dirty = true;
    }
    if let Some(id) = crate::widescreen::profile_id() {
        camera_selector(ui, video, id, video_dirty);
        ui.label(RichText::new("Widescreen expands the match camera horizontally. Menus keep their original framing.").color(MUTED).small());
        if video.geometry_control.is_some() {
            resolution_selector(ui, video, id, video_dirty, "3D resolution");
        }
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        use crate::video_config::AntiAliasing::{Fxaa, Off};
        ui.label("Anti-aliasing");
        let mut mode = video.effective_anti_aliasing();
        for (value, name) in [(Off, "Off"), (Fxaa, "FXAA")] {
            if ui.selectable_value(&mut mode, value, name).changed() {
                video.set_anti_aliasing(value);
                *video_dirty = true;
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label("Display filter");
        for (filter, name) in [
            (DisplayFilter::Sharp, "Sharp"),
            (DisplayFilter::Smooth, "Smooth"),
        ] {
            if ui
                .selectable_value(&mut video.display_filter, filter, name)
                .changed()
            {
                *video_dirty = true;
            }
        }
    });
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label("Overscan crop");
        if ui
            .add(egui::Slider::new(&mut video.overscan, 0..=16).suffix(" px"))
            .changed()
        {
            *video_dirty = true;
        }
    });
    ui.label(
        RichText::new(
            "Columns cropped from the right edge on present. Hides the uncovered \
             overscan column some games leave as stale pixels. 0 shows the raw scanout.",
        )
        .color(MUTED)
        .small(),
    );

    ui.add_space(8.0);
    if crate::widescreen::profile_id().is_some() {
        return;
    }
    if ui
        .checkbox(&mut video.zoom_fill, "Stretch image to fill window")
        .changed()
    {
        *video_dirty = true;
    }
    ui.label(
        RichText::new(
            "Off preserves the original 4:3 picture. Stretch changes the shape of the picture. \
             The game camera keeps the same field of view.",
        )
        .color(MUTED)
        .small(),
    );
}

/// The Audio tab: a placeholder frame for future audio settings.
fn draw_audio_tab(ui: &mut egui::Ui) {
    ui.label(RichText::new("AUDIO").color(MUTED).small().strong());
    ui.add_space(4.0);
    ui.label(RichText::new("No audio settings yet.").color(MUTED));
}

fn bindings_grid(ui: &mut egui::Ui, config: &mut InputConfig, capture: &mut Option<Capture>) {
    let sections: [(&str, &[N64Button]); 4] = [
        ("FACE", &[N64Button::A, N64Button::B, N64Button::Start]),
        (
            "C-CLUSTER",
            &[
                N64Button::CUp,
                N64Button::CDown,
                N64Button::CLeft,
                N64Button::CRight,
            ],
        ),
        ("TRIGGERS", &[N64Button::Z, N64Button::L, N64Button::R]),
        (
            "D-PAD",
            &[
                N64Button::DUp,
                N64Button::DDown,
                N64Button::DLeft,
                N64Button::DRight,
            ],
        ),
    ];

    // Stick section first: it's the control players touch most.
    ui.label(RichText::new("STICK").color(MUTED).small());
    egui::Grid::new("stick-grid").num_columns(3).show(ui, |ui| {
        ui.label(RichText::new("CONTROL").color(MUTED).small());
        ui.label(RichText::new("KEYBOARD").color(MUTED).small());
        ui.label(RichText::new("GAMEPAD").color(MUTED).small());
        ui.end_row();
        for dir in StickDir::ALL {
            ui.label(RichText::new(dir.label()).color(MUTED));
            let armed = *capture == Some(Capture::Key(BindTarget::Stick(dir)));
            let text = if armed {
                "…".to_string()
            } else {
                config
                    .keyboard_stick
                    .get(&dir)
                    .map(|&k| key_label(k))
                    .unwrap_or_else(|| "—".to_string())
            };
            if ui
                .button(RichText::new(text).monospace())
                .on_hover_text("Click, then press a keyboard key")
                .clicked()
            {
                *capture = Some(Capture::Key(BindTarget::Stick(dir)));
            }
            // Gamepad column: the stick is always the physical left stick.
            ui.label(RichText::new("left stick").color(MUTED).small());
            ui.end_row();
        }
    });

    for (title, buttons) in sections {
        ui.add_space(4.0);
        ui.label(RichText::new(title).color(MUTED).small());
        egui::Grid::new(title).num_columns(3).show(ui, |ui| {
            for &button in buttons {
                ui.label(RichText::new(button.label()).color(accent(button)).strong());

                let key_armed = *capture == Some(Capture::Key(BindTarget::Button(button)));
                let key_text = if key_armed {
                    "…".to_string()
                } else {
                    config
                        .keyboard
                        .get(&button)
                        .map(|&k| key_label(k))
                        .unwrap_or_else(|| "—".to_string())
                };
                if ui
                    .button(RichText::new(key_text).monospace())
                    .on_hover_text("Click, then press a keyboard key")
                    .clicked()
                {
                    *capture = Some(Capture::Key(BindTarget::Button(button)));
                }

                let pad_armed = *capture == Some(Capture::Pad(button));
                let pad_text = if pad_armed {
                    "…".to_string()
                } else {
                    config
                        .gamepad
                        .get(&button)
                        .map(|&b| format!("{b:?}"))
                        .unwrap_or_else(|| {
                            if matches!(
                                button,
                                N64Button::CUp
                                    | N64Button::CDown
                                    | N64Button::CLeft
                                    | N64Button::CRight
                            ) {
                                "right stick".to_string()
                            } else {
                                "—".to_string()
                            }
                        })
                };
                if ui
                    .button(RichText::new(pad_text).monospace())
                    .on_hover_text("Click, then press a controller button")
                    .clicked()
                {
                    *capture = Some(Capture::Pad(button));
                }
                ui.end_row();
            }
        });
    }
}

/// The signature element: a live scope showing the raw stick position, the
/// deadzone ring, and the post-deadzone position the game actually sees.
fn stick_scope(ui: &mut egui::Ui, config: &mut InputConfig, gamepads: &Gamepads, dirty: &mut bool) {
    ui.label(RichText::new("ANALOG").color(MUTED).small());
    let (response, painter) = ui.allocate_painter(Vec2::splat(132.0), egui::Sense::hover());
    let rect = response.rect;
    let center = rect.center();
    let radius = rect.width() / 2.0 - 6.0;

    painter.circle_stroke(center, radius, Stroke::new(1.0_f32, MUTED));
    painter.circle_filled(
        center,
        radius * config.deadzone,
        Color32::from_rgb(0x22, 0x22, 0x27),
    );
    painter.circle_stroke(
        center,
        radius * config.deadzone,
        Stroke::new(1.0_f32, Color32::from_rgb(0x3A, 0x3A, 0x41)),
    );

    // egui y grows downward; stick y grows upward.
    let to_screen = |x: f32, y: f32| center + Vec2::new(x, -y) * radius;
    let (rx, ry) = gamepads.raw_stick();
    let (fx, fy) = apply_deadzone_f(rx, ry, config.deadzone);
    painter.circle_filled(to_screen(rx, ry), 3.0, MUTED);
    painter.circle_filled(to_screen(fx, fy), 4.5, C_YELLOW);
    painter.line_segment(
        [to_screen(rx, ry), to_screen(fx, fy)],
        Stroke::new(1.0_f32, Color32::from_rgb(0x3A, 0x3A, 0x41)),
    );

    ui.add_space(4.0);
    ui.label(RichText::new("deadzone").color(MUTED).small());
    let slider = ui.add(
        egui::Slider::new(&mut config.deadzone, 0.0..=0.5)
            .fixed_decimals(2)
            .trailing_fill(true),
    );
    // Save when the drag ends, not on every tick of the drag.
    if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
        *dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_config() -> InputConfig {
        InputConfig {
            persist: false,
            ..InputConfig::default()
        }
    }

    #[test]
    fn armed_keyboard_capture_rebinds_once_and_disarms() {
        let mut overlay = Overlay::new();
        let mut config = scratch_config();
        overlay.capture = Some(Capture::Key(BindTarget::Button(N64Button::A)));

        assert!(overlay.apply_key_capture(&mut config, KeyCode::F12));
        assert_eq!(config.keyboard.get(&N64Button::A), Some(&KeyCode::F12));
        assert_eq!(overlay.capture, None);
        assert!(!overlay.apply_key_capture(&mut config, KeyCode::F11));
        assert_eq!(config.keyboard.get(&N64Button::A), Some(&KeyCode::F12));
    }

    #[test]
    fn delete_clears_keyboard_or_gamepad_capture_and_disarms() {
        let mut overlay = Overlay::new();
        let mut config = scratch_config();

        overlay.capture = Some(Capture::Key(BindTarget::Stick(StickDir::Up)));
        assert!(overlay.apply_key_capture(&mut config, KeyCode::Delete));
        assert!(!config.keyboard_stick.contains_key(&StickDir::Up));
        assert_eq!(overlay.capture, None);

        overlay.capture = Some(Capture::Pad(N64Button::Start));
        assert!(overlay.apply_key_capture(&mut config, KeyCode::Backspace));
        assert!(!config.gamepad.contains_key(&N64Button::Start));
        assert_eq!(overlay.capture, None);
    }

    #[test]
    fn overlay_typography_exceeds_egui_nine_point_small_default() {
        let overlay = Overlay::new();
        let style = overlay.ctx.style_of(egui::Theme::Dark);
        assert!(style.text_styles[&egui::TextStyle::Small].size >= 13.0);
        assert!(style.text_styles[&egui::TextStyle::Body].size >= 16.0);
        assert!(style.text_styles[&egui::TextStyle::Monospace].size >= 15.0);
    }

    #[test]
    fn toggle_clears_transient_capture_and_reset_state() {
        let mut overlay = Overlay::new();
        overlay.capture = Some(Capture::Pad(N64Button::Start));
        overlay.reset_armed = true;

        overlay.toggle();

        assert!(overlay.open);
        assert_eq!(overlay.capture, None);
        assert!(!overlay.reset_armed);
    }

    fn label_center(output: &egui::FullOutput, label: &str) -> Option<Pos2> {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            })
    }
    fn click(pos: Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(pos), button(true), button(false)]
    }

    #[test]
    fn hud_changes_game_camera_and_resolution_while_playing() {
        use crate::video_config::{CameraAspect::Widescreen, RenderResolution::Double};

        let ctx = Overlay::new().ctx;
        let mut video = VideoConfig {
            persist: false,
            ..Default::default()
        };
        let readout = HudReadout {
            identity: crate::stack::hud_identity("wgpu"),
            camera: "4:3 active".into(),
            geometry: "Native (1×)".into(),
            profile: Some("test-game"),
            geometry_supported: true,
            scale_shortcut: true,
            alarm: false,
            live: None,
        };
        let mut frame = |events| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640., 480.))),
                events,
                ..Default::default()
            };
            let mut dirty = false;
            let mut output = ctx.run_ui(raw, |ui| {
                draw_hud(ui.ctx(), &readout, &mut video, true, &mut dirty);
            });
            output.textures_delta.clear();
            (output, dirty)
        };
        frame(Vec::new());
        let (layout, _) = frame(Vec::new());
        let scale = label_center(&layout, "2×").expect("HUD scale choice");
        let (layout, dirty) = frame(click(scale));
        assert!(dirty);
        let wide = label_center(&layout, "Widescreen 16:9").expect("HUD widescreen choice");
        let (_, dirty) = frame(click(wide));
        assert!(dirty);
        assert_eq!(video.game_resolutions.get("test-game"), Some(&Double));
        assert_eq!(video.game_cameras.get("test-game"), Some(&Widescreen));
        crate::widescreen::request(crate::video_config::CameraAspect::Original);
    }

    #[test]
    fn eight_x_native_match_explains_its_refusal() {
        use crate::video_config::RenderResolution::{Octuple, Quadruple};
        use crate::video_config::UpscaleStyle::{CrispHd, NativeMatch};
        assert!(upscale_style_note(Octuple, NativeMatch).is_some());
        assert_eq!(upscale_style_note(Octuple, CrispHd), None);
        assert_eq!(upscale_style_note(Quadruple, NativeMatch), None);
        assert_eq!(
            geometry_readout(Some(Octuple), 8, 3832, 1896),
            "8× active · 3832×1896 · 8× selected"
        );
    }

    #[test]
    fn hud_distinguishes_staged_extensions_from_selected_settings() {
        use crate::video_config::CameraAspect::{Original, Widescreen};
        use crate::video_config::RenderResolution::Quadruple;
        assert_eq!(
            geometry_readout(Some(Quadruple), 1, 480, 237),
            "Native (1×) · 480×237 · 4× selected"
        );
        assert_eq!(
            geometry_readout(Some(Quadruple), 4, 1916, 948),
            "4× active · 1916×948 · 4× selected"
        );
        assert_eq!(
            camera_readout(Original, Some(Widescreen)),
            "4:3 active · 16:9 selected"
        );
        assert_eq!(
            camera_readout(Widescreen, Some(Widescreen)),
            "16:9 active · 16:9 selected"
        );
        assert_eq!(
            camera_readout(Original, None),
            "4:3 active · widescreen unavailable"
        );
        assert_eq!(
            geometry_readout(None, 1, 320, 240),
            "Native (1×) · 320×240 · upscaling unavailable"
        );
    }

    #[test]
    fn video_panel_changes_filter_and_completes_with_play_or_done() {
        use crate::video_config::DisplayFilter;

        let pads = Gamepads::new();
        for (before_game, action) in [(true, "Play"), (false, "Done")] {
            let ctx = Overlay::new().ctx;
            let mut config = scratch_config();
            let mut video = VideoConfig {
                persist: false,
                ..Default::default()
            };
            let mut tab = Tab::Video;
            let mut capture = None;
            let mut reset_armed = false;
            let mut frame = |events| {
                let mut input_dirty = false;
                let mut video_dirty = false;
                let mut closed = false;
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640., 480.))),
                    events,
                    ..Default::default()
                };
                let mut output = ctx.run_ui(raw, |ui| {
                    draw_ui(
                        ui.ctx(),
                        &mut config,
                        &mut video,
                        &pads,
                        &mut tab,
                        &mut capture,
                        &mut reset_armed,
                        &mut input_dirty,
                        &mut video_dirty,
                        &mut closed,
                        before_game,
                    );
                });
                // This headless test inspects widget shapes without a texture renderer.
                output.textures_delta.clear();
                assert!(!input_dirty);
                (
                    output,
                    video.display_filter,
                    video_dirty,
                    closed,
                    video.hud_visible(),
                )
            };
            let (first, initial_filter, dirty, closed, hud_open) = frame(Vec::new());
            assert_eq!(initial_filter, DisplayFilter::Sharp);
            assert!(!dirty && !closed && !hud_open);
            if label_center(&first, action).is_none() {
                assert!(
                    first.viewport_output[&egui::ViewportId::ROOT]
                        .repaint_delay
                        .is_zero(),
                    "egui must request another frame while the window is sizing"
                );
            }
            let (layout, ..) = frame(Vec::new());
            let toggle = label_center(&layout, "Show fn64 HUD (F3 in game)").expect("HUD checkbox");
            let (layout, _, dirty, closed, hud_open) = frame(click(toggle));
            assert!(hud_open && dirty && !closed);
            let smooth = label_center(&layout, "Smooth").expect("visible Smooth selector");
            let (selected, filter, dirty, closed, _) = frame(click(smooth));
            assert_eq!(filter, DisplayFilter::Smooth);
            assert!(dirty && !closed);
            let button = label_center(&selected, action).expect("visible panel action");
            let (_, filter, dirty, closed, hud_open) = frame(click(button));
            assert_eq!(filter, DisplayFilter::Smooth);
            assert!(!dirty && closed && hud_open);
        }
    }
}
