//! Settings overlay and stack/fps HUD built on `egui` 0.36.
//!
//! Preserves the N64 hardware accent palette and enlarged typography
//! (`Small = 13 pt`, `Body/Button = 16 pt`, `Monospace = 15.5 pt`,
//! `Heading = 22 pt`) while keeping all mutations behind typed [`UiCommand`]s.

use crate::controls::{
    draw_controls_inspector, BindingRowData, BuiltInPreset, ControlScope, ControllerProfile,
    ControlsAction, ControlsInspectorMode, ControlsInspectorSnapshot, ControlsInspectorState,
    OnePadScreen, PhysicalButton, PortControlsStatus,
};
use crate::model::{
    apply_deadzone_f, AntiAliasing, AudioSnapshot, CameraAspect, Capture,
    CaptureResolution, CrtMode, DebugSnapshot, DisplayFilter, FrameRateTarget, GamepadNavEvent,
    HdrMode, HudReadout, InputSnapshot, MotionInterpolation, MsaaMode, N64Button, NetplayMode,
    NetplaySnapshot,
    NetplayStatus, RemasterLightingMode, RenderResolution, SpriteFilter, Tab, UiCommand,
    UiSnapshot, UpscaleStyle, VideoSnapshot,
};
use egui::{Align2, Color32, CornerRadius, Pos2, Rect, RichText, Stroke, Vec2};

// The N64's own hardware palette carries the accents; everything else stays quiet.
pub(crate) const SMOKE: Color32 = Color32::from_rgb(0x14, 0x14, 0x17);
pub(crate) const INK: Color32 = Color32::from_rgb(0xE8, 0xE6, 0xE1);
pub(crate) const A_BLUE: Color32 = Color32::from_rgb(0x2E, 0x64, 0xFE);
pub(crate) const B_GREEN: Color32 = Color32::from_rgb(0x00, 0xA6, 0x51);
pub(crate) const START_RED: Color32 = Color32::from_rgb(0xE6, 0x00, 0x12);
pub(crate) const C_YELLOW: Color32 = Color32::from_rgb(0xF5, 0xB3, 0x01);
pub(crate) const MUTED: Color32 = Color32::from_rgb(0x8A, 0x88, 0x83);

/// Output of one host-neutral UI frame (`Overlay::run_frame`).
///
/// Hosts that render with wgpu must pass `full_output` to
/// [`Overlay::prepare_gpu_frame`] (or explicitly clear `full_output.textures_delta`
/// in headless tests), because egui emits one-time font-atlas texture uploads
/// that are lost if dropped unapplied.
pub struct UiFrame {
    pub full_output: egui::FullOutput,
    pub commands: Vec<UiCommand>,
    /// True when egui requested an immediate follow-up redraw (e.g. first
    /// layout measurement pass in `before_game` mode when no VI fields drive redraws).
    pub needs_immediate_repaint: bool,
}

/// Prepared tessellation and GPU descriptor for one overlay render pass.
///
/// Must be handed to [`Overlay::finish_gpu_frame`] after the render pass (even
/// when swapchain acquisition is skipped or fails) so retired egui textures are
/// freed. Dropping a non-empty free list panics in debug builds.
#[cfg(feature = "wgpu-renderer")]
pub struct PreparedOverlayPaint {
    primitives: Vec<egui::ClippedPrimitive>,
    screen: egui_wgpu::ScreenDescriptor,
    textures_to_free: Vec<egui::TextureId>,
}

#[cfg(feature = "wgpu-renderer")]
impl PreparedOverlayPaint {
    pub(crate) fn new(
        primitives: Vec<egui::ClippedPrimitive>,
        screen: egui_wgpu::ScreenDescriptor,
        textures_to_free: Vec<egui::TextureId>,
    ) -> Self {
        Self {
            primitives,
            screen,
            textures_to_free,
        }
    }

    pub(crate) fn primitives(&self) -> &[egui::ClippedPrimitive] {
        &self.primitives
    }

    pub(crate) fn screen(&self) -> &egui_wgpu::ScreenDescriptor {
        &self.screen
    }

    pub(crate) fn take_textures_to_free(&mut self) -> Vec<egui::TextureId> {
        std::mem::take(&mut self.textures_to_free)
    }
}

#[cfg(feature = "wgpu-renderer")]
impl Drop for PreparedOverlayPaint {
    fn drop(&mut self) {
        debug_assert!(
            self.textures_to_free.is_empty() || std::thread::panicking(),
            "PreparedOverlayPaint dropped with {} unfreed textures; call Overlay::finish_gpu_frame",
            self.textures_to_free.len()
        );
    }
}

/// Host-neutral settings overlay + HUD state machine.
pub struct Overlay {
    pub open: bool,
    pub before_game: bool,
    /// Selected settings tab, persisted across redraws (not to disk).
    tab: Tab,
    input_exited: bool,
    pub capture: Option<Capture>,
    ctx: egui::Context,
    #[cfg(feature = "wgpu-renderer")]
    renderer: Option<egui_wgpu::Renderer>,
    #[cfg(feature = "wgpu-renderer")]
    renderer_format: Option<wgpu::TextureFormat>,
    /// Retained texture deltas so rebuilding `egui_wgpu::Renderer` for a new
    /// target format replays fonts and registered images without resetting
    /// `self.ctx` (preserving focus, scroll positions, and widget memory).
    #[cfg(feature = "wgpu-renderer")]
    retained_textures: std::collections::HashMap<egui::TextureId, Vec<egui::epaint::ImageDelta>>,
    #[cfg(feature = "wgpu-renderer")]
    needs_texture_replay: bool,
    /// Pending egui events drained each frame.
    events: Vec<egui::Event>,
    #[cfg(feature = "winit")]
    winit_input: crate::winit_input::WinitInputTranslator,
    started: std::time::Instant,
    /// Reset is deliberately two-step: a stray click must not replace every
    /// binding in a persistent user config.
    reset_armed: bool,
    /// Persistent presentation state for the Comp B + Comp C Controls Inspector.
    controls_state: ControlsInspectorState,
    /// True when the latest Controls snapshot had an active game for per-game scope.
    last_can_use_per_game: bool,
    /// Whether the opt-in Debug tab is enabled by the host (`UiSnapshot::debug`).
    debug_tab_enabled: bool,
}

impl Default for Overlay {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn apply_n64_theme(ctx: &egui::Context) {
    ctx.set_fonts(crate::couch::theme::build_font_definitions());
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(0x0E, 0x10, 0x16);
    visuals.window_fill = Color32::from_rgb(0x0E, 0x10, 0x16);
    visuals.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x2A, 0x2F, 0x3E));
    visuals.window_corner_radius = CornerRadius::same(10);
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
}

impl Overlay {
    pub fn new() -> Self {
        let ctx = egui::Context::default();
        apply_n64_theme(&ctx);
        Self {
            open: false,
            before_game: false,
            tab: Tab::default(),
            input_exited: false,
            capture: None,
            ctx,
            #[cfg(feature = "wgpu-renderer")]
            renderer: None,
            #[cfg(feature = "wgpu-renderer")]
            renderer_format: None,
            #[cfg(feature = "wgpu-renderer")]
            retained_textures: std::collections::HashMap::new(),
            #[cfg(feature = "wgpu-renderer")]
            needs_texture_replay: false,
            events: Vec::new(),
            #[cfg(feature = "winit")]
            winit_input: crate::winit_input::WinitInputTranslator::new(),
            started: std::time::Instant::now(),
            reset_armed: false,
            controls_state: ControlsInspectorState::default(),
            last_can_use_per_game: false,
            debug_tab_enabled: false,
        }
    }

    /// Explicitly configure whether the opt-in Debug tab is reachable.
    /// [`Self::run_frame`] also synchronizes this from `snapshot.debug.is_some()`.
    pub fn set_debug_tab_enabled(&mut self, enabled: bool) {
        self.debug_tab_enabled = enabled;
        if !enabled && self.tab == Tab::Debug {
            self.tab = Tab::Input;
        }
    }

    fn available_tabs(&self) -> Vec<Tab> {
        let mut tabs = vec![Tab::Input, Tab::Video, Tab::Audio, Tab::Netplay];
        if self.debug_tab_enabled {
            tabs.push(Tab::Debug);
        }
        tabs
    }

