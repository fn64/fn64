//! Pre-boot ROM Linker view built on `egui` 0.36.
//!
//! Runs BEFORE `boot_thread0`, `load_rom`, or any `fn64-abi` initialization so
//! a zero-ROM-byte linked build can ask the player for their own cartridge ROM
//! (drag-and-drop or typed path), validate and cache it, and relaunch cleanly.

use std::path::PathBuf;
use std::time::Instant;

use egui::{Align2, Color32, CornerRadius, Pos2, Rect, RichText, Stroke, Vec2};

use crate::overlay::{apply_n64_theme, A_BLUE, B_GREEN, C_YELLOW, INK, MUTED, SMOKE, START_RED};

#[cfg(feature = "wgpu-renderer")]
use crate::overlay::PreparedOverlayPaint;

/// Immutable host state rendered by [`RomLinker::run_frame`].
#[derive(Debug, Clone, Default)]
pub struct RomLinkerSnapshot<'a> {
    pub title: &'a str,
    pub expected_sha256: &'a str,
    pub status: Option<&'a str>,
    pub error: Option<&'a str>,
}

/// Typed user actions emitted by [`RomLinker::run_frame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RomLinkerCommand {
    /// Attempt to validate and link the ROM at this host filesystem path.
    LinkPath(PathBuf),
    /// User asked to exit without linking a ROM.
    Quit,
}

/// Output of one pre-boot ROM Linker frame.
pub struct RomLinkerFrame {
    pub full_output: egui::FullOutput,
    pub commands: Vec<RomLinkerCommand>,
    pub needs_immediate_repaint: bool,
}

/// Host-neutral state machine for the pre-boot ROM Linker window.
pub struct RomLinker {
    ctx: egui::Context,
    #[cfg(feature = "wgpu-renderer")]
    renderer: Option<egui_wgpu::Renderer>,
    started: Instant,
    events: Vec<egui::Event>,
    #[cfg(feature = "winit")]
    winit_input: crate::winit_input::WinitInputTranslator,
    pub path_input: String,
}

impl Default for RomLinker {
    fn default() -> Self {
        Self::new()
    }
}

impl RomLinker {
    pub fn new() -> Self {
        let ctx = egui::Context::default();
        apply_n64_theme(&ctx);
        Self {
            ctx,
            #[cfg(feature = "wgpu-renderer")]
            renderer: None,
            started: Instant::now(),
            events: Vec::new(),
            #[cfg(feature = "winit")]
            winit_input: crate::winit_input::WinitInputTranslator::new(),
            path_input: String::new(),
        }
    }

    pub fn push_event(&mut self, event: egui::Event) {
        self.events.push(event);
    }

    pub fn wants_keyboard_input(&self) -> bool {
        self.ctx.egui_wants_keyboard_input()
    }

    #[cfg(feature = "winit")]
    pub fn on_modifiers_changed(&mut self, modifiers: &winit::event::Modifiers) {
        self.winit_input.on_modifiers_changed(modifiers);
    }

    #[cfg(feature = "winit")]
    pub fn on_window_event(&mut self, event: &winit::event::WindowEvent, scale_factor: f32) -> bool {
        let before = self.events.len();
        let wants_keyboard = self.wants_keyboard_input();
        self.winit_input
            .translate(event, scale_factor, wants_keyboard, &mut self.events);
        self.events.len() > before
    }

