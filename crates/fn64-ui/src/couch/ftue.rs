//! 3-step First-Time User Experience (FTUE) onboarding view (`#1272`).
//!
//! Single-screen horizontal 3-card stage:
//! - Step 01 · Add Your Games (drag-drop target + Choose Folder / Open ROM + up to 3 titles)
//! - Step 02 · Controller Check (live read-only `FtueState.pad_preview` octagonal stick & buttons)
//! - Step 03 · Jump In (Start Playing + Join a Friend's Room + Auto-Save on Exit toggle)
//!
//! Registers all interactive controls with [`FocusZone`] / [`FocusGraph`] and
//! renders strictly single-device-pure dynamic glyphs via [`InputGlyphSet`].

use egui::{
    Align2, Color32, CornerRadius, Id, Pos2, Rect, RichText, Sense, Shape, Stroke, StrokeKind, Ui,
    Vec2,
};

use super::cover::{cover_art, paint_cover};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::glyphs::{draw_footer_hint_bar, paint_glyph_cap, UiAction, FTUE_FOOTER_HINTS};
use super::icons::{paint_icon, Icon};
use super::logo::paint_app_mark;
use super::model::{
    ControllerPreset, CouchCommand, CouchGame, FtueState, InputGlyphSet, LivePadPreview,
};
use super::theme::{
    display_font, mono_medium, ui_medium, ui_regular, ui_semibold, BUILDING, CANVAS, FOCUS_RING,
    HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED,
    TEXT_SECONDARY,
};
use super::widgets::{
    child_at, drop_zone, hline, primary_button, secondary_button, status_dot, toggle_row,
};

const TOP_BAR_H: f32 = 56.0;
const FOOTER_H: f32 = 52.0;
const N64_OCTAGON_DIAGONAL_RATIO: f32 = 0.85;
const N64_STICK_MAX: f32 = 80.0;

/// Standard N64 `OSContPad.button` bitmasks used for live input chips.
const LIVE_BUTTONS: [(&str, u16); 10] = [
    ("A", 0x8000),
    ("B", 0x4000),
    ("Z", 0x2000),
    ("Start", 0x1000),
    ("C-U", 0x0008),
    ("C-D", 0x0004),
    ("C-L", 0x0002),
    ("C-R", 0x0001),
    ("L", 0x0020),
    ("R", 0x0010),
];

/// Persistent UI state for the FTUE onboarding screen.
#[derive(Debug, Default)]
pub struct FtueViewState {
    pub active_step: usize,
    pub focus: FocusGraph,
}

impl FtueViewState {
    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }
}

/// Render the 3-step FTUE welcome stage. Returns `true` when this view painted
/// the active screen (`state.visible == true`).
pub fn draw(
    ui: &mut Ui,
    state: &FtueState<'_>,
    view: &mut FtueViewState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    draw_with_games(ui, state, &[], false, view, commands)
}