    /// Expose the underlying `egui::Context` for callers inspecting style or
    /// running custom host panels.
    pub fn context(&self) -> &egui::Context {
        &self.ctx
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// Whether anything needs the egui pass this frame.
    pub fn active(&self, hud_visible: bool) -> bool {
        self.open || hud_visible
    }

    /// Whether anything (settings, HUD, or live input visualizer) needs the
    /// egui pass this frame.
    pub fn active_with_overlays(
        &self,
        hud_visible: bool,
        input_visualizer_visible: bool,
    ) -> bool {
        self.open || hud_visible || input_visualizer_visible
    }

    /// True when an egui widget (e.g. a room-code or IP text field) currently
    /// holds keyboard focus.
    pub fn wants_keyboard_input(&self) -> bool {
        self.open && self.capture.is_none() && self.ctx.egui_wants_keyboard_input()
    }

    /// Remember even a close and reopen between two controller polls.
    pub fn take_input_exit(&mut self) -> bool {
        std::mem::take(&mut self.input_exited)
    }

    pub fn toggle(&mut self) {
        self.input_exited |= self.open && self.tab == Tab::Input;
        self.open = !self.open;
        self.capture = None;
        self.reset_armed = false;
        if !self.open {
            self.controls_state.clear_draft();
            self.controls_state.reset_subscreen();
        } else {
            self.controls_state.request_initial_focus = true;
        }
        // Undrained input events from the closing frame must not replay into
        // the next open.
        self.events.clear();
    }

    pub fn close(&mut self) {
        self.input_exited |= self.tab == Tab::Input;
        self.open = false;
        self.capture = None;
        self.reset_armed = false;
        self.controls_state.clear_draft();
        self.controls_state.reset_subscreen();
    }

    /// Jump to a tab (F1/F2/F3 while the panel is open). Drops any pending
    /// capture slot so switching tabs abandons an armed rebind. Selecting
    /// [`Tab::Debug`] while the opt-in Debug tab is disabled is ignored.
    pub fn select_tab(&mut self, tab: Tab) {
        if tab == Tab::Debug && !self.debug_tab_enabled {
            return;
        }
        self.set_tab(tab);
        self.capture = None;
    }

    fn set_tab(&mut self, tab: Tab) {
        self.input_exited |= self.tab == Tab::Input && tab != Tab::Input;
        self.tab = tab;
    }

    /// Drive the overlay 100% from gamepad navigation events (no mouse or
    /// keyboard required). Returns `true` when the overlay state or event queue
    /// changed and a redraw is needed.
    pub fn handle_gamepad_nav(&mut self, event: GamepadNavEvent) -> bool {
        match event {
            GamepadNavEvent::ToggleOverlay => {
                if self.capture.is_some() {
                    return false;
                }
                if self.open {
                    self.close();
                } else {
                    self.open = true;
                }
                true
            }
            GamepadNavEvent::PrevTab if self.open && self.capture.is_none() => {
                let tabs = self.available_tabs();
                let idx = tabs.iter().position(|&t| t == self.tab).unwrap_or(0);
                self.set_tab(tabs[(idx + tabs.len() - 1) % tabs.len()]);
                self.reset_armed = false;
                true
            }
            GamepadNavEvent::NextTab if self.open && self.capture.is_none() => {
                let tabs = self.available_tabs();
                let idx = tabs.iter().position(|&t| t == self.tab).unwrap_or(0);
                self.set_tab(tabs[(idx + 1) % tabs.len()]);
                self.reset_armed = false;
                true
            }
            GamepadNavEvent::Back if self.open => {
                if self.capture.take().is_some() {
                    return true;
                }
                if self.tab == Tab::Input {
                    if self.controls_state.profile_picker_open {
                        self.controls_state.profile_picker_open = false;
                        return true;
                    }
                    if self.controls_state.screen != OnePadScreen::Main {
                        if self.controls_state.screen == OnePadScreen::ChangeButton
                            && self.controls_state.selected_physical.is_some()
                        {
                            self.controls_state.selected_physical = None;
                            self.controls_state.preview_target = None;
                        } else {
                            self.controls_state.screen = OnePadScreen::Main;
                            self.controls_state.request_initial_focus = true;
                        }
                        return true;
                    }
                    if self.controls_state.draft_dirty && self.last_can_use_per_game {
                        self.controls_state.screen = OnePadScreen::KeepLayout;
                        self.controls_state.request_initial_focus = true;
                        return true;
                    }
                }
                self.close();
                true
            }
            GamepadNavEvent::Up if self.open && self.capture.is_none() => {
                if self.tab == Tab::Input
                    && self
                        .controls_state
                        .step_target_grid_focus(&self.ctx, 0, -1)
                {
                    return true;
                }
                self.push_nav_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                true
            }
            GamepadNavEvent::Down if self.open && self.capture.is_none() => {
                if self.tab == Tab::Input
                    && self.controls_state.step_target_grid_focus(&self.ctx, 0, 1)
                {
                    return true;
                }
                self.push_nav_key(egui::Key::Tab, egui::Modifiers::NONE);
                true
            }
            GamepadNavEvent::Left if self.open && self.capture.is_none() => {
                if self.tab == Tab::Input
                    && self
                        .controls_state
                        .step_target_grid_focus(&self.ctx, -1, 0)
                {
                    return true;
                }
                self.push_nav_key(egui::Key::ArrowLeft, egui::Modifiers::NONE);
                true
            }
            GamepadNavEvent::Right if self.open && self.capture.is_none() => {
                if self.tab == Tab::Input
                    && self.controls_state.step_target_grid_focus(&self.ctx, 1, 0)
                {
                    return true;
                }
                self.push_nav_key(egui::Key::ArrowRight, egui::Modifiers::NONE);
                true
            }
            GamepadNavEvent::Activate if self.open && self.capture.is_none() => {
                // `Space` activates buttons, checkboxes, and selectable labels in
                // egui without opening numeric DragValue text boxes into text-edit mode.
                self.push_nav_key(egui::Key::Space, egui::Modifiers::NONE);
                true
            }
            GamepadNavEvent::Options if self.open && self.tab == Tab::Input => {
                // `X` / `Square` clears the focused binding (or armed capture).
                self.push_nav_key(egui::Key::Delete, egui::Modifiers::NONE);
                true
            }
            _ => false,
        }
    }

    fn push_nav_key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        self.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        });
        self.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers,
        });
    }

    /// Queue a raw `egui::Event` directly (used by non-winit hosts and tests).
    pub fn push_event(&mut self, event: egui::Event) {
        self.events.push(event);
    }

    /// Translate one `winit::event::WindowEvent` into egui events.
    ///
    /// Always tracks `ModifiersChanged` so releasing Shift/Ctrl/Cmd while
    /// closed never leaves stale modifiers on reopen. Pointer events are
    /// ignored when neither the settings overlay nor the HUD is visible.
    /// Keyboard text/editing events are only forwarded while the settings
    /// overlay is open, no rebind capture is armed, AND an egui widget
    /// explicitly wants keyboard input (e.g. a focused text field) so Tab,
    /// Enter, or arrow keys never unexpectedly drive unfocused buttons/sliders.
    #[cfg(feature = "winit")]
    pub fn on_window_event(
        &mut self,
        event: &winit::event::WindowEvent,
        scale_factor: f32,
        hud_visible: bool,
    ) {
        if let winit::event::WindowEvent::ModifiersChanged(mods) = event {
            self.winit_input.on_modifiers_changed(mods);
            return;
        }
        if !self.open && !hud_visible {
            self.events.clear();
            return;
        }
        let accept_keyboard = self.wants_keyboard_input();
        self.winit_input
            .translate(event, scale_factor, accept_keyboard, &mut self.events);
    }

    /// Resolve an arriving keyboard key against an armed capture slot.
    ///
    /// Pass `is_clear = true` for Delete/Backspace (which clears either a
    /// keyboard or gamepad slot). Disarms `self.capture` when a resolution is
    /// returned.
    pub fn resolve_key_capture(&mut self, is_clear: bool) -> Option<CaptureResolution> {
        let resolution = match self.capture {
            Some(Capture::Key(target)) if is_clear => CaptureResolution::UnbindKey(target),
            Some(Capture::Pad(target)) if is_clear => CaptureResolution::UnbindPad(target),
            Some(Capture::Key(target)) => CaptureResolution::BindKey(target),
            Some(Capture::Pad(_)) | None => return None,
        };
        self.capture = None;
        Some(resolution)
    }

    /// True when the Input tab is waiting for a raw physical controller button
    /// press in Phase A of "Change a button".
    pub fn controls_awaiting_physical_button(&self) -> bool {
        self.open
            && self.tab == Tab::Input
            && self.controls_state.awaiting_physical_button()
    }

    /// Feed a pressed physical gamepad button into One Pad's "Change a button"
    /// screen when waiting for button selection.
    pub fn select_controls_physical_button(&mut self, button: PhysicalButton) -> bool {
        if self.controls_awaiting_physical_button() {
            self.controls_state.select_physical_button(button);
            return true;
        }
        false
    }

    /// Cancel Phase A of "Change a button" back to Main (triggered by Circle/Back).
    pub fn cancel_controls_physical_pick(&mut self) -> bool {
        if self.controls_awaiting_physical_button() {
            self.controls_state.screen = OnePadScreen::Main;
            self.controls_state.request_initial_focus = true;
            return true;
        }
        false
    }

    /// Access the controls presentation state (for tests and snapshot setup).
    pub fn controls_state_mut(&mut self) -> &mut ControlsInspectorState {
        &mut self.controls_state
    }

    /// Resolve an arriving gamepad button against an armed gamepad capture
    /// slot, returning the target N64 button and disarming `self.capture`.
    pub fn resolve_pad_capture(&mut self) -> Option<N64Button> {
        let Capture::Pad(target) = self.capture? else {
            return None;
        };
        self.capture = None;
        Some(target)
    }

    /// Run one UI layout/interaction step against `snapshot` and return the
    /// rendered shapes plus typed [`UiCommand`]s.
    pub fn run_frame(
        &mut self,
        screen_size_px: (u32, u32),
        scale_factor: f32,
        snapshot: &UiSnapshot<'_>,
    ) -> UiFrame {
        let width = screen_size_px.0.max(1);
        let height = screen_size_px.1.max(1);
        let scale = if scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(width as f32, height as f32) / scale,
            )),
            time: Some(self.started.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(scale);

        self.set_debug_tab_enabled(snapshot.debug.is_some());
        self.last_can_use_per_game = snapshot
            .input
            .inspector
            .as_ref()
            .is_some_and(|i| i.can_use_per_game);

        let mut capture = self.capture;
        let mut reset_armed = self.reset_armed;
        let mut controls_state = self.controls_state.clone();
        let mut tab = self.tab;
        let mut commands = Vec::new();
        let settings_open = self.open;
        let before_game = self.before_game;

        let full_output = self.ctx.clone().run_ui(raw, |ui| {
            let ctx = ui.ctx();
            if let Some(readout) = snapshot.hud {
                draw_hud(ctx, readout, &snapshot.video, !settings_open, &mut commands);
            }
            if !settings_open {
                if let Some(visualizer) = snapshot.input_visualizer.as_ref() {
                    crate::input_visualizer::draw_input_visualizer(ctx, visualizer);
                }
            }
            if settings_open {
                draw_ui(
                    ctx,
                    &snapshot.input,
                    &snapshot.video,
                    &snapshot.audio,
                    &snapshot.netplay,
                    snapshot.debug.as_ref(),
                    snapshot.title_settings,
                    snapshot.restart_pending,
                    snapshot.diagnostics,
                    &mut tab,
                    &mut capture,
                    &mut reset_armed,
                    &mut controls_state,
                    before_game,
                    &mut commands,
                );
            }
        });

        self.capture = capture;
        self.reset_armed = reset_armed;
        self.controls_state = controls_state;
        self.set_tab(tab);
        if commands.iter().any(|cmd| matches!(cmd, UiCommand::CloseOverlay)) {
            self.close();
        }

        let needs_immediate_repaint = self.before_game
            && self.open
            && full_output.viewport_output[&egui::ViewportId::ROOT]
                .repaint_delay
                .is_zero();

        UiFrame {
            full_output,
            commands,
            needs_immediate_repaint,
        }
    }

    /// Create or rebuild the egui GPU pipeline for `surface_format`.
    ///
    /// Preserves `egui::Context` state (focus, scroll offsets, widget memory)
    /// across target-format transitions (e.g. toggling HDR live) and replays
    /// retained font/image textures into the rebuilt renderer on the next
    /// [`Self::prepare_gpu_frame`].
    #[cfg(feature = "wgpu-renderer")]
    pub fn prepare_wgpu(&mut self, device: &wgpu::Device, surface_format: wgpu::TextureFormat) {
        if self.renderer_format == Some(surface_format) && self.renderer.is_some() {
            return;
        }
        self.renderer = Some(egui_wgpu::Renderer::new(
            device,
            surface_format,
            egui_wgpu::RendererOptions {
                msaa_samples: 1,
                depth_stencil_format: None,
                ..Default::default()
            },
        ));
        self.renderer_format = Some(surface_format);
        self.needs_texture_replay = true;
    }

    /// Upload font/image texture deltas and tessellate shapes BEFORE acquiring
    /// the swapchain drawable. egui emits each font atlas update once, so
    /// uploading before acquisition ensures a skipped drawable never drops it.
    #[cfg(feature = "wgpu-renderer")]
    pub fn prepare_gpu_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_format: wgpu::TextureFormat,
        mut full_output: egui::FullOutput,
        screen_size_px: (u32, u32),
    ) -> PreparedOverlayPaint {
        let pixels_per_point = full_output.pixels_per_point;
        let primitives = self.ctx.tessellate(full_output.shapes, pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [screen_size_px.0.max(1), screen_size_px.1.max(1)],
            pixels_per_point,
        };
        self.prepare_wgpu(device, surface_format);
        let renderer = self
            .renderer
            .as_mut()
            .expect("prepare_wgpu initializes renderer");
        if std::mem::take(&mut self.needs_texture_replay) {
            for (id, deltas) in &self.retained_textures {
                for delta in deltas {
                    renderer.update_texture(device, queue, *id, delta);
                }
            }
        }
        for (id, deltas) in full_output.textures_delta.set.drain() {
            let history = self.retained_textures.entry(id).or_default();
            for delta in deltas {
                renderer.update_texture(device, queue, id, &delta);
                if delta.is_whole() {
                    history.clear();
                }
                history.push(delta);
            }
        }
        PreparedOverlayPaint {
            primitives,
            screen,
            textures_to_free: full_output.textures_delta.free.drain().collect(),
        }
    }

    /// Encode the overlay render pass on top of the already-encoded game frame
    /// (`LoadOp::Load`). Call inside the presenter's command-encoder closure.
    #[cfg(feature = "wgpu-renderer")]
    pub fn encode_gpu_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        prepared: &PreparedOverlayPaint,
    ) {
        self.encode_gpu_frame_with_load(
            device,
            queue,
            encoder,
            target,
            prepared,
            wgpu::LoadOp::Load,
        );
    }

    /// Encode the overlay into a dedicated offscreen `Rgba8UnormSrgb` target
    /// cleared to transparent, for linear-light compositing over an HDR scene.
    #[cfg(feature = "wgpu-renderer")]
    pub fn encode_gpu_frame_cleared(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        prepared: &PreparedOverlayPaint,
    ) {
        self.encode_gpu_frame_with_load(
            device,
            queue,
            encoder,
            target,
            prepared,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
    }

    #[cfg(feature = "wgpu-renderer")]
    fn encode_gpu_frame_with_load(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        prepared: &PreparedOverlayPaint,
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        let renderer = self
            .renderer
            .as_mut()
            .expect("prepare_gpu_frame must run before encode_gpu_frame");
        let user_buffers = renderer.update_buffers(
            device,
            queue,
            encoder,
            &prepared.primitives,
            &prepared.screen,
        );
        debug_assert!(user_buffers.is_empty(), "no egui paint callbacks in use");
        let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64 overlay"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        renderer.render(
            &mut pass.forget_lifetime(),
            &prepared.primitives,
            &prepared.screen,
        );
    }

    /// Free textures retired by egui after the frame's render pass completes.
    #[cfg(feature = "wgpu-renderer")]
    pub fn finish_gpu_frame(&mut self, mut prepared: PreparedOverlayPaint) {
        let free_ids = std::mem::take(&mut prepared.textures_to_free);
        if let Some(renderer) = self.renderer.as_mut() {
            for id in free_ids {
                renderer.free_texture(&id);
                self.retained_textures.remove(&id);
            }
        }
    }
}

/// The HUD accepts pointer input in game. Settings takes over when its modal is open.
fn draw_hud(
    ctx: &egui::Context,
    readout: &HudReadout,
    video: &VideoSnapshot<'_>,
    interactive: bool,
    commands: &mut Vec<UiCommand>,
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
                    .chain([
                        ("3D", &readout.geometry),
                        ("Camera", &readout.camera),
                        ("Rate", &readout.frame_rate),
                    ])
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
                    camera_selector(ui, video, id, commands);
                }
                if let Some(id) = video
                    .resolution_id
                    .filter(|_| interactive && readout.geometry_supported)
                {
                    let label = if readout.scale_shortcut {
                        "3D resolution  F4"
                    } else {
                        "3D resolution"
                    };
                    resolution_selector(ui, video, id, label, commands);
                }
                ui.label(
                    RichText::new(readout.live.as_deref().unwrap_or("measuring…"))
                        .color(if readout.live.is_some() { INK } else { MUTED })
                        .monospace(),
                );
            });
        });
}

#[allow(dead_code)]
fn accent(button: N64Button) -> Color32 {
    match button {
        N64Button::A => A_BLUE,
        N64Button::B => B_GREEN,
        N64Button::Start => START_RED,
        N64Button::CUp | N64Button::CDown | N64Button::CLeft | N64Button::CRight => C_YELLOW,
        _ => MUTED,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_ui(
    ctx: &egui::Context,
    input: &InputSnapshot<'_>,
    video: &VideoSnapshot<'_>,
    audio: &AudioSnapshot<'_>,
    netplay: &NetplaySnapshot<'_>,
    debug: Option<&DebugSnapshot<'_>>,
    title_settings: &[crate::settings::TitleSettingEntry<'_>],
    restart_pending: bool,
    diagnostics: crate::model::DiagnosticStatus<'_>,
    tab: &mut Tab,
    capture: &mut Option<Capture>,
    reset_armed: &mut bool,
    controls_state: &mut ControlsInspectorState,
    before_game: bool,
    commands: &mut Vec<UiCommand>,
) {
    let screen = ctx.content_rect();

    // Concept 4 ("Side Rail"): when paused in-game on Tab::Input, dock a sleek
    // right-edge rail beside the paused game viewport instead of covering the
    // game with a dimmed modal box.
    if *tab == Tab::Input && !before_game {
        let rail_w = (screen.width() * 0.33).clamp(320.0, 420.0).min(screen.width());
        let rail_rect = Rect::from_min_max(
            Pos2::new(screen.right() - rail_w, screen.top()),
            screen.max,
        );
        egui::Area::new(egui::Id::new("fn64-controls-side-rail"))
            .order(egui::Order::Foreground)
            .fade_in(false)
            .fixed_pos(rail_rect.min)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgb(0x0B, 0x0D, 0x12))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(0x1F, 0x25, 0x33)))
                    .inner_margin(egui::Margin::symmetric(20, 14))
                    .show(ui, |ui| {
                        ui.set_width((rail_w - 40.0).max(260.0));
                        ui.set_min_height((screen.height() - 28.0).max(200.0));
                        ui.set_max_height((screen.height() - 28.0).max(200.0));

                        // Quiet top tab strip so Video / Audio / Netplay / Debug remain 1 click away.
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            let mut tab_chip = |target: Tab, label: &str| {
                                let active = *tab == target;
                                let resp = ui.add(
                                    egui::Button::new(
                                        RichText::new(label)
                                            .size(12.0)
                                            .color(if active { INK } else { MUTED })
                                            .strong(),
                                    )
                                    .frame(false),
                                );
                                if resp.clicked() {
                                    *tab = target;
                                    *capture = None;
                                }
                            };
                            tab_chip(Tab::Input, "Controls");
                            tab_chip(Tab::Video, "Video");
                            tab_chip(Tab::Audio, "Audio");
                            tab_chip(Tab::Netplay, "Netplay");
                            if debug.is_some() {
                                tab_chip(Tab::Debug, "Debug");
                            }
                        });
                        ui.add_space(6.0);

                        let rail_body_h = (screen.height() - 64.0).max(220.0);
                        draw_input_tab(
                            ui,
                            input,
                            capture,
                            reset_armed,
                            controls_state,
                            rail_body_h,
                            ControlsInspectorMode::DesktopOverlay,
                            commands,
                        );
                    });
            });
        return;
    }

    // Dim the game underneath so the panel reads as a modal layer.
    egui::Area::new(egui::Id::new("fn64-dim"))
        .order(egui::Order::Background)
        .fixed_pos(Pos2::ZERO)
        .show(ctx, |ui| {
            ui.painter().rect_filled(
                ctx.content_rect(),
                CornerRadius::ZERO,
                Color32::from_black_alpha(165),
            );
        });

    // Room for the title bar, the hint row, and the window frame's padding.
    let chrome = if matches!(diagnostics, crate::model::DiagnosticStatus::Hidden) {
        142.0
    } else {
        172.0
    };
    // NO lower floor here: a `.max(160.0)` would win whenever the viewport is
    // under 256px tall and hand the ScrollArea more height than the screen
    // has, reintroducing the clipped-title bug it exists to fix.
    let body_max_height = (screen.height() - chrome).clamp(48.0, screen.height());
    let mut window = egui::Window::new(RichText::new("SETTINGS").strong().color(INK))
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .fade_in(false)
        .max_height(screen.height() - 24.0)
        .max_width(screen.width() - 24.0);
    if *tab == Tab::Input && screen.width() >= 760.0 {
        window = window.default_width((screen.width() - 48.0).clamp(720.0, 1180.0));
    }
    window.show(ctx, |ui| {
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
                if ui
                    .selectable_label(*tab == Tab::Netplay, RichText::new("Netplay").strong())
                    .clicked()
                {
                    *tab = Tab::Netplay;
                    *capture = None;
                }
                if debug.is_some()
                    && ui
                        .selectable_label(*tab == Tab::Debug, RichText::new("Debug").strong())
                        .clicked()
                {
                    *tab = Tab::Debug;
                    *capture = None;
                }
            });
            ui.separator();
            ui.add_space(4.0);

            match *tab {
                Tab::Input => draw_input_tab(
                    ui,
                    input,
                    capture,
                    reset_armed,
                    controls_state,
                    body_max_height,
                    ControlsInspectorMode::CouchFullScreen,
                    commands,
                ),
                Tab::Video => {
                    egui::ScrollArea::vertical()
                        .max_height(body_max_height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            draw_video_tab(ui, video, title_settings, commands);
                        });
                }
                Tab::Audio => {
                    egui::ScrollArea::vertical()
                        .max_height(body_max_height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            draw_audio_tab(ui, audio, commands);
                        });
                }
                Tab::Netplay => {
                    egui::ScrollArea::vertical()
                        .max_height(body_max_height)
                        .show(ui, |ui| {
                            draw_netplay_tab(ui, netplay, commands);
                        });
                }
                Tab::Debug => {
                    if let Some(dbg) = debug {
                        egui::ScrollArea::vertical()
                            .max_height(body_max_height)
                            .show(ui, |ui| {
                                draw_debug_tab(ui, dbg, commands);
                            });
                    }
                }
            }

            ui.add_space(6.0);
            if diagnostic_action(ui, diagnostics) {
                commands.push(UiCommand::ExportDiagnosticZip);
            }
            if restart_pending {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x2A, 0x18, 0x1A))
                    .stroke(Stroke::new(1.0, START_RED))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Restart required for pending setting changes.")
                                    .color(INK)
                                    .small(),
                            );
                            if ui.button(RichText::new("Restart now").strong()).clicked() {
                                commands.push(UiCommand::RestartNow);
                            }
                        });
                    });
                ui.add_space(4.0);
            }
            ui.separator();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let action = if before_game { "Play" } else { "Done" };
                if ui.button(RichText::new(action).strong()).clicked() {
                    commands.push(UiCommand::CloseOverlay);
                }
                ui.label(
                    RichText::new("Changes save automatically")
                        .color(MUTED)
                        .small(),
                );
            });
            ui.add_space(3.0);
            let hint = match capture {
                Some(Capture::Key(_)) => "press a key to bind / Delete clears / Esc cancels",
                Some(Capture::Pad(_)) => "press a controller button / Delete clears / Esc cancels",
                None => "F1/F2/F3 switch tabs / Esc closes / F11 fullscreen",
            };
            ui.label(RichText::new(hint).color(MUTED).small());
        });
}

