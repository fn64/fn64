//! The in-game drawers:
//! - Docked Couch Drawer (`Tab`, ideal for side-by-side online room chat)
//! - Floating `F1` Quick Drawer (`rgba(10, 11, 15, 0.92)`,
//!   unobstructed live game on the left, coexisting cleanly with `Tab` chat).

use std::time::Instant;

use egui::{
    Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::glyphs::{
    draw_footer_hint_bar, paint_glyph_cap, UiAction, QUICK_DRAWER_FOOTER_HINTS,
    QUICK_SUBVIEW_FOOTER_HINTS,
};
use super::icons::{paint_icon, Icon};
use super::model::{
    save_label, AccessoriesState, ControlsState, CouchCommand, DrawerTab, EngineMode,
    EnginePillTone, EngineStatusPill, ExportStatus, FastForwardHotkey, GameAspect, GameAudio,
    GameAudioChange, GameSnapshot, InputGlyphSet, InternalResolution, LatencyPresetChoice,
    LiveStats, MouseRouteMode, OfflineCheatsState, P1AccessoryChoice, PortOccupant,
    PresentModeOption, RoomPhase, TextureAction, TextureImportAction, ViewFilter, VisualPreset,
};
use super::room::{
    chat_composer, chat_lines, link_indicator, member_controls, notice_card, voice_controls,
};
use super::save_cards::{
    draw_active_save_summary, draw_quick_save_strip, draw_saves_manager_from_snapshot,
    draw_saves_tab, SaveCardsState,
};
use super::theme::{
    display_font, mono_medium, ui_medium, ui_regular, ui_semibold, ALERT, AMBER, BUILDING, CANVAS,
    FOCUS_RING, GLASS, HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT,
    TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{
    automatic_native_switch, card_frame, child_at, compact_action_button, engine_status_pill,
    hline, native_status, paint_focus_ring, port_badge, port_status, primary_button,
    secondary_button, segmented, tab, BUILD_NATIVE, COMPILE_NATIVE, RESTART_IN_NATIVE,
};

const CHAT_MIN_HEIGHT: f32 = 96.0;
/// Fixed height reserved at the bottom of the side panel for the live stats
/// card so fallback reasons never cause vertical layout jumps.
const LIVE_STATS_BASE_HEIGHT: f32 = 112.0;
const LIVE_STATS_EXTENDED_HEIGHT: f32 = 148.0;
const QUICK_SLIDE_SECS: f32 = 0.18;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum QuickSubview {
    #[default]
    Root,
    SaveManager,
    Display,
    ControllersAndPaks,
    ModsAndTextures,
    OnlineRoom,
    ExportAndEngine,
}

#[derive(Debug, Default)]
pub(super) struct DrawerState {
    pub tab: DrawerTab,
    pub quick_subview: QuickSubview,
    pub quick_opened_at: Option<Instant>,
    pub focus_resume_next_frame: bool,
    pub confirm_leave_match: bool,
    pub chat_input: String,
    pub cheat_input: String,
    pub save_cards: SaveCardsState,
    pub volume_slider: Option<egui::Id>,
}

impl DrawerState {
    pub(super) fn on_quick_opened(&mut self) {
        self.quick_subview = QuickSubview::Root;
        self.quick_opened_at = Some(Instant::now());
        self.focus_resume_next_frame = true;
        self.confirm_leave_match = false;
    }

    pub(super) fn return_to_quick_root(&mut self) {
        self.quick_subview = QuickSubview::Root;
        self.focus_resume_next_frame = true;
        self.confirm_leave_match = false;
    }

    pub(super) fn quick_wants_textures(&self) -> bool {
        self.quick_subview == QuickSubview::ModsAndTextures
    }

    pub(super) fn quick_wants_live_preview(&self) -> bool {
        self.quick_subview == QuickSubview::SaveManager
    }
}

/// Output flags from one Floating `F1` Quick Drawer paint.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct QuickDrawerOutcome {
    pub close_quick: bool,
    pub toggle_docked: bool,
    pub ptt_held: bool,
}

/// Draw the Floating `F1` Quick Drawer (`rgba(10, 11, 15, 0.92)`
/// honest no-blur baseline, 1 px hairline border, unobstructed live game on the left).
pub(super) fn draw_quick_drawer(
    ui: &mut Ui,
    target_rect: Rect,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    docked_open: bool,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) -> QuickDrawerOutcome {
    let mut outcome = QuickDrawerOutcome::default();
    if !target_rect.is_positive() {
        return outcome;
    }

    state.volume_slider = None;
    let glyph_set = snapshot.glyph_set;

    // 180 ms slide-in (Δx 24px -> 0, α 0 -> 0.92) when opened.
    let progress = match state.quick_opened_at {
        Some(started) => {
            let raw = (started.elapsed().as_secs_f32() / QUICK_SLIDE_SECS).clamp(0.0, 1.0);
            if raw < 1.0 {
                ui.ctx().request_repaint();
            } else {
                state.quick_opened_at = None;
            }
            1.0 - (1.0 - raw).powi(3)
        }
        None => 1.0,
    };
    let dx = (1.0 - progress) * 24.0;
    let rect = target_rect.translate(Vec2::new(dx, 0.0));
    let alpha = (GLASS.a() as f32 * progress).round() as u8;
    let fill = Color32::from_rgba_unmultiplied(10, 11, 15, alpha);
    let border_alpha = (HAIRLINE_STRONG.a() as f32 * progress).round() as u8;
    let border = Color32::from_rgba_unmultiplied(255, 255, 255, border_alpha);

    ui.painter().rect(
        rect,
        CornerRadius::same(14),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );

    let inner = rect.shrink2(Vec2::new(16.0, 14.0));
    let mut drawer = child_at(ui, inner);
    let ui = &mut drawer;
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

    if state.quick_subview != QuickSubview::Root {
        draw_quick_subview_header(ui, state, glyph_set);
        ui.add_space(6.0);
        hline(ui, inner, ui.cursor().top());
        ui.add_space(8.0);
        let available = ui.available_rect_before_wrap();
        let footer_height = match state.quick_subview {
            QuickSubview::Root | QuickSubview::SaveManager => 0.0,
            _ => 28.0,
        };
        let (body, footer) = available.split_top_bottom_at_y(
            (available.bottom() - footer_height).max(available.top()),
        );
        let mut body = child_at(ui, body);
        scroll(&mut body, "fn64-quick-subview", |ui| match state.quick_subview {
            QuickSubview::Root => {}
            QuickSubview::SaveManager => {
                let mut zone = FocusZone::new(FocusZoneId::SAVES);
                draw_saves_manager_from_snapshot(
                    ui,
                    snapshot,
                    &mut state.save_cards,
                    &mut zone,
                    commands,
                );
                focus.register_zone(zone);
            }
            QuickSubview::Display => {
                let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
                let enabled = snapshot.enhancements.is_none_or(|state| state.solo_screen_crop_availability.is_available());
                ui.add_enabled_ui(enabled, |ui| draw_solo_screen(ui, snapshot, &mut zone, commands));
                super::enhancements_panel::draw_with_focus(ui, snapshot, &mut zone, commands);
                focus.register_zone(zone);
            }
            QuickSubview::ControllersAndPaks => {
                super::controller_panel::draw_with_focus(ui, snapshot, commands, focus);
            }
            QuickSubview::ModsAndTextures => {
                draw_textures_section(ui, snapshot, commands);
                if !snapshot.in_match && snapshot.room.is_none() {
                    if let Some(cheats) = snapshot.offline_cheats {
                        ui.add_space(10.0);
                        draw_offline_cheats_section(
                            ui,
                            None,
                            cheats,
                            &mut state.cheat_input,
                            true,
                            commands,
                        );
                    }
                }
            }
            QuickSubview::OnlineRoom => {
                outcome.ptt_held = draw_quick_online_room(
                    ui,
                    snapshot,
                    state,
                    docked_open,
                    &mut outcome.toggle_docked,
                    commands,
                );
            }
            QuickSubview::ExportAndEngine => {
                draw_export_tab(ui, snapshot, commands);
            }
        });
        if footer.is_positive() {
            let mut footer = child_at(ui, footer);
            if state.quick_subview == QuickSubview::ControllersAndPaks {
                super::controller_panel::draw_footer(&mut footer, snapshot);
            } else {
                draw_footer_hint_bar(&mut footer, glyph_set, &QUICK_SUBVIEW_FOOTER_HINTS);
            }
        }
        return outcome;
    }

    // Reserve compact footer for bottom buttons + gamepad hints.
    let footer_h = 74.0;
    let available = ui.available_rect_before_wrap();
    let split = (available.bottom() - footer_h).max(available.top());
    let body_rect = Rect::from_min_max(available.min, Pos2::new(available.right(), split));
    let footer_rect = Rect::from_min_max(Pos2::new(available.left(), split), available.max);

    let mut body = child_at(ui, body_rect);
    scroll(&mut body, "fn64-quick-root", |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(snapshot.game_title.unwrap_or("fn64"))
                    .font(display_font(23.0))
                    .color(TEXT),
            )
            .truncate(),
        );
        ui.add_space(6.0);
        draw_quick_engine_strip(ui, snapshot, commands);
        if let Some(room) = &snapshot.room {
            super::room::draw_cheats(ui, room);
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let focus_resume = std::mem::take(&mut state.focus_resume_next_frame);
            if draw_resume_button(ui, focus_resume, glyph_set) {
                outcome.close_quick = true;
            }
            super::save_cards::quick_save_button(ui, snapshot.save_states.as_ref(), commands);
            if secondary_button(ui, "Quit")
                .on_hover_text("Return to Library")
                .clicked()
            {
                if snapshot.in_match {
                    state.confirm_leave_match = true;
                } else {
                    commands.push(CouchCommand::ReturnToLibrary);
                }
            }
        });
        if !snapshot.in_match {
            state.confirm_leave_match = false;
        }
        if state.confirm_leave_match && snapshot.in_match {
            ui.add_space(8.0);
            card_frame()
                .stroke(Stroke::new(1.2, ALERT))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Leave this online match and return to Library?")
                            .font(ui_medium(12.5))
                            .color(TEXT),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if primary_button(ui, "Leave Match").clicked() {
                            state.confirm_leave_match = false;
                            commands.push(CouchCommand::ReturnToLibrary);
                        }
                        if secondary_button(ui, "Stay").clicked() {
                            state.confirm_leave_match = false;
                        }
                    });
                });
        }
        ui.add_space(14.0);

        if snapshot.visuals.instant_replay {
            let clip = secondary_button(ui, super::enhancements_panel::SAVE_CLIP);
            if clip.clicked() {
                commands.push(CouchCommand::SaveInstantReplay);
            }
            ui.add_space(8.0);
        }

        if crate::overlay::diagnostic_action(ui, snapshot.diagnostics) {
            commands.push(CouchCommand::ExportDiagnosticZip);
        }

        if draw_quick_save_strip(
            ui,
            snapshot.save_states.as_ref(),
            &mut state.save_cards,
            commands,
        ) {
            state.quick_subview = QuickSubview::SaveManager;
        }

        ui.add_space(12.0);
        hline(ui, inner, ui.cursor().top());
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Look & Feel")
                    .font(ui_semibold(14.0))
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let display = ui.add(
                    egui::Button::new(
                        RichText::new("Display & Latency ›")
                            .font(ui_medium(12.0))
                            .color(TEXT_SECONDARY),
                    )
                    .frame(false),
                );
                paint_focus_ring(ui, &display);
                if display.clicked() {
                    state.quick_subview = QuickSubview::Display;
                }
            });
        });
        ui.add_space(6.0);
        let enh = super::enhancements_panel::effective_enhancements(snapshot);
        let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOT);
        super::enhancements_panel::draw_look_presets(ui, snapshot, &enh, &mut zone, commands);
        focus.register_zone(zone);
        ui.add_space(8.0);
        if let Some(wide) = super::widgets::toggle_row(
            ui,
            "Widescreen",
            enh.widescreen.reason(),
            matches!(
                snapshot.visuals.aspect,
                GameAspect::Wide16x9 | GameAspect::Ultra21x9
            ),
            enh.widescreen.is_available(),
        ) {
            commands.push(CouchCommand::SetAspect(if wide {
                GameAspect::Wide16x9
            } else {
                GameAspect::FourThree
            }));
        }
        ui.add_space(8.0);
        if let Some(audio) = snapshot.game_audio {
            state.volume_slider = Some(draw_game_audio(ui, audio, commands));
        } else {
            ui.label(RichText::new("Game audio unavailable").color(TEXT_MUTED));
        }
        ui.add_space(12.0);
        hline(ui, inner, ui.cursor().top());
        ui.add_space(10.0);

        // 5. Drill-down navigation cards (Controllers & Paks, Mods & Textures, Online Room).
        let ctrl_summary = match (&snapshot.accessories, snapshot.controls) {
            (Some(acc), Some(ctrl)) => format!(
                "P1 {} / {}",
                acc.active_p1.label(),
                if ctrl.per_game_profile {
                    "Per-Game"
                } else {
                    "Global"
                }
            ),
            (Some(acc), None) => format!("P1 {}", acc.active_p1.label()),
            (None, Some(ctrl)) => {
                if ctrl.per_game_profile {
                    "Per-Game input profile".to_owned()
                } else {
                    "Global input profile".to_owned()
                }
            }
            (None, None) => "Ports & Rumble Pak".to_owned(),
        };
        if draw_quick_nav_row(ui, Icon::Gamepad, "Controllers & Paks", &ctrl_summary, None) {
            state.quick_subview = QuickSubview::ControllersAndPaks;
        }
        ui.add_space(6.0);

        let tex_summary = match snapshot.textures {
            Some(pack) if pack.overrides_enabled => "Texture packs on",
            _ => "Texture packs",
        };
        if draw_quick_nav_row(ui, Icon::Layers, "Mods & Textures", tex_summary, None) {
            state.quick_subview = QuickSubview::ModsAndTextures;
        }
        ui.add_space(6.0);

        let (room_summary, room_dot) = match &snapshot.room {
            Some(room) => {
                let seated = room.members.iter().filter(|m| m.seat.is_some()).count();
                let ping = room
                    .link
                    .map(|l| format!(" / {} ms", l.ping_ms))
                    .unwrap_or_default();
                (
                    format!("Room {} / {seated}/4 seated{ping}", room.code),
                    Some(READY),
                )
            }
            None => ("Offline / Join from Library".to_owned(), None),
        };
        if draw_quick_nav_row(ui, Icon::Users, "Online Room", &room_summary, room_dot) {
            state.quick_subview = QuickSubview::OnlineRoom;
        }
    });

    // Keep navigation hints reachable above the bottom edge.
    let mut footer = child_at(ui, footer_rect);
    footer.add_space(4.0);
    hline(&footer, inner, footer.cursor().top());
    footer.add_space(8.0);
    footer.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let btn_w = ((ui.available_width() - 6.0) / 2.0).max(70.0);
        let mut action = |label: &str| {
            let response = ui.add_sized(
                Vec2::new(btn_w, 30.0),
                egui::Button::new(
                    RichText::new(label)
                        .font(ui_medium(12.0))
                        .color(TEXT_SECONDARY),
                )
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(8)),
            );
            paint_focus_ring(ui, &response);
            response
        };
        if action("Export App").clicked() {
            state.quick_subview = QuickSubview::ExportAndEngine;
        }
        if action("Settings")
            .on_hover_text("Open full settings overlay (keybinds, camera, audio, debug)")
            .clicked()
        {
            outcome.close_quick = true;
            commands.push(CouchCommand::OpenAdvancedSettings);
        }
    });
    footer.add_space(6.0);
    draw_footer_hint_bar(&mut footer, glyph_set, &QUICK_DRAWER_FOOTER_HINTS);

    outcome
}

