//! [`CouchUi`]: input, frame, and paint state for both Couch views
//! (Home Library, 4P Online Room, `Tab` Docked Drawer, and Floating `F1` Quick Drawer).

use std::path::{Path, PathBuf};
use std::time::Instant;

use egui::{Pos2, Rect, Vec2};

use super::drawer::{draw_drawer, draw_quick_drawer, DrawerState, QuickSubview};
use super::home::{draw_home, filtered_indices, resolve_selection, HomeState};
use super::layout::{compute_drawer_rect, compute_floating_drawer_rect, ViewportRect};
use super::model::{CouchCommand, CouchHomeSnapshot, DrawerTab, GameSnapshot, HomeTab, Toast};
use super::theme::{apply_couch_theme, UiScaleMode};
use super::widgets::draw_toast;
use crate::model::GamepadNavEvent;
use crate::overlay::Overlay;

#[cfg(feature = "wgpu-renderer")]
use crate::overlay::PreparedOverlayPaint;

/// ROM filename extensions accepted by drag-and-drop, case-insensitively.
pub const ROM_EXTENSIONS: [&str; 3] = ["z64", "n64", "v64"];

/// Output of one Couch frame.
pub struct CouchFrame {
    pub full_output: egui::FullOutput,
    pub commands: Vec<CouchCommand>,
    pub needs_immediate_repaint: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Home,
    Game,
}

/// Host-neutral state for the Obsidian Cinema home view, `Tab` docked drawer,
/// and Floating `F1` Quick Drawer.
pub struct CouchUi {
    /// A private [`Overlay`] supplies the egui context and GPU pipeline,
    /// including font-texture replay across surface format changes.
    painter: Overlay,
    view: View,
    scale_mode: UiScaleMode,
    home: HomeState,
    drawer: DrawerState,
    /// `Tab` 75/25 docked side drawer (for side-by-side online room chat).
    drawer_open: bool,
    /// `F1` floating smoked-obsidian Quick Drawer (coexists cleanly with `Tab`).
    quick_drawer_open: bool,
    /// Cached floating drawer bounds in logical points for pointer hit-testing.
    last_quick_rect: Option<Rect>,
    ptt_held: bool,
    /// Visible (filtered) game ids and availability from the last home frame,
    /// for gamepad navigation.
    visible_games: Vec<(String, bool)>,
    /// That frame showed a [`super::LaunchCard`], not the tabs.
    launching: bool,
    events: Vec<egui::Event>,
    pending: Vec<CouchCommand>,
    hovering_file: bool,
    notice: Option<String>,
    started: Instant,
    #[cfg(feature = "winit")]
    winit_input: crate::winit_input::WinitInputTranslator,
    #[cfg(feature = "winit")]
    cursor: Option<Pos2>,
}

impl Default for CouchUi {
    fn default() -> Self {
        Self::new()
    }
}

impl CouchUi {
    pub fn new() -> Self {
        let painter = Overlay::new();
        apply_couch_theme(painter.context());
        Self {
            painter,
            view: View::Home,
            scale_mode: UiScaleMode::Desktop,
            home: HomeState::default(),
            drawer: DrawerState::default(),
            drawer_open: true,
            quick_drawer_open: false,
            last_quick_rect: None,
            ptt_held: false,
            visible_games: Vec::new(),
            launching: false,
            events: Vec::new(),
            pending: Vec::new(),
            hovering_file: false,
            notice: None,
            started: Instant::now(),
            #[cfg(feature = "winit")]
            winit_input: crate::winit_input::WinitInputTranslator::new(),
            #[cfg(feature = "winit")]
            cursor: None,
        }
    }

    pub fn context(&self) -> &egui::Context {
        self.painter.context()
    }

    pub fn ui_scale_mode(&self) -> UiScaleMode {
        self.scale_mode
    }

    pub fn set_ui_scale_mode(&mut self, mode: UiScaleMode) {
        self.scale_mode = mode;
    }

    pub fn home_tab(&self) -> HomeTab {
        self.home.tab
    }

    pub fn select_home_tab(&mut self, tab: HomeTab) {
        self.home.tab = tab;
    }