pub(crate) fn diagnostic_action(
    ui: &mut egui::Ui,
    status: crate::model::DiagnosticStatus<'_>,
) -> bool {
    use crate::model::DiagnosticStatus;
    let notice = match status {
        DiagnosticStatus::Hidden => return false,
        DiagnosticStatus::Ready => None,
        DiagnosticStatus::Writing => Some("Saving\u{2026}"),
        DiagnosticStatus::Saved(path) => Some(path),
        DiagnosticStatus::Failed => Some("Could not save report"),
    };
    ui.horizontal(|ui| {
        let response = ui.add_enabled(
            !matches!(status, DiagnosticStatus::Writing),
            egui::Button::new("Export Diagnostic Zip"),
        );
        if let Some(text) = notice {
            if response.has_focus() && matches!(status, DiagnosticStatus::Saved(_)) {
                response.show_tooltip_text(text);
            }
            ui.add(egui::Label::new(egui::RichText::new(text).small()).truncate())
                .on_hover_text(text);
        }
        response.clicked()
    })
    .inner
}

#[allow(clippy::too_many_arguments)]
fn draw_input_tab(
    ui: &mut egui::Ui,
    input: &InputSnapshot<'_>,
    capture: &mut Option<Capture>,
    reset_armed: &mut bool,
    controls_state: &mut ControlsInspectorState,
    body_max_height: f32,
    mode: ControlsInspectorMode,
    commands: &mut Vec<UiCommand>,
) {
    let fallback_snap;
    let inspector = match input.inspector.as_ref() {
        Some(snap) => snap,
        None => {
            fallback_snap = synthesize_inspector_from_input(input);
            &fallback_snap
        }
    };
    controls_state.confirm_reset_armed = *reset_armed;
    let mut actions = Vec::new();
    draw_controls_inspector(
        ui,
        mode,
        inspector,
        controls_state,
        capture,
        Some(body_max_height),
        None,
        &mut actions,
    );
    *reset_armed = controls_state.confirm_reset_armed;
    for action in actions {
        match action {
            ControlsAction::SelectPort(port) => commands.push(UiCommand::SelectControlPort(port)),
            ControlsAction::SetScope(scope) => commands.push(UiCommand::SetControlScope(scope)),
            ControlsAction::SetProfileOverride { port, profile } => {
                commands.push(UiCommand::SetControllerProfile { port, profile });
            }
            ControlsAction::SelectPreset(id) => commands.push(UiCommand::SelectControlPreset(id)),
            ControlsAction::SwapPhysicalButton {
                port,
                physical,
                target,
            } => {
                commands.push(UiCommand::SwapPhysicalPadButton {
                    port,
                    physical,
                    target,
                });
            }
            ControlsAction::UseGlobalForGame => commands.push(UiCommand::UseGlobalControlsForGame),
            ControlsAction::KeepForGameOnly => commands.push(UiCommand::KeepControlsForGameOnly),
            ControlsAction::KeepForEveryGame => commands.push(UiCommand::KeepControlsForEveryGame),
            ControlsAction::UndoDraft => commands.push(UiCommand::UndoControlsDraft),
            ControlsAction::Close => commands.push(UiCommand::CloseOverlay),
            ControlsAction::SaveCustomPreset { name } => {
                commands.push(UiCommand::SaveCustomControlPreset { name });
            }
            ControlsAction::DuplicatePreset {
                source_id,
                new_name,
            } => {
                commands.push(UiCommand::DuplicateControlPreset {
                    source_id,
                    new_name,
                });
            }
            ControlsAction::RenameCustomPreset { id, new_name } => {
                commands.push(UiCommand::RenameCustomControlPreset { id, new_name });
            }
            ControlsAction::DeleteCustomPreset { id } => {
                commands.push(UiCommand::DeleteCustomControlPreset { id });
            }
            ControlsAction::ResetToDefault => {
                *capture = None;
                *reset_armed = false;
                commands.push(UiCommand::RestoreInputDefaults);
            }
            ControlsAction::ArmCapture(cap) => {
                *capture = Some(cap);
            }
            ControlsAction::ClearKeyBind(target) => {
                commands.push(UiCommand::ClearKeyBinding(target));
            }
            ControlsAction::ClearPadBind(button) => {
                commands.push(UiCommand::ClearPadBinding(button));
            }
            ControlsAction::CancelCapture => {
                *capture = None;
            }
            ControlsAction::SetDeadzone { deadzone, commit } => {
                commands.push(UiCommand::SetDeadzone { deadzone, commit });
            }
            ControlsAction::CalibrateStick => commands.push(UiCommand::CalibrateStick),
            ControlsAction::SaveStickCalibration => commands.push(UiCommand::SaveStick),
            ControlsAction::CancelStickCalibration => commands.push(UiCommand::CancelStick),
            ControlsAction::ResetStickCalibration => commands.push(UiCommand::RestoreInputDefaults),
            ControlsAction::SetPak(choice) => commands.push(UiCommand::SetControlPak(choice)),
            ControlsAction::RestartForPak => commands.push(UiCommand::RestartForControlPak),
            ControlsAction::SetRumbleEnabled(enabled) => {
                commands.push(UiCommand::SetRumbleEnabled(enabled));
            }
            ControlsAction::TestRumble { port } => {
                commands.push(UiCommand::TestPortRumble { port });
            }
        }
    }
}

fn parse_legacy_pad_button(raw: &str) -> Option<PhysicalButton> {
    match raw {
        "South" => Some(PhysicalButton::South),
        "East" => Some(PhysicalButton::East),
        "West" => Some(PhysicalButton::West),
        "North" => Some(PhysicalButton::North),
        "C" => Some(PhysicalButton::C),
        "Z" => Some(PhysicalButton::Z),
        "LeftTrigger" | "L1" | "LB" => Some(PhysicalButton::LeftBumper),
        "RightTrigger" | "R1" | "RB" => Some(PhysicalButton::RightBumper),
        "LeftTrigger2" | "L2" | "LT" | "ZL" => Some(PhysicalButton::LeftTrigger),
        "RightTrigger2" | "R2" | "RT" | "ZR" => Some(PhysicalButton::RightTrigger),
        "Start" | "Menu" | "Options" => Some(PhysicalButton::Start),
        "Select" | "View" | "Share" => Some(PhysicalButton::Select),
        "Mode" | "Home" => Some(PhysicalButton::Home),
        "LeftThumb" | "L3" => Some(PhysicalButton::LeftThumb),
        "RightThumb" | "R3" => Some(PhysicalButton::RightThumb),
        "DPadUp" | "D-Up" => Some(PhysicalButton::DPadUp),
        "DPadDown" | "D-Down" => Some(PhysicalButton::DPadDown),
        "DPadLeft" | "D-Left" => Some(PhysicalButton::DPadLeft),
        "DPadRight" | "D-Right" => Some(PhysicalButton::DPadRight),
        _ => None,
    }
}

fn synthesize_inspector_from_input<'a>(input: &'a InputSnapshot<'a>) -> ControlsInspectorSnapshot<'a> {
    let connected = input.active_pad_name.is_some();
    let detected = match input.active_pad_name {
        Some(name) => {
            let lower = name.to_ascii_lowercase();
            if lower.contains("dualsense") || lower.contains("dualshock") || lower.contains("playstation") {
                ControllerProfile::PlayStation
            } else if lower.contains("n64") || lower.contains("brawler64") {
                ControllerProfile::NsoN64
            } else if lower.contains("switch") || lower.contains("pro controller") {
                ControllerProfile::SwitchPro
            } else if lower.contains("m30") || lower.contains("6-btn") || lower.contains("six") {
                ControllerProfile::SixButton
            } else if lower.contains("xbox") || lower.contains("xinput") {
                ControllerProfile::Xbox
            } else {
                ControllerProfile::GenericGamepad
            }
        }
        None => ControllerProfile::Keyboard,
    };
    let bindings = std::array::from_fn(|i| {
        let button = N64Button::ALL[i];
        let pad_raw = input.pad_button_labels[i].as_deref();
        let pad_button = pad_raw
            .and_then(parse_legacy_pad_button)
            .or_else(|| match button {
                N64Button::CUp => Some(PhysicalButton::RightStickUp),
                N64Button::CDown => Some(PhysicalButton::RightStickDown),
                N64Button::CLeft => Some(PhysicalButton::RightStickLeft),
                N64Button::CRight => Some(PhysicalButton::RightStickRight),
                _ => None,
            });
        BindingRowData {
            button,
            key_label: input.key_button_labels[i].as_deref(),
            pad_button,
            pad_fallback_label: pad_raw,
        }
    });
    let stick_key_labels = std::array::from_fn(|i| input.key_stick_labels[i].as_deref());
    let (fx, fy) = apply_deadzone_f(input.raw_stick.0, input.raw_stick.1, input.deadzone);
    ControlsInspectorSnapshot {
        selected_port: 1,
        ports: [
            PortControlsStatus {
                port: 1,
                connected,
                device_name: input.active_pad_name,
                detected_profile: detected,
                effective_profile: detected,
                profile_is_auto: true,
                rumble_ready: connected,
                guest_motor_active: false,
                test_rumble_active: false,
            },
            PortControlsStatus {
                port: 2,
                ..Default::default()
            },
            PortControlsStatus {
                port: 3,
                ..Default::default()
            },
            PortControlsStatus {
                port: 4,
                ..Default::default()
            },
        ],
        scope: ControlScope::Global,
        game_title: None,
        can_use_per_game: false,
        has_game_override: false,
        active_preset_id: BuiltInPreset::Modern.id(),
        global_preset_label: BuiltInPreset::Modern.one_pad_title(),
        custom_presets: &[],
        bindings,
        stick_key_labels,
        raw_stick: input.raw_stick,
        n64_stick: (
            (fx * 80.0).round().clamp(-80.0, 80.0) as i8,
            (fy * 80.0).round().clamp(-80.0, 80.0) as i8,
        ),
        raw_right_stick: (0.0, 0.0),
        live_n64_buttons: 0,
        live_physical_buttons: 0,
        deadzone: input.deadzone,
        octagonal_gate: true,
        calibration: input.calibration,
        pak_choice: crate::couch::P1AccessoryChoice::RumblePak,
        pak_active: crate::couch::P1AccessoryChoice::RumblePak,
        pak_restart_required: false,
        pak_locked_reason: None,
        rumble_enabled: true,
        right_stick_threshold_percent: 50,
        status_notice: None,
    }
}

fn camera_selector(
    ui: &mut egui::Ui,
    video: &VideoSnapshot<'_>,
    id: &str,
    commands: &mut Vec<UiCommand>,
) {
    use CameraAspect::{Original, Ultrawide, Widescreen};
    ui.horizontal(|ui| {
        ui.label("Game camera");
        let mut selected = video.camera_aspect;
        for (aspect, label) in [
            (Original, "Original 4:3"),
            (Widescreen, "Widescreen 16:9"),
            (Ultrawide, "Ultrawide 21:9"),
        ] {
            if ui.selectable_value(&mut selected, aspect, label).changed() {
                commands.push(UiCommand::SetGameCamera {
                    profile_id: id.to_owned(),
                    aspect,
                });
            }
        }
    });
}