fn draw_quick_engine_strip(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let pill = EngineStatusPill::for_game(
        snapshot.engine,
        snapshot.native,
        snapshot.native_elapsed,
        snapshot.native_unavailable_note,
    );
    if snapshot.engine == EngineMode::InstantPlay && snapshot.native.in_progress() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.spacing_mut().item_spacing.y = 4.0;
        engine_status_pill(ui, &pill, true);
        if snapshot.engine == EngineMode::InstantPlay {
            if snapshot.native.is_ready() && !snapshot.in_match {
                if compact_action_button(ui, RESTART_IN_NATIVE).clicked() {
                    commands.push(CouchCommand::SetEngineMode(EngineMode::LocalNativeAot));
                }
            } else if snapshot.native.can_compile()
                && compact_action_button(ui, BUILD_NATIVE).clicked()
            {
                commands.push(CouchCommand::SetEngineMode(EngineMode::LocalNativeAot));
            }
        }
    });
    if snapshot.engine == EngineMode::InstantPlay
        && snapshot.native.is_ready()
        && snapshot.in_match
    {
        ui.label(
            RichText::new("Leave the match to restart in native.")
                .font(ui_regular(11.5))
                .color(TEXT_MUTED),
        );
    } else if let Some(note) = pill.detail.as_deref() {
        let color = if pill.tone == EnginePillTone::Failed {
            ALERT
        } else {
            TEXT_MUTED
        };
        ui.label(RichText::new(note).font(ui_regular(11.5)).color(color));
    }
}

fn draw_quick_subview_header(ui: &mut Ui, state: &mut DrawerState, glyph_set: InputGlyphSet) {
    let title = match state.quick_subview {
        QuickSubview::Root => "",
        QuickSubview::SaveManager => "Save States",
        QuickSubview::Display => "Display & Latency",
        QuickSubview::ControllersAndPaks => "Controllers & Paks",
        QuickSubview::ModsAndTextures => "Mods & Textures",
        QuickSubview::OnlineRoom => "Online Room",
        QuickSubview::ExportAndEngine => "Engine & Export",
    };
    ui.horizontal(|ui| {
        if secondary_button(ui, "← Back").clicked() {
            state.return_to_quick_root();
        }
        ui.add_space(6.0);
        ui.label(RichText::new(title).font(display_font(17.0)).color(TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            paint_glyph_cap(ui, glyph_set, UiAction::Back);
        });
    });
}

fn activated_by_click_or_gamepad(ui: &Ui, response: &egui::Response) -> bool {
    response.clicked()
        || (response.has_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)))
}

fn draw_resume_button(ui: &mut Ui, request_focus: bool, glyph_set: InputGlyphSet) -> bool {
    let size = Vec2::new((ui.available_width() - 155.0).clamp(144.0, 230.0), 38.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::CLICK | Sense::FOCUSABLE);
    if request_focus {
        response.request_focus();
    }
    let fill = if response.hovered() || response.has_focus() {
        Color32::WHITE
    } else {
        FOCUS_RING
    };
    ui.painter().rect_filled(rect, CornerRadius::same(19), fill);
    paint_focus_ring(ui, &response);
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 20.0, rect.center().y),
        Vec2::splat(13.0),
    );
    paint_icon(ui.painter(), icon_rect, Icon::Play, CANVAS);
    ui.painter().text(
        Pos2::new(rect.left() + 34.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Resume",
        ui_semibold(14.5),
        CANVAS,
    );
    // Single-device-pure Select cap on right edge.
    let select_label = glyph_set.cap_label(UiAction::Select);
    let badge_w = (select_label.len() as f32 * 7.0 + 12.0).max(22.0);
    let badge = Rect::from_center_size(
        Pos2::new(rect.right() - 10.0 - badge_w * 0.5, rect.center().y),
        Vec2::new(badge_w, 20.0),
    );
    let badge_radius = if glyph_set.is_gamepad() { 10 } else { 5 };
    ui.painter().rect_filled(
        badge,
        CornerRadius::same(badge_radius),
        Color32::from_rgba_unmultiplied(6, 7, 10, 26),
    );
    ui.painter().text(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        select_label,
        mono_medium(11.0),
        CANVAS,
    );
    activated_by_click_or_gamepad(ui, &response)
}

fn draw_game_audio(ui: &mut Ui, audio: GameAudio, commands: &mut Vec<CouchCommand>) -> egui::Id {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let label = ui.label(
            RichText::new("Game Volume")
                .font(ui_medium(13.0))
                .color(TEXT),
        );
        ui.spacing_mut().slider_width = (ui.available_width() - 120.0).max(72.0);
        let mut percent = audio.volume_percent;
        let slider = ui
            .add(
                egui::Slider::new(&mut percent, 0..=100)
                    .step_by(1.0)
                    .show_value(false)
                    .trailing_fill(true),
            )
            .labelled_by(label.id);
        paint_focus_ring(ui, &slider);
        if slider.changed() || slider.drag_stopped() {
            commands.push(CouchCommand::GameAudio(GameAudioChange::Volume {
                percent,
                commit: !slider.dragged() || slider.drag_stopped(),
            }));
        }
        ui.add_sized(
            Vec2::new(38.0, 24.0),
            egui::Label::new(
                RichText::new(format!("{percent}%"))
                    .font(mono_medium(12.0))
                    .color(TEXT_SECONDARY),
            ),
        );
        let mute = ui.selectable_label(audio.muted, if audio.muted { "Unmute" } else { "Mute" });
        paint_focus_ring(ui, &mute);
        if mute.clicked() {
            commands.push(CouchCommand::GameAudio(GameAudioChange::Mute(!audio.muted)));
        }
        slider.id
    })
    .inner
}