    pub fn drawer_tab(&self) -> DrawerTab {
        self.drawer.tab
    }

    pub fn select_drawer_tab(&mut self, tab: DrawerTab) {
        self.drawer.tab = tab;
    }

    pub fn drawer_open(&self) -> bool {
        self.drawer_open
    }

    /// Whether the floating smoked-obsidian `F1` Quick Drawer is currently open.
    pub fn quick_drawer_open(&self) -> bool {
        self.quick_drawer_open
    }

    /// Open or close the floating `F1` Quick Drawer without disturbing the `Tab`
    /// docked drawer's open state (they coexist cleanly during online matches).
    pub fn set_quick_drawer_open(&mut self, open: bool) {
        if self.quick_drawer_open == open {
            return;
        }
        self.quick_drawer_open = open;
        if open {
            self.drawer.on_quick_opened();
        } else {
            self.last_quick_rect = None;
            self.release_focus();
            if !self.drawer_open {
                self.release_push_to_talk();
            }
        }
    }

    pub fn toggle_quick_drawer(&mut self) {
        self.set_quick_drawer_open(!self.quick_drawer_open);
    }

    /// True when the Quick Drawer is drilled into the Mods & Textures sub-view.
    pub fn quick_subview_wants_textures(&self) -> bool {
        self.quick_drawer_open && self.drawer.quick_wants_textures()
    }

    /// True when the Quick Drawer is drilled into the full Save Manager sub-view.
    pub fn quick_subview_wants_live_preview(&self) -> bool {
        self.quick_drawer_open && self.drawer.quick_wants_live_preview()
    }

    /// Number of save-card / live-preview thumbnail textures uploaded so far.
    pub fn thumbnail_uploads(&self) -> u64 {
        self.drawer.save_cards.texture_uploads()
    }

    /// Focus the shelf on the game with this id; `false` if it is not visible.
    pub fn select_game(&mut self, id: &str) -> bool {
        let Some(index) = self
            .visible_games
            .iter()
            .position(|(known, _)| known == id)
        else {
            return false;
        };
        self.home.selected = index;
        self.home.preferred_id = Some(id.to_owned());
        self.home.active_id = Some(id.to_owned());
        self.home.reveal_selected = true;
        true
    }

    pub fn selected_game_id(&self) -> Option<&str> {
        self.visible_games
            .get(self.home.selected)
            .map(|(id, _)| id.as_str())
    }

    pub fn search_query(&self) -> &str {
        &self.home.search_query
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) {
        self.home.search_query = query.into();
    }

    pub fn recent_only(&self) -> bool {
        self.home.recent_only
    }

    pub fn set_recent_only(&mut self, recent_only: bool) {
        self.home.recent_only = recent_only;
    }

    /// Prefill the name shown to other room members.
    pub fn set_player_name(&mut self, name: &str) {
        self.home.player_name = name.to_owned();
    }

    /// Prefill the WebSocket relay URL shown in the Multiplayer tab.
    pub fn set_relay_url(&mut self, url: &str) {
        self.home.relay_url = url.to_owned();
    }

    /// Prefill the room code or `fn64://room/...` invite link in the Join field.
    pub fn set_join_code(&mut self, code: &str) {
        self.home.join_code = code.to_owned();
    }

    /// Open or collapse the `Tab` docked drawer, queuing [`CouchCommand::SetDrawerOpen`].
    pub fn set_drawer_open(&mut self, open: bool) {
        if self.drawer_open == open {
            return;
        }
        self.drawer_open = open;
        if !open {
            self.release_focus();
            if !self.quick_drawer_open {
                self.release_push_to_talk();
            }
        }
        self.pending.push(CouchCommand::SetDrawerOpen(open));
    }

    pub fn toggle_drawer(&mut self) {
        self.set_drawer_open(!self.drawer_open);
    }

    /// True while a text field has focus; keystrokes must not reach the game.
    pub fn wants_keyboard_input(&self) -> bool {
        self.context().text_edit_focused()
    }

    /// Queue a raw `egui::Event` (non-winit hosts, paste support, tests).
    pub fn push_event(&mut self, event: egui::Event) {
        self.events.push(event);
    }