/// Render the 3-step FTUE welcome stage with optional detected library titles
/// and live drag-hover state from the host window.
pub(super) fn draw_with_games(
    ui: &mut Ui,
    state: &FtueState<'_>,
    games: &[CouchGame<'_>],
    hovering_file: bool,
    view: &mut FtueViewState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    if !state.visible {
        return false;
    }

    view.focus.begin_frame();
    let mut header_zone = FocusZone::new(FocusZoneId("ftue.header"));
    let mut step1_zone = FocusZone::new(FocusZoneId::FTUE_STEP_1);
    let mut step2_zone = FocusZone::new(FocusZoneId::FTUE_STEP_2);
    let mut step3_zone = FocusZone::new(FocusZoneId::FTUE_STEP_3);

    let indexed_count = state.indexed_game_count.max(games.len());
    let has_games = indexed_count > 0;
    let pad = state.pad_preview;
    let glyph_set = state.glyph_set;

    if has_games && view.active_step == 0 {
        view.active_step = 2;
    }

    let screen = ui.ctx().content_rect();
    ui.painter().rect_filled(screen, CornerRadius::ZERO, CANVAS);

    // Subtle warm top-center radial cinema wash (zero external assets).
    ui.painter().circle_filled(
        Pos2::new(screen.center().x, screen.top() + screen.height() * 0.16),
        screen.width() * 0.28,
        Color32::from_rgba_unmultiplied(229, 169, 60, 10),
    );

    let top_rect = Rect::from_min_size(screen.min, Vec2::new(screen.width(), TOP_BAR_H));
    let footer_rect = Rect::from_min_max(
        Pos2::new(screen.left(), (screen.bottom() - FOOTER_H).max(top_rect.bottom())),
        screen.max,
    );
    let body_rect = Rect::from_min_max(
        Pos2::new(screen.left(), top_rect.bottom()),
        Pos2::new(screen.right(), footer_rect.top()),
    )
    .shrink2(Vec2::new(28.0_f32.min(screen.width() * 0.03), 14.0));

    draw_top_bar(
        &mut child_at(ui, top_rect),
        top_rect,
        pad,
        glyph_set,
        &mut header_zone,
        commands,
    );
    hline(ui, screen, top_rect.bottom());

    let mut body_ui = child_at(ui, body_rect);
    egui::ScrollArea::vertical()
        .id_salt("fn64-ftue-scroll")
        .auto_shrink([false, false])
        .show(&mut body_ui, |ui| {
            ui.add_space(6.0);
            draw_welcome_header(ui);
            ui.add_space(18.0);

            let avail_w = ui.available_width();
            let gap = 16.0;
            if avail_w >= 860.0 {
                let col_w = ((avail_w - 2.0 * gap) / 3.0).floor().max(260.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    ui.allocate_ui_with_layout(
                        Vec2::new(col_w, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_max_width(col_w);
                            draw_step_1_card(
                                ui,
                                col_w,
                                indexed_count,
                                games,
                                hovering_file,
                                &mut step1_zone,
                                commands,
                            );
                        },
                    );
                    ui.allocate_ui_with_layout(
                        Vec2::new(col_w, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_max_width(col_w);
                            draw_step_2_card(ui, col_w, pad, glyph_set, &mut step2_zone, commands);
                        },
                    );
                    ui.allocate_ui_with_layout(
                        Vec2::new(col_w, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_max_width(col_w);
                            draw_step_3_card(
                                ui,
                                col_w,
                                has_games,
                                games,
                                state.auto_save_on_exit,
                                glyph_set,
                                &mut step3_zone,
                                commands,
                            );
                        },
                    );
                });
            } else {
                draw_step_1_card(
                    ui,
                    avail_w,
                    indexed_count,
                    games,
                    hovering_file,
                    &mut step1_zone,
                    commands,
                );
                ui.add_space(12.0);
                draw_step_2_card(ui, avail_w, pad, glyph_set, &mut step2_zone, commands);
                ui.add_space(12.0);
                draw_step_3_card(
                    ui,
                    avail_w,
                    has_games,
                    games,
                    state.auto_save_on_exit,
                    glyph_set,
                    &mut step3_zone,
                    commands,
                );
            }
        });

    ui.painter().rect_filled(
        footer_rect,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(6, 7, 10, 238),
    );
    hline(ui, screen, footer_rect.top());
    draw_footer_bar(
        &mut child_at(ui, footer_rect.shrink2(Vec2::new(24.0, 8.0))),
        pad,
        glyph_set,
    );

    view.focus.register_zone(step1_zone);
    view.focus.register_zone(step2_zone);
    view.focus.register_zone(step3_zone);
    view.focus.register_zone(header_zone);
    view.focus.ensure_valid_focus();
    true
}

fn draw_top_bar(
    ui: &mut Ui,
    rect: Rect,
    pad: Option<LivePadPreview<'_>>,
    glyph_set: InputGlyphSet,
    header_zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    ui.set_min_size(rect.size());
    ui.horizontal_centered(|ui| {
        ui.add_space(20.0);
        let (mark, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
        paint_app_mark(ui.painter(), mark);
        ui.add_space(2.0);
        ui.label(RichText::new("fn64").font(display_font(19.0)).color(TEXT));

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(20.0);
            paint_glyph_cap(ui, glyph_set, UiAction::Skip);
            let skip_resp = secondary_button(ui, "Skip to Library");
            header_zone.register(skip_resp.id);
            if skip_resp.clicked() {
                commands.push(CouchCommand::SkipFtue);
            }

            ui.add_space(10.0);
            let (device_label, dot_color) = pad_header_label(pad);
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(16))
                .inner_margin(egui::Margin::symmetric(12, 5))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            RichText::new(device_label)
                                .font(ui_medium(12.0))
                                .color(TEXT_SECONDARY),
                        );
                        status_dot(ui, dot_color);
                    });
                });
        });
    });
}