fn resolution_selector(
    ui: &mut egui::Ui,
    video: &VideoSnapshot<'_>,
    id: &str,
    label: &str,
    commands: &mut Vec<UiCommand>,
) {
    use RenderResolution::{Double, Native, Quadruple};
    use UpscaleStyle::{CrispHd, NativeMatch};
    ui.horizontal(|ui| {
        ui.label(label);
        let mut resolution = video.game_resolution;
        for (scale, name) in [(Native, "Native"), (Double, "2×"), (Quadruple, "4×")] {
            if ui.selectable_value(&mut resolution, scale, name).changed() {
                commands.push(UiCommand::SetGameResolution {
                    profile_id: id.to_owned(),
                    resolution: scale,
                });
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label("Upscale style");
        let mut style = video.upscale_style;
        for (value, name) in [(CrispHd, "Crisp HD"), (NativeMatch, "Native Match")] {
            if ui.selectable_value(&mut style, value, name).changed() {
                commands.push(UiCommand::SetUpscaleStyle(value));
            }
        }
    });
    ui.horizontal(|ui| {
        use SpriteFilter::{EdgeSmooth, Off, Smart2d, Smooth};
        ui.label("2D HUD filter");
        let mut filter = video.sprite_filter;
        for (value, name) in [
            (Off, "Off"),
            (Smooth, "Smooth"),
            (EdgeSmooth, "Edge Smooth"),
            (Smart2d, "Smart 2D"),
        ] {
            if ui.selectable_value(&mut filter, value, name).changed() {
                commands.push(UiCommand::SetSpriteFilter(value));
            }
        }
    });
    ui.horizontal(|ui| {
        use MsaaMode::{Off, X4};
        ui.label("MSAA");
        let mut msaa = video.msaa;
        for (value, name) in [(Off, "Off"), (X4, "4×")] {
            if ui.selectable_value(&mut msaa, value, name).changed() {
                commands.push(UiCommand::SetMsaa(value));
            }
        }
    });
    if video.game_resolution == RenderResolution::Native {
        ui.label(
            RichText::new("2D HUD filter and MSAA apply at 2× and 4×.")
                .color(MUTED)
                .small(),
        );
    }
}

fn draw_video_tab(
    ui: &mut egui::Ui,
    video: &VideoSnapshot<'_>,
    title_settings: &[crate::settings::TitleSettingEntry<'_>],
    commands: &mut Vec<UiCommand>,
) {
    ui.label(RichText::new("DISPLAY").color(MUTED).small().strong());
    ui.horizontal(|ui| {
        let mut hud = video.hud_visible;
        if ui
            .checkbox(&mut hud, "Show fn64 HUD (F3 in game)")
            .changed()
        {
            commands.push(UiCommand::SetHudVisible(hud));
        }
        let mut input_vis = video.input_visualizer_visible;
        if ui
            .checkbox(&mut input_vis, "Show input overlay")
            .changed()
        {
            commands.push(UiCommand::SetInputVisualizerVisible(input_vis));
        }
    });
    let title_owns_camera = title_settings.iter().any(|entry| entry.decl.key == "camera");
    if let Some(id) = video.widescreen_profile_id {
        if !title_owns_camera {
            camera_selector(ui, video, id, commands);
            ui.label(
                RichText::new(
                    "Widescreen expands the match camera horizontally. Menus keep their original framing.",
                )
                .color(MUTED)
                .small(),
            );
        }
    }
    if let Some(id) = video.resolution_id.filter(|_| video.geometry_supported) {
        resolution_selector(ui, video, id, "3D resolution", commands);
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        use AntiAliasing::{Fxaa, Off};
        ui.label("Anti-aliasing");
        let mut mode = video.anti_aliasing;
        for (value, name) in [(Off, "Off"), (Fxaa, "FXAA")] {
            if ui.selectable_value(&mut mode, value, name).changed() {
                commands.push(UiCommand::SetAntiAliasing(value));
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label("Display filter");
        let mut filter = video.display_filter;
        for (value, name) in [
            (DisplayFilter::Sharp, "Sharp"),
            (DisplayFilter::Smooth, "Smooth"),
        ] {
            if ui.selectable_value(&mut filter, value, name).changed() {
                commands.push(UiCommand::SetDisplayFilter(value));
            }
        }
    });
    ui.horizontal(|ui| {
        let mut vi_deblur = video.vi_deblur;
        if ui.checkbox(&mut vi_deblur, "VI de-blur").changed() {
            commands.push(UiCommand::SetViDeblur(vi_deblur));
        }
        let mut integer_scale = video.integer_scale;
        if ui.checkbox(&mut integer_scale, "Integer scaling").changed() {
            commands.push(UiCommand::SetIntegerScale(integer_scale));
        }
    });
    ui.horizontal(|ui| {
        use CrtMode::{ApertureGrille, Off, Scanlines, StudioMonitor};
        ui.label("CRT shader");
        let mut mode = video.crt_mode;
        for (value, name) in [
            (Off, "Off"),
            (Scanlines, "Scanlines"),
            (ApertureGrille, "Aperture Grille"),
            (StudioMonitor, "Studio Monitor CRT"),
        ] {
            if ui.selectable_value(&mut mode, value, name).changed() {
                commands.push(UiCommand::SetCrtMode(value));
            }
        }
    });
    ui.horizontal(|ui| {
        use HdrMode::{Auto, Off};
        ui.label("HDR output");
        let mut mode = video.hdr_mode;
        for (value, name) in [(Off, "Off"), (Auto, "Auto")] {
            if ui.selectable_value(&mut mode, value, name).changed() {
                commands.push(UiCommand::SetHdrMode(value));
            }
        }
        ui.add_space(12.0);
        ui.label("Remaster lighting");
        let mut lighting = video.remaster_lighting;
        for (value, name) in [
            (RemasterLightingMode::Off, "Off"),
            (RemasterLightingMode::Subtle, "Subtle"),
        ] {
            if ui.selectable_value(&mut lighting, value, name).changed() {
                commands.push(UiCommand::SetRemasterLighting(value));
            }
        }
    });
    if video.hdr_mode == HdrMode::Auto {
        let status = if video.hdr_active {
            "HDR is on."
        } else {
            "This display does not support HDR; using SDR."
        };
        ui.label(RichText::new(status).color(MUTED).small());
    }
    if video.interpolation_supported {
        ui.horizontal(|ui| {
            use FrameRateTarget::{Hz120, Hz30, Hz60, Native};
            ui.label("Frame rate");
            let mut target = video.frame_rate_target;
            for (value, name) in [
                (Native, "Native"),
                (Hz30, "30 Hz"),
                (Hz60, "60 Hz"),
                (Hz120, "120 Hz"),
            ] {
                if ui.selectable_value(&mut target, value, name).changed() {
                    commands.push(UiCommand::SetFrameRateTarget(value));
                }
            }
        });
        let badge_color = match video.frame_rate_compatibility {
            crate::model::FrameRateCompatibility::Supported { .. } => B_GREEN,
            crate::model::FrameRateCompatibility::LimitedToNativeMotion(_) => MUTED,
            crate::model::FrameRateCompatibility::Warning(_) => C_YELLOW,
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(video.frame_rate_compatibility.short_badge())
                    .color(badge_color)
                    .small()
                    .strong(),
            );
            ui.label(
                RichText::new(video.frame_rate_compatibility.detail_text())
                    .color(MUTED)
                    .small(),
            );
        });
        ui.add_space(4.0);
        let mut smooth_motion = video.motion_interpolation.is_enabled();
        if ui
            .checkbox(&mut smooth_motion, "Smooth 3D motion")
            .changed()
        {
            commands.push(UiCommand::SetMotionInterpolation(if smooth_motion {
                MotionInterpolation::Guarded3d
            } else {
                MotionInterpolation::Off
            }));
        }
        ui.label(
            RichText::new(crate::model::SMOOTH_3D_MOTION_DISCLOSURE)
                .color(MUTED)
                .small(),
        );
        if video.motion_interpolation.is_enabled() {
            if video.motion_active {
                ui.label(
                    RichText::new("Active — rendering guarded 3D intermediate frames.")
                        .color(B_GREEN)
                        .small()
                        .strong(),
                );
            } else if let Some(reason) = video.motion_inactive_reason {
                ui.label(
                    RichText::new(format!("Inactive: {reason}"))
                        .color(C_YELLOW)
                        .small(),
                );
            }
        }
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Overscan crop");
        let mut overscan = video.overscan;
        if ui
            .add(egui::Slider::new(&mut overscan, 0..=16).suffix(" px"))
            .changed()
        {
            commands.push(UiCommand::SetOverscan(overscan));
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

    ui.add_space(4.0);
    if video.widescreen_profile_id.is_none() {
        let mut zoom_fill = video.zoom_fill;
        if ui
            .checkbox(&mut zoom_fill, "Stretch image to fill window")
            .changed()
        {
            commands.push(UiCommand::SetZoomFill(zoom_fill));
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

    if !title_settings.is_empty() {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(RichText::new("TITLE SETTINGS").color(MUTED).small().strong());
        draw_title_settings(ui, title_settings, commands);
    }
}

fn draw_title_settings(
    ui: &mut egui::Ui,
    entries: &[crate::settings::TitleSettingEntry<'_>],
    commands: &mut Vec<UiCommand>,
) {
    use crate::settings::{SettingKind, SettingScope, SettingValue};
    for entry in entries {
        let decl = entry.decl;
        ui.add_space(4.0);
        let draw_badges = |ui: &mut egui::Ui| {
            if decl.scope == SettingScope::Simulation {
                ui.label(RichText::new("SYNCED").color(C_YELLOW).small().strong());
            }
            if decl.requires_restart {
                ui.label(RichText::new("RESTART").color(START_RED).small().strong());
            }
        };
        match (decl.kind, &entry.value) {
            (SettingKind::Bool, SettingValue::Bool(current)) => {
                let mut val = *current;
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut val, decl.label).changed() {
                        commands.push(UiCommand::SetTitleSetting {
                            key: decl.key.to_owned(),
                            value: SettingValue::Bool(val),
                        });
                    }
                    draw_badges(ui);
                });
            }
            (SettingKind::Enum { variants }, SettingValue::Enum(current)) => {
                ui.horizontal(|ui| {
                    ui.label(decl.label);
                    draw_badges(ui);
                    let mut selected = current.as_str();
                    for &(variant_key, variant_label) in variants {
                        if ui
                            .selectable_value(&mut selected, variant_key, variant_label)
                            .changed()
                        {
                            commands.push(UiCommand::SetTitleSetting {
                                key: decl.key.to_owned(),
                                value: SettingValue::Enum(variant_key.to_owned()),
                            });
                        }
                    }
                });
            }
            (SettingKind::IntRange { min, max, suffix }, SettingValue::Int(current)) => {
                ui.horizontal(|ui| {
                    ui.label(decl.label);
                    draw_badges(ui);
                    let mut val = *current;
                    let slider = if suffix.is_empty() {
                        egui::Slider::new(&mut val, min..=max)
                    } else {
                        egui::Slider::new(&mut val, min..=max).suffix(suffix)
                    };
                    if ui.add(slider).changed() {
                        commands.push(UiCommand::SetTitleSetting {
                            key: decl.key.to_owned(),
                            value: SettingValue::Int(val),
                        });
                    }
                });
            }
            (SettingKind::FloatRange { min, max, decimals }, SettingValue::Float(current)) => {
                ui.horizontal(|ui| {
                    ui.label(decl.label);
                    draw_badges(ui);
                    let mut val = *current;
                    if ui
                        .add(egui::Slider::new(&mut val, min..=max).fixed_decimals(decimals))
                        .changed()
                    {
                        commands.push(UiCommand::SetTitleSetting {
                            key: decl.key.to_owned(),
                            value: SettingValue::Float(val),
                        });
                    }
                });
            }
            (kind, value) => unreachable!(
                "SettingDecl `{}` kind {:?} mismatched rendered value {:?}",
                decl.key, kind, value
            ),
        }
        if !decl.description.is_empty() {
            ui.label(RichText::new(decl.description).color(MUTED).small());
        }
    }
}

fn draw_audio_tab(ui: &mut egui::Ui, audio: &AudioSnapshot<'_>, commands: &mut Vec<UiCommand>) {
    ui.label(RichText::new("AUDIO").color(MUTED).small().strong());
    ui.add_space(4.0);

    let mut volume_pct = (audio.master_volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    ui.horizontal(|ui| {
        ui.label("Master volume");
        let resp = ui.add(egui::Slider::new(&mut volume_pct, 0..=100).suffix("%"));
        if resp.changed() || resp.drag_stopped() {
            let volume = (volume_pct as f32 / 100.0).clamp(0.0, 1.0);
            let commit = resp.drag_stopped() || (resp.changed() && !resp.dragged());
            commands.push(UiCommand::SetMasterVolume { volume, commit });
        }
    });

    let mut music_pct = (audio.music_volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    ui.horizontal(|ui| {
        ui.label("Music volume");
        let resp = ui.add(egui::Slider::new(&mut music_pct, 0..=100).suffix("%"));
        if resp.changed() || resp.drag_stopped() {
            let volume = (music_pct as f32 / 100.0).clamp(0.0, 1.0);
            let commit = resp.drag_stopped() || (resp.changed() && !resp.dragged());
            commands.push(UiCommand::SetMusicVolume { volume, commit });
        }
    });

    let mut sfx_pct = (audio.sfx_volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    ui.horizontal(|ui| {
        ui.label("Game audio / SFX");
        let resp = ui.add(egui::Slider::new(&mut sfx_pct, 0..=100).suffix("%"));
        if resp.changed() || resp.drag_stopped() {
            let volume = (sfx_pct as f32 / 100.0).clamp(0.0, 1.0);
            let commit = resp.drag_stopped() || (resp.changed() && !resp.dragged());
            commands.push(UiCommand::SetSfxVolume { volume, commit });
        }
    });

    ui.label(
        RichText::new("Music controls custom soundtrack tracks; Game audio / SFX controls the game's audio stream.")
            .color(MUTED)
            .small(),
    );

    ui.add_space(4.0);
    let mut custom_pack = audio.custom_audio_pack_enabled;
    if ui
        .checkbox(&mut custom_pack, "Custom audio pack (OGG/FLAC/WAV)")
        .changed()
    {
        commands.push(UiCommand::SetCustomAudioPackEnabled(custom_pack));
    }
    let track_count_label = |n: usize| {
        if n == 1 {
            "1 track".to_owned()
        } else {
            format!("{n} tracks")
        }
    };
    let pack_status = if !audio.custom_audio_pack_enabled {
        format!(
            "Custom audio pack: off ({} indexed).",
            track_count_label(audio.audio_pack_tracks_indexed)
        )
    } else {
        match (audio.audio_pack_tracks_indexed, audio.active_music_track) {
            (0, None) => "Custom audio pack: no tracks indexed for this ROM.".to_owned(),
            (n, None) => format!("Custom audio pack: {} indexed.", track_count_label(n)),
            (n, Some(track)) => {
                format!(
                    "Custom audio pack: playing `{track}` ({} indexed).",
                    track_count_label(n)
                )
            }
        }
    };
    ui.label(RichText::new(pack_status).color(MUTED).small());

    ui.add_space(4.0);
    let mut muted = audio.muted;
    if ui.checkbox(&mut muted, "Mute audio").changed() {
        commands.push(UiCommand::SetMuted(muted));
    }

    let mut mute_unfocused = audio.mute_on_unfocus;
    if ui
        .checkbox(&mut mute_unfocused, "Mute when window is unfocused")
        .changed()
    {
        commands.push(UiCommand::SetMuteOnUnfocus(mute_unfocused));
    }

    let mut limiter = audio.limiter_enabled;
    if ui
        .checkbox(&mut limiter, "Soft peak compression (0.85 knee)")
        .on_hover_text(
            "Gently compresses peaks above -1.4 dBFS for quieter listening; off by default for unmodified output.",
        )
        .changed()
    {
        commands.push(UiCommand::SetAudioLimiter(limiter));
    }

    ui.add_space(6.0);
    let recovery_line = if audio.device_recovery_count == 0 {
        "Output device auto-recovery: active (0 recoveries)".to_owned()
    } else {
        format!(
            "Output device auto-recovery: active (recovered {}×)",
            audio.device_recovery_count
        )
    };
    ui.label(RichText::new(recovery_line).color(MUTED).small());
    ui.label(
        RichText::new("Host presentation only; guest audio timing is unaffected.")
            .color(MUTED)
            .small(),
    );
}

fn draw_netplay_tab(
    ui: &mut egui::Ui,
    netplay: &NetplaySnapshot<'_>,
    commands: &mut Vec<UiCommand>,
) {
    ui.label(
        RichText::new("LOCKSTEP NETPLAY")
            .color(MUTED)
            .small()
            .strong(),
    );
    ui.add_space(4.0);

    if netplay.locked {
        egui::Frame::NONE
            .fill(Color32::from_rgb(0x1C, 0x24, 0x2C))
            .stroke(Stroke::new(1.0, A_BLUE))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                let msg = netplay.status_detail.unwrap_or(
                    "CLI --netplay-* lockstep session active; overlay lobby controls are locked.",
                );
                ui.label(RichText::new(msg).color(INK).small());
            });
        return;
    }

    // Waiting-for-peer / Desynced status banners.
    match netplay.status {
        NetplayStatus::WaitingForPeer => {
            egui::Frame::NONE
                .fill(Color32::from_rgb(0x2B, 0x24, 0x12))
                .stroke(Stroke::new(1.0, C_YELLOW))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "Waiting for peer input — simulation paused, host audio faded.",
                        )
                        .color(C_YELLOW)
                        .small(),
                    );
                });
            ui.add_space(4.0);
        }
        NetplayStatus::Desynced => {
            egui::Frame::NONE
                .fill(Color32::from_rgb(0x2A, 0x16, 0x18))
                .stroke(Stroke::new(1.0, START_RED))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    let msg = match netplay.desync_ordinal {
                        Some(ord) => format!("Desync detected at poll {ord} — session halted."),
                        None => "Desync detected — session halted.".to_owned(),
                    };
                    ui.label(RichText::new(msg).color(START_RED).strong().small());
                });
            ui.add_space(4.0);
        }
        _ => {}
    }

    // Mode toggle: Relay Room vs Direct LAN.
    ui.horizontal(|ui| {
        ui.label("Transport");
        if ui
            .selectable_label(netplay.mode == NetplayMode::RelayRoom, "Relay Room")
            .clicked()
            && netplay.mode != NetplayMode::RelayRoom
        {
            commands.push(UiCommand::NetplaySetMode(NetplayMode::RelayRoom));
        }
        if ui
            .selectable_label(netplay.mode == NetplayMode::DirectLan, "Direct LAN")
            .clicked()
            && netplay.mode != NetplayMode::DirectLan
        {
            commands.push(UiCommand::NetplaySetMode(NetplayMode::DirectLan));
        }
    });

    match netplay.mode {
        NetplayMode::RelayRoom => {
            let mut relay_url = netplay.relay_url.to_owned();
            ui.horizontal(|ui| {
                ui.label("Relay URL");
                if ui.text_edit_singleline(&mut relay_url).changed() {
                    commands.push(UiCommand::NetplaySetRelayUrl(relay_url));
                }
            });
            let mut room_code = netplay.room_code.to_owned();
            ui.horizontal(|ui| {
                ui.label("Room code");
                if ui
                    .add(egui::TextEdit::singleline(&mut room_code).char_limit(6))
                    .changed()
                {
                    commands.push(UiCommand::NetplaySetRoomCode(
                        room_code.to_ascii_uppercase(),
                    ));
                }
            });
        }
        NetplayMode::DirectLan => {
            let mut addr = netplay.direct_addr.to_owned();
            ui.horizontal(|ui| {
                ui.label("Direct IP");
                if ui.text_edit_singleline(&mut addr).changed() {
                    commands.push(UiCommand::NetplaySetDirectAddr(addr));
                }
            });
        }
    }

    // Input delay displayed explicitly in milliseconds (1 NTSC poll ~= 16.67 ms).
    let mut delay_polls = netplay.input_delay_polls.clamp(1, 10);
    let delay_ms = f32::from(delay_polls) * (1000.0 / 60.0);
    ui.horizontal(|ui| {
        ui.label("Input delay");
        if ui.add(egui::Slider::new(&mut delay_polls, 1..=10)).changed() {
            commands.push(UiCommand::NetplaySetDelayPolls(delay_polls));
        }
        ui.label(
            RichText::new(format!("{delay_ms:.1} ms ({delay_polls} polls)"))
                .monospace()
                .small(),
        );
    });

    let mut spectator = netplay.spectator_replay;
    if ui
        .checkbox(&mut spectator, "Boot-from-start replay spectating")
        .changed()
    {
        commands.push(UiCommand::NetplaySetSpectatorReplay(spectator));
    }

    ui.add_space(4.0);
    let active = matches!(
        netplay.status,
        NetplayStatus::Hosting
            | NetplayStatus::Connecting
            | NetplayStatus::Connected
            | NetplayStatus::WaitingForPeer
    );
    ui.horizontal_wrapped(|ui| {
        if !active {
            if ui.button("Host Match").clicked() {
                commands.push(UiCommand::NetplayHost);
            }
            if ui.button("Join Match").clicked() {
                commands.push(UiCommand::NetplayJoin);
            }
        } else {
            if ui.button("Disconnect").clicked() {
                commands.push(UiCommand::NetplayDisconnect);
            }
            if ui.button("Swap P1 / P2 Ports").clicked() {
                commands.push(UiCommand::NetplaySwapPortOwnership);
            }
        }
        if netplay.status == NetplayStatus::Desynced || active {
            if ui.button("Export Desync Replay").clicked() {
                commands.push(UiCommand::NetplayExportDesyncReplay);
            }
        }
    });

    ui.add_space(4.0);
    let rtt_text = match netplay.rtt_ms {
        Some(ms) => format!("RTT: {ms} ms"),
        None => "RTT: measuring…".to_owned(),
    };
    let ownership_text = if netplay.host_owns_p1 {
        "Ports: Host=P1, Guest=P2"
    } else {
        "Ports: Host=P2, Guest=P1"
    };
    ui.horizontal(|ui| {
        ui.label(RichText::new(rtt_text).monospace().small());
        ui.separator();
        ui.label(
            RichText::new(format!("Peers: {}", netplay.peer_count))
                .color(MUTED)
                .small(),
        );
        ui.separator();
        ui.label(RichText::new(ownership_text).color(MUTED).small());
    });
    if let Some(detail) = netplay.status_detail {
        ui.label(RichText::new(detail).color(MUTED).small());
    }
}