fn draw_quick_nav_row(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: &str,
    dot: Option<Color32>,
) -> bool {
    let size = Vec2::new(ui.available_width(), 52.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::CLICK | Sense::FOCUSABLE);
    let fill = if response.hovered() || response.has_focus() {
        RAISED
    } else {
        SURFACE_ELEVATED
    };
    let stroke = if response.has_focus() {
        Stroke::new(1.5, FOCUS_RING)
    } else if response.hovered() {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(10),
        fill,
        stroke,
        StrokeKind::Inside,
    );

    let icon_box = Rect::from_center_size(
        Pos2::new(rect.left() + 24.0, rect.center().y),
        Vec2::splat(28.0),
    );
    ui.painter().rect_filled(
        icon_box,
        CornerRadius::same(7),
        Color32::from_rgba_unmultiplied(255, 255, 255, 10),
    );
    paint_icon(ui.painter(), icon_box.shrink(6.0), icon, TEXT_SECONDARY);

    let text_x = icon_box.right() + 10.0;
    ui.painter().text(
        Pos2::new(text_x, rect.center().y - 8.0),
        egui::Align2::LEFT_CENTER,
        title,
        ui_medium(13.5),
        TEXT,
    );
    let mut sub_x = text_x;
    if let Some(dot_color) = dot {
        ui.painter().circle_filled(
            Pos2::new(sub_x + 3.5, rect.center().y + 9.0),
            3.2,
            dot_color,
        );
        sub_x += 11.0;
    }
    ui.painter().text(
        Pos2::new(sub_x, rect.center().y + 9.0),
        egui::Align2::LEFT_CENTER,
        subtitle,
        ui_regular(11.5),
        TEXT_MUTED,
    );

    let chev = Rect::from_center_size(
        Pos2::new(rect.right() - 16.0, rect.center().y),
        Vec2::splat(14.0),
    );
    paint_icon(ui.painter(), chev, Icon::ChevronRight, TEXT_MUTED);
    activated_by_click_or_gamepad(ui, &response)
}

fn drawer_voice(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    if snapshot.room.is_some_and(|room| room.muted_by_host()) {
        ui.label(RichText::new("Chat and voice muted by host").color(ALERT));
    }
    ui.horizontal_wrapped(|ui| {
        voice_controls(
            ui,
            snapshot.room.as_ref(),
            snapshot.muted,
            snapshot.deafened,
            None,
            commands,
        )
    })
    .inner
}

fn draw_quick_online_room(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    docked_open: bool,
    toggle_docked: &mut bool,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut ptt_held = false;
    let dock_label = match (docked_open, snapshot.glyph_set.is_gamepad()) {
        (true, true) => "Hide Docked Room Chat",
        (false, true) => "Dock Room Chat Beside Game",
        (true, false) => "Hide Docked Room Chat (Tab)",
        (false, false) => "Dock Room Chat Beside Game (Tab)",
    };
    if secondary_button(ui, dock_label).clicked() {
        *toggle_docked = true;
    }
    ui.add_space(8.0);
    for (index, port) in snapshot.ports.iter().enumerate() {
        ui.horizontal(|ui| {
            port_badge(ui, index, port);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                if port.occupant == PortOccupant::Empty {
                    ui.label(RichText::new("Open slot").color(TEXT_MUTED));
                    if ui.small_button("Invite").clicked() {
                        commands.push(CouchCommand::InvitePort {
                            port: index as u8 + 1,
                        });
                    }
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new(port.name).font(ui_semibold(13.0)).color(TEXT),
                        )
                        .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(port_status(port))
                                .font(ui_regular(11.5))
                                .color(TEXT_MUTED),
                        )
                        .truncate(),
                    );
                }
            });
        });
    }
    if let Some(room) = &snapshot.room {
        super::room::draw_cheats(ui, room);
        if let Some(link) = room.link {
            ui.add_space(4.0);
            link_indicator(ui, link);
        }
        if let Some(notice) = room.notice {
            ui.add_space(4.0);
            notice_card(ui, notice);
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if secondary_button(ui, "Copy Room Link").clicked() {
                commands.push(CouchCommand::CopyRoomLink);
            }
            if room.phase == RoomPhase::Playing {
                let label = if room.is_host {
                    "End Match"
                } else {
                    "Leave Match"
                };
                if secondary_button(ui, label).clicked() {
                    commands.push(CouchCommand::EndMatch);
                }
            }
        });
        ui.add_space(4.0);
        ptt_held = drawer_voice(ui, snapshot, commands);
        if let Some(controls) = snapshot.controls {
            let key_lbl = if controls.ptt_key_label.is_empty() {
                "Off"
            } else {
                controls.ptt_key_label
            };
            let pad_lbl = if controls.ptt_gamepad_label.is_empty() {
                "Off"
            } else {
                controls.ptt_gamepad_label
            };
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Push-to-Talk: Key {key_lbl} / Pad {pad_lbl}"))
                        .font(mono_medium(11.0))
                        .color(TEXT_MUTED),
                );
                if controls.ptt_listening_keyboard {
                    ui.label(
                        RichText::new("Press a key...")
                            .font(mono_medium(11.0))
                            .color(BUILDING),
                    );
                    if ui.small_button("Cancel").clicked() {
                        commands.push(CouchCommand::CancelButtonRemap);
                    }
                } else if ui.small_button("Bind PTT Key").clicked() {
                    commands.push(CouchCommand::BeginPttRemap { gamepad: false });
                }
            });
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new("ROOM CHAT")
                .font(ui_semibold(11.5))
                .color(TEXT_MUTED),
        );
        if snapshot.chat.is_empty() {
            ui.label(RichText::new("No messages yet.").color(TEXT_MUTED));
        } else {
            chat_lines(ui, "fn64-quick-room-chat", snapshot.chat, 180.0);
        }
        ui.add_space(6.0);
        chat_composer(ui, !room.muted_by_host(), &mut state.chat_input, commands);
    } else {
        ui.add_space(8.0);
        ui.label(
            RichText::new("Join or host an online room from the Library Multiplayer tab.")
                .color(TEXT_MUTED),
        );
    }
    ptt_held
}

/// Draw the docked `Tab` Couch Drawer into `rect` and report whether the
/// push-to-talk button is held.
pub(super) fn draw_drawer(
    ui: &mut Ui,
    rect: Rect,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    ui.painter().rect_filled(rect, CornerRadius::ZERO, CANVAS);
    ui.painter().vline(
        rect.left() + 0.5,
        rect.y_range(),
        Stroke::new(1.0, HAIRLINE),
    );
    let inner = rect.shrink2(Vec2::new(12.0, 10.0));
    let mut drawer = child_at(ui, inner);
    let ui = &mut drawer;
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().button_padding.x = 4.0;
        ui.spacing_mut().item_spacing.x = 10.0;
        for (value, label) in [
            (DrawerTab::Couch, "Couch"),
            (DrawerTab::Saves, "Saves"),
            (DrawerTab::VisualsAndMods, "Visuals & Mods"),
            (DrawerTab::Export, "Export"),
        ] {
            if tab(ui, label, state.tab == value) {
                state.tab = value;
            }
        }
    });
    ui.add_space(4.0);
    hline(ui, rect, ui.cursor().top());
    ui.add_space(6.0);

    let mut available = ui.available_rect_before_wrap();
    if snapshot.glyph_set.is_gamepad() {
        let stacked = available.width() < 236.0;
        let height = if stacked { 54.0 } else { 28.0 };
        let top = (available.bottom() - height).max(available.top());
        let footer = Rect::from_min_max(Pos2::new(available.left(), top), available.max);
        available.max.y = top;
        draw_dock_hints(&mut child_at(ui, footer), snapshot.glyph_set, stacked);
    }
    let (body_rect, stats_rect) = if let Some(stats) = snapshot.live_stats {
        let extra_rows =
            usize::from(stats.predicted_raster.is_some() || stats.hd_coverage.is_some())
                + usize::from(
                    stats.negotiated_present_mode.is_some()
                        || stats.latency_preset_label.is_some()
                        || stats.audio_underrun_delta.is_some_and(|n| n > 0),
                );
        let panel_height = if extra_rows > 0 {
            LIVE_STATS_EXTENDED_HEIGHT
        } else {
            LIVE_STATS_BASE_HEIGHT
        };
        let split = (available.bottom() - panel_height).max(available.top());
        (
            Rect::from_min_max(available.min, egui::pos2(available.right(), split)),
            Some(Rect::from_min_max(
                egui::pos2(available.left(), split),
                available.max,
            )),
        )
    } else {
        (available, None)
    };

    let mut body_ui = child_at(ui, body_rect);
    let ptt_held = match state.tab {
        DrawerTab::Couch => draw_couch_tab(&mut body_ui, snapshot, state, commands),
        DrawerTab::Saves => {
            scroll(&mut body_ui, "fn64-drawer-saves", |ui| {
                draw_saves_tab(
                    ui,
                    snapshot.save_states.as_ref(),
                    snapshot.glyph_set,
                    &mut state.save_cards,
                    commands,
                );
            });
            false
        }
        DrawerTab::VisualsAndMods => {
            scroll(&mut body_ui, "fn64-drawer-visuals", |ui| {
                draw_visuals_tab(ui, snapshot, &mut state.cheat_input, commands);
            });
            false
        }
        DrawerTab::Export => {
            scroll(&mut body_ui, "fn64-drawer-export", |ui| {
                draw_export_tab(ui, snapshot, commands);
            });
            false
        }
    };

    if let (Some(stats_rect), Some(stats)) = (stats_rect, snapshot.live_stats) {
        draw_live_stats_panel(ui, rect, stats_rect, snapshot, stats);
    }

    ptt_held
}

fn draw_dock_hints(ui: &mut Ui, set: InputGlyphSet, stacked: bool) {
    let caption = |text| {
        RichText::new(text)
            .font(ui_medium(11.5))
            .color(TEXT_SECONDARY)
    };
    let tabs = |ui: &mut Ui| {
        paint_glyph_cap(ui, set, UiAction::PrevTab);
        paint_glyph_cap(ui, set, UiAction::NextTab);
        ui.label(caption("Tabs"));
    };
    ui.spacing_mut().item_spacing = Vec2::new(4.0, 3.0);
    ui.horizontal(|ui| {
        for (action, label) in [(UiAction::Select, "Select"), (UiAction::Back, "Close")] {
            paint_glyph_cap(ui, set, action);
            ui.label(caption(label));
            ui.add_space(4.0);
        }
        if !stacked {
            tabs(ui);
        }
    });
    if stacked {
        ui.horizontal(tabs);
    }
}

fn scroll(ui: &mut Ui, id: &str, add: impl FnOnce(&mut Ui)) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show(ui, add);
}

