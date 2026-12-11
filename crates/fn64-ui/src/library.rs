//! Multi-Title Library view built on `egui` 0.36.
//!
//! A library build (N statically linked `TitlePlugin`s) opens this view before
//! any session boots; a standalone single-title build never shows it (the host
//! resolves `fn64_app::LaunchPlan` and launches directly). The view is 100%
//! gamepad-navigable through the same [`GamepadNavEvent`] stream the settings
//! overlay uses: stick/D-pad moves the focus with wraparound, A (South,
//! `Activate`) launches the focused title, and B (East, `Back`) quits -- the
//! physical mapping lives in `fn64-shell`'s `gamepad.rs`
//! (`Button::South -> Activate`, `Button::East -> Back`). Mouse clicks launch
//! the clicked row and the Quit button exits, so a desktop player is never
//! forced onto a controller.
//!
//! Exactly one terminal action resolves per frame: the activating input
//! captures its target the moment it arrives, and a later input in the same
//! frame overwrites it, so a host can never receive a contradictory or
//! duplicated launch/quit pair. The bounded window keeps the focused row
//! inside a sliding visible slice, so gamepad focus can never move past the
//! end of the screen.
//!
//! Like every `fn64-ui` surface it is host-neutral: the host hands an
//! immutable [`LibrarySnapshot`] in each frame and receives typed
//! [`LibraryCommand`]s back; selection state lives here and nowhere else.

use std::time::Instant;

use egui::{Align2, CornerRadius, Pos2, Rect, RichText, Vec2};

use crate::model::GamepadNavEvent;
use crate::overlay::{apply_n64_theme, INK, MUTED, SMOKE, START_RED};

#[cfg(feature = "wgpu-renderer")]
use crate::overlay::PreparedOverlayPaint;

/// Display identity of one library row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry<'a> {
    /// Display name of the title.
    pub title: &'a str,
    /// Optional one-line detail (TV standard, save chip, port count, ...).
    pub detail: Option<&'a str>,
}

/// Immutable host state rendered by [`Library::run_frame`].
#[derive(Debug, Clone, Default)]
pub struct LibrarySnapshot<'a> {
    /// The registered titles, in registry order.
    pub entries: &'a [LibraryEntry<'a>],
    /// Host status line (e.g. which title was last launched).
    pub status: Option<&'a str>,
    /// Host error line; rendered in the alarm colour.
    pub error: Option<&'a str>,
}

/// Typed user actions emitted by [`Library::run_frame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryCommand {
    /// Launch the registry entry at this index in a fresh session.
    Launch {
        /// The registry index the host launched.
        index: usize,
    },
    /// User asked to exit without launching a title.
    Quit,
}

/// Output of one Library frame.
pub struct LibraryFrame {
    pub full_output: egui::FullOutput,
    pub commands: Vec<LibraryCommand>,
    pub needs_immediate_repaint: bool,
}

/// The one terminal action a frame may resolve. Captured the moment the
/// activating input arrives -- never re-derived from `selected` at drain time
/// -- so a later input in the same frame cannot retarget or duplicate it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAction {
    Launch { index: usize },
    Quit,
}

/// Rows the bounded window shows at once. The focused row is always kept
/// inside the visible slice, so gamepad focus can never move past the end of
/// the screen.
const VISIBLE_ROWS: usize = 8;

/// First visible row of the sliding slice: keeps `selected` inside
/// `[start, start + VISIBLE_ROWS)` and the slice inside the registry.
fn visible_start(selected: usize, count: usize) -> usize {
    if count <= VISIBLE_ROWS {
        0
    } else {
        selected
            .saturating_sub(VISIBLE_ROWS - 1)
            .min(count - VISIBLE_ROWS)
    }
}

/// Host-neutral state machine for the Multi-Title Library window.
pub struct Library {
    ctx: egui::Context,
    #[cfg(feature = "wgpu-renderer")]
    renderer: Option<egui_wgpu::Renderer>,
    started: Instant,
    events: Vec<egui::Event>,
    /// Focused row; moved only by gamepad nav, `select`, or a row click.
    selected: usize,
    /// Row count from the most recent frame; wraparound nav needs it between
    /// frames, where no snapshot is in hand.
    entry_count: usize,
    /// The one pending terminal action, if the most recent input set one.
    pending: Option<PendingAction>,
}