    /// Run one host-neutral UI frame and return typed [`RomLinkerCommand`]s.
    pub fn run_frame(
        &mut self,
        viewport_px: (u32, u32),
        scale_factor: f32,
        snapshot: &RomLinkerSnapshot<'_>,
    ) -> RomLinkerFrame {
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

        let mut commands = Vec::new();
        let path_input = &mut self.path_input;

        let full_output = self.ctx.clone().run_ui(raw, |ui| {
            let ctx = ui.ctx();
            egui::Area::new(egui::Id::new("fn64-rom-linker-bg"))
                .order(egui::Order::Background)
                .fixed_pos(Pos2::ZERO)
                .show(ctx, |ui| {
                    ui.painter()
                        .rect_filled(ctx.content_rect(), CornerRadius::ZERO, SMOKE);
                });

            let screen = ctx.content_rect();
            egui::Window::new(RichText::new("LINK CARTRIDGE ROM").strong().color(INK))
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .max_width((screen.width() - 32.0).clamp(320.0, 620.0))
                .max_height((screen.height() - 32.0).max(200.0))
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(snapshot.title)
                            .heading()
                            .strong()
                            .color(INK),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "This build contains zero ROM bytes. Supply your own legally obtained \
                             N64 cartridge image to link and launch.",
                        )
                        .color(MUTED),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Expected SHA-256:").color(MUTED).small());
                        let short = snapshot
                            .expected_sha256
                            .get(..16)
                            .unwrap_or(snapshot.expected_sha256);
                        ui.label(
                            RichText::new(format!("{short}…"))
                                .monospace()
                                .color(C_YELLOW)
                                .small(),
                        );
                    });
                    ui.label(
                        RichText::new(snapshot.expected_sha256)
                            .monospace()
                            .color(MUTED)
                            .small(),
                    );
                    ui.add_space(10.0);

                    egui::Frame::NONE
                        .fill(Color32::from_rgb(0x1C, 0x1C, 0x22))
                        .stroke(Stroke::new(1.0, A_BLUE))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("Drop a ROM file onto this window")
                                    .strong()
                                    .color(INK),
                            );
                            ui.label(
                                RichText::new("Accepts .z64, .v64, .n64, .rom, .zip, or .gz")
                                    .color(MUTED)
                                    .small(),
                            );
                        });

                    ui.add_space(10.0);
                    ui.label(RichText::new("Or enter ROM path:").color(MUTED).small());
                    let edit = ui.add(
                        egui::TextEdit::singleline(path_input)
                            .desired_width(f32::INFINITY)
                            .hint_text("/path/to/cartridge.z64"),
                    );
                    let submitted_via_enter =
                        edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    ui.add_space(8.0);
                    let trimmed = path_input.trim();
                    let can_link = !trimmed.is_empty();
                    ui.horizontal(|ui| {
                        let clicked = ui
                            .add_enabled(can_link, egui::Button::new("Link ROM"))
                            .clicked();
                        if (clicked || submitted_via_enter) && can_link {
                            commands.push(RomLinkerCommand::LinkPath(PathBuf::from(trimmed)));
                        }
                        if ui.button("Quit").clicked() {
                            commands.push(RomLinkerCommand::Quit);
                        }
                    });

                    if let Some(status) = snapshot.status {
                        ui.add_space(8.0);
                        ui.label(RichText::new(status).color(B_GREEN));
                    }
                    if let Some(error) = snapshot.error {
                        ui.add_space(8.0);
                        ui.label(RichText::new(error).color(START_RED));
                    }
                });
        });

        let needs_immediate_repaint = full_output.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero();

        RomLinkerFrame {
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
            label: Some("fn64 rom linker"),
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

    #[test]
    fn rom_linker_emits_link_path_and_quit_commands() {
        let mut linker = RomLinker::new();
        linker.path_input = "  /tmp/cart.v64  ".to_owned();
        let snap = RomLinkerSnapshot {
            title: "Synthetic Title",
            expected_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            status: None,
            error: None,
        };
        let mut f1 = linker.run_frame((800, 600), 1.0, &snap);
        f1.full_output.textures_delta.clear();
        let mut f2 = linker.run_frame((800, 600), 1.0, &snap);
        f2.full_output.textures_delta.clear();

        let link_pos = label_center(&f2.full_output, "Link ROM").expect("Link ROM button");
        for ev in click(link_pos) {
            linker.push_event(ev);
        }
        let mut f3 = linker.run_frame((800, 600), 1.0, &snap);
        f3.full_output.textures_delta.clear();
        assert_eq!(
            f3.commands,
            vec![RomLinkerCommand::LinkPath(PathBuf::from("/tmp/cart.v64"))]
        );

        let quit_pos = label_center(&f2.full_output, "Quit").expect("Quit button");
        for ev in click(quit_pos) {
            linker.push_event(ev);
        }
        let mut f4 = linker.run_frame((800, 600), 1.0, &snap);
        f4.full_output.textures_delta.clear();
        assert_eq!(f4.commands, vec![RomLinkerCommand::Quit]);
    }
}