fn draw_debug_tab(
    ui: &mut egui::Ui,
    debug: &DebugSnapshot<'_>,
    commands: &mut Vec<UiCommand>,
) {
    ui.label(
        RichText::new("DEBUG & FLIGHT RECORDER")
            .color(MUTED)
            .small()
            .strong(),
    );
    ui.add_space(4.0);

    ui.horizontal(|ui| {
        ui.label(RichText::new("Renderer").color(MUTED).small());
        ui.label(RichText::new(debug.active_renderer).monospace().small());
    });
    if let Some(policy_hex) = debug.simulation_policy_digest_hex {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Sim policy").color(MUTED).small());
            ui.label(RichText::new(policy_hex).monospace().small());
        });
    }

    ui.add_space(6.0);
    let rec_status = if debug.recording_active {
        format!("Recording active ({} polls)", debug.recorded_polls)
    } else {
        format!("Idle ({} recorded polls)", debug.recorded_polls)
    };
    ui.label(
        RichText::new(rec_status)
            .color(if debug.recording_active { B_GREEN } else { INK })
            .strong(),
    );

    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        let toggle_label = if debug.recording_active {
            "Stop Flight Recording"
        } else {
            "Start Flight Recording"
        };
        if ui.button(toggle_label).clicked() {
            commands.push(UiCommand::ToggleFlightRecording);
        }
        if ui.button("Capture State Digest").clicked() {
            commands.push(UiCommand::CaptureStateDigest);
        }
        if ui.button("Export Bug-Report Bundle").clicked() {
            commands.push(UiCommand::ExportBugReportBundle);
        }
    });

    if let Some(digest_hex) = debug.last_state_digest_hex {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Last digest").color(MUTED).small());
            ui.label(RichText::new(digest_hex).monospace().small());
        });
    }
    if let Some(path) = debug.last_export_path {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Last bundle").color(MUTED).small());
            ui.label(RichText::new(path).monospace().small());
        });
    }
    if let Some(status) = debug.status_message {
        ui.add_space(4.0);
        ui.label(RichText::new(status).color(MUTED).small());
    }

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(6.0);
    ui.label(
        RichText::new("HD TEXTURES & TEXTURE DUMP")
            .color(MUTED)
            .small()
            .strong(),
    );
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new("HD overrides").color(MUTED).small());
        ui.label(
            RichText::new(format!("{} available", debug.texture_overrides_indexed))
                .monospace()
                .small(),
        );
    });
    let dump_status = if debug.texture_dump_enabled {
        format!("Saving textures ({} written)", debug.textures_dumped)
    } else {
        format!("Texture dump off ({} saved)", debug.textures_dumped)
    };
    ui.label(
        RichText::new(dump_status)
            .color(if debug.texture_dump_enabled { B_GREEN } else { INK })
            .strong(),
    );
    if let Some(dir) = debug.texture_dump_dir {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Dump dir").color(MUTED).small());
            ui.label(RichText::new(dir).monospace().small());
        });
    }
    ui.add_space(4.0);
    let dump_label = if debug.texture_dump_enabled {
        "Stop Dumping Textures"
    } else {
        "Dump Textures"
    };
    if ui.button(dump_label).clicked() {
        commands.push(UiCommand::ToggleTextureDump);
    }

    if debug.rdram_watchers_count > 0
        || debug.rich_presence_details.is_some()
        || debug.rich_presence_state.is_some()
        || debug.achievements_unlocked > 0
    {
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        ui.label(
            RichText::new("RICH PRESENCE & RDRAM WATCHERS")
                .color(MUTED)
                .small()
                .strong(),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Watchers").color(MUTED).small());
            ui.label(
                RichText::new(format!(
                    "{} active / {} achievements unlocked",
                    debug.rdram_watchers_count, debug.achievements_unlocked
                ))
                .monospace()
                .small(),
            );
        });
        if let Some(details) = debug.rich_presence_details {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Presence").color(MUTED).small());
                ui.label(RichText::new(details).monospace().small());
            });
        }
        if let Some(state) = debug.rich_presence_state {
            ui.horizontal(|ui| {
                ui.label(RichText::new("State").color(MUTED).small());
                ui.label(RichText::new(state).monospace().small());
            });
        }
    }
}