fn draw_welcome_header(ui: &mut Ui) {
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        let badge_text = "First-Time Setup · Ready in 10 seconds";
        let galley = ui.painter().layout_no_wrap(
            badge_text.to_owned(),
            ui_medium(12.0),
            TEXT_SECONDARY,
        );
        let pill_w = galley.size().x + 36.0;
        let pill_h = 26.0;
        let (pill_rect, _) = ui.allocate_exact_size(Vec2::new(pill_w, pill_h), Sense::hover());
        ui.painter().rect(
            pill_rect,
            CornerRadius::same(13),
            SURFACE_ELEVATED,
            Stroke::new(1.0, HAIRLINE),
            StrokeKind::Inside,
        );
        ui.painter().circle_filled(
            Pos2::new(pill_rect.left() + 14.0, pill_rect.center().y),
            3.5,
            BUILDING,
        );
        let text_pos = Pos2::new(
            pill_rect.left() + 24.0,
            pill_rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, TEXT_SECONDARY);
        ui.label(
            RichText::new("Welcome to fn64.")
                .font(display_font(36.0))
                .color(TEXT),
        );
        ui.label(
            RichText::new(
                "Local native speed, modern clarity, and effortless 4-player online. Drop your own game files, check your controller, and jump straight in.",
            )
            .font(ui_regular(13.5))
            .color(TEXT_SECONDARY),
        );
    });
}

fn step_card_frame(highlighted: bool) -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(
            if highlighted { 1.5 } else { 1.0 },
            if highlighted { FOCUS_RING } else { HAIRLINE },
        ))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(egui::Margin::same(18))
}

fn step_header(
    ui: &mut Ui,
    num: &str,
    title: &str,
    badge_text: &str,
    badge_color: Color32,
    highlighted: bool,
) {
    ui.horizontal(|ui| {
        let num_fill = if highlighted { FOCUS_RING } else { RAISED };
        let num_ink = if highlighted { CANVAS } else { badge_color };
        egui::Frame::new()
            .fill(num_fill)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(7, 2))
            .show(ui, |ui| {
                ui.label(RichText::new(num).font(mono_medium(11.5)).color(num_ink));
            });
        ui.add_space(6.0);
        ui.label(RichText::new(title).font(display_font(17.5)).color(TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, badge_color.gamma_multiply(0.4)))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(9, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(
                            RichText::new(badge_text)
                                .font(ui_medium(11.5))
                                .color(badge_color),
                        );
                        status_dot(ui, badge_color);
                    });
                });
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_step_1_card(
    ui: &mut Ui,
    width: f32,
    indexed_count: usize,
    games: &[CouchGame<'_>],
    hovering_file: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let inner_w = (width - 38.0).max(200.0);
    let (badge, badge_color) = if indexed_count > 0 {
        (format!("{indexed_count} ready"), READY)
    } else {
        ("Waiting".to_owned(), BUILDING)
    };
    step_card_frame(false).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_width(inner_w);
            ui.set_min_height(410.0);
            ui.spacing_mut().item_spacing.y = 10.0;

            step_header(ui, "01", "Add Your Games", &badge, badge_color, false);
            ui.label(
                RichText::new("Drag in your ROM files or point fn64 at your local library folder.")
                    .font(ui_regular(12.5))
                    .color(TEXT_MUTED),
            );

            // Obsidian drag-drop target.
            let drop_h = 152.0;
            let (drop_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, drop_h), Sense::hover());
            drop_zone(ui, drop_rect, hovering_file);
            let mut dz_ui = child_at(ui, drop_rect.shrink2(Vec2::new(12.0, 12.0)));
            dz_ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let (icon_box, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
                ui.painter().rect(
                    icon_box,
                    CornerRadius::same(7),
                    RAISED,
                    Stroke::new(1.0, HAIRLINE_STRONG),
                    StrokeKind::Inside,
                );
                paint_icon(
                    ui.painter(),
                    icon_box.shrink(6.0),
                    Icon::Plus,
                    if hovering_file { FOCUS_RING } else { TEXT_SECONDARY },
                );
                let title = if hovering_file {
                    "Release to add"
                } else {
                    "Drop ROMs or a folder here"
                };
                ui.label(RichText::new(title).font(ui_semibold(13.5)).color(TEXT));
                ui.label(
                    RichText::new(".z64  ·  .n64  ·  .v64")
                        .font(mono_medium(11.5))
                        .color(TEXT_MUTED),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let row_w = ui.available_width();
                    let pad = ((row_w - 220.0) * 0.5).max(0.0);
                    ui.add_space(pad);
                    let folder_btn = secondary_button(ui, "Choose Folder…");
                    zone.register(folder_btn.id);
                    if folder_btn.clicked() {
                        commands.push(CouchCommand::AddLibraryFolder);
                    }
                    let rom_btn = secondary_button(ui, "Open ROM…");
                    zone.register(rom_btn.id);
                    if rom_btn.clicked() {
                        commands.push(CouchCommand::OpenRomDialog);
                    }
                });
            });

            // Up to 3 detected titles inline when available.
            if !games.is_empty() {
                for game in games.iter().take(3) {
                    egui::Frame::new()
                        .fill(SURFACE_ELEVATED)
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(inner_w - 22.0);
                            ui.horizontal(|ui| {
                                let (thumb, _) =
                                    ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
                                paint_cover(
                                    ui.painter(),
                                    thumb,
                                    cover_art(game.content_hash, game.title),
                                    "",
                                );
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(game.title)
                                                .font(ui_semibold(12.5))
                                                .color(TEXT),
                                        )
                                        .truncate(),
                                    );
                                    let sub = game
                                        .detail
                                        .or(game.native.label())
                                        .unwrap_or("Local ROM ready");
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(sub)
                                                .font(ui_regular(11.0))
                                                .color(TEXT_MUTED),
                                        )
                                        .truncate(),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        status_dot(
                                            ui,
                                            if game.available { READY } else { BUILDING },
                                        );
                                    },
                                );
                            });
                        });
                }
            } else if indexed_count > 0 {
                egui::Frame::new()
                    .fill(SURFACE_ELEVATED)
                    .stroke(Stroke::new(1.0, HAIRLINE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_width(inner_w - 26.0);
                        ui.horizontal(|ui| {
                            status_dot(ui, READY);
                            let label = if indexed_count == 1 {
                                "1 local game indexed and ready".to_owned()
                            } else {
                                format!("{indexed_count} local games indexed and ready")
                            };
                            ui.label(RichText::new(label).font(ui_medium(12.5)).color(TEXT));
                        });
                    });
            }

            ui.add_space(4.0);
            ui.label(
                RichText::new("Local files stay strictly on your device — never uploaded or shared.")
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
        });
    });
}