fn draw_couch_tab(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let footer_height = if snapshot.live_stats.is_some() {
        44.0
    } else {
        84.0
    };
    let available = ui.available_rect_before_wrap();
    let split = (available.bottom() - footer_height).max(available.top());
    let upper = Rect::from_min_max(available.min, egui::pos2(available.right(), split));
    let lower = Rect::from_min_max(egui::pos2(available.left(), split), available.max);

    let mut ptt_held = false;
    let mut open_saves = false;
    let mut upper_ui = child_at(ui, upper);
    egui::ScrollArea::vertical()
        .id_salt("fn64-drawer-couch")
        .auto_shrink([false, false])
        .show(&mut upper_ui, |ui| {
            for (index, port) in snapshot.ports.iter().enumerate() {
                ui.horizontal(|ui| {
                    port_badge(ui, index, port);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        if port.occupant == PortOccupant::Empty {
                            ui.label(RichText::new("Open slot").color(TEXT_MUTED));
                            if ui.small_button("Invite").clicked() {
                                commands.push(CouchCommand::InvitePort {
                                    port: index as u8 + 1,
                                });
                            }
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(port.name).font(ui_semibold(13.0)).color(TEXT),
                                )
                                .truncate(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(port_status(port))
                                        .font(ui_regular(11.5))
                                        .color(TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        }
                    });
                });
                if let Some(room) = &snapshot.room {
                    if let Some(member) = room
                        .members
                        .iter()
                        .find(|m| !m.me && m.seat == Some(index as u8 + 1))
                    {
                        member_controls(ui, room, member, None, commands);
                    }
                }
            }
            if let Some(room) = &snapshot.room {
                for member in room.members.iter().filter(|member| member.seat.is_none()) {
                    ui.label(
                        RichText::new(format!("Watching: {}", member.name))
                            .font(ui_regular(12.0))
                            .color(TEXT_MUTED),
                    );
                    if !member.me {
                        member_controls(ui, room, member, None, commands);
                    }
                }
                super::room::draw_cheats(ui, room);
                if let Some(link) = room.link {
                    link_indicator(ui, link);
                }
                if let Some(notice) = room.notice {
                    notice_card(ui, notice);
                }
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let in_room = snapshot.room.is_some();
                let link = ui.add_enabled(in_room, egui::Button::new("Copy Room Link"));
                if link.clicked() {
                    commands.push(CouchCommand::CopyRoomLink);
                }
                let playing = |room: &super::model::RoomInfo<'_>| room.phase == RoomPhase::Playing;
                if let Some(room) = snapshot.room.as_ref().filter(|room| playing(room)) {
                    let label = if room.is_host {
                        "End Match"
                    } else {
                        "Leave Match"
                    };
                    if ui.button(label).clicked() {
                        commands.push(CouchCommand::EndMatch);
                    }
                }
            });
            ptt_held = drawer_voice(ui, snapshot, commands);
            if let Some(status) = snapshot
                .room
                .and_then(|room| room.voice)
                .and_then(|voice| voice.status)
            {
                ui.label(RichText::new(status).small().color(AMBER));
            }
            if let Some(states) = snapshot.save_states.as_ref() {
                ui.add_space(6.0);
                if draw_active_save_summary(ui, states, &mut state.save_cards, commands) {
                    open_saves = true;
                }
            }
            if let Some(controls) = snapshot.controls {
                ui.add_space(6.0);
                draw_controls_section(ui, controls, snapshot.glyph_set, commands);
            }
            if let Some(accessories) = snapshot.accessories.as_ref() {
                ui.add_space(6.0);
                draw_accessories_section(ui, accessories, commands);
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("ROOM CHAT")
                    .font(ui_semibold(11.5))
                    .color(TEXT_MUTED),
            );
            if snapshot.chat.is_empty() {
                let text = if snapshot.room.is_some() {
                    "No messages yet."
                } else {
                    "Join or host a room to chat."
                };
                ui.label(RichText::new(text).color(TEXT_MUTED));
            }
            let height = ui.available_height().max(CHAT_MIN_HEIGHT);
            chat_lines(ui, "fn64-drawer-chat", snapshot.chat, height);
        });
    if open_saves {
        state.tab = DrawerTab::Saves;
    }

    let mut lower_ui = child_at(ui, lower);
    let ui = &mut lower_ui;
    ui.add_space(6.0);
    let can_chat = snapshot.room.is_some_and(|room| !room.muted_by_host());
    chat_composer(ui, can_chat, &mut state.chat_input, commands);
    if snapshot.live_stats.is_none() {
        telemetry_pill(ui, snapshot);
    }
    ptt_held
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScaleTone {
    Normal,
    Active,
    Fallback,
}

fn format_rate_line(stats: &LiveStats<'_>) -> String {
    let fps = stats
        .present_fps
        .filter(|v| v.is_finite())
        .map_or_else(|| "-- fps".to_owned(), |v| format!("{v:.0} fps"));
    let vi = stats
        .vi_fps
        .filter(|v| v.is_finite())
        .map_or_else(|| "-- Hz".to_owned(), |v| format!("{v:.1} Hz"));
    let ms = stats
        .frame_time_ms
        .filter(|v| v.is_finite())
        .map_or_else(|| "-- ms".to_owned(), |v| format!("{v:.1} ms"));
    format!("{fps} / {vi} / {ms}")
}

fn format_scale_line(stats: &LiveStats<'_>) -> (String, ScaleTone) {
    let req = stats.requested_scale.max(1);
    let act = stats.actual_scale.max(1);
    if req == 1 && act == 1 {
        ("1× (native)".to_owned(), ScaleTone::Normal)
    } else if act == req {
        (format!("{act}×"), ScaleTone::Active)
    } else if act > req {
        (format!("{req}× → {act}×"), ScaleTone::Active)
    } else if let Some(progress) = stats.recovery {
        let reason = progress.last_blocker.unwrap_or("warming up");
        (
            format!(
                "{req}× → {act}× / {}/{} / {reason}",
                progress.consecutive, progress.required
            ),
            ScaleTone::Fallback,
        )
    } else if let Some(reason) = stats.scale_fallback_reason {
        (
            format!("{req}× → {act}× (fallback: {reason})"),
            ScaleTone::Fallback,
        )
    } else {
        (format!("{req}× → {act}× (fallback)"), ScaleTone::Fallback)
    }
}

fn format_hd_line(stats: &LiveStats<'_>) -> Option<(&'static str, String)> {
    let raster = stats
        .predicted_raster
        .map(|(w, h)| match (stats.auto_scale, stats.raster_budget_capped) {
            (true, true) => format!("{w}×{h} (Auto, cap)"),
            (true, false) => format!("{w}×{h} (Auto)"),
            (false, _) => format!("{w}×{h}"),
        });
    let coverage = stats.hd_coverage.and_then(|cov| {
        cov.hd_share_percent().map(|pct| {
            format!(
                "HD {pct}% ({}/{}/{})",
                cov.enhanced_fields, cov.refused_fields, cov.suppressed_fields
            )
        })
    });
    match (raster, coverage) {
        (Some(r), Some(c)) => Some(("HD", format!("{r} / {c}"))),
        (None, Some(c)) => Some(("HD", c)),
        (Some(r), None) => Some(("Raster", r)),
        (None, None) => None,
    }
}

fn format_latency_line(stats: &LiveStats<'_>) -> Option<(String, bool)> {
    let mut parts = Vec::new();
    if let Some(mode) = stats.negotiated_present_mode {
        parts.push(PresentModeOption::negotiated_label(mode).to_owned());
    }
    if let Some(preset) = stats.latency_preset_label {
        parts.push(format!("{preset} preset"));
    }
    let underrun_warn = stats.audio_underrun_delta.is_some_and(|delta| delta > 0);
    if let Some(delta) = stats.audio_underrun_delta.filter(|&n| n > 0) {
        parts.push(format!("underruns +{delta}"));
    }
    (!parts.is_empty()).then(|| (parts.join(" / "), underrun_warn))
}

fn draw_live_stats_panel(
    ui: &mut Ui,
    drawer_rect: Rect,
    stats_rect: Rect,
    snapshot: &GameSnapshot<'_>,
    stats: LiveStats<'_>,
) {
    hline(ui, drawer_rect, stats_rect.top());
    let inner = Rect::from_min_max(
        egui::pos2(stats_rect.left(), stats_rect.top() + 6.0),
        stats_rect.max,
    );
    let mut panel = child_at(ui, inner);
    draw_live_stats_card(&mut panel, snapshot, stats);
}

fn draw_live_stats_card(ui: &mut Ui, snapshot: &GameSnapshot<'_>, stats: LiveStats<'_>) {
    let header = match snapshot.save_chip {
        Some(chip) if !chip.is_empty() => format!("LIVE STATS / {}", save_label(chip)),
        _ => "LIVE STATS".to_owned(),
    };
    let rate_text = format_rate_line(&stats);
    let rate_measured = stats.present_fps.is_some()
        || stats.vi_fps.is_some()
        || stats.frame_time_ms.is_some();
    let (scale_text, scale_tone) = format_scale_line(&stats);
    let scale_color = match scale_tone {
        ScaleTone::Normal => TEXT,
        ScaleTone::Active => READY,
        ScaleTone::Fallback => BUILDING,
    };
    let hd_line = format_hd_line(&stats);
    let latency_line = format_latency_line(&stats);

    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.label(
                RichText::new(header)
                    .font(ui_semibold(11.0))
                    .color(TEXT_MUTED),
            );
            ui.label(
                RichText::new(rate_text)
                    .font(mono_medium(11.5))
                    .color(if rate_measured { TEXT } else { TEXT_MUTED }),
            );
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new("Engine")
                        .font(ui_regular(11.5))
                        .color(TEXT_MUTED),
                );
                ui.label(
                    RichText::new(snapshot.engine.stats_label())
                        .font(mono_medium(11.5))
                        .color(TEXT),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new("Scale")
                        .font(ui_regular(11.5))
                        .color(TEXT_MUTED),
                );
                ui.label(
                    RichText::new(scale_text)
                        .font(mono_medium(11.5))
                        .color(scale_color),
                );
            });
            if let Some((prefix, text)) = hd_line {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new(prefix)
                            .font(ui_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                    ui.label(RichText::new(text).font(mono_medium(11.5)).color(TEXT));
                });
            }
            if let Some((text, underrun_warn)) = latency_line {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new("Latency")
                            .font(ui_regular(11.5))
                            .color(TEXT_MUTED),
                    );
                    ui.label(
                        RichText::new(text)
                            .font(mono_medium(11.5))
                            .color(if underrun_warn { BUILDING } else { TEXT }),
                    );
                });
            }
        });
}

fn telemetry_pill(ui: &mut Ui, snapshot: &GameSnapshot<'_>) {
    let fps = snapshot
        .fps
        .map_or_else(|| "-- fps".to_owned(), |fps| format!("{fps:.0} fps"));
    let text = format!(
        "{} / {fps} / {}",
        snapshot.save_chip.map(save_label).unwrap_or("no save"),
        snapshot.engine.label()
    );
    egui::Frame::new()
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .font(mono_medium(11.5))
                    .color(TEXT_MUTED),
            );
        });
}

fn section(ui: &mut Ui, label: &str) {
    ui.add_space(8.0);
    ui.label(
        RichText::new(label)
            .font(ui_semibold(11.5))
            .color(TEXT_MUTED),
    );
}

fn draw_visuals_tab(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    cheat_input: &mut String,
    commands: &mut Vec<CouchCommand>,
) {
    draw_visuals_display_controls(ui, snapshot, commands);
    draw_textures_section(ui, snapshot, commands);
    if !snapshot.in_match && snapshot.room.is_none() {
        if let Some(cheats) = snapshot.offline_cheats {
            draw_offline_cheats_section(ui, None, cheats, cheat_input, true, commands);
        }
    }
}