    fn release_focus(&self) {
        self.context().memory_mut(|memory| {
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
        });
    }

    fn release_push_to_talk(&mut self) {
        if std::mem::take(&mut self.ptt_held) {
            self.pending.push(CouchCommand::SetPushToTalk(false));
        }
    }

    fn push_key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        for pressed in [true, false] {
            self.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            });
        }
    }

    /// A file is being dragged over the window.
    pub fn file_hovered(&mut self) {
        self.hovering_file = true;
    }

    pub fn file_hover_cancelled(&mut self) {
        self.hovering_file = false;
    }

    /// A file was dropped. Returns whether it was turned into a command.
    pub fn file_dropped(&mut self, path: PathBuf) -> bool {
        self.hovering_file = false;
        if is_rom_path(&path) {
            self.notice = None;
            self.pending.push(CouchCommand::RomDropped(path));
        } else if self.view == View::Home {
            self.notice = None;
            self.pending.push(CouchCommand::PathDropped(path));
        } else {
            self.notice = Some("Not a ROM: use a .z64, .n64, or .v64 file.".to_owned());
            return false;
        }
        true
    }

    /// Gamepad navigation. Returns whether the event was consumed.
    pub fn handle_gamepad_nav(&mut self, event: GamepadNavEvent) -> bool {
        if self.view == View::Game && !self.drawer_open && !self.quick_drawer_open {
            return false;
        }
        // Floating F1 Quick Drawer takes gamepad navigation priority while open:
        // ↑↓/←→ walk focus across controls, A activates, B backs out / resumes.
        if self.view == View::Game && self.quick_drawer_open {
            match event {
                GamepadNavEvent::Up | GamepadNavEvent::Left => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                }
                GamepadNavEvent::Down | GamepadNavEvent::Right => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Activate => {
                    self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                }
                GamepadNavEvent::Back => {
                    if self.wants_keyboard_input() {
                        self.release_focus();
                    } else if self.drawer.quick_subview != QuickSubview::Root {
                        self.release_focus();
                        self.drawer.return_to_quick_root();
                    } else {
                        self.set_quick_drawer_open(false);
                    }
                }
                GamepadNavEvent::ToggleOverlay => {
                    self.set_quick_drawer_open(false);
                }
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {}
            }
            return true;
        }
        let focused = self.context().memory(|memory| memory.focused()).is_some();
        if self.view == View::Home && self.launching {
            match event {
                GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => return true,
                GamepadNavEvent::Activate if !focused => return true,
                GamepadNavEvent::Left => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT);
                    return true;
                }
                GamepadNavEvent::Right => {
                    self.push_key(egui::Key::Tab, egui::Modifiers::NONE);
                    return true;
                }
                GamepadNavEvent::Back => {
                    self.pending.push(CouchCommand::CancelLaunch);
                    return true;
                }
                _ => {}
            }
        }
        match event {
            GamepadNavEvent::PrevTab | GamepadNavEvent::NextTab => {
                self.release_focus();
                match self.view {
                    View::Home => {
                        const TABS: [HomeTab; 3] =
                            [HomeTab::Library, HomeTab::Multiplayer, HomeTab::AddRom];
                        let step = if event == GamepadNavEvent::NextTab {
                            1
                        } else {
                            TABS.len() - 1
                        };
                        let at = TABS.iter().position(|&t| t == self.home.tab).unwrap_or(0);
                        self.home.tab = TABS[(at + step) % TABS.len()];
                    }
                    View::Game => {
                        const TABS: [DrawerTab; 4] = [
                            DrawerTab::Couch,
                            DrawerTab::Saves,
                            DrawerTab::VisualsAndMods,
                            DrawerTab::Export,
                        ];
                        let step = if event == GamepadNavEvent::NextTab {
                            1
                        } else {
                            TABS.len() - 1
                        };
                        let at = TABS.iter().position(|&t| t == self.drawer.tab).unwrap_or(0);
                        self.drawer.tab = TABS[(at + step) % TABS.len()];
                    }
                }
            }
            GamepadNavEvent::Up => self.push_key(egui::Key::Tab, egui::Modifiers::SHIFT),
            GamepadNavEvent::Down => self.push_key(egui::Key::Tab, egui::Modifiers::NONE),
            GamepadNavEvent::Left | GamepadNavEvent::Right => {
                let right = event == GamepadNavEvent::Right;
                let count = self.visible_games.len();
                if self.view == View::Home && self.home.tab == HomeTab::Library && count > 0 {
                    self.release_focus();
                    let step = if right { 1 } else { count - 1 };
                    self.home.selected = (self.home.selected + step) % count;
                    let id = self.visible_games[self.home.selected].0.clone();
                    self.home.preferred_id = Some(id.clone());
                    self.home.active_id = Some(id);
                    self.home.reveal_selected = true;
                } else {
                    let key = if right {
                        egui::Key::ArrowRight
                    } else {
                        egui::Key::ArrowLeft
                    };
                    self.push_key(key, egui::Modifiers::NONE);
                }
            }
            GamepadNavEvent::Activate => {
                let on_shelf =
                    self.view == View::Home && self.home.tab == HomeTab::Library && !focused;
                if on_shelf {
                    if let Some((id, available)) = self.visible_games.get(self.home.selected) {
                        if *available {
                            self.pending.push(CouchCommand::Play { id: id.clone() });
                        }
                    }
                } else {
                    self.push_key(egui::Key::Space, egui::Modifiers::NONE);
                }
            }
            GamepadNavEvent::Back => {
                if focused {
                    self.release_focus();
                } else if self.view == View::Game && self.quick_drawer_open {
                    self.set_quick_drawer_open(false);
                } else if self.view == View::Game {
                    self.set_drawer_open(false);
                } else if self.home.tab != HomeTab::Library {
                    self.home.tab = HomeTab::Library;
                } else if self.home.has_active_filter() {
                    self.home.clear_filter();
                } else {
                    return false;
                }
            }
            GamepadNavEvent::ToggleOverlay => return false,
        }
        true
    }

    /// Route one winit event. Returns `true` when the game must not see it.
    ///
    /// In game, `Tab` toggles the docked drawer while `F1` (handled by the
    /// shell) toggles the floating Quick Drawer; `Escape` closes an open Quick
    /// Drawer cleanly. Key releases are never consumed, so a key held when chat
    /// gains focus cannot stick down in the game.
    #[cfg(feature = "winit")]
    pub fn on_window_event(
        &mut self,
        event: &winit::event::WindowEvent,
        scale_factor: f32,
    ) -> bool {
        use winit::event::{ElementState, WindowEvent};
        use winit::keyboard::{Key, NamedKey};

        let effective_scale = self.effective_scale(scale_factor);

        match event {
            WindowEvent::HoveredFile(_) => self.file_hovered(),
            WindowEvent::HoveredFileCancelled => self.file_hover_cancelled(),
            WindowEvent::DroppedFile(path) => {
                self.file_dropped(path.clone());
            }
            WindowEvent::Focused(false) => {
                if let Some(pos) = self.cursor {
                    self.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                self.release_push_to_talk();
            }
            WindowEvent::KeyboardInput { event: key, .. } => {
                let pressed = key.state == ElementState::Pressed;
                let typing = self.wants_keyboard_input();
                if self.view == View::Game && key.logical_key == Key::Named(NamedKey::Tab) {
                    if pressed && !key.repeat {
                        self.toggle_drawer();
                    }
                    return pressed;
                }
                if self.view == View::Game
                    && pressed
                    && !key.repeat
                    && key.logical_key == Key::Named(NamedKey::Escape)
                    && self.quick_drawer_open
                    && !typing
                {
                    self.set_quick_drawer_open(false);
                    return true;
                }
                if self.view == View::Game && !typing {
                    return false;
                }
                if pressed && key.logical_key == Key::Named(NamedKey::Escape) && typing {
                    self.release_focus();
                    return true;
                }
                if self.view == View::Home && !typing && pressed {
                    let nav = match key.logical_key {
                        Key::Named(NamedKey::ArrowLeft) => Some(GamepadNavEvent::Left),
                        Key::Named(NamedKey::ArrowRight) => Some(GamepadNavEvent::Right),
                        Key::Named(NamedKey::Enter) => Some(GamepadNavEvent::Activate),
                        Key::Named(NamedKey::Escape)
                            if self.launching
                                || (self.home.tab == HomeTab::Library
                                    && self.home.has_active_filter()) =>
                        {
                            Some(GamepadNavEvent::Back)
                        }
                        _ => None,
                    };
                    if let Some(nav) = nav {
                        return self.handle_gamepad_nav(nav);
                    }
                }
                self.winit_input
                    .translate(event, effective_scale, true, &mut self.events);
                return pressed;
            }
            _ => {
                self.winit_input
                    .translate(event, effective_scale, false, &mut self.events);
                if let Some(egui::Event::PointerMoved(pos)) = self.events.last() {
                    self.cursor = Some(*pos);
                }
                let over_docked = self.view == View::Game
                    && self.drawer_open
                    && self.cursor.is_some_and(|cursor| {
                        let width = self.context().content_rect().width();
                        cursor.x >= width * 0.75
                    });
                let over_quick = self.view == View::Game
                    && self.quick_drawer_open
                    && self
                        .cursor
                        .zip(self.last_quick_rect)
                        .is_some_and(|(cursor, rect)| rect.contains(cursor));
                return (over_docked || over_quick)
                    && matches!(
                        event,
                        WindowEvent::MouseInput {
                            state: ElementState::Pressed,
                            ..
                        } | WindowEvent::MouseWheel { .. }
                    );
            }
        }
        false
    }

    /// Run one home-view frame.
    pub fn run_home(
        &mut self,
        viewport_px: (u32, u32),
        scale_factor: f32,
        snapshot: &CouchHomeSnapshot<'_>,
    ) -> CouchFrame {
        if self.view == View::Game {
            self.release_push_to_talk();
            self.release_focus();
            self.view = View::Home;
        }
        self.launching = snapshot.launch.is_some();
        let visible = filtered_indices(
            snapshot.games,
            &self.home.search_query,
            self.home.recent_only,
        );
        resolve_selection(snapshot.games, &visible, &mut self.home);

        let (raw, _) = self.raw_input(viewport_px, scale_factor);
        let mut commands = std::mem::take(&mut self.pending);
        let ctx = self.context().clone();
        let (home, scale_mode, hovering, notice) = (
            &mut self.home,
            &mut self.scale_mode,
            self.hovering_file,
            &self.notice,
        );
        let mut ptt = false;
        let full_output = ctx.run_ui(raw, |ui| {
            ptt = draw_home(
                ui,
                snapshot,
                home,
                scale_mode,
                hovering,
                notice.as_deref(),
                &mut commands,
            );
        });
        if ptt != self.ptt_held {
            self.ptt_held = ptt;
            commands.push(CouchCommand::SetPushToTalk(ptt));
        }
        let post_visible = filtered_indices(
            snapshot.games,
            &self.home.search_query,
            self.home.recent_only,
        );
        resolve_selection(snapshot.games, &post_visible, &mut self.home);
        self.visible_games = post_visible
            .into_iter()
            .map(|idx| {
                let game = &snapshot.games[idx];
                (game.id.to_owned(), game.available)
            })
            .collect();
        finish(full_output, commands)
    }

    /// Run one in-game frame. Paints the `Tab` docked drawer and/or the
    /// Floating `F1` Quick Drawer over the host's game image; when both are
    /// collapsed, paints nothing (except standing warnings / toasts).
    pub fn run_game(
        &mut self,
        viewport_px: (u32, u32),
        scale_factor: f32,
        snapshot: &GameSnapshot<'_>,
    ) -> CouchFrame {
        if self.view == View::Home {
            self.release_focus();
            self.view = View::Game;
        }
        let (raw, scale) = self.raw_input(viewport_px, scale_factor);
        let drawer_rect = points(compute_drawer_rect(viewport_px), scale);
        let quick_rect = points(
            compute_floating_drawer_rect(viewport_px, scale, self.drawer_open),
            scale,
        );
        let mut commands = std::mem::take(&mut self.pending);
        let ctx = self.context().clone();
        let docked_open = self.drawer_open;
        let quick_open = self.quick_drawer_open;
        let drawer = &mut self.drawer;
        let mut ptt = false;
        let mut close_quick = false;
        let mut toggle_docked = false;
        let full_output = ctx.run_ui(raw, |ui| {
            if docked_open {
                ptt |= draw_drawer(ui, drawer_rect, snapshot, drawer, &mut commands);
            }
            if quick_open {
                let outcome = draw_quick_drawer(
                    ui,
                    quick_rect,
                    snapshot,
                    drawer,
                    docked_open,
                    &mut commands,
                );
                close_quick = outcome.close_quick;
                toggle_docked = outcome.toggle_docked;
                ptt |= outcome.ptt_held;
            }
            let screen = ui.max_rect();
            let right = if docked_open {
                drawer_rect.left()
            } else {
                screen.right()
            };
            let mut game = screen.with_max_x(right);
            if let Some(text) = snapshot.warning {
                let warning = draw_toast(ui, game, &Toast { text, failed: true });
                game.min.y = warning.bottom() - 8.0;
            }
            if let Some(toast) = &snapshot.toast {
                draw_toast(ui, game, toast);
            }
        });
        self.last_quick_rect = quick_open.then_some(quick_rect);
        if close_quick {
            self.set_quick_drawer_open(false);
        }
        if toggle_docked {
            self.toggle_drawer();
            commands.extend(std::mem::take(&mut self.pending));
        }
        if ptt != self.ptt_held {
            self.ptt_held = ptt;
            commands.push(CouchCommand::SetPushToTalk(ptt));
        }
        finish(full_output, commands)
    }

    fn effective_scale(&self, scale_factor: f32) -> f32 {
        let base = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        base * self.scale_mode.factor()
    }

    fn raw_input(&mut self, viewport_px: (u32, u32), scale_factor: f32) -> (egui::RawInput, f32) {
        let scale = self.effective_scale(scale_factor);
        let size = Vec2::new(viewport_px.0.max(1) as f32, viewport_px.1.max(1) as f32) / scale;
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(self.started.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(scale);
        (raw, scale)
    }

    /// See [`Overlay::prepare_gpu_frame`].
    #[cfg(feature = "wgpu-renderer")]
    pub fn prepare_gpu_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_format: wgpu::TextureFormat,
        full_output: egui::FullOutput,
        screen_size_px: (u32, u32),
    ) -> PreparedOverlayPaint {
        self.painter
            .prepare_gpu_frame(device, queue, surface_format, full_output, screen_size_px)
    }

    /// Draw over the existing target contents (`LoadOp::Load`). The home view
    /// covers the whole window, so it needs no prior clear.
    #[cfg(feature = "wgpu-renderer")]
    pub fn encode_gpu_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        prepared: &PreparedOverlayPaint,
    ) {
        self.painter
            .encode_gpu_frame(device, queue, encoder, target, prepared);
    }

    #[cfg(feature = "wgpu-renderer")]
    pub fn finish_gpu_frame(&mut self, prepared: PreparedOverlayPaint) {
        self.painter.finish_gpu_frame(prepared);
    }
}

fn finish(full_output: egui::FullOutput, commands: Vec<CouchCommand>) -> CouchFrame {
    let needs_immediate_repaint = full_output.viewport_output[&egui::ViewportId::ROOT]
        .repaint_delay
        .is_zero();
    CouchFrame {
        full_output,
        commands,
        needs_immediate_repaint,
    }
}

fn points(rect: ViewportRect, scale: f32) -> Rect {
    Rect::from_min_size(
        Pos2::new(rect.x as f32, rect.y as f32) / scale,
        Vec2::new(rect.width as f32, rect.height as f32) / scale,
    )
}

fn is_rom_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ROM_EXTENSIONS
                .iter()
                .any(|rom| ext.eq_ignore_ascii_case(rom))
        })
}

#[cfg(test)]
mod tests;