fn draw_step_2_card(
    ui: &mut Ui,
    width: f32,
    pad: Option<LivePadPreview<'_>>,
    glyph_set: InputGlyphSet,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let inner_w = (width - 38.0).max(200.0);
    let connected = pad.is_some_and(|p| p.connected);
    let (badge, badge_color) = if connected {
        ("Detected", READY)
    } else {
        ("Keyboard", TEXT_SECONDARY)
    };
    step_card_frame(false).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_width(inner_w);
            ui.set_min_height(410.0);
            ui.spacing_mut().item_spacing.y = 10.0;

            step_header(ui, "02", "Controller Check", badge, badge_color, false);
            ui.label(
                RichText::new(
                    "Move the stick or tap any button to verify input. Presets auto-match your hardware.",
                )
                .font(ui_regular(12.5))
                .color(TEXT_MUTED),
            );

            // Detected hardware summary plate.
            let device_name = pad
                .filter(|p| !p.device_name.trim().is_empty())
                .map(|p| p.device_name)
                .or_else(|| pad.map(|p| p.family.label()))
                .unwrap_or("Keyboard");
            let preset_label = pad
                .map(|p| p.preset.label())
                .unwrap_or_else(|| ControllerPreset::Keyboard.label());
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(inner_w - 26.0);
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(device_name)
                                        .font(ui_semibold(13.0))
                                        .color(TEXT),
                                )
                                .truncate(),
                            );
                            ui.label(
                                RichText::new(format!("Port 1 · Preset: {preset_label}"))
                                    .font(ui_regular(11.5))
                                    .color(TEXT_MUTED),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let tag = if connected { "Auto-Mapped" } else { "Active" };
                            let color = if connected { BUILDING } else { TEXT_SECONDARY };
                            egui::Frame::new()
                                .fill(RAISED)
                                .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(egui::Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(tag).font(ui_medium(11.0)).color(color));
                                });
                        });
                    });
                });

            // Live 110 px octagonal-gate stick visualizer + live button chips.
            let preview = pad.unwrap_or_default();
            let box_inner_w = (inner_w - 26.0).max(180.0);
            let right_col_w = (box_inner_w - 110.0 - 14.0).max(96.0);
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(box_inner_w);
                    ui.set_max_width(box_inner_w);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 14.0;
                        ui.vertical(|ui| {
                            ui.set_max_width(114.0);
                            ui.spacing_mut().item_spacing.y = 6.0;
                            let (oct_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(110.0), Sense::hover());
                            paint_octagon_stick(ui.painter(), oct_rect, &preview);
                            egui::Frame::new()
                                .fill(SURFACE)
                                .stroke(Stroke::new(1.0, HAIRLINE))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "X:{:+04} Y:{:+04}",
                                            preview.n64_stick_x, preview.n64_stick_y
                                        ))
                                        .font(mono_medium(11.0))
                                        .color(TEXT_SECONDARY),
                                    );
                                });
                        });

                        ui.allocate_ui_with_layout(
                            Vec2::new(right_col_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_max_width(right_col_w);
                                ui.spacing_mut().item_spacing.y = 6.0;
                                ui.label(
                                    RichText::new("LIVE INPUT")
                                        .font(mono_medium(10.5))
                                        .color(TEXT_MUTED),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                                    for (name, mask) in LIVE_BUTTONS {
                                        let active = (preview.buttons_mask & mask) != 0;
                                        let fill = if active {
                                            Color32::from_rgba_unmultiplied(229, 169, 60, 42)
                                        } else {
                                            SURFACE
                                        };
                                        let stroke = if active {
                                            Stroke::new(1.2, BUILDING)
                                        } else {
                                            Stroke::new(1.0, HAIRLINE)
                                        };
                                        let ink = if active { BUILDING } else { TEXT_MUTED };
                                        let galley = ui.painter().layout_no_wrap(
                                            name.to_owned(),
                                            mono_medium(11.0),
                                            ink,
                                        );
                                        let chip_w = (galley.size().x + 12.0).max(24.0);
                                        let (chip_rect, _) = ui.allocate_exact_size(
                                            Vec2::new(chip_w, 22.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().rect(
                                            chip_rect,
                                            CornerRadius::same(6),
                                            fill,
                                            stroke,
                                            StrokeKind::Inside,
                                        );
                                        let pos = Align2::CENTER_CENTER
                                            .align_size_within_rect(galley.size(), chip_rect);
                                        ui.painter().galley(pos.min, galley, ink);
                                    }
                                });
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    ui.label(
                                        RichText::new("Press")
                                            .font(ui_regular(11.5))
                                            .color(TEXT_MUTED),
                                    );
                                    paint_glyph_cap(ui, glyph_set, UiAction::QuickMenu);
                                    ui.label(
                                        RichText::new("anytime to remap.")
                                            .font(ui_regular(11.5))
                                            .color(TEXT_MUTED),
                                    );
                                });
                            },
                        );
                    });
                });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let cal_btn = secondary_button(ui, "Calibrate Stick…");
                zone.register(cal_btn.id);
                if cal_btn.clicked() {
                    commands.push(CouchCommand::BeginStickCalibration);
                }
                let kb_btn = secondary_button(ui, "Use Keyboard");
                zone.register(kb_btn.id);
                if kb_btn.clicked() {
                    commands.push(CouchCommand::SelectControllerPreset(
                        ControllerPreset::Keyboard,
                    ));
                }
            });
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_step_3_card(
    ui: &mut Ui,
    width: f32,
    has_games: bool,
    games: &[CouchGame<'_>],
    auto_save_on_exit: bool,
    glyph_set: InputGlyphSet,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let inner_w = (width - 38.0).max(200.0);
    let first_playable = games.iter().find(|g| g.available);
    let (badge, badge_color) = if has_games {
        ("Ready", READY)
    } else {
        ("Add a ROM", BUILDING)
    };

    step_card_frame(has_games).show(ui, |ui| {
        ui.vertical(|ui| {
            ui.set_width(inner_w);
            ui.set_min_height(410.0);
            ui.spacing_mut().item_spacing.y = 10.0;

            step_header(ui, "03", "Jump In", badge, badge_color, has_games);
            ui.label(
                RichText::new(
                    "Launch straight into HD play, or paste a friend's invite link to join an online couch.",
                )
                .font(ui_regular(12.5))
                .color(TEXT_MUTED),
            );

            // Preview plate for first playable game (or calm placeholder).
            let plate_h = 148.0;
            let (plate_rect, _) =
                ui.allocate_exact_size(Vec2::new(inner_w, plate_h), Sense::hover());
            if let Some(game) = first_playable {
                let art_rect = Rect::from_min_max(
                    plate_rect.min,
                    Pos2::new(plate_rect.right(), plate_rect.bottom() - 42.0),
                );
                paint_cover(
                    ui.painter(),
                    art_rect,
                    cover_art(game.content_hash, game.title),
                    "",
                );
                let caption_rect = Rect::from_min_max(
                    Pos2::new(plate_rect.left(), art_rect.bottom()),
                    plate_rect.max,
                );
                ui.painter().rect_filled(
                    caption_rect,
                    CornerRadius {
                        nw: 0,
                        ne: 0,
                        sw: 10,
                        se: 10,
                    },
                    SURFACE_ELEVATED,
                );
                let mut cap_ui = child_at(ui, caption_rect.shrink2(Vec2::new(10.0, 5.0)));
                cap_ui.horizontal_centered(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new(game.title).font(ui_semibold(13.0)).color(TEXT),
                            )
                            .truncate(),
                        );
                        ui.label(
                            RichText::new(game.native.label().unwrap_or("Ready to launch"))
                                .font(ui_regular(11.0))
                                .color(TEXT_MUTED),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("60 Hz").font(mono_medium(11.0)).color(READY));
                    });
                });
            } else {
                ui.painter().rect(
                    plate_rect,
                    CornerRadius::same(10),
                    SURFACE_ELEVATED,
                    Stroke::new(1.0, HAIRLINE),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    plate_rect.center(),
                    Align2::CENTER_CENTER,
                    if has_games {
                        "Your library is ready to launch"
                    } else {
                        "Add a ROM in Step 01 to unlock Start Playing"
                    },
                    ui_regular(12.5),
                    TEXT_MUTED,
                );
            }

            // Auto-Save on Exit toggle (default ON per UX-SPEC §2.1).
            if let Some(next) = toggle_row(
                ui,
                "Auto-Save on Exit",
                Some("Resume right where you left off"),
                auto_save_on_exit,
                true,
            ) {
                commands.push(CouchCommand::SetAutoSaveEnabled(next));
            }
            zone.register(Id::new("ftue-autosave-toggle"));

            // Primary CTA: Start Playing (enabled once >= 1 ROM is indexed).
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let start_resp = ui
                    .add_enabled_ui(has_games, |ui| primary_button(ui, "Start Playing"))
                    .inner;
                zone.register_enabled(start_resp.id, has_games);
                if start_resp.clicked() && has_games {
                    commands.push(CouchCommand::CompleteFtue);
                    if let Some(game) = first_playable {
                        commands.push(CouchCommand::Play {
                            id: game.id.to_owned(),
                        });
                    }
                }
                if has_games {
                    paint_glyph_cap(ui, glyph_set, UiAction::Select);
                }
            });

            // Secondary CTA: Join a Friend's Room (always available!).
            let join_resp = secondary_button(ui, "Join a Friend's Room");
            zone.register(join_resp.id);
            if join_resp.clicked() {
                commands.push(CouchCommand::OpenJoinModal);
            }
        });
    });
}