fn draw_solo_screen(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    section(ui, "SOLO SCREEN");
    let crop = snapshot.visuals.solo_screen_crop;
    let mut enabled = crop != crate::settings::SoloScreenCrop::Off;
    let label = if snapshot.glyph_set.is_gamepad() {
        "Solo screen"
    } else {
        "Solo screen (F7)"
    };
    let toggle = ui.checkbox(&mut enabled, label);
    zone.register_enabled(toggle.id, toggle.enabled());
    if toggle.changed() {
        commands.push(CouchCommand::ToggleSoloScreenCrop);
    }
    let choice = egui::ComboBox::from_id_salt("solo-screen-crop")
        .selected_text(crop.label())
        .show_ui(ui, |ui| {
            for mode in crate::settings::SoloScreenCrop::ALL {
                if ui.selectable_label(mode == crop, mode.label()).clicked() {
                    commands.push(CouchCommand::SetSoloScreenCrop(mode));
                }
            }
        });
    zone.register_enabled(choice.response.id, choice.response.enabled());
}

pub(super) fn draw_visuals_display_controls(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let visuals = snapshot.visuals;
    section(ui, "VISUAL PRESETS");
    ui.horizontal_wrapped(|ui| {
        for (preset, name) in [
            (VisualPreset::Original, "Original"),
            (VisualPreset::CrispHd, "Crisp HD"),
            (VisualPreset::Remaster, "Remaster"),
            (VisualPreset::Crt, "CRT"),
        ] {
            if secondary_button(ui, name).clicked() {
                commands.push(CouchCommand::ApplyPreset(preset));
            }
        }
        if snapshot.can_restore && secondary_button(ui, "Restore").clicked() {
            commands.push(CouchCommand::RestorePreset);
        }
    });
    ui.small("Resolution is per game. Other preset settings are shared across games.");
    if let Some(message) = snapshot.preset_message {
        ui.label(message);
    }

    section(ui, "RESOLUTION");
    if let Some(value) = segmented(
        ui,
        visuals.resolution,
        &[
            (InternalResolution::Auto, "Auto"),
            (InternalResolution::Original, "1×"),
            (InternalResolution::Double, "2×"),
            (InternalResolution::Quadruple, "4×"),
        ],
    ) {
        commands.push(CouchCommand::SetResolution(value));
    }
    if let Some((w, h)) = visuals.predicted_raster {
        let note = match (
            visuals.resolution == InternalResolution::Auto,
            visuals.resolved_scale,
            visuals.raster_budget_capped,
        ) {
            (true, Some(scale), true) => format!("Auto -> {scale}× / {w}×{h} (8.4M px cap)"),
            (true, Some(scale), false) => format!("Auto -> {scale}× / {w}×{h}"),
            _ => format!("Predicted raster: {w}×{h}"),
        };
        ui.small(note);
    }
    section(ui, "ASPECT");
    if let Some(camera) = visuals.camera {
        ui.label(camera);
        ui.small(if snapshot.in_match {
            "Camera changes are locked during online matches."
        } else if snapshot.glyph_set.is_gamepad() {
            "Change the camera in Settings. Presets leave it unchanged."
        } else {
            "Change the camera in Settings (F1). Presets leave it unchanged."
        });
    } else {
        if let Some(value) = segmented(
            ui,
            visuals.aspect,
            &[
                (GameAspect::FourThree, "4:3"),
                (GameAspect::Wide16x9, "16:9"),
                (GameAspect::Ultra21x9, "21:9"),
                (GameAspect::Fill, "Fill"),
            ],
        ) {
            commands.push(CouchCommand::SetAspect(value));
        }
        ui.small(match visuals.aspect {
            GameAspect::Wide16x9 | GameAspect::Ultra21x9 => {
                "True widescreen 3D widens HLE perspective scenes (uses 2× minimum internal scale; 2D HUD stays centered; LLE/2D falls back to 4:3)."
            }
            GameAspect::Fill => "Fill stretches the image without changing the view.",
            GameAspect::FourThree => {
                "Original 4:3 framing. 16:9 and 21:9 widen HLE 3D scenes at 2× minimum scale."
            }
        });
    }
    section(ui, "FILTER");
    if let Some(value) = segmented(
        ui,
        visuals.filter,
        &[
            (ViewFilter::Clean, "Clean"),
            (ViewFilter::CrtScanlines, "Scanlines"),
            (ViewFilter::ApertureGrille, "Grille"),
            (ViewFilter::StudioMonitorCrt, "Studio Monitor CRT"),
            (ViewFilter::N64Blur, "Hardware VI Blur"),
        ],
    ) {
        commands.push(CouchCommand::SetFilter(value));
    }
    section(ui, "SYNC & CAPTURE");
    ui.horizontal_wrapped(|ui| {
        let mut replay = visuals.instant_replay;
        if ui.checkbox(&mut replay, "Instant replay").changed() {
            commands.push(CouchCommand::SetInstantReplay(replay));
        }
        if ui
            .add_enabled(replay, egui::Button::new(super::enhancements_panel::SAVE_CLIP))
            .clicked()
        {
            commands.push(CouchCommand::SaveInstantReplay);
        }
    });
    let mut vsync = visuals.vsync;
    if ui
        .add_enabled(
            visuals.vsync_locked.is_none(),
            egui::Checkbox::new(&mut vsync, "V-Sync"),
        )
        .changed()
    {
        commands.push(CouchCommand::SetVsync(vsync));
    }
    if let Some(reason) = visuals.vsync_locked {
        ui.small(reason);
    }
    if let Some(motion) = snapshot.motion {
        ui.label(motion);
    }
    if let Some(sm) = snapshot.smooth_motion {
        section(ui, "SMOOTH 3D MOTION");
        draw_smooth_motion_card(ui, sm, commands);
    }
    if let Some(latency) = snapshot.latency {
        section(ui, "LATENCY");
        if let Some(value) = segmented(
            ui,
            latency.preset,
            &[
                (LatencyPresetChoice::Safe, "Safe (80 ms)"),
                (LatencyPresetChoice::Low, "Low (40 ms)"),
            ],
        ) {
            commands.push(CouchCommand::SetLatencyPreset(value));
        }
        ui.small(format!(
            "Display / {}",
            PresentModeOption::negotiated_label(latency.negotiated_present_mode)
        ));
        if latency.audio_available {
            let delta = latency.audio_underrun_delta.unwrap_or(0);
            ui.small(format!(
                "Audio queue target: {} ms / underrun delta +{delta}",
                latency.audio_target_ms
            ));
        } else {
            ui.small("Audio output inactive.");
        }
        if latency.supported_present_modes.len() > 1 {
            let mut options = Vec::with_capacity(latency.supported_present_modes.len() + 1);
            options.push((PresentModeOption::Auto, PresentModeOption::Auto.label()));
            for &mode in latency.supported_present_modes {
                if mode != PresentModeOption::Auto {
                    options.push((mode, mode.label()));
                }
            }
            if let Some(value) = segmented(ui, latency.selected_present_mode, &options) {
                commands.push(CouchCommand::SetPresentMode(value));
            }
        }
    }
}

pub(super) fn draw_smooth_motion_card(
    ui: &mut Ui,
    sm: super::model::SmoothMotionState<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut enabled = sm.enabled;
            if ui
                .checkbox(
                    &mut enabled,
                    RichText::new("Smooth 3D motion")
                        .font(ui_medium(13.0))
                        .color(TEXT),
                )
                .changed()
            {
                commands.push(CouchCommand::SetSmoothMotion(enabled));
            }
            ui.label(
                RichText::new(crate::model::SMOOTH_3D_MOTION_DISCLOSURE)
                    .font(ui_regular(11.0))
                    .color(TEXT_MUTED),
            );
            if sm.enabled {
                if sm.active {
                    let rate_suffix = sm
                        .distinct_scene_hz
                        .map(|hz| format!(" / {hz} Hz scene"))
                        .unwrap_or_default();
                    ui.label(
                        RichText::new(format!(
                            "Active{rate_suffix} / Guest {} / Subframes {}",
                            sm.guest_frames, sm.interpolated_subframes
                        ))
                        .font(mono_medium(11.0))
                        .color(READY),
                    );
                } else if let Some(reason) = sm.inactive_reason {
                    ui.label(
                        RichText::new(format!("Inactive: {reason}"))
                            .font(ui_regular(11.0))
                            .color(BUILDING),
                    );
                }
            } else if let Some(reason) = sm.inactive_reason {
                ui.label(
                    RichText::new(reason)
                        .font(ui_regular(11.0))
                        .color(TEXT_MUTED),
                );
            }
        });
}

fn draw_textures_section(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    section(ui, "LOCAL TEXTURES");
    let Some(pack) = snapshot.textures else {
        ui.small("Texture packs need a game profile.");
        return;
    };
    let drop_stroke = if pack.drop_hovered {
        Stroke::new(1.5, READY)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(drop_stroke)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let prompt = if pack.drop_hovered {
                "Drop folder or .nrm archive to inspect/load textures"
            } else {
                "Drop a texture folder or .nrm archive here."
            };
            let color = if pack.drop_hovered { READY } else { TEXT_MUTED };
            ui.label(RichText::new(prompt).font(ui_regular(12.0)).color(color));
        });

    let mut overrides_enabled = pack.overrides_enabled;
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                pack.indexed.is_some() && !pack.busy,
                egui::Checkbox::new(&mut overrides_enabled, "Enable overrides"),
            )
            .changed()
        {
            commands.push(CouchCommand::Texture(TextureAction::SetOverridesEnabled(
                overrides_enabled,
            )));
        }
        if ui
            .add_enabled(
                pack.indexed.is_some() && !pack.busy,
                egui::Button::new("Choose Folder…"),
            )
            .clicked()
        {
            commands.push(CouchCommand::Texture(TextureAction::ChooseFolder));
        }
        if pack.busy && ui.button("Cancel").clicked() {
            commands.push(CouchCommand::Texture(TextureAction::Cancel));
        }
    });
    if pack.busy {
        ui.label("Working…");
    } else if pack.import_preview.is_some() {
        ui.label("Open Advanced to review or cancel this import.");
    } else if pack.rejected_preview || pack.message_is_error {
        ui.colored_label(ALERT, "Couldn’t load this pack. See Advanced for details.");
    } else if let Some(reason) = pack.inactive_reason {
        ui.label(reason);
    } else if let Some(count) = pack.indexed {
        ui.label(format!("{count} textures available"));
    }
    ui.collapsing("Advanced", |ui| draw_texture_tools(ui, pack, commands));
}