#[cfg(test)]
/// Live analog-stick scope showing raw stick position, deadzone ring, and
/// post-deadzone position.
fn stick_scope(ui: &mut egui::Ui, input: &InputSnapshot<'_>, commands: &mut Vec<UiCommand>) {
    ui.label(RichText::new("ANALOG").color(MUTED).small());
    let (response, painter) = ui.allocate_painter(Vec2::splat(132.0), egui::Sense::hover());
    let rect = response.rect;
    let center = rect.center();
    let radius = rect.width() / 2.0 - 6.0;

    let mut deadzone = input.deadzone;
    painter.circle_stroke(center, radius, Stroke::new(1.0_f32, MUTED));
    painter.circle_filled(
        center,
        radius * deadzone,
        Color32::from_rgb(0x22, 0x22, 0x27),
    );
    painter.circle_stroke(
        center,
        radius * deadzone,
        Stroke::new(1.0_f32, Color32::from_rgb(0x3A, 0x3A, 0x41)),
    );

    // egui y grows downward; stick y grows upward.
    let to_screen = |x: f32, y: f32| center + Vec2::new(x, -y) * radius;
    let (rx, ry) = input.raw_stick;
    let (fx, fy) = apply_deadzone_f(rx, ry, deadzone);
    painter.circle_filled(to_screen(rx, ry), 3.0, MUTED);
    painter.circle_filled(to_screen(fx, fy), 4.5, C_YELLOW);
    painter.line_segment(
        [to_screen(rx, ry), to_screen(fx, fy)],
        Stroke::new(1.0_f32, Color32::from_rgb(0x3A, 0x3A, 0x41)),
    );

    ui.add_space(4.0);
    ui.label(RichText::new("deadzone").color(MUTED).small());
    let slider = ui.add(
        egui::Slider::new(&mut deadzone, 0.0..=0.5)
            .fixed_decimals(2)
            .trailing_fill(true),
    );
    let commit = slider.drag_stopped() || (slider.changed() && !slider.dragged());
    if slider.changed() || commit {
        commands.push(UiCommand::SetDeadzone { deadzone, commit });
    }
    ui.set_max_width(190.0);
    match input.calibration {
        crate::StickCalibration::Hidden => {}
        crate::StickCalibration::Idle {
            suggest,
            saved,
            failed,
            centered,
        } => {
            if failed {
                ui.label("Could not save. Check your settings folder and try again.");
            } else if saved {
                ui.label("Saved for the next game.");
            } else if suggest {
                ui.label("Short stick travel detected. Calibrate if full tilt feels slow.");
            }
            ui.label(
                "Release the stick before starting. Identical controllers share this setting.",
            );
            if ui
                .add_enabled(centered, egui::Button::new("Calibrate stick"))
                .clicked()
            {
                commands.push(UiCommand::CalibrateStick);
            }
        }
        crate::StickCalibration::Measuring { ready } => {
            ui.label("Circle the edge slowly, then hold each direction briefly.");
            if ui
                .add_enabled(ready, egui::Button::new("Save for next game"))
                .clicked()
            {
                commands.push(UiCommand::SaveStick);
            }
            if ui.button("Cancel").clicked() {
                commands.push(UiCommand::CancelStick);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{camera_readout, geometry_readout, BindTarget, StickDir};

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
    fn stick_calibration_buttons_require_center_and_complete_sweep() {
        use crate::StickCalibration::{Idle, Measuring};
        let press = |calibration, label| {
            let overlay = Overlay::new();
            let input = InputSnapshot {
                calibration,
                ..Default::default()
            };
            let mut commands = Vec::new();
            let mut draw = |events| {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320., 700.))),
                    events,
                    ..Default::default()
                };
                let mut output = overlay
                    .ctx
                    .run_ui(raw, |ui| stick_scope(ui, &input, &mut commands));
                output.textures_delta.clear();
                output
            };
            let button = label_center(&draw(Vec::new()), label).expect("stick button");
            let _ = draw(click(button));
            commands
        };
        let idle = |centered| Idle {
            suggest: true,
            saved: false,
            failed: false,
            centered,
        };
        assert!(press(idle(false), "Calibrate stick").is_empty());
        assert_eq!(
            press(idle(true), "Calibrate stick"),
            [UiCommand::CalibrateStick]
        );
        let sweep = Measuring { ready: false };
        assert!(press(sweep, "Save for next game").is_empty());
        assert_eq!(press(sweep, "Cancel"), [UiCommand::CancelStick]);
        assert_eq!(
            press(Measuring { ready: true }, "Save for next game"),
            [UiCommand::SaveStick]
        );
    }

    #[test]
    fn overlay_typography_exceeds_egui_nine_point_small_default() {
        let overlay = Overlay::new();
        let style = overlay.ctx.style_of(egui::Theme::Dark);
        assert!(style.text_styles[&egui::TextStyle::Small].size >= 13.0);
        assert!(style.text_styles[&egui::TextStyle::Body].size >= 16.0);
        assert!(style.text_styles[&egui::TextStyle::Monospace].size >= 15.0);
        assert!(style.text_styles[&egui::TextStyle::Heading].size >= 22.0);
    }

    #[test]
    fn capture_resolution_disarms_once_for_key_clear_and_pad() {
        let mut overlay = Overlay::new();
        overlay.capture = Some(Capture::Key(BindTarget::Button(N64Button::A)));
        assert_eq!(
            overlay.resolve_key_capture(false),
            Some(CaptureResolution::BindKey(BindTarget::Button(N64Button::A)))
        );
        assert_eq!(overlay.capture, None);
        assert_eq!(overlay.resolve_key_capture(false), None);

        overlay.capture = Some(Capture::Key(BindTarget::Stick(StickDir::Up)));
        assert_eq!(
            overlay.resolve_key_capture(true),
            Some(CaptureResolution::UnbindKey(BindTarget::Stick(
                StickDir::Up
            )))
        );
        assert_eq!(overlay.capture, None);

        overlay.capture = Some(Capture::Pad(N64Button::Start));
        assert_eq!(
            overlay.resolve_key_capture(true),
            Some(CaptureResolution::UnbindPad(N64Button::Start))
        );
        assert_eq!(overlay.capture, None);

        overlay.capture = Some(Capture::Pad(N64Button::Z));
        assert_eq!(overlay.resolve_key_capture(false), None);
        assert_eq!(overlay.capture, Some(Capture::Pad(N64Button::Z)));
        assert_eq!(overlay.resolve_pad_capture(), Some(N64Button::Z));
        assert_eq!(overlay.capture, None);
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

    #[test]
    fn hud_emits_typed_camera_and_resolution_commands() {
        let mut overlay = Overlay::new();
        let readout = HudReadout {
            identity: [("Lane", "rs".into()), ("GPU", "wgpu".into())],
            camera: "4:3 active".into(),
            geometry: "Native (1×)".into(),
            frame_rate: "Native".into(),
            profile: Some("test-game"),
            geometry_supported: true,
            scale_shortcut: true,
            alarm: false,
            live: None,
        };
        let snapshot = UiSnapshot {
            input: InputSnapshot::default(),
            video: VideoSnapshot {
                hud_visible: true,
                widescreen_profile_id: Some("test-game"),
                resolution_id: Some("test-game"),
                widescreen_enabled: false,
                geometry_supported: true,
                ..Default::default()
            },
            hud: Some(&readout),
            input_visualizer: None,
            title_settings: &[],
            restart_pending: false,
            diagnostics: Default::default(),
            audio: AudioSnapshot::default(),
            netplay: NetplaySnapshot::default(),
            debug: None,
        };
        let mut first = overlay.run_frame((640, 480), 1.0, &snapshot);
        first.full_output.textures_delta.clear();
        let mut layout = overlay.run_frame((640, 480), 1.0, &snapshot);
        layout.full_output.textures_delta.clear();

        let scale = label_center(&layout.full_output, "2×").expect("HUD scale choice");
        for ev in click(scale) {
            overlay.push_event(ev);
        }
        let mut after_scale = overlay.run_frame((640, 480), 1.0, &snapshot);
        after_scale.full_output.textures_delta.clear();
        assert_eq!(
            after_scale.commands,
            vec![UiCommand::SetGameResolution {
                profile_id: "test-game".into(),
                resolution: RenderResolution::Double,
            }]
        );

        let wide =
            label_center(&after_scale.full_output, "Widescreen 16:9").expect("HUD widescreen");
        for ev in click(wide) {
            overlay.push_event(ev);
        }
        let mut after_wide = overlay.run_frame((640, 480), 1.0, &snapshot);
        after_wide.full_output.textures_delta.clear();
        assert_eq!(
            after_wide.commands,
            vec![UiCommand::SetGameCamera {
                profile_id: "test-game".into(),
                aspect: CameraAspect::Widescreen,
            }]
        );
    }

    #[test]
    fn video_panel_emits_filter_hud_and_close_commands() {
        for (before_game, action) in [(true, "Play"), (false, "Done")] {
            let mut overlay = Overlay::new();
            overlay.open = true;
            overlay.before_game = before_game;
            overlay.select_tab(Tab::Video);

            let mut video = VideoSnapshot::default();
            let step = |overlay: &mut Overlay, video: &VideoSnapshot<'_>, events| {
                for ev in events {
                    overlay.push_event(ev);
                }
                let snapshot = UiSnapshot {
                    input: InputSnapshot::default(),
                    video: *video,
                    hud: None,
                    input_visualizer: None,
                    title_settings: &[],
                    restart_pending: false,
                    diagnostics: Default::default(),
                    audio: AudioSnapshot::default(),
                    netplay: NetplaySnapshot::default(),
                    debug: None,
                };
                let mut frame = overlay.run_frame((640, 480), 1.0, &snapshot);
                frame.full_output.textures_delta.clear();
                frame
            };

            let first = step(&mut overlay, &video, Vec::new());
            assert!(first.commands.is_empty());
            if before_game && label_center(&first.full_output, action).is_none() {
                assert!(
                    first.needs_immediate_repaint,
                    "egui must request another frame while sizing before_game"
                );
            }

            let layout = step(&mut overlay, &video, Vec::new());
            let toggle = label_center(&layout.full_output, "Show fn64 HUD (F3 in game)")
                .expect("HUD checkbox");
            let after_hud = step(&mut overlay, &video, click(toggle));
            assert_eq!(after_hud.commands, vec![UiCommand::SetHudVisible(true)]);
            video.hud_visible = true;

            let smooth = label_center(&after_hud.full_output, "Smooth").expect("Smooth selector");
            let after_smooth = step(&mut overlay, &video, click(smooth));
            assert_eq!(
                after_smooth.commands,
                vec![UiCommand::SetDisplayFilter(DisplayFilter::Smooth)]
            );
            video.display_filter = DisplayFilter::Smooth;

            let button = label_center(&after_smooth.full_output, action).expect("action button");
            let after_close = step(&mut overlay, &video, click(button));
            assert_eq!(after_close.commands, vec![UiCommand::CloseOverlay]);
            assert!(!overlay.open);
        }
    }

    #[test]
    fn hud_distinguishes_staged_extensions_from_selected_settings() {
        assert_eq!(
            geometry_readout(Some(RenderResolution::Quadruple), 1, 480, 237),
            "Native (1×) / 480×237 / 4× selected"
        );
        assert_eq!(
            geometry_readout(Some(RenderResolution::Quadruple), 4, 1916, 948),
            "4× active / 1916×948 / 4× selected"
        );
        assert_eq!(
            camera_readout(CameraAspect::Original, Some(CameraAspect::Widescreen)),
            "4:3 active / 16:9 selected"
        );
        assert_eq!(
            camera_readout(CameraAspect::Widescreen, Some(CameraAspect::Widescreen)),
            "16:9 active / 16:9 selected"
        );
        assert_eq!(
            camera_readout(CameraAspect::Original, None),
            "4:3 active / widescreen unavailable"
        );
        assert_eq!(
            camera_readout(CameraAspect::Ultrawide, Some(CameraAspect::Ultrawide)),
            "21:9 active / 21:9 selected"
        );
        assert_eq!(
            geometry_readout(None, 1, 320, 240),
            "Native (1×) / 320×240 / upscaling unavailable"
        );
    }

    #[test]
    fn text_and_backspace_events_drive_real_egui_text_edit() {
        let overlay = Overlay::new();
        let mut text = String::new();
        let run = |text: &mut String, events| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320., 120.))),
                events,
                ..Default::default()
            };
            let mut out = overlay.ctx.run_ui(raw, |ui| {
                let resp = ui.text_edit_singleline(text);
                resp.request_focus();
            });
            out.textures_delta.clear();
        };

        run(&mut text, Vec::new());
        run(&mut text, vec![egui::Event::Text("ROOM42".into())]);
        assert_eq!(text, "ROOM42");
        run(
            &mut text,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(text, "ROOM4");
    }

    #[test]
    fn keyboard_input_gate_is_off_when_no_text_widget_has_focus() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Video);
        let snapshot = UiSnapshot::default();
        let mut frame = overlay.run_frame((640, 480), 1.0, &snapshot);
        frame.full_output.textures_delta.clear();
        assert!(
            !overlay.wants_keyboard_input(),
            "settings panel without a focused text field must not claim keyboard input"
        );
    }

    #[test]
    fn declarative_title_settings_render_and_emit_typed_commands() {
        use crate::settings::{SettingDecl, SettingDefault, SettingKind, SettingScope, SettingStore, SettingValue};
        const DECLS: &[SettingDecl] = &[SettingDecl {
            key: "extended-draw",
            label: "Extended draw distance",
            description: "Increases guest frustum distance.",
            scope: SettingScope::Simulation,
            requires_restart: false,
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(false),
        }];
        let store = SettingStore::new();
        let entries = store.entries(DECLS);

        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Video);
        let snapshot = UiSnapshot {
            title_settings: &entries,
            ..UiSnapshot::default()
        };
        let mut first = overlay.run_frame((640, 640), 1.0, &snapshot);
        first.full_output.textures_delta.clear();
        let mut layout = overlay.run_frame((640, 640), 1.0, &snapshot);
        layout.full_output.textures_delta.clear();

        let toggle =
            label_center(&layout.full_output, "Extended draw distance").expect("title bool widget");
        for ev in click(toggle) {
            overlay.push_event(ev);
        }
        let mut after = overlay.run_frame((640, 640), 1.0, &snapshot);
        after.full_output.textures_delta.clear();
        assert_eq!(
            after.commands,
            vec![UiCommand::SetTitleSetting {
                key: "extended-draw".into(),
                value: SettingValue::Bool(true),
            }]
        );
    }

    #[test]
    fn diagnostic_export_without_debug_at_720p() {
        use crate::model::DiagnosticStatus;
        for input in ["mouse", "gamepad", "keyboard"] {
            let mut overlay = Overlay::new();
            overlay.open = true;
            overlay.select_tab(Tab::Audio);
            let mut snapshot = UiSnapshot {
                diagnostics: DiagnosticStatus::Ready,
                ..Default::default()
            };
            let frame = |overlay: &mut Overlay, snapshot: &UiSnapshot<'_>| {
                let mut result = overlay.run_frame((1280, 720), 1.0, snapshot);
                result.full_output.textures_delta.clear();
                result
            };
            frame(&mut overlay, &snapshot);
            let layout = frame(&mut overlay, &snapshot);
            let pos = label_center(&layout.full_output, "Export Diagnostic Zip").unwrap();
            assert!(pos.y < 720.0);
            if input == "mouse" {
                for event in click(pos) {
                    overlay.push_event(event);
                }
            } else {
                for _ in 0..32 {
                    if input == "gamepad" {
                        overlay.handle_gamepad_nav(GamepadNavEvent::Down);
                    } else {
                        overlay.push_nav_key(egui::Key::Tab, egui::Modifiers::NONE);
                    }
                    frame(&mut overlay, &snapshot);
                    if overlay.ctx.memory(|m| m.focused())
                        .and_then(|id| overlay.ctx.read_response(id))
                        .is_some_and(|r| r.rect.contains(pos))
                    {
                        break;
                    }
                }
                if input == "gamepad" {
                    overlay.handle_gamepad_nav(GamepadNavEvent::Activate);
                } else {
                    overlay.push_nav_key(egui::Key::Enter, egui::Modifiers::NONE);
                }
            }
            let result = frame(&mut overlay, &snapshot);
            assert_eq!(result.commands, [UiCommand::ExportDiagnosticZip], "{input}");
            snapshot.diagnostics = DiagnosticStatus::Writing;
            frame(&mut overlay, &snapshot);
            for event in click(pos) {
                overlay.push_event(event);
            }
            let result = frame(&mut overlay, &snapshot);
            assert!(result.commands.is_empty());
            assert!(label_center(&result.full_output, "Saving\u{2026}").is_some());
        }
    }

    #[test]
    fn restart_pending_banner_emits_restart_now_command() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Video);
        let snapshot = UiSnapshot {
            restart_pending: true,
            ..UiSnapshot::default()
        };
        let mut first = overlay.run_frame((640, 640), 1.0, &snapshot);
        first.full_output.textures_delta.clear();
        let mut layout = overlay.run_frame((640, 640), 1.0, &snapshot);
        layout.full_output.textures_delta.clear();

        let btn = label_center(&layout.full_output, "Restart now").expect("Restart now button");
        for ev in click(btn) {
            overlay.push_event(ev);
        }
        let mut after = overlay.run_frame((640, 640), 1.0, &snapshot);
        after.full_output.textures_delta.clear();
        assert_eq!(after.commands, vec![UiCommand::RestartNow]);
    }

    #[test]
    fn gamepad_nav_opens_switches_tabs_toggles_audio_mute_and_closes_without_mouse_or_keyboard() {
        let mut overlay = Overlay::new();
        assert!(!overlay.open);

        // Start+Select chord opens settings.
        assert!(overlay.handle_gamepad_nav(GamepadNavEvent::ToggleOverlay));
        assert!(overlay.open);
        assert_eq!(overlay.tab(), Tab::Input);

        // NextTab cycles Input -> Video -> Audio.
        assert!(overlay.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(overlay.tab(), Tab::Video);
        assert!(overlay.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert_eq!(overlay.tab(), Tab::Audio);

        let snapshot = UiSnapshot::default();
        let step = |ov: &mut Overlay| {
            let mut frame = ov.run_frame((640, 640), 1.0, &snapshot);
            frame.full_output.textures_delta.clear();
            frame.commands
        };
        let _ = step(&mut overlay);

        // Step focus with D-pad Down through the Audio tab controls (skipping
        // the first 4 top tab-bar buttons) and verify A toggles Mute without
        // touching mouse or keyboard.
        let mut got_mute = false;
        for step_idx in 0..14 {
            overlay.handle_gamepad_nav(GamepadNavEvent::Down);
            let _ = step(&mut overlay);
            // Skip the 4 tab bar buttons (Input, Video, Audio, Netplay) so we stay on Audio.
            if step_idx < 4 {
                continue;
            }
            overlay.handle_gamepad_nav(GamepadNavEvent::Activate);
            let cmds = step(&mut overlay);
            if cmds.contains(&UiCommand::SetMuted(true)) {
                got_mute = true;
                break;
            }
        }
        assert!(
            got_mute,
            "gamepad-only navigation must reach and toggle Audio tab Mute checkbox"
        );

        // B closes the overlay.
        assert!(overlay.handle_gamepad_nav(GamepadNavEvent::Back));
        assert!(!overlay.open);
    }

    #[test]
    fn debug_tab_is_hidden_and_unreachable_when_debug_snapshot_is_none() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        let snapshot = UiSnapshot::default();
        let mut frame = overlay.run_frame((640, 640), 1.0, &snapshot);
        frame.full_output.textures_delta.clear();
        assert!(
            label_center(&frame.full_output, "Debug").is_none(),
            "Debug tab must not render when UiSnapshot::debug is None"
        );

        // Explicit select_tab(Tab::Debug) is ignored when disabled.
        overlay.select_tab(Tab::Debug);
        assert_eq!(overlay.tab(), Tab::Input);

        // Full L1/R1 cycle never visits Tab::Debug.
        for _ in 0..8 {
            overlay.handle_gamepad_nav(GamepadNavEvent::NextTab);
            assert_ne!(overlay.tab(), Tab::Debug);
        }
        for _ in 0..8 {
            overlay.handle_gamepad_nav(GamepadNavEvent::PrevTab);
            assert_ne!(overlay.tab(), Tab::Debug);
        }
    }

    #[test]
    fn debug_tab_is_opt_in_reachable_and_emits_flight_recorder_commands() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        let snapshot = UiSnapshot {
            debug: Some(DebugSnapshot {
                active_renderer: "wgpu",
                simulation_policy_digest_hex: Some("deadbeef"),
                recording_active: false,
                recorded_polls: 12,
                last_state_digest_hex: Some("0123456789abcdef"),
                last_export_path: None,
                status_message: Some("Ready"),
                texture_dump_enabled: false,
                textures_dumped: 3,
                texture_overrides_indexed: 2,
                texture_dump_dir: Some("/tmp/textures/dumps"),
                rich_presence_details: Some("In Match — 1P vs CPU"),
                rich_presence_state: Some("Arena: Alpha"),
                rdram_watchers_count: 3,
                achievements_unlocked: 1,
            }),
            ..UiSnapshot::default()
        };
        let mut first = overlay.run_frame((640, 640), 1.0, &snapshot);
        first.full_output.textures_delta.clear();

        // L1/R1 reaches Tab::Debug once enabled.
        overlay.handle_gamepad_nav(GamepadNavEvent::PrevTab);
        assert_eq!(overlay.tab(), Tab::Debug);

        let mut layout = overlay.run_frame((800, 640), 1.0, &snapshot);
        layout.full_output.textures_delta.clear();
        let mut layout = overlay.run_frame((800, 640), 1.0, &snapshot);
        layout.full_output.textures_delta.clear();

        let toggle_pos = label_center(&layout.full_output, "Start Flight Recording")
            .expect("Start Flight Recording button");
        for ev in click(toggle_pos) {
            overlay.push_event(ev);
        }
        let mut after_toggle = overlay.run_frame((800, 640), 1.0, &snapshot);
        after_toggle.full_output.textures_delta.clear();
        assert_eq!(after_toggle.commands, vec![UiCommand::ToggleFlightRecording]);

        let digest_pos = label_center(&after_toggle.full_output, "Capture State Digest")
            .expect("Capture State Digest button");
        for ev in click(digest_pos) {
            overlay.push_event(ev);
        }
        let mut after_digest = overlay.run_frame((800, 640), 1.0, &snapshot);
        after_digest.full_output.textures_delta.clear();
        assert_eq!(after_digest.commands, vec![UiCommand::CaptureStateDigest]);

        let export_pos = label_center(&after_digest.full_output, "Export Bug-Report Bundle")
            .expect("Export Bug-Report Bundle button");
        for ev in click(export_pos) {
            overlay.push_event(ev);
        }
        let mut after_export = overlay.run_frame((800, 640), 1.0, &snapshot);
        after_export.full_output.textures_delta.clear();
        assert_eq!(after_export.commands, vec![UiCommand::ExportBugReportBundle]);

        let dump_pos =
            label_center(&after_export.full_output, "Dump Textures").expect("Dump Textures button");
        for ev in click(dump_pos) {
            overlay.push_event(ev);
        }
        let mut after_dump = overlay.run_frame((800, 640), 1.0, &snapshot);
        after_dump.full_output.textures_delta.clear();
        assert_eq!(after_dump.commands, vec![UiCommand::ToggleTextureDump]);

        // Disabling debug snaps back to Tab::Input.
        let disabled = UiSnapshot::default();
        let mut after_disable = overlay.run_frame((640, 640), 1.0, &disabled);
        after_disable.full_output.textures_delta.clear();
        assert_eq!(overlay.tab(), Tab::Input);
    }

    #[test]
    fn netplay_tab_displays_delay_in_ms_banners_and_emits_typed_commands() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Netplay);
        let idle_snap = UiSnapshot {
            netplay: NetplaySnapshot {
                mode: NetplayMode::RelayRoom,
                status: NetplayStatus::Idle,
                room_code: "A2B3C4",
                direct_addr: "127.0.0.1:8788",
                relay_url: "ws://127.0.0.1:8787",
                input_delay_polls: 3,
                rtt_ms: None,
                peer_count: 0,
                host_owns_p1: true,
                spectator_replay: false,
                desync_ordinal: None,
                status_detail: Some("Ready"),
                locked: false,
            },
            ..UiSnapshot::default()
        };
        let mut first = overlay.run_frame((800, 640), 1.0, &idle_snap);
        first.full_output.textures_delta.clear();
        let mut layout = overlay.run_frame((800, 640), 1.0, &idle_snap);
        layout.full_output.textures_delta.clear();

        // Verify delay is displayed in milliseconds (`50.0 ms (3 polls)`).
        assert!(
            label_center(&layout.full_output, "50.0 ms (3 polls)").is_some(),
            "Netplay tab must display input delay in ms"
        );

        let host_pos = label_center(&layout.full_output, "Host Match").expect("Host Match button");
        for ev in click(host_pos) {
            overlay.push_event(ev);
        }
        let mut after_host = overlay.run_frame((800, 640), 1.0, &idle_snap);
        after_host.full_output.textures_delta.clear();
        assert_eq!(after_host.commands, vec![UiCommand::NetplayHost]);

        // Connected / waiting state exposes Swap P1 / P2 Ports + Export Desync Replay.
        let waiting_snap = UiSnapshot {
            netplay: NetplaySnapshot {
                status: NetplayStatus::WaitingForPeer,
                rtt_ms: Some(24),
                peer_count: 1,
                ..idle_snap.netplay
            },
            ..UiSnapshot::default()
        };
        let mut w1 = overlay.run_frame((800, 640), 1.0, &waiting_snap);
        w1.full_output.textures_delta.clear();
        let mut w2 = overlay.run_frame((800, 640), 1.0, &waiting_snap);
        w2.full_output.textures_delta.clear();
        assert!(label_center(&w2.full_output, "RTT: 24 ms").is_some());

        let swap_pos =
            label_center(&w2.full_output, "Swap P1 / P2 Ports").expect("Swap P1 / P2 Ports button");
        for ev in click(swap_pos) {
            overlay.push_event(ev);
        }
        let mut after_swap = overlay.run_frame((800, 640), 1.0, &waiting_snap);
        after_swap.full_output.textures_delta.clear();
        assert_eq!(after_swap.commands, vec![UiCommand::NetplaySwapPortOwnership]);

        let export_pos = label_center(&after_swap.full_output, "Export Desync Replay")
            .expect("Export Desync Replay button");
        for ev in click(export_pos) {
            overlay.push_event(ev);
        }
        let mut after_export = overlay.run_frame((800, 640), 1.0, &waiting_snap);
        after_export.full_output.textures_delta.clear();
        assert_eq!(
            after_export.commands,
            vec![UiCommand::NetplayExportDesyncReplay]
        );

        // Locked CLI session hides lobby defaults/controls and shows locked notice.
        let locked_snap = UiSnapshot {
            netplay: NetplaySnapshot {
                locked: true,
                status_detail: Some(
                    "CLI --netplay-* lockstep session active; overlay lobby controls are locked.",
                ),
                ..idle_snap.netplay
            },
            ..UiSnapshot::default()
        };
        let mut l1 = overlay.run_frame((800, 640), 1.0, &locked_snap);
        l1.full_output.textures_delta.clear();
        let mut l2 = overlay.run_frame((800, 640), 1.0, &locked_snap);
        l2.full_output.textures_delta.clear();
        assert!(label_center(
            &l2.full_output,
            "CLI --netplay-* lockstep session active; overlay lobby controls are locked."
        )
        .is_some());
        assert!(label_center(&l2.full_output, "Host Match").is_none());
        assert!(label_center(&l2.full_output, "RTT: measuring…").is_none());
    }

    #[test]
    fn video_tab_exposes_composable_post_processing_controls() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Video);
        let mut video = VideoSnapshot {
            widescreen_profile_id: Some("wm2000"),
            resolution_id: Some("test-geometry"),
            geometry_supported: true,
            game_resolution: RenderResolution::Double,
            ..VideoSnapshot::default()
        };
        let step = |overlay: &mut Overlay, video: &VideoSnapshot<'_>, events: Vec<egui::Event>| {
            for ev in events {
                overlay.push_event(ev);
            }
            let snapshot = UiSnapshot {
                video: *video,
                ..UiSnapshot::default()
            };
            let mut frame = overlay.run_frame((800, 900), 1.0, &snapshot);
            frame.full_output.textures_delta.clear();
            frame
        };

        let _ = step(&mut overlay, &video, Vec::new());
        let layout = step(&mut overlay, &video, Vec::new());

        // VI de-blur toggle
        let deblur_pos = label_center(&layout.full_output, "VI de-blur").expect("VI de-blur");
        let after = step(&mut overlay, &video, click(deblur_pos));
        assert_eq!(after.commands, vec![UiCommand::SetViDeblur(true)]);
        video.vi_deblur = true;

        // CRT shader selector
        let crt_pos = label_center(&after.full_output, "Aperture Grille").expect("Aperture Grille");
        let after = step(&mut overlay, &video, click(crt_pos));
        assert_eq!(
            after.commands,
            vec![UiCommand::SetCrtMode(CrtMode::ApertureGrille)]
        );
        video.crt_mode = CrtMode::ApertureGrille;
        let studio_crt_pos =
            label_center(&after.full_output, "Studio Monitor CRT").expect("Studio Monitor CRT");
        let after = step(&mut overlay, &video, click(studio_crt_pos));
        assert_eq!(
            after.commands,
            vec![UiCommand::SetCrtMode(CrtMode::StudioMonitor)]
        );
        video.crt_mode = CrtMode::StudioMonitor;

        // Integer scaling toggle
        let int_pos = label_center(&after.full_output, "Integer scaling").expect("Integer scaling");
        let after = step(&mut overlay, &video, click(int_pos));
        assert_eq!(after.commands, vec![UiCommand::SetIntegerScale(true)]);
        video.integer_scale = true;

        // Remaster lighting selector
        let lighting_pos = label_center(&after.full_output, "Subtle").expect("Remaster Subtle");
        let after = step(&mut overlay, &video, click(lighting_pos));
        assert_eq!(
            after.commands,
            vec![UiCommand::SetRemasterLighting(RemasterLightingMode::Subtle)]
        );
        video.remaster_lighting = RemasterLightingMode::Subtle;

        // HDR output selector
        let hdr_pos = label_center(&after.full_output, "Auto").expect("HDR Auto");
        let after = step(&mut overlay, &video, click(hdr_pos));
        assert_eq!(after.commands, vec![UiCommand::SetHdrMode(HdrMode::Auto)]);
        video.hdr_mode = HdrMode::Auto;
        video.hdr_active = false;
        let hdr_status = step(&mut overlay, &video, Vec::new());
        assert!(label_center(
            &hdr_status.full_output,
            "This display does not support HDR; using SDR."
        )
        .is_some());
        video.hdr_active = true;
        let hdr_active_status = step(&mut overlay, &video, Vec::new());
        assert!(label_center(&hdr_active_status.full_output, "HDR is on.").is_some());

        // Frame rate selector stays hidden when interpolation is unsupported.
        assert!(label_center(&hdr_active_status.full_output, "60 Hz").is_none());

        // When supported, Frame rate selector renders Native / 30 / 60 / 120 Hz
        // and surfaces automatic FrameRateCompatibility badges.
        video.interpolation_supported = true;
        let interp_ready = step(&mut overlay, &video, Vec::new());
        let hz30_pos = label_center(&interp_ready.full_output, "30 Hz").expect("30 Hz");
        let after = step(&mut overlay, &video, click(hz30_pos));
        assert_eq!(
            after.commands,
            vec![UiCommand::SetFrameRateTarget(FrameRateTarget::Hz30)]
        );
        video.frame_rate_target = FrameRateTarget::Hz30;
        video.frame_rate_compatibility = crate::model::FrameRateCompatibility::Warning(
            crate::model::FrameRateCompatibilityWarning::TargetBelowObservedCadence {
                target: FrameRateTarget::Hz30,
                observed_hz: std::num::NonZeroU16::new(60).unwrap(),
            },
        );
        let warn_frame = step(&mut overlay, &video, Vec::new());
        assert!(label_center(&warn_frame.full_output, "Warning").is_some());

        let hz60_pos = label_center(&warn_frame.full_output, "60 Hz").expect("60 Hz");
        let after = step(&mut overlay, &video, click(hz60_pos));
        assert_eq!(
            after.commands,
            vec![UiCommand::SetFrameRateTarget(FrameRateTarget::Hz60)]
        );
        video.frame_rate_target = FrameRateTarget::Hz60;

        let hz120_pos = label_center(&after.full_output, "120 Hz").expect("120 Hz");
        let after = step(&mut overlay, &video, click(hz120_pos));
        assert_eq!(
            after.commands,
            vec![UiCommand::SetFrameRateTarget(FrameRateTarget::Hz120)]
        );
    }

    #[test]
    fn audio_tab_exposes_music_sfx_balance_and_custom_audio_pack_toggle() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Audio);

        let mut audio = AudioSnapshot {
            master_volume: 0.8,
            music_volume: 0.65,
            sfx_volume: 0.9,
            custom_audio_pack_enabled: true,
            audio_pack_tracks_indexed: 4,
            active_music_track: Some("arena_theme"),
            ..AudioSnapshot::default()
        };

        let step = |overlay: &mut Overlay, audio: &AudioSnapshot<'_>, events: Vec<egui::Event>| {
            for ev in events {
                overlay.push_event(ev);
            }
            let snapshot = UiSnapshot {
                audio: *audio,
                ..UiSnapshot::default()
            };
            let mut frame = overlay.run_frame((800, 700), 1.0, &snapshot);
            frame.full_output.textures_delta.clear();
            frame
        };

        let _ = step(&mut overlay, &audio, Vec::new());
        let layout = step(&mut overlay, &audio, Vec::new());
        assert!(label_center(&layout.full_output, "Music volume").is_some());
        assert!(label_center(&layout.full_output, "Game audio / SFX").is_some());
        assert!(label_center(
            &layout.full_output,
            "Custom audio pack: playing `arena_theme` (4 tracks indexed)."
        )
        .is_some());

        let pack_toggle = label_center(
            &layout.full_output,
            "Custom audio pack (OGG/FLAC/WAV)",
        )
        .expect("custom audio pack checkbox");
        let after = step(&mut overlay, &audio, click(pack_toggle));
        assert_eq!(
            after.commands,
            vec![UiCommand::SetCustomAudioPackEnabled(false)]
        );
        audio.custom_audio_pack_enabled = false;
        let disabled_frame = step(&mut overlay, &audio, Vec::new());
        assert!(label_center(
            &disabled_frame.full_output,
            "Custom audio pack: off (4 tracks indexed)."
        )
        .is_some());

        // Disabled with no active track still reports off rather than indexed.
        audio.active_music_track = None;
        let disabled_idle = step(&mut overlay, &audio, Vec::new());
        assert!(label_center(
            &disabled_idle.full_output,
            "Custom audio pack: off (4 tracks indexed)."
        )
        .is_some());
    }

    #[test]
    fn video_tab_renders_declarative_draw_distance_lod_and_fog_scene_hooks() {
        use crate::scene_hooks::{
            draw_distance_setting_decl, fog_end_setting_decl, fog_start_setting_decl,
            lod_distance_setting_decl, SceneHookScope,
        };
        use crate::settings::{SettingDecl, SettingStore};

        const DECLS: &[SettingDecl] = &[
            draw_distance_setting_decl(SceneHookScope::GuestSimulation),
            lod_distance_setting_decl(SceneHookScope::GuestSimulation),
            fog_start_setting_decl(SceneHookScope::PresentationUniform, 960),
            fog_end_setting_decl(SceneHookScope::PresentationUniform, 1000),
        ];

        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Video);
        let store = SettingStore::new();
        let entries = store.entries(DECLS);
        let snapshot = UiSnapshot {
            title_settings: &entries,
            ..UiSnapshot::default()
        };
        let mut frame = overlay.run_frame((800, 1600), 1.0, &snapshot);
        frame.full_output.textures_delta.clear();
        for _ in 0..3 {
            frame = overlay.run_frame((800, 1600), 1.0, &snapshot);
            frame.full_output.textures_delta.clear();
        }
        assert!(label_center(&frame.full_output, "Draw distance").is_some());
        assert!(label_center(&frame.full_output, "LOD distance").is_some());
        let fog_start_pos =
            label_center(&frame.full_output, "Fog start plane").expect("Fog start plane");
        assert!(label_center(&frame.full_output, "SYNCED").is_some());

        // Scroll inside the Video tab ScrollArea to verify the last declarative row renders too.
        overlay.push_event(egui::Event::PointerMoved(fog_start_pos));
        overlay.push_event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -300.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        });
        let mut scrolled = overlay.run_frame((800, 1600), 1.0, &snapshot);
        scrolled.full_output.textures_delta.clear();
        let mut scrolled = overlay.run_frame((800, 1600), 1.0, &snapshot);
        scrolled.full_output.textures_delta.clear();
        assert!(label_center(&scrolled.full_output, "Fog end plane").is_some());
    }

    #[test]
    fn input_visualizer_renders_buttons_stick_and_rumble_without_emitting_commands() {
        use crate::model::{
            ControllerVisualizerState, InputVisualizerPosition, InputVisualizerSnapshot,
        };

        let mut overlay = Overlay::new();
        assert!(!overlay.active_with_overlays(false, false));
        assert!(overlay.active_with_overlays(false, true));

        // Hidden visualizer (`None`) paints zero shapes.
        let hidden_snap = UiSnapshot::default();
        let mut hidden_frame = overlay.run_frame((640, 480), 1.0, &hidden_snap);
        hidden_frame.full_output.textures_delta.clear();
        assert!(hidden_frame.full_output.shapes.is_empty());
        assert!(hidden_frame.commands.is_empty());

        // Visible neutral state renders P1 + zeroed coordinates and no RUMBLE badge.
        // Anchored egui Areas measure on frame 1 and paint at their settled position on frame 2.
        let neutral_snap = UiSnapshot {
            input_visualizer: Some(InputVisualizerSnapshot {
                position: InputVisualizerPosition::BottomLeft,
                state: ControllerVisualizerState::default(),
            }),
            ..UiSnapshot::default()
        };
        let mut warmup = overlay.run_frame((640, 480), 1.0, &neutral_snap);
        warmup.full_output.textures_delta.clear();
        let mut neutral_frame = overlay.run_frame((640, 480), 1.0, &neutral_snap);
        neutral_frame.full_output.textures_delta.clear();
        assert!(!neutral_frame.full_output.shapes.is_empty());
        assert!(neutral_frame.commands.is_empty());
        assert!(label_center(&neutral_frame.full_output, "P1").is_some());
        assert!(label_center(&neutral_frame.full_output, "X:+000 Y:+000").is_some());
        assert!(label_center(&neutral_frame.full_output, "RUMBLE").is_none());

        // Deflecting the stick alone (without toggling rumble) adds the stem line segment.
        let deflected_only = UiSnapshot {
            input_visualizer: Some(InputVisualizerSnapshot {
                position: InputVisualizerPosition::BottomLeft,
                state: ControllerVisualizerState::from_raw(0, 80, -68),
            }),
            ..UiSnapshot::default()
        };
        let mut d_frame = overlay.run_frame((640, 480), 1.0, &deflected_only);
        d_frame.full_output.textures_delta.clear();
        assert!(label_center(&d_frame.full_output, "RUMBLE").is_none());
        assert_eq!(
            d_frame.full_output.shapes.len(),
            neutral_frame.full_output.shapes.len() + 1,
            "deflecting the stick without rumble must add exactly the stick stem segment"
        );

        // Active buttons, deflected stick, and rumble render cleanly across anchors and scale factors.
        let active_buttons = N64Button::A.bit()
            | N64Button::B.bit()
            | N64Button::Z.bit()
            | N64Button::Start.bit()
            | N64Button::L.bit()
            | N64Button::R.bit()
            | N64Button::CUp.bit()
            | N64Button::DRight.bit();
        let active_state = ControllerVisualizerState::from_raw(active_buttons, 80, -68)
            .with_port(2)
            .with_rumble(true);
        for btn in [
            N64Button::A,
            N64Button::B,
            N64Button::Z,
            N64Button::Start,
            N64Button::L,
            N64Button::R,
            N64Button::CUp,
            N64Button::DRight,
        ] {
            assert!(active_state.is_pressed(btn));
        }
        assert!(!active_state.is_pressed(N64Button::CDown));
        let (nx, ny) = active_state.normalized_stick();
        assert!((nx - 1.0).abs() < 1e-6);
        assert!((ny - (-0.85)).abs() < 1e-6);

        for pos in [
            InputVisualizerPosition::BottomLeft,
            InputVisualizerPosition::BottomRight,
            InputVisualizerPosition::TopRight,
        ] {
            let active_snap = UiSnapshot {
                input_visualizer: Some(InputVisualizerSnapshot {
                    position: pos,
                    state: active_state,
                }),
                ..UiSnapshot::default()
            };
            let mut w = overlay.run_frame((640, 480), 2.0, &active_snap);
            w.full_output.textures_delta.clear();
            let mut active_frame = overlay.run_frame((640, 480), 2.0, &active_snap);
            active_frame.full_output.textures_delta.clear();
            assert!(active_frame.commands.is_empty());
            assert!(label_center(&active_frame.full_output, "P2").is_some());
            assert!(label_center(&active_frame.full_output, "X:+080 Y:-068").is_some());
            assert!(label_center(&active_frame.full_output, "RUMBLE").is_some());
        }

        // Tiny viewport (320x240 @ 2.0 = 160x120 pt) scales down to stay within content_rect.
        let tiny_snap = UiSnapshot {
            input_visualizer: Some(InputVisualizerSnapshot {
                position: InputVisualizerPosition::BottomLeft,
                state: active_state,
            }),
            ..UiSnapshot::default()
        };
        let mut t1 = overlay.run_frame((320, 240), 2.0, &tiny_snap);
        t1.full_output.textures_delta.clear();
        let mut t2 = overlay.run_frame((320, 240), 2.0, &tiny_snap);
        t2.full_output.textures_delta.clear();
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(160.0, 120.0));
        assert!(!t2.full_output.shapes.is_empty());
        for clipped in &t2.full_output.shapes {
            let b = clipped.shape.visual_bounding_rect();
            if b.is_finite() && b.width() > 0.0 && b.height() > 0.0 {
                assert!(
                    b.min.x >= viewport.min.x - 1.0
                        && b.min.y >= viewport.min.y - 1.0
                        && b.max.x <= viewport.max.x + 1.0
                        && b.max.y <= viewport.max.y + 1.0,
                    "scaled visualizer shape {b:?} escaped tiny viewport {viewport:?}"
                );
            }
        }

        // Opening the Settings window hides the Foreground visualizer so it never occludes controls.
        overlay.open = true;
        let mut open_frame = overlay.run_frame((640, 480), 1.0, &neutral_snap);
        open_frame.full_output.textures_delta.clear();
        assert!(
            label_center(&open_frame.full_output, "X:+000 Y:+000").is_none(),
            "input visualizer must hide while the Settings modal is open"
        );
    }

    #[test]
    fn video_tab_toggles_input_visualizer_command() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Video);

        let snapshot = UiSnapshot::default();
        let mut f1 = overlay.run_frame((800, 700), 1.0, &snapshot);
        f1.full_output.textures_delta.clear();
        let mut layout = overlay.run_frame((800, 700), 1.0, &snapshot);
        layout.full_output.textures_delta.clear();

        let toggle_pos =
            label_center(&layout.full_output, "Show input overlay").expect("input overlay checkbox");
        for ev in click(toggle_pos) {
            overlay.push_event(ev);
        }
        let mut after = overlay.run_frame((800, 700), 1.0, &snapshot);
        after.full_output.textures_delta.clear();
        assert_eq!(after.commands, vec![UiCommand::SetInputVisualizerVisible(true)]);
    }

    #[test]
    fn video_tab_smooth_3d_motion_toggle_discloses_latency_and_emits_command() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        overlay.select_tab(Tab::Video);

        let mut snapshot = UiSnapshot::default();
        snapshot.video.interpolation_supported = true;
        snapshot.video.motion_interpolation = crate::model::MotionInterpolation::Off;
        snapshot.video.motion_active = false;
        snapshot.video.motion_inactive_reason =
            Some("Requires 120 Hz frame rate (currently Native)");

        let mut f1 = overlay.run_frame((900, 900), 1.0, &snapshot);
        f1.full_output.textures_delta.clear();
        let mut layout = overlay.run_frame((900, 900), 1.0, &snapshot);
        layout.full_output.textures_delta.clear();

        let toggle_pos =
            label_center(&layout.full_output, "Smooth 3D motion").expect("Smooth 3D motion toggle");
        assert!(
            label_center(&layout.full_output, crate::model::SMOOTH_3D_MOTION_DISCLOSURE).is_some(),
            "F1 Video tab must disclose 17–50 ms visual latency"
        );

        for ev in click(toggle_pos) {
            overlay.push_event(ev);
        }
        let mut after = overlay.run_frame((900, 900), 1.0, &snapshot);
        after.full_output.textures_delta.clear();
        assert_eq!(
            after.commands,
            vec![UiCommand::SetMotionInterpolation(
                crate::model::MotionInterpolation::Guarded3d
            )]
        );

        // Once enabled while prerequisites are unmet, the truthful inactive reason appears.
        snapshot.video.motion_interpolation = crate::model::MotionInterpolation::Guarded3d;
        let mut enabled_frame = overlay.run_frame((900, 900), 1.0, &snapshot);
        enabled_frame.full_output.textures_delta.clear();
        assert!(
            label_center(
                &enabled_frame.full_output,
                "Inactive: Requires 120 Hz frame rate (currently Native)"
            )
            .is_some(),
            "F1 Video tab must show truthful inactive reason when enabled but blocked"
        );
    }

    #[test]
    #[should_panic(expected = "port 0 out of range 1..=4")]
    fn controller_visualizer_rejects_invalid_port_loudly() {
        let _ = crate::model::ControllerVisualizerState::default().with_port(0);
    }

    #[test]
    fn debug_tab_renders_rich_presence_and_watcher_telemetry_and_hides_when_empty() {
        let mut overlay = Overlay::new();
        overlay.open = true;
        let empty_snap = UiSnapshot {
            debug: Some(DebugSnapshot {
                active_renderer: "wgpu",
                ..DebugSnapshot::default()
            }),
            ..UiSnapshot::default()
        };
        let mut e1 = overlay.run_frame((800, 900), 1.0, &empty_snap);
        e1.full_output.textures_delta.clear();
        overlay.select_tab(Tab::Debug);
        let mut e2 = overlay.run_frame((800, 900), 1.0, &empty_snap);
        e2.full_output.textures_delta.clear();
        assert!(
            label_center(&e2.full_output, "RICH PRESENCE & RDRAM WATCHERS").is_none(),
            "Debug tab must hide watcher chrome when no hooks are active"
        );

        let snapshot = UiSnapshot {
            debug: Some(DebugSnapshot {
                active_renderer: "wgpu",
                rich_presence_details: Some("In Match — 1P vs CPU"),
                rich_presence_state: Some("Arena: Alpha"),
                rdram_watchers_count: 4,
                achievements_unlocked: 2,
                ..DebugSnapshot::default()
            }),
            ..UiSnapshot::default()
        };
        let mut f1 = overlay.run_frame((800, 900), 1.0, &snapshot);
        f1.full_output.textures_delta.clear();
        let mut f2 = overlay.run_frame((800, 900), 1.0, &snapshot);
        f2.full_output.textures_delta.clear();

        assert!(label_center(&f2.full_output, "4 active / 2 achievements unlocked").is_some());
        assert!(label_center(&f2.full_output, "In Match — 1P vs CPU").is_some());
        assert!(label_center(&f2.full_output, "Arena: Alpha").is_some());
    }
}