fn paint_octagon_stick(painter: &egui::Painter, rect: Rect, pad: &LivePadPreview<'_>) {
    let center = rect.center();
    let radius = (rect.width().min(rect.height()) * 0.44).max(16.0);

    // Subtle outer raw circle.
    painter.circle_stroke(
        center,
        radius,
        Stroke::new(1.0, HAIRLINE),
    );

    // 8-vertex N64 octagonal gate (`±80` cardinals, `±68` diagonals = 0.85 ratio).
    let mut oct = Vec::with_capacity(8);
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let r = if i % 2 == 0 {
            radius
        } else {
            radius * N64_OCTAGON_DIAGONAL_RATIO * std::f32::consts::SQRT_2 * 0.707_106_77
        };
        oct.push(Pos2::new(center.x + r * angle.cos(), center.y - r * angle.sin()));
    }
    painter.add(Shape::convex_polygon(
        oct.clone(),
        Color32::from_rgba_unmultiplied(20, 23, 32, 220),
        Stroke::new(1.2, HAIRLINE_STRONG),
    ));

    // Cardinal crosshair hairlines.
    painter.line_segment(
        [Pos2::new(center.x - radius, center.y), Pos2::new(center.x + radius, center.y)],
        Stroke::new(0.8, HAIRLINE),
    );
    painter.line_segment(
        [Pos2::new(center.x, center.y - radius), Pos2::new(center.x, center.y + radius)],
        Stroke::new(0.8, HAIRLINE),
    );

    // Live deflection vector (prefers calibrated N64 output, falls back to raw).
    let (nx, ny) = if pad.n64_stick_x != 0 || pad.n64_stick_y != 0 {
        (
            (pad.n64_stick_x as f32 / N64_STICK_MAX).clamp(-1.0, 1.0),
            (pad.n64_stick_y as f32 / N64_STICK_MAX).clamp(-1.0, 1.0),
        )
    } else {
        (
            pad.raw_stick_x.clamp(-1.0, 1.0),
            pad.raw_stick_y.clamp(-1.0, 1.0),
        )
    };
    let tip = Pos2::new(center.x + nx * radius, center.y - ny * radius);
    painter.line_segment([center, tip], Stroke::new(1.8, BUILDING));
    painter.circle_filled(tip, 4.5, FOCUS_RING);
    painter.circle_stroke(tip, 4.5, Stroke::new(1.2, BUILDING));
}