fn draw_texture_tools(
    ui: &mut Ui,
    pack: super::model::LocalTextures<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let mut dump_enabled = pack.dumping;
    if ui
        .add_enabled(
            pack.indexed.is_some() && !pack.busy,
            egui::Checkbox::new(&mut dump_enabled, "Dump textures"),
        )
        .changed()
    {
        commands.push(CouchCommand::Texture(TextureAction::SetDump(dump_enabled)));
    }
    if let Some(count) = pack.indexed {
        let mut summary = format!("{count} indexed overrides");
        if pack.loaded_on_gpu > 0 {
            summary.push_str(&format!(" ({} loaded)", pack.loaded_on_gpu));
        }
        if pack.generation > 0 {
            summary.push_str(&format!(" / gen {}", pack.generation));
        }
        ui.label(summary);
    }
    ui.horizontal_wrapped(|ui| {
        for (name, action) in [
            ("Open Texture Folder", TextureAction::OpenFolder),
            ("Copy Path", TextureAction::CopyPath),
            ("Reload", TextureAction::Reload),
        ] {
            let available = action != TextureAction::Reload || pack.indexed.is_some();
            if ui
                .add_enabled(available && !pack.busy, egui::Button::new(name))
                .clicked()
            {
                commands.push(CouchCommand::Texture(action));
            }
        }
        if !pack.default_folder
            && ui
                .add_enabled(
                    pack.indexed.is_some() && !pack.busy,
                    egui::Button::new("Use Default"),
                )
                .clicked()
        {
            commands.push(CouchCommand::Texture(TextureAction::ResetFolder));
        }
    });
    ui.add(egui::Label::new(pack.folder).selectable(true).wrap());
    if pack.dumping
        || pack.dumped_count > 0
        || pack.skipped_existing_dumps > 0
        || pack.dump_errors > 0
    {
        let mut progress = format!("Dumped: {} tiles", pack.dumped_count);
        if pack.skipped_existing_dumps > 0 {
            progress.push_str(&format!(" / {} existing", pack.skipped_existing_dumps));
        }
        if pack.dump_errors > 0 {
            progress.push_str(&format!(" / {} errors", pack.dump_errors));
        }
        ui.label(
            RichText::new(progress)
                .font(mono_medium(11.5))
                .color(TEXT_MUTED),
        );
    }
    ui.small(format!("Dumps in {}", pack.dumps));
    if pack.observed_tiles > 0 || pack.observations_invalidated.is_some() {
        ui.label(
            RichText::new(format!("Observed tiles (session): {}", pack.observed_tiles))
                .font(mono_medium(11.5))
                .color(TEXT_MUTED),
        );
    }
    if let Some(inv) = pack.observations_invalidated {
        ui.label(
            RichText::new(inv)
                .font(ui_regular(12.0))
                .color(TEXT_SECONDARY),
        );
    }
    if let Some(tree_hash) = pack.last_import_tree_hash {
        let short_tree = &tree_hash[..tree_hash.len().min(12)];
        ui.label(
            RichText::new(format!("Imported tree: {short_tree}…"))
                .font(mono_medium(11.5))
                .color(READY),
        );
    }

    ui.add_space(4.0);
    ui.label(
        RichText::new("IMPORT & INSPECT PACKS")
            .font(ui_semibold(11.5))
            .color(TEXT_MUTED),
    );
    ui.horizontal_wrapped(|ui| {
        for (name, action) in [
            ("Import Pack…", TextureImportAction::ChooseSourceFolder),
            ("Inspect .nrm…", TextureImportAction::ChooseNrmArchive),
            ("Pair Dump…", TextureImportAction::ChooseManualPair),
        ] {
            if ui
                .add_enabled(pack.indexed.is_some() && !pack.busy, egui::Button::new(name))
                .clicked()
            {
                commands.push(CouchCommand::Texture(TextureAction::Import(action)));
            }
        }
    });

    if let Some(preview) = pack.import_preview {
        ui.add_space(4.0);
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let title = if preview.inspection_only {
                format!("INSPECT ONLY / Job #{}", preview.job_id)
            } else if preview.is_nrm {
                format!("NRM IMPORT PREVIEW / Job #{}", preview.job_id)
            } else {
                format!("IMPORT PREVIEW / Job #{}", preview.job_id)
            };
            ui.label(
                RichText::new(title)
                    .font(ui_semibold(12.0))
                    .color(if preview.inspection_only {
                        TEXT_SECONDARY
                    } else {
                        READY
                    }),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(preview.source_label)
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                )
                .truncate(),
            );
            if let Some(nrm) = preview.nrm_info {
                let mut id_line = format!("{} v{}", nrm.id, nrm.version);
                if !nrm.game_id.is_empty() {
                    id_line.push_str(&format!(" / game_id: {}", nrm.game_id));
                }
                ui.label(RichText::new(id_line).font(mono_medium(11.5)).color(TEXT));
                if let Some(name) = nrm.display_name {
                    ui.label(RichText::new(name).font(ui_regular(12.0)).color(TEXT));
                }
                if !nrm.authors.is_empty() {
                    ui.small(format!("Authors: {}", nrm.authors));
                }
                if !nrm.dependencies.is_empty() {
                    ui.label(
                        RichText::new(format!("Dependencies: {}", nrm.dependencies))
                            .font(ui_regular(12.0))
                            .color(TEXT_SECONDARY),
                    );
                }
                if !nrm.unknown_fields.is_empty() {
                    ui.small(format!("Unknown fields (not granted): {}", nrm.unknown_fields));
                }
                if let Some(reason) = nrm.metadata_only_reason {
                    ui.label(
                        RichText::new(reason)
                            .font(ui_regular(12.0))
                            .color(TEXT_SECONDARY),
                    );
                }
            }

            let counts_line = format!(
                "Proven {} / Manual {} / Unmatched {} / Ambiguous {} / Unsupported {} / Invalid {} / Unsafe {}",
                preview.proven_count,
                preview.manual_count,
                preview.unmatched_count,
                preview.ambiguous_count,
                preview.unsupported_count,
                preview.invalid_count,
                preview.unsafe_count
            );
            ui.label(RichText::new(counts_line).font(mono_medium(11.5)).color(TEXT));
            if preview.coalesced_duplicates > 0 {
                ui.small(format!(
                    "Coalesced {} byte-identical duplicate(s).",
                    preview.coalesced_duplicates
                ));
            }

            for row in preview.rows {
                let tone = match row.category {
                    "proven" | "manual" => READY,
                    "unmatched" | "ambiguous" | "unsupported" => TEXT_SECONDARY,
                    _ => ALERT,
                };
                let key_suffix = row
                    .target_key
                    .map(|k| format!(" -> {}…", &k[..k.len().min(12)]))
                    .unwrap_or_default();
                ui.label(
                    RichText::new(format!(
                        "[{}] {}{}: {}",
                        row.category, row.source_path, key_suffix, row.detail
                    ))
                    .font(ui_regular(12.0))
                    .color(tone),
                );
            }
            if preview.total_rows > preview.displayed_cap {
                ui.small(format!(
                    "Showing first {} of {} total rows.",
                    preview.displayed_cap, preview.total_rows
                ));
            }
            if preview.page_count > 1 {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            preview.page_index > 0 && !pack.busy,
                            egui::Button::new("Prev").small(),
                        )
                        .clicked()
                    {
                        commands.push(CouchCommand::Texture(TextureAction::Import(
                            TextureImportAction::PrevPage,
                        )));
                    }
                    ui.small(format!("Page {}/{}", preview.page_index + 1, preview.page_count));
                    if ui
                        .add_enabled(
                            preview.page_index + 1 < preview.page_count && !pack.busy,
                            egui::Button::new("Next").small(),
                        )
                        .clicked()
                    {
                        commands.push(CouchCommand::Texture(TextureAction::Import(
                            TextureImportAction::NextPage,
                        )));
                    }
                });
            }

            if preview.requires_subset_approval && !preview.inspection_only {
                let mut approved = preview.subset_approved;
                if ui
                    .add_enabled(
                        !pack.busy,
                        egui::Checkbox::new(
                            &mut approved,
                            "Exclude unmatched/unsupported rows and import proven subset",
                        ),
                    )
                    .changed()
                {
                    commands.push(CouchCommand::Texture(TextureAction::Import(
                        TextureImportAction::ToggleSubsetApproval(approved),
                    )));
                }
            }

            if let Some(reason) = preview.confirm_blocked_reason {
                ui.label(
                    RichText::new(reason)
                        .font(ui_regular(12.0))
                        .color(TEXT_SECONDARY),
                );
            }

            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        preview.can_confirm && !pack.busy,
                        egui::Button::new("Confirm Import"),
                    )
                    .clicked()
                {
                    commands.push(CouchCommand::Texture(TextureAction::Import(
                        TextureImportAction::Confirm,
                    )));
                }
                if ui
                    .add_enabled(!pack.busy, egui::Button::new("Cancel Import"))
                    .clicked()
                {
                    commands.push(CouchCommand::Texture(TextureAction::Import(
                        TextureImportAction::Cancel,
                    )));
                }
            });
        });
    }

    if let Some(message) = pack.message {
        let color = if pack.message_is_error { ALERT } else { TEXT };
        ui.label(RichText::new(message).color(color));
    }

    if pack.rejected_preview {
        ui.label(
            RichText::new("Last scan rejected — previous pack kept active.")
                .font(ui_regular(12.0))
                .color(ALERT),
        );
    }

    if pack.invalid_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Invalid files ({})", pack.invalid_total))
                .font(ui_semibold(12.0))
                .color(ALERT),
        );
        for bad in pack.invalid {
            ui.label(
                RichText::new(format!(
                    "{}: {} — {}",
                    bad.file_name, bad.category, bad.detail
                ))
                .font(ui_regular(12.0))
                .color(ALERT),
            );
        }
        if pack.invalid_total > pack.invalid.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more invalid",
                    pack.invalid_total - pack.invalid.len()
                ))
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
            );
        }
    }

    if pack.conflicts_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Format conflicts ({})", pack.conflicts_total))
                .font(ui_semibold(12.0))
                .color(TEXT_SECONDARY),
        );
        for conflict in pack.conflicts {
            ui.label(
                RichText::new(format!(
                    "{} shadows {}",
                    conflict.winner_file, conflict.shadowed_file
                ))
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
            );
        }
        if pack.conflicts_total > pack.conflicts.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more conflicts",
                    pack.conflicts_total - pack.conflicts.len()
                ))
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
            );
        }
    }

    if pack.matched_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Matched keys ({})", pack.matched_total))
                .font(ui_semibold(12.0))
                .color(TEXT_MUTED),
        );
        for item in pack.matched {
            let short_hash = &item.hash[..item.hash.len().min(12)];
            let label = if item.width > 0 && item.height > 0 {
                format!(
                    "{short_hash}… / {} / {}×{}",
                    item.format, item.width, item.height
                )
            } else {
                format!("{short_hash}… / {} / validating…", item.format)
            };
            ui.label(RichText::new(label).font(mono_medium(11.5)).color(TEXT));
        }
        if pack.matched_total > pack.matched.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more matched",
                    pack.matched_total - pack.matched.len()
                ))
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
            );
        }
    }
}