impl Default for Library {
    fn default() -> Self {
        Self::new()
    }
}

impl Library {
    pub fn new() -> Self {
        let ctx = egui::Context::default();
        apply_n64_theme(&ctx);
        Self {
            ctx,
            #[cfg(feature = "wgpu-renderer")]
            renderer: None,
            started: Instant::now(),
            events: Vec::new(),
            selected: 0,
            entry_count: 0,
            pending: None,
        }
    }

    /// The focused row of the most recent frame.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Move focus to `index`, trapping loudly when the registry does not have
    /// that row. The host calls this when re-showing the library (e.g. after a
    /// title switch) to restore or reset focus.
    pub fn select(&mut self, index: usize) {
        assert!(
            index < self.entry_count,
            "fn64-ui: Library::select index {index} is out of range ({} registered)",
            self.entry_count
        );
        self.selected = index;
    }

    pub fn push_event(&mut self, event: egui::Event) {
        self.events.push(event);
    }

    /// Apply one edge-triggered gamepad navigation event. Returns whether the
    /// library consumed it; unconsumed events (tabs, chords) belong to the
    /// in-game overlay, never to the library.
    pub fn handle_gamepad_nav(&mut self, event: GamepadNavEvent) -> bool {
        match event {
            GamepadNavEvent::Up | GamepadNavEvent::Down if self.entry_count > 0 => {
                let delta = if matches!(event, GamepadNavEvent::Down) {
                    1
                } else {
                    self.entry_count - 1
                };
                // Wraparound in both directions: a couch library has no ends.
                self.selected = (self.selected + delta) % self.entry_count;
                true
            }
            GamepadNavEvent::Activate if self.entry_count > 0 => {
                // Capture the target now: a later input before the frame
                // resolves must not retarget this launch.
                self.pending = Some(PendingAction::Launch {
                    index: self.selected,
                });
                true
            }
            GamepadNavEvent::Back => {
                self.pending = Some(PendingAction::Quit);
                true
            }
            _ => false,
        }
    }

    /// Run one host-neutral UI frame and return typed [`LibraryCommand`]s.
    pub fn run_frame(
        &mut self,
        viewport_px: (u32, u32),
        scale_factor: f32,
        snapshot: &LibrarySnapshot<'_>,
    ) -> LibraryFrame {
        let (width, height) = (viewport_px.0.max(1), viewport_px.1.max(1));
        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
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

        self.entry_count = snapshot.entries.len();
        // A host that re-shows the library over a smaller registry keeps focus
        // on the last row instead of rendering past the end.
        if self.entry_count > 0 {
            self.selected = self.selected.min(self.entry_count - 1);
        } else {
            self.selected = 0;
        }

        let mut commands = Vec::new();

        let full_output = self.ctx.clone().run_ui(raw, |ui| {
            let ctx = ui.ctx();
            egui::Area::new(egui::Id::new("fn64-library-bg"))
                .order(egui::Order::Background)
                .fixed_pos(Pos2::ZERO)
                .show(ctx, |ui| {
                    ui.painter()
                        .rect_filled(ctx.content_rect(), CornerRadius::ZERO, SMOKE);
                });

            let screen = ctx.content_rect();
            egui::Window::new(RichText::new("FN64 LIBRARY").strong().color(INK))
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .max_width((screen.width() - 32.0).clamp(320.0, 620.0))
                .max_height((screen.height() - 32.0).max(200.0))
                .show(ctx, |ui| {
                    if snapshot.entries.is_empty() {
                        ui.label(
                            RichText::new(
                                "No titles are registered in this build. Link a title, or quit.",
                            )
                            .color(MUTED),
                        );
                    }
                    // Sliding visible slice around the focus: the bounded
                    // window can never let gamepad focus move past the end of
                    // the screen.
                    let start = visible_start(self.selected, snapshot.entries.len());
                    let end = (start + VISIBLE_ROWS).min(snapshot.entries.len());
                    if start > 0 {
                        ui.label(
                            RichText::new(format!("… {start} above")).color(MUTED).small(),
                        );
                    }
                    for (index, entry) in snapshot
                        .entries
                        .iter()
                        .enumerate()
                        .take(end)
                        .skip(start)
                    {
                        let focused = index == self.selected;
                        // The same selectable-row idiom the overlay's tab bar
                        // uses: the widget owns highlight and click response.
                        let clicked = ui
                            .selectable_label(focused, RichText::new(entry.title).strong())
                            .clicked();
                        if let Some(detail) = entry.detail {
                            ui.label(RichText::new(detail).monospace().color(MUTED).small());
                        }
                        if clicked {
                            self.selected = index;
                            // The click is newer input than any pending
                            // gamepad intent: it overwrites the one slot.
                            self.pending = Some(PendingAction::Launch { index });
                        }
                    }
                    if end < snapshot.entries.len() {
                        ui.label(
                            RichText::new(format!("… {} below", snapshot.entries.len() - end))
                                .color(MUTED)
                                .small(),
                        );
                    }

                    ui.add_space(8.0);
                    if ui.button("Quit").clicked() {
                        self.pending = Some(PendingAction::Quit);
                    }

                    if let Some(status) = snapshot.status {
                        ui.add_space(6.0);
                        ui.label(RichText::new(status).color(MUTED).small());
                    }
                    if let Some(error) = snapshot.error {
                        ui.label(RichText::new(error).color(START_RED));
                    }
                });
        });

        // Exactly one terminal action resolves per frame. The captured index
        // is resolved against THIS frame's registry: a host that shrinks the
        // registry under a pending launch has a host bug, and it traps loudly
        // instead of silently retargeting or dropping the launch.
        if let Some(action) = self.pending.take() {
            match action {
                PendingAction::Launch { index } => {
                    assert!(
                        index < snapshot.entries.len(),
                        "fn64-ui: Library resolved a pending launch for index {index} \
                         against a registry of {} entries -- the host shrank the \
                         registry under a pending launch",
                        snapshot.entries.len()
                    );
                    commands.push(LibraryCommand::Launch { index });
                }
                PendingAction::Quit => commands.push(LibraryCommand::Quit),
            }
        }

        let needs_immediate_repaint = full_output.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero();

        LibraryFrame {
            full_output,
            commands,
            needs_immediate_repaint,
        }
    }