fn draw_footer_bar(ui: &mut Ui, pad: Option<LivePadPreview<'_>>, glyph_set: InputGlyphSet) {
    ui.horizontal_centered(|ui| {
        let (device_label, dot_color) = pad_header_label(pad);
        status_dot(ui, dot_color);
        ui.label(
            RichText::new(device_label)
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            draw_footer_hint_bar(ui, glyph_set, &FTUE_FOOTER_HINTS);
        });
    });
}

fn pad_header_label(pad: Option<LivePadPreview<'_>>) -> (String, Color32) {
    match pad {
        Some(p) if p.connected => {
            let name = if p.device_name.trim().is_empty() {
                p.family.label()
            } else {
                p.device_name
            };
            (format!("{name} · Port 1"), READY)
        }
        _ => ("Keyboard & Mouse · Port 1".to_owned(), READY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::model::{ControllerFamily, LaunchRoute, NativeStatus};
    use crate::couch::theme::apply_couch_theme;

    fn run_ftue(
        ctx: &egui::Context,
        state: &FtueState<'_>,
        games: &[CouchGame<'_>],
        view: &mut FtueViewState,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<CouchCommand>, bool) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
            events,
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(1.0);
        let mut commands = Vec::new();
        let mut painted = false;
        let mut out = ctx.run_ui(raw, |ui| {
            painted = draw_with_games(ui, state, games, false, view, &mut commands);
        });
        out.textures_delta.clear();
        (out, commands, painted)
    }

    fn find_label(out: &egui::FullOutput, text: &str) -> Option<Pos2> {
        out.shapes.iter().find_map(|clipped| match &clipped.shape {
            Shape::Text(shape) if shape.galley.text() == text => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        })
    }

    fn click_events(pos: Pos2) -> Vec<egui::Event> {
        vec![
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
    fn setup_footer_has_one_distinct_binding_for_each_real_action() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        for set in [
            InputGlyphSet::KeyboardMouse,
            InputGlyphSet::StandardAbxy,
            InputGlyphSet::ShapeButtons,
            InputGlyphSet::ClassicSixButton,
        ] {
            let mut out = ctx.run_ui(Default::default(), |ui| draw_footer_bar(ui, None, set));
            out.textures_delta.clear();
            let mut caps = std::collections::HashSet::new();
            for hint in FTUE_FOOTER_HINTS {
                assert!(caps.insert(set.cap_label(hint.action)));
                let count = out
                    .shapes
                    .iter()
                    .filter(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text() == hint.label))
                    .count();
                assert_eq!(count, 1, "{set:?} {}", hint.label);
            }
            for stale in ["Back", "Skip Setup", "Quick Menu"] {
                assert!(find_label(&out, stale).is_none());
            }
        }
    }

    #[test]
    fn ftue_hidden_returns_false_without_painting() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut view = FtueViewState::default();
        let state = FtueState {
            visible: false,
            ..FtueState::default()
        };
        let (_, cmds, painted) = run_ftue(&ctx, &state, &[], &mut view, Vec::new());
        assert!(!painted);
        assert!(cmds.is_empty());
    }

    #[test]
    fn ftue_renders_all_three_steps_registers_focus_zones_and_handles_skip_and_join() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut view = FtueViewState::default();
        let state = FtueState {
            visible: true,
            completed: false,
            indexed_game_count: 0,
            pad_preview: Some(LivePadPreview {
                device_name: "USB Gamepad",
                family: ControllerFamily::Generic,
                connected: true,
                preset: ControllerPreset::ModernDualStick,
                raw_stick_x: 0.5,
                raw_stick_y: 0.4,
                n64_stick_x: 40,
                n64_stick_y: 34,
                buttons_mask: 0x8000,
            }),
            auto_save_on_exit: true,
            glyph_set: ControllerFamily::Generic.glyph_set(),
        };
        // Two frames for layout settlement.
        let _ = run_ftue(&ctx, &state, &[], &mut view, Vec::new());
        let (out, _, painted) = run_ftue(&ctx, &state, &[], &mut view, Vec::new());
        assert!(painted);
        for expected in [
            "Welcome to fn64.",
            "Add Your Games",
            "Controller Check",
            "Jump In",
            "USB Gamepad",
            "X:+040 Y:+034",
            "Skip to Library",
            "Join a Friend's Room",
            "Start Playing",
        ] {
            assert!(find_label(&out, expected).is_some(), "missing {expected:?}");
        }

        // All 3 step focus zones registered with enabled controls.
        let zones: Vec<FocusZoneId> = view.focus_graph().zones().iter().map(|z| z.id()).collect();
        assert!(zones.contains(&FocusZoneId::FTUE_STEP_1));
        assert!(zones.contains(&FocusZoneId::FTUE_STEP_2));
        assert!(zones.contains(&FocusZoneId::FTUE_STEP_3));

        // Start Playing is disabled when 0 ROMs are indexed.
        let start_pos = find_label(&out, "Start Playing").unwrap();
        let (_, cmds, _) = run_ftue(&ctx, &state, &[], &mut view, click_events(start_pos));
        assert!(cmds.is_empty(), "Start Playing must stay disabled with 0 ROMs");

        // Skip to Library emits SkipFtue.
        let skip_pos = find_label(&out, "Skip to Library").unwrap();
        let (_, cmds, _) = run_ftue(&ctx, &state, &[], &mut view, click_events(skip_pos));
        assert_eq!(cmds, [CouchCommand::SkipFtue]);

        // Join a Friend's Room emits OpenJoinModal.
        let join_pos = find_label(&out, "Join a Friend's Room").unwrap();
        let (_, cmds, _) = run_ftue(&ctx, &state, &[], &mut view, click_events(join_pos));
        assert_eq!(cmds, [CouchCommand::OpenJoinModal]);
    }

    #[test]
    fn ftue_step_progression_enables_start_playing_once_games_are_indexed() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut view = FtueViewState::default();
        let games = [CouchGame {
            id: "alpenglow",
            title: "Alpenglow GP",
            detail: Some("USA · Cached Native"),
            disambiguator: None,
            content_hash: "aa",
            native: NativeStatus::Ready,
            recent: false,
            available: true,
            launch_route: LaunchRoute::CachedNative,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        }];
        let state = FtueState {
            visible: true,
            completed: false,
            indexed_game_count: 1,
            pad_preview: None,
            auto_save_on_exit: true,
            glyph_set: InputGlyphSet::KeyboardMouse,
        };
        let _ = run_ftue(&ctx, &state, &games, &mut view, Vec::new());
        let (out, _, _) = run_ftue(&ctx, &state, &games, &mut view, Vec::new());
        assert!(find_label(&out, "1 ready").is_some());
        assert!(find_label(&out, "Alpenglow GP").is_some());
        assert_eq!(view.active_step, 2);

        let start_pos = find_label(&out, "Start Playing").unwrap();
        let (_, cmds, _) = run_ftue(&ctx, &state, &games, &mut view, click_events(start_pos));
        assert_eq!(
            cmds,
            [
                CouchCommand::CompleteFtue,
                CouchCommand::Play {
                    id: "alpenglow".into(),
                },
            ]
        );
    }
}