/// Shared Offline Cheats (GameShark) section rendered in per-game Home settings
/// and the in-game Drawer when strictly offline (never shown in online rooms).
pub(super) fn draw_offline_cheats_section(
    ui: &mut Ui,
    game_id: Option<&str>,
    cheats: OfflineCheatsState<'_>,
    cheat_input: &mut String,
    allow_restart_button: bool,
    commands: &mut Vec<CouchCommand>,
) {
    let target_id = || game_id.map(str::to_owned);
    section(ui, "OFFLINE CHEATS (GAMESHARK)");
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Offline only")
                    .font(ui_semibold(11.5))
                    .color(BUILDING),
            );
            ui.label(
                RichText::new("Saved per game without modifying your ROM.")
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
        });
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::multiline(cheat_input)
                .desired_rows(3)
                .desired_width(ui.available_width())
                .hint_text("[Cheat Label]\n80100000 0063"),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let trimmed = cheat_input.trim();
            if ui
                .add_enabled(!trimmed.is_empty(), egui::Button::new("Add Codes"))
                .clicked()
            {
                let source = cheat_input.clone();
                cheat_input.clear();
                commands.push(CouchCommand::AddOfflineCheatBlock {
                    id: target_id(),
                    source,
                });
            }
            if !cheats.entries.is_empty() && secondary_button(ui, "Clear All").clicked() {
                commands.push(CouchCommand::ClearOfflineCheats { id: target_id() });
            }
        });
        if let Some(status) = cheats.status {
            ui.add_space(4.0);
            ui.label(
                RichText::new(status)
                    .font(ui_regular(11.5))
                    .color(if cheats.status_is_error { ALERT } else { READY }),
            );
        }
        if cheats.restart_required && allow_restart_button {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Restart the game to apply cheat changes.")
                        .font(ui_regular(11.5))
                        .color(BUILDING),
                );
                if secondary_button(ui, "Restart Now").clicked() {
                    commands.push(CouchCommand::RestartForAccessory);
                }
            });
        }
        if cheats.entries.is_empty() {
            ui.add_space(4.0);
            ui.label(
                RichText::new("No offline cheats added for this game yet.")
                    .font(ui_regular(11.5))
                    .color(TEXT_MUTED),
            );
        } else {
            ui.add_space(6.0);
            for entry in cheats.entries {
                ui.horizontal(|ui| {
                    let mut enabled = entry.enabled;
                    if ui.checkbox(&mut enabled, entry.label).changed() {
                        commands.push(CouchCommand::ToggleOfflineCheat {
                            id: target_id(),
                            label: entry.label.to_owned(),
                            enabled,
                        });
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Remove").clicked() {
                            commands.push(CouchCommand::RemoveOfflineCheat {
                                id: target_id(),
                                label: entry.label.to_owned(),
                            });
                        }
                        let lines_word = if entry.line_count == 1 { "line" } else { "lines" };
                        ui.label(
                            RichText::new(format!("{} {lines_word}", entry.line_count))
                                .font(mono_medium(10.5))
                                .color(TEXT_MUTED),
                        );
                    });
                });
            }
        }
    });
}

fn draw_export_tab(ui: &mut Ui, snapshot: &GameSnapshot<'_>, commands: &mut Vec<CouchCommand>) {
    section(ui, "ENGINE MODE");
    let match_first = snapshot.in_match && snapshot.native.is_ready();
    ui.add_enabled_ui(!match_first, |ui| {
        if let Some(value) = segmented(
            ui,
            snapshot.engine,
            &[
                (EngineMode::InstantPlay, EngineMode::InstantPlay.label()),
                (
                    EngineMode::LocalNativeAot,
                    EngineMode::LocalNativeAot.label(),
                ),
            ],
        ) {
            commands.push(CouchCommand::SetEngineMode(value));
        }
    });
    if snapshot.engine == EngineMode::InstantPlay {
        native_status(ui, snapshot.native, true);
        if snapshot.native.in_progress() {
            ui.label(
                RichText::new("Native builds apply after a restart, not mid-session.")
                    .font(ui_regular(12.0))
                    .color(TEXT_MUTED),
            );
        }
        let action = if match_first {
            ui.label(RichText::new("Leave the match to restart in native.").color(TEXT_MUTED));
            None
        } else if snapshot.native.is_ready() {
            Some("Restart in Native")
        } else {
            snapshot.native.can_compile().then_some(COMPILE_NATIVE)
        };
        if let Some(label) = action {
            if secondary_button(ui, label).clicked() {
                commands.push(CouchCommand::SetEngineMode(EngineMode::LocalNativeAot));
            }
        }
    }
    automatic_native_switch(ui, snapshot.automatic_native, commands);
    ui.add_space(10.0);
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let ready = matches!(
            snapshot.export,
            ExportStatus::Ready | ExportStatus::Done { .. } | ExportStatus::Failed { .. }
        );
        if ui
            .add_enabled_ui(ready, |ui| primary_button(ui, "Export Standalone App"))
            .inner
            .clicked()
        {
            commands.push(CouchCommand::ExportStandaloneApp);
        }
        let (text, color) = match snapshot.export {
            ExportStatus::Unavailable { reason } => (reason.to_owned(), TEXT_MUTED),
            ExportStatus::Ready => ("Ready to export.".to_owned(), TEXT_MUTED),
            ExportStatus::Running { step } => (format!("Exporting: {step}"), TEXT_MUTED),
            ExportStatus::Done { path } => (format!("Exported to {path}"), READY),
            ExportStatus::Failed { message } => (format!("Export failed: {message}"), ALERT),
        };
        ui.label(RichText::new(text).color(color));
    });
}

fn draw_controls_section(
    ui: &mut Ui,
    controls: ControlsState<'_>,
    glyph_set: InputGlyphSet,
    commands: &mut Vec<CouchCommand>,
) {
    let header = if controls.per_game_profile {
        "CONTROLS / Per-Game"
    } else {
        "CONTROLS / Global"
    };
    egui::CollapsingHeader::new(
        RichText::new(header)
            .font(ui_semibold(11.5))
            .color(TEXT_MUTED),
    )
    .id_salt("fn64-drawer-controls")
    .default_open(false)
    .show(ui, |ui| {
        draw_controls_body(ui, controls, glyph_set, commands)
    });
}

pub(super) fn draw_controls_body(
    ui: &mut Ui,
    controls: ControlsState<'_>,
    glyph_set: InputGlyphSet,
    commands: &mut Vec<CouchCommand>,
) {
    ui.horizontal_wrapped(|ui| {
        let mut per_game = controls.per_game_profile;
        if ui
            .add_enabled(
                controls.can_use_per_game,
                egui::Checkbox::new(&mut per_game, "Per-game profile"),
            )
            .changed()
        {
            commands.push(CouchCommand::SetPerGameInputProfile(per_game));
        }
        if controls.per_game_profile && ui.small_button("Reset to Global").clicked() {
            commands.push(CouchCommand::SetPerGameInputProfile(false));
        }
    });
    ui.small(if controls.per_game_profile {
        "Overrides layer over global input.toml; omitted controls inherit global."
    } else {
        "Inheriting global input.toml."
    });

    section(ui, "RIGHT STICK -> C-BUTTONS");
    let mut thresh_pct = (controls.right_stick_threshold * 100.0).round() as u8;
    if ui
        .add(egui::Slider::new(&mut thresh_pct, 15..=90).text("Threshold %"))
        .changed()
    {
        commands.push(CouchCommand::SetRightStickThresholdPercent(thresh_pct));
    }
    let mut hyst_pct = (controls.right_stick_hysteresis * 100.0).round() as u8;
    if ui
        .add(egui::Slider::new(&mut hyst_pct, 0..=40).text("Hysteresis %"))
        .changed()
    {
        commands.push(CouchCommand::SetRightStickHysteresisPercent(hyst_pct));
    }
    ui.horizontal_wrapped(|ui| {
        let mut inv_x = controls.right_stick_invert_x;
        if ui.checkbox(&mut inv_x, "Invert X").changed() {
            commands.push(CouchCommand::SetRightStickInvertX(inv_x));
        }
        let mut inv_y = controls.right_stick_invert_y;
        if ui.checkbox(&mut inv_y, "Invert Y").changed() {
            commands.push(CouchCommand::SetRightStickInvertY(inv_y));
        }
    });

    section(ui, "MOUSE ROUTING (OPT-IN)");
    if let Some(mode) = segmented(
        ui,
        controls.mouse_mode,
        &[
            (MouseRouteMode::Off, "Off"),
            (MouseRouteMode::CButtons, "C-Btns"),
            (MouseRouteMode::AnalogStick, "Stick"),
        ],
    ) {
        commands.push(CouchCommand::SetMouseRouteMode(mode));
    }
    if controls.mouse_mode != MouseRouteMode::Off {
        let mut sens_pct = (controls.mouse_sensitivity * 100.0).round() as u16;
        if ui
            .add(egui::Slider::new(&mut sens_pct, 10..=500).text("Sensitivity %"))
            .changed()
        {
            commands.push(CouchCommand::SetMouseSensitivityPercent(sens_pct));
        }
        ui.horizontal_wrapped(|ui| {
            let mut inv_x = controls.mouse_invert_x;
            if ui.checkbox(&mut inv_x, "Invert X").changed() {
                commands.push(CouchCommand::SetMouseInvertX(inv_x));
            }
            let mut inv_y = controls.mouse_invert_y;
            if ui.checkbox(&mut inv_y, "Invert Y").changed() {
                commands.push(CouchCommand::SetMouseInvertY(inv_y));
            }
        });
        if !glyph_set.is_gamepad() {
            ui.small(if controls.mouse_captured {
                "Mouse captured (Esc, Tab, or focus loss releases)."
            } else {
                "Close drawer (Tab) and click game to capture. Esc or focus loss releases."
            });
        }
    }

    if !glyph_set.is_gamepad() {
        section(ui, "FAST-FORWARD (HOLD)");
        if let Some(hotkey) = segmented(
            ui,
            controls.fast_forward_hotkey,
            &[
                (FastForwardHotkey::Space, FastForwardHotkey::Space.label()),
                (
                    FastForwardHotkey::Backquote,
                    FastForwardHotkey::Backquote.label(),
                ),
                (FastForwardHotkey::F8, FastForwardHotkey::F8.label()),
                (
                    FastForwardHotkey::Disabled,
                    FastForwardHotkey::Disabled.label(),
                ),
            ],
        ) {
            commands.push(CouchCommand::SetFastForwardHotkey(hotkey));
        }
    }
    if let Some(reason) = controls.fast_forward_blocked {
        ui.label(
            RichText::new(reason)
                .font(ui_regular(12.0))
                .color(TEXT_SECONDARY),
        );
    } else if controls.fast_forward_active {
        ui.label(
            RichText::new("Fast-forward active (audio muted).")
                .font(ui_regular(12.0))
                .color(READY),
        );
    } else if !glyph_set.is_gamepad() {
        ui.small("Hold key to accelerate eligible offline play.");
    }
}

fn draw_accessories_section(
    ui: &mut Ui,
    accessories: &AccessoriesState<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let header = format!("ACCESSORIES / P1 {}", accessories.active_p1.label());
    egui::CollapsingHeader::new(
        RichText::new(header)
            .font(ui_semibold(11.5))
            .color(TEXT_MUTED),
    )
    .id_salt("fn64-drawer-accessories")
    .default_open(false)
    .show(ui, |ui| draw_accessories_body(ui, accessories, commands));
}