    #[cfg(feature = "wgpu-renderer")]
    pub fn prepare_wgpu(&mut self, device: &wgpu::Device, surface_format: wgpu::TextureFormat) {
        self.renderer.get_or_insert_with(|| {
            egui_wgpu::Renderer::new(
                device,
                surface_format,
                egui_wgpu::RendererOptions {
                    msaa_samples: 1,
                    depth_stencil_format: None,
                    ..Default::default()
                },
            )
        });
    }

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
        for (id, deltas) in full_output.textures_delta.set.drain() {
            for delta in deltas {
                renderer.update_texture(device, queue, id, &delta);
            }
        }
        PreparedOverlayPaint::new(
            primitives,
            screen,
            full_output.textures_delta.free.drain().collect(),
        )
    }

    #[cfg(feature = "wgpu-renderer")]
    pub fn encode_gpu_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        prepared: &PreparedOverlayPaint,
    ) {
        let renderer = self
            .renderer
            .as_mut()
            .expect("prepare_gpu_frame must run before encode_gpu_frame");
        let user_buffers = renderer.update_buffers(
            device,
            queue,
            encoder,
            prepared.primitives(),
            prepared.screen(),
        );
        debug_assert!(user_buffers.is_empty(), "no egui paint callbacks in use");
        let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64 library"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.08,
                        g: 0.08,
                        b: 0.09,
                        a: 1.0,
                    }),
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
            prepared.primitives(),
            prepared.screen(),
        );
    }

    #[cfg(feature = "wgpu-renderer")]
    pub fn finish_gpu_frame(&mut self, mut prepared: PreparedOverlayPaint) {
        let free_ids = prepared.take_textures_to_free();
        if let Some(renderer) = self.renderer.as_mut() {
            for id in free_ids {
                renderer.free_texture(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries<'a>(names: &'a [&'a str]) -> Vec<LibraryEntry<'a>> {
        names
            .iter()
            .map(|name| LibraryEntry {
                title: name,
                detail: Some("NTSC · 4 ports"),
            })
            .collect()
    }

    fn snapshot<'a>(entries: &'a [LibraryEntry<'a>]) -> LibrarySnapshot<'a> {
        LibrarySnapshot {
            entries,
            status: None,
            error: None,
        }
    }

    fn click(pos: Pos2) -> [egui::Event; 3] {
        [
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn label_center(output: &egui::FullOutput, needle: &str) -> Option<Pos2> {
        output.shapes.iter().find_map(|clipped| {
            let egui::epaint::Shape::Text(text) = &clipped.shape else {
                return None;
            };
            text.galley
                .text()
                .contains(needle)
                .then(|| text.visual_bounding_rect().center())
        })
    }

    #[test]
    fn library_gamepad_nav_moves_selection_with_wraparound() {
        let names = ["Title A", "Title B", "Title C"];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(library.selected(), 0);

        // Down wraps forward; Up wraps backward; both ends have no edge.
        for _ in 0..3 {
            assert!(library.handle_gamepad_nav(GamepadNavEvent::Down));
        }
        assert_eq!(library.selected(), 0, "Down past the last row wraps to 0");
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Up));
        assert_eq!(library.selected(), 2, "Up from 0 wraps to the last row");

        // Tab/chord events belong to the in-game overlay, never the library.
        assert!(!library.handle_gamepad_nav(GamepadNavEvent::ToggleOverlay));
        assert!(!library.handle_gamepad_nav(GamepadNavEvent::PrevTab));
        assert!(!library.handle_gamepad_nav(GamepadNavEvent::NextTab));
        assert!(!library.handle_gamepad_nav(GamepadNavEvent::Left));
        assert!(!library.handle_gamepad_nav(GamepadNavEvent::Right));
        assert_eq!(library.selected(), 2, "unconsumed events never move focus");
    }

    #[test]
    fn library_gamepad_activate_emits_launch_for_the_focused_entry() {
        let names = ["Title A", "Title B"];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();

        assert!(library.handle_gamepad_nav(GamepadNavEvent::Down));
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(
            frame.commands,
            vec![LibraryCommand::Launch { index: 1 }],
            "Activate (A/South) launches the focused row"
        );

        // The intent drains: an idle frame emits nothing.
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert!(frame.commands.is_empty());
    }

    #[test]
    fn library_gamepad_back_emits_quit() {
        let names = ["Title A"];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();

        assert!(library.handle_gamepad_nav(GamepadNavEvent::Back));
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(frame.commands, vec![LibraryCommand::Quit]);
    }

    #[test]
    fn library_mouse_click_launches_the_row_and_quit_button_exits() {
        let names = ["Title A", "Title B"];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();

        let row_pos = label_center(&frame.full_output, "Title B").expect("Title B row");
        for event in click(row_pos) {
            library.push_event(event);
        }
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(
            frame.commands,
            vec![LibraryCommand::Launch { index: 1 }],
            "clicking a row selects and launches it"
        );
        assert_eq!(library.selected(), 1);

        let quit_pos = label_center(&frame.full_output, "Quit").expect("Quit button");
        for event in click(quit_pos) {
            library.push_event(event);
        }
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(frame.commands, vec![LibraryCommand::Quit]);
    }

    #[test]
    fn library_empty_registry_offers_no_launch() {
        let rows: Vec<LibraryEntry<'_>> = Vec::new();
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();

        // Nothing to navigate or activate; Back still quits honestly.
        assert!(!library.handle_gamepad_nav(GamepadNavEvent::Down));
        assert!(!library.handle_gamepad_nav(GamepadNavEvent::Activate));
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert!(frame.commands.is_empty());

        assert!(library.handle_gamepad_nav(GamepadNavEvent::Back));
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(frame.commands, vec![LibraryCommand::Quit]);
    }

    #[test]
    fn library_selection_clamps_when_the_registry_shrinks_between_frames() {
        let names = ["Title A", "Title B", "Title C"];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        library.handle_gamepad_nav(GamepadNavEvent::Down);
        library.handle_gamepad_nav(GamepadNavEvent::Down);
        assert_eq!(library.selected(), 2);

        // A host re-showing the library over a smaller registry keeps the last
        // row focused instead of rendering past the end.
        let smaller = entries(&names[..2]);
        let snap = snapshot(&smaller);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(library.selected(), 1);
        library.select(0);
        assert_eq!(library.selected(), 0);
        let bad = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut copy = library;
            copy.select(2);
        }));
        assert!(bad.is_err(), "select past the registry must trap");
    }

    #[test]
    fn library_activate_captures_the_focused_index_before_later_nav() {
        let names = ["Title A", "Title B", "Title C"];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();

        // Activate on row 0, then move focus before the frame resolves: the
        // launch keeps the index captured at Activate, never the moved focus.
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Down));
        assert_eq!(library.selected(), 1);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(
            frame.commands,
            vec![LibraryCommand::Launch { index: 0 }],
            "the launch target is captured at activation, not re-derived at drain"
        );
    }

    #[test]
    fn library_resolves_one_terminal_action_per_frame_last_input_wins() {
        let names = ["Title A", "Title B"];
        let rows = entries(&names);
        let snap = snapshot(&rows);

        // Activate then Back in the same frame: the single resolved action is
        // the later input (Quit), never a contradictory launch+quit pair.
        let mut library = Library::new();
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Back));
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(frame.commands, vec![LibraryCommand::Quit]);

        // The reverse order resolves the later Activate instead.
        let mut library = Library::new();
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Back));
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(frame.commands, vec![LibraryCommand::Launch { index: 0 }]);

        // A pending gamepad launch plus a same-frame row click resolves the
        // newer click once, never two launches.
        let mut library = Library::new();
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));
        let row_pos = label_center(&frame.full_output, "Title B").expect("Title B row");
        for event in click(row_pos) {
            library.push_event(event);
        }
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert_eq!(
            frame.commands,
            vec![LibraryCommand::Launch { index: 1 }],
            "the newer click overwrites the pending launch exactly once"
        );
    }

    #[test]
    fn library_pending_launch_against_a_shrunk_registry_traps() {
        let names = ["Title A", "Title B", "Title C"];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        library.handle_gamepad_nav(GamepadNavEvent::Down);
        library.handle_gamepad_nav(GamepadNavEvent::Down);
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));

        // The host shrinks the registry under the pending launch: resolving it
        // must trap loudly, never silently retarget or drop the launch.
        let smaller = entries(&names[..2]);
        let shrunk = snapshot(&smaller);
        let trapped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut copy = &mut library;
            let mut frame = copy.run_frame((800, 600), 1.0, &shrunk);
            frame.full_output.textures_delta.clear();
        }));
        assert!(
            trapped.is_err(),
            "a pending launch over a shrunk registry must trap"
        );
    }

    #[test]
    fn library_overflow_keeps_the_focused_row_visible() {
        let names = [
            "Title 0", "Title 1", "Title 2", "Title 3", "Title 4", "Title 5", "Title 6",
            "Title 7", "Title 8", "Title 9",
        ];
        let rows = entries(&names);
        let mut library = Library::new();
        let snap = snapshot(&rows);

        // Pure slice math: the focus always stays inside the visible window.
        assert_eq!(visible_start(0, 10), 0);
        assert_eq!(visible_start(9, 10), 2);
        assert_eq!(visible_start(5, 10), 0);
        assert_eq!(visible_start(0, 8), 0);

        // At the top of a 10-row registry only the first 8 rows render, with
        // an explicit overflow indicator; the focused row is always one of
        // them. (Two frames, the crate's warm-up idiom: the first egui frame
        // has not tessellated glyph shapes yet.)
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert!(
            label_center(&frame.full_output, "Title 0").is_some(),
            "the focused row renders"
        );
        assert!(
            label_center(&frame.full_output, "Title 9").is_none(),
            "rows outside the visible slice do not render"
        );
        assert!(
            label_center(&frame.full_output, "2 below").is_some(),
            "the overflow indicator names the hidden rows"
        );

        // Walk focus to the last row: the slice slides, the focus never does.
        for _ in 0..9 {
            assert!(library.handle_gamepad_nav(GamepadNavEvent::Down));
        }
        assert_eq!(library.selected(), 9);
        let mut frame = library.run_frame((800, 600), 1.0, &snap);
        frame.full_output.textures_delta.clear();
        assert!(
            label_center(&frame.full_output, "Title 9").is_some(),
            "the focused row stays visible after the slice slides"
        );
        assert!(
            label_center(&frame.full_output, "2 above").is_some(),
            "the upper overflow indicator appears"
        );
    }
}