pub(super) fn draw_accessories_body(
    ui: &mut Ui,
    accessories: &AccessoriesState<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    section(ui, "P1-P4 PORT MAP & RUMBLE");
    for port in &accessories.ports {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let dev = port.device_name.unwrap_or("Disconnected");
                ui.label(
                    RichText::new(format!("P{}: {dev}", port.port))
                        .font(ui_semibold(13.0))
                        .color(TEXT),
                );
            });
            let guest_motor = if port.guest_motor_active {
                "Guest motor: ON"
            } else {
                "Guest motor: Off"
            };
            let host_haptics = port.host_haptics.label();
            ui.label(
                RichText::new(format!("{guest_motor} / {host_haptics}"))
                    .font(ui_regular(12.0))
                    .color(if port.guest_motor_active {
                        READY
                    } else {
                        TEXT_MUTED
                    }),
            );
            let test_label = if port.test_rumble_active {
                "Testing…"
            } else {
                "Test Rumble"
            };
            if ui
                .add_enabled(
                    port.host_haptics.can_test() && !port.test_rumble_active,
                    egui::Button::new(test_label).small(),
                )
                .clicked()
            {
                commands.push(CouchCommand::TestPortRumble { port: port.port });
            }
        });
    }

    section(ui, "PORT 1 ACCESSORY (RESTART-SAFE)");
    let locked = accessories.p1_locked_reason.is_some();
    ui.add_enabled_ui(!locked, |ui| {
        if let Some(choice) = segmented(
            ui,
            accessories.saved_p1,
            &[
                (
                    P1AccessoryChoice::RumblePak,
                    P1AccessoryChoice::RumblePak.label(),
                ),
                (
                    P1AccessoryChoice::ControllerPak,
                    P1AccessoryChoice::ControllerPak.label(),
                ),
                (P1AccessoryChoice::None, P1AccessoryChoice::None.label()),
            ],
        ) {
            commands.push(CouchCommand::SetP1Accessory(choice));
        }
    });
    if let Some(reason) = accessories.p1_locked_reason {
        ui.label(
            RichText::new(reason)
                .font(ui_regular(12.0))
                .color(TEXT_SECONDARY),
        );
    } else if accessories.p1_restart_required {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "Active: {}. Restart to switch to {}.",
                    accessories.active_p1.label(),
                    accessories.saved_p1.label()
                ))
                .font(ui_regular(12.0))
                .color(TEXT_SECONDARY),
            );
            if ui.small_button("Restart Now").clicked() {
                commands.push(CouchCommand::RestartForAccessory);
            }
        });
    }
    ui.small("Transfer Pak hot-swapping is not available in this build.");

    section(ui, "P1 CONTROLLER PAK BACKUPS");
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !accessories.pak_restore_busy,
                egui::Button::new("Refresh").small(),
            )
            .clicked()
        {
            commands.push(CouchCommand::RefreshPakBackups);
        }
    });
    if accessories.pak_backups.is_empty() {
        ui.small("No Controller Pak recovery copies found for this game yet.");
    } else {
        for item in accessories.pak_backups {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{} ({} KiB)", item.label, item.size_kib))
                        .font(ui_regular(12.0)),
                );
                if ui
                    .add_enabled(
                        !accessories.pak_restore_busy && !locked,
                        egui::Button::new("Restore").small(),
                    )
                    .clicked()
                {
                    commands.push(CouchCommand::RestorePakBackup {
                        file_name: item.file_name.to_owned(),
                    });
                }
            });
        }
    }
    if let Some(status) = accessories.pak_status {
        ui.label(
            RichText::new(status)
                .font(ui_regular(12.0))
                .color(TEXT_MUTED),
        );
    }
}

#[cfg(test)]
mod controls_and_accessories_tests {
    use super::super::model::{
        AccessoriesState, ControlsState, CouchCommand, FastForwardHotkey, GameSnapshot,
        MouseRouteMode, P1AccessoryChoice, PakBackupItem, PortAccessoryStatus,
        PortHapticCapability,
    };
    use super::super::ui::CouchUi;

    fn extract_texts(frame: &super::super::ui::CouchFrame) -> Vec<String> {
        let mut out = Vec::new();
        for clipped in &frame.full_output.shapes {
            collect_shape_text(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_shape_text(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::epaint::Shape::Vec(list) => {
                for s in list {
                    collect_shape_text(s, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn quick_footer_stays_visible_while_scrolling_at_720p() {
        use super::{DrawerState, FocusGraph, InputGlyphSet, QuickSubview};
        use egui::{pos2, vec2, Rect};

        let viewport = crate::couch::layout::compute_floating_drawer_rect((1280, 720), 1.0, false);
        let drawer = Rect::from_min_size(
            pos2(viewport.x as f32, viewport.y as f32),
            vec2(viewport.width as f32, viewport.height as f32),
        );
        let snapshot = GameSnapshot {
            glyph_set: InputGlyphSet::StandardAbxy,
            ..Default::default()
        };
        for (quick_subview, heading, action) in [
            (QuickSubview::Display, "LOOK PRESET", "Toggle"),
            (QuickSubview::ControllersAndPaks, "LAYOUT PRESET", "Rebind"),
        ] {
            let ctx = egui::Context::default();
            crate::couch::theme::apply_couch_theme(&ctx);
            let mut state = DrawerState {
                quick_subview,
                ..Default::default()
            };
            let mut frame = |scroll| {
                let mut input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0))),
                    events: vec![egui::Event::PointerMoved(drawer.center())],
                    ..Default::default()
                };
                if scroll {
                    input.events.push(egui::Event::MouseWheel {
                        phase: egui::TouchPhase::Move,
                        unit: egui::MouseWheelUnit::Point,
                        delta: vec2(0.0, -24.0),
                        modifiers: Default::default(),
                    });
                }
                let mut output = ctx.run_ui(input, |ui| {
                    super::draw_quick_drawer(
                        ui,
                        drawer,
                        &snapshot,
                        &mut state,
                        false,
                        &mut FocusGraph::new(),
                        &mut vec![],
                    );
                });
                output.textures_delta.clear();
                let label = |name: &str| {
                    output
                        .shapes
                        .iter()
                        .find_map(|shape| match &shape.shape {
                            egui::Shape::Text(t) if t.galley.text() == name => {
                                let rect = Rect::from_min_size(t.pos, t.galley.size());
                                assert!(
                                    drawer.intersect(shape.clip_rect).contains_rect(rect),
                                    "{name}: {rect:?}"
                                );
                                Some(rect)
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| panic!("missing {name} in {quick_subview:?}"))
                };
                (
                    label(heading).top(),
                    [label("Navigate"), label(action), label("Back")],
                )
            };
            let (before, hints) = frame(false);
            frame(true);
            let (after, scrolled_hints) = frame(false);
            assert!(after < before);
            assert_eq!(hints, scrolled_hints);
        }
    }

    #[test]
    fn keyboard_shortcuts_stay_out_of_gamepad_display_chat_settings_and_controls() {
        use super::super::model::{RoomInfo, VisualsState};
        use super::super::theme::apply_couch_theme;
        use super::{DrawerState, FocusZone, FocusZoneId, InputGlyphSet, ViewFilter};

        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        for glyph_set in [
            InputGlyphSet::KeyboardMouse,
            InputGlyphSet::StandardAbxy,
            InputGlyphSet::ShapeButtons,
            InputGlyphSet::ClassicSixButton,
        ] {
            for captured in [true, false] {
                let snap = GameSnapshot {
                    glyph_set,
                    room: Some(RoomInfo::default()),
                    visuals: VisualsState {
                        camera: Some("Default"),
                        filter: ViewFilter::N64Blur,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let controls = ControlsState {
                    mouse_mode: MouseRouteMode::CButtons,
                    mouse_captured: captured,
                    ..Default::default()
                };
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_width(400.0);
                    let mut commands = Vec::new();
                    let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
                    super::draw_solo_screen(ui, &snap, &mut zone, &mut commands);
                    super::draw_visuals_display_controls(ui, &snap, &mut commands);
                    super::draw_quick_online_room(
                        ui,
                        &snap,
                        &mut DrawerState::default(),
                        captured,
                        &mut false,
                        &mut commands,
                    );
                    super::draw_controls_body(ui, controls, glyph_set, &mut commands);
                });
                output.textures_delta.clear();
                let mut labels = Vec::new();
                for shape in &output.shapes {
                    collect_shape_text(&shape.shape, &mut labels);
                }
                let text = labels.join(" ");
                for title in [
                    "Solo screen",
                    "Hardware VI Blur",
                    "Room Chat",
                    "Settings",
                    "Sensitivity",
                ] {
                    assert!(text.contains(title), "missing {title} in {text}");
                }
                for key in ["F1", "F7", "F8", "Tab", "Esc", "Space", "Hold key", "`"] {
                    assert_eq!(
                        text.contains(key),
                        !glyph_set.is_gamepad(),
                        "{glyph_set:?}: {key} in {text}"
                    );
                }
                for key in ["F5", "F9", "F10", "F12"] {
                    assert!(!text.contains(key));
                }
            }
        }
    }

    #[test]
    fn f3_f7_f10_drawer_renders_controls_fast_forward_and_accessories_honestly() {
        let mut ui = CouchUi::new();
        let backups = [PakBackupItem {
            file_name: "before-last-save.mpk",
            label: "Before last save",
            size_kib: 32,
        }];
        let snapshot = GameSnapshot {
            controls: Some(ControlsState {
                per_game_profile: true,
                can_use_per_game: true,
                right_stick_threshold: 0.55,
                right_stick_hysteresis: 0.12,
                right_stick_invert_x: false,
                right_stick_invert_y: true,
                mouse_mode: MouseRouteMode::CButtons,
                mouse_sensitivity: 1.5,
                mouse_invert_x: false,
                mouse_invert_y: false,
                mouse_captured: false,
                fast_forward_hotkey: FastForwardHotkey::Space,
                fast_forward_active: false,
                fast_forward_blocked: Some("Fast-forward is unavailable during online netplay."),
                ..ControlsState::default()
            }),
            accessories: Some(AccessoriesState {
                ports: [
                    PortAccessoryStatus {
                        port: 1,
                        device_name: Some("Keyboard"),
                        gamepad_connected: false,
                        guest_connected: true,
                        guest_motor_active: true,
                        host_haptics: PortHapticCapability::NoGamepad,
                        test_rumble_active: false,
                    },
                    PortAccessoryStatus {
                        port: 2,
                        device_name: Some("USB Pad"),
                        gamepad_connected: true,
                        guest_connected: true,
                        guest_motor_active: false,
                        host_haptics: PortHapticCapability::Supported,
                        test_rumble_active: false,
                    },
                    PortAccessoryStatus {
                        port: 3,
                        device_name: None,
                        ..Default::default()
                    },
                    PortAccessoryStatus {
                        port: 4,
                        device_name: None,
                        ..Default::default()
                    },
                ],
                active_p1: P1AccessoryChoice::RumblePak,
                saved_p1: P1AccessoryChoice::ControllerPak,
                p1_restart_required: true,
                p1_locked_reason: None,
                pak_backups: &backups,
                pak_status: None,
                pak_restore_busy: false,
            }),
            ..GameSnapshot::default()
        };

        let mut frame = ui.run_game((1280, 720), 1.0, &snapshot);
        let texts = extract_texts(&frame);
        frame.full_output.textures_delta.clear();
        assert!(
            texts.iter().any(|t| t.contains("CONTROLS / Per-Game")),
            "expected controls header in {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("ACCESSORIES / P1 Rumble Pak")),
            "expected accessories header in {texts:?}"
        );
        assert!(
            frame.commands.is_empty()
                || frame
                    .commands
                    .iter()
                    .all(|c| !matches!(c, CouchCommand::RestorePakBackup { .. }))
        );
    }
}
