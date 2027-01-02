//! The overlaid right-edge `Esc` Command Rail (Obsidian Cinema):
//! - Full-bleed live game stays untouched on the left ~75% (subtle right-edge
//!   vignette only; never resizes or re-letterboxes the gameplay viewport).
//! - Solid/alpha `320px` right-edge rail (`rgba(11, 13, 18, 0.94)`, `1px` left
//!   border) with a calm Root menu and 1-level tactile drill-in sub-panels.

use std::time::Instant;

use egui::{
    Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::focus::{FocusGraph, FocusInputMode, FocusZone, FocusZoneId};
use super::glyphs::UiAction;
use super::icons::{paint_icon, Icon};
use super::model::{
    ControlsState, CouchCommand, DrawerTab, EngineMode, EnginePillTone, EngineStatusPill,
    ExportStatus, FastForwardHotkey, GameAspect, GameAudioChange, GameSnapshot, InputGlyphSet,
    InternalResolution, LatencyPresetChoice, MouseRouteMode, OfflineCheatsState, PortOccupant,
    RoomPhase, SaveStatesAvailability, SlotCardState, TextureAction, TextureImportAction,
    ViewFilter, VisualPreset,
};
#[cfg(test)]
use super::model::PresentModeOption;
use super::room::{
    chat_composer, chat_lines, draw_rail_voice_strip, link_indicator, member_controls, notice_card,
    voice_controls,
};
use super::save_cards::{draw_saves_manager_from_snapshot, SaveCardsState};
use super::theme::{
    color_with_alpha, current_ui_scale_mode, focus_ring_stroke, font_body_semibold, font_caption,
    font_caption_medium, font_caption_mono, font_caption_semibold, font_display, font_label,
    font_label_semibold, font_legend, font_title, ALERT, ALERT_BG, ALERT_BORDER_STRONG, BUILDING,
    BUILDING_BG, BUILDING_BORDER, CTA_BADGE_BG, CTA_BADGE_BORDER, CTA_BADGE_TEXT, CTA_BG, CTA_FG,
    FORM_RADIUS_PILL, FORM_RADIUS_TRACK, HAIRLINE, HAIRLINE_STRONG, RADIUS_LG, RADIUS_MD,
    RADIUS_PILL, RADIUS_XS, RAIL_BG, RAIL_BORDER, RAIL_CARD_BG, RAIL_CARD_HOVER, RAIL_SCRIM, READY,
    READY_BG, READY_BORDER, READY_ROW_BG, READY_ROW_BORDER, READY_ROW_HOVER, READY_TEXT, SURFACE,
    TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
#[cfg(test)]
use super::theme::SURFACE_ELEVATED;
use super::widgets::{
    automatic_native_switch, card_frame, child_at, compact_action_button, destructive_button,
    form_compact_button, form_compact_button_enabled, form_disclosure, form_menu_row,
    form_multiline_input, form_primary_button, form_secondary_button, form_segmented,
    form_select_row, form_slider_row, form_toggle_row, hline, native_status, paint_focus_ring,
    paint_focus_ring_rect, port_badge, port_status, status_dot, FormMenuRowOptions,
    FormSegmentedOptions, FormSliderOptions, FormTextInputOptions, FormToggleOptions, BUILD_NATIVE,
    COMPILE_NATIVE, RESTART_IN_NATIVE,
};
#[cfg(test)]
use super::widgets::secondary_button;

const QUICK_SLIDE_SECS: f32 = 0.14;
const RAIL_VIGNETTE_WIDTH_PT: f32 = 64.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(super) enum QuickSubview {
    #[default]
    Root,
    SaveStates,
    Display,
    Audio,
    Controls,
    Cheats,
    OnlineRoom,
}

#[derive(Debug, Default)]
pub(super) struct DrawerState {
    pub tab: DrawerTab,
    pub quick_subview: QuickSubview,
    pub quick_opened_at: Option<Instant>,
    pub focus_resume_next_frame: bool,
    pub confirm_leave_match: bool,
    pub focus_stay_next_frame: bool,
    pub leave_match_trigger_id: Option<egui::Id>,
    pub stay_button_id: Option<egui::Id>,
    pub chat_input: String,
    pub cheat_input: String,
    pub save_cards: SaveCardsState,
    pub volume_slider: Option<egui::Id>,
    /// Whether the tucked-away Advanced / Compatibility Fallback section is expanded.
    pub advanced_engine_open: bool,
}

impl DrawerState {
    pub(super) fn on_quick_opened(&mut self) {
        self.quick_subview = QuickSubview::Root;
        self.quick_opened_at = Some(Instant::now());
        self.focus_resume_next_frame = true;
        self.confirm_leave_match = false;
        self.focus_stay_next_frame = false;
        self.leave_match_trigger_id = None;
        self.stay_button_id = None;
        self.advanced_engine_open = false;
    }

    pub(super) fn open_subview(&mut self, subview: QuickSubview) {
        self.quick_subview = subview;
        self.quick_opened_at = Some(Instant::now());
        self.focus_resume_next_frame = subview == QuickSubview::Root;
        self.confirm_leave_match = false;
        self.focus_stay_next_frame = false;
        self.leave_match_trigger_id = None;
        self.stay_button_id = None;
        self.advanced_engine_open = false;
    }

    pub(super) fn return_to_quick_root(&mut self) {
        self.quick_subview = QuickSubview::Root;
        self.focus_resume_next_frame = true;
        self.confirm_leave_match = false;
        self.focus_stay_next_frame = false;
        self.leave_match_trigger_id = None;
        self.stay_button_id = None;
        self.advanced_engine_open = false;
    }

    pub(super) fn quick_wants_textures(&self) -> bool {
        self.quick_subview == QuickSubview::Display
    }

    pub(super) fn quick_wants_live_preview(&self) -> bool {
        self.quick_subview == QuickSubview::SaveStates
    }
}

/// Output flags from one overlaid Command Rail paint.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct QuickDrawerOutcome {
    pub close_quick: bool,
    pub ptt_held: bool,
}

/// Draw the overlaid `320px` Right-Edge `Esc` Command Rail (`rgba(11, 13, 18, 0.94)`,
/// `1px` left border, subtle right-edge vignette over the full-bleed live game).
pub(super) fn draw_quick_drawer(
    ui: &mut Ui,
    target_rect: Rect,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) -> QuickDrawerOutcome {
    let mut outcome = QuickDrawerOutcome::default();
    if !target_rect.is_positive() {
        return outcome;
    }

    state.volume_slider = None;
    let glyph_set = snapshot.glyph_set;
    let compact = target_rect.height() <= 620.0;
    let tight = target_rect.height() <= 500.0;

    // Short tactile slide-in when opened.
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
    let dx = (1.0 - progress) * 20.0;
    let rect = target_rect.translate(Vec2::new(dx, 0.0));

    // Subtle solid/alpha right-edge vignette immediately left of the rail (zero blur).
    paint_right_edge_vignette(ui, rect, progress);

    let alpha = (RAIL_BG.a() as f32 * progress).round() as u8;
    let fill = color_with_alpha(RAIL_SCRIM, alpha);
    let border_alpha = (RAIL_BORDER.a() as f32 * progress).round() as u8;
    let border = color_with_alpha(Color32::WHITE, border_alpha);

    ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
    ui.painter()
        .vline(rect.left() + 0.5, rect.y_range(), Stroke::new(1.0, border));

    let pad_top = if tight {
        6.0
    } else if compact {
        10.0
    } else {
        16.0
    };
    let pad_bottom = if tight {
        8.0
    } else if compact {
        10.0
    } else {
        16.0
    };
    let inner = Rect::from_min_max(
        Pos2::new(rect.left() + 14.0, rect.top() + pad_top),
        Pos2::new(rect.right() - 14.0, rect.bottom() - pad_bottom),
    );
    let mut rail = child_at(ui, inner);
    let ui = &mut rail;
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

    if state.quick_subview != QuickSubview::Root {
        draw_subview(ui, rect, inner, snapshot, state, compact, focus, commands, &mut outcome);
        return outcome;
    }

    // Reserve pinned footer for Quit to Library + menu gesture + adaptive input legend.
    let legend_parts = root_input_legend_parts(snapshot, glyph_set);
    let legend_font = font_legend();
    let legend_lines =
        wrap_dot_separated_lines(ui.painter(), &legend_parts, &legend_font, inner.width());
    let extra_legend_h = (legend_lines.len().saturating_sub(1) as f32) * 19.0;
    let footer_h = (if compact { 84.0 } else { 94.0 }) + extra_legend_h;
    let available = ui.available_rect_before_wrap();
    let split = (available.bottom() - footer_h).max(available.top());
    let body_rect = Rect::from_min_max(available.min, Pos2::new(available.right(), split));
    let footer_rect = Rect::from_min_max(Pos2::new(available.left(), split), available.max);

    let mut body = child_at(ui, body_rect);
    let mut confirm_handled_this_frame = false;
    scroll(&mut body, "fn64-esc-rail-root", |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.add_space(if tight { 0.0 } else { 2.0 });
        ui.horizontal(|ui| {
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    RichText::new(snapshot.game_title.unwrap_or("fn64"))
                        .font(if compact { font_title() } else { font_display() })
                        .color(TEXT),
                )
                .truncate(),
            );
        });
        ui.add_space(if tight {
            2.0
        } else if compact {
            4.0
        } else {
            6.0
        });
        draw_rail_engine_strip(ui, snapshot, commands);
        if let Some(room) = &snapshot.room {
            if !room.cheat_labels.is_empty() {
                ui.add_space(if tight { 3.0 } else { 6.0 });
                super::room::draw_cheats(ui, room);
            }
        }
        ui.add_space(if tight {
            5.0
        } else if compact {
            9.0
        } else {
            14.0
        });

        let focus_resume = std::mem::take(&mut state.focus_resume_next_frame);
        let (resume_id, resume_activated) =
            draw_resume_button(ui, focus_resume, glyph_set, compact, tight);
        if resume_activated && !(state.confirm_leave_match && state.focus_stay_next_frame) {
            outcome.close_quick = true;
        }

        let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOT);

        if !snapshot.in_match {
            state.confirm_leave_match = false;
            state.focus_stay_next_frame = false;
            state.leave_match_trigger_id = None;
            state.stay_button_id = None;
        }
        if state.confirm_leave_match && snapshot.in_match {
            ui.add_space(8.0);
            card_frame()
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.2, ALERT))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Leave this online match and return to Library?")
                            .font(font_label())
                            .color(TEXT),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let confirm_leave = destructive_button(ui, "Leave Match");
                        zone.register_with_rect(confirm_leave.id, confirm_leave.rect);
                        if confirm_leave.clicked() {
                            state.confirm_leave_match = false;
                            state.focus_stay_next_frame = false;
                            state.leave_match_trigger_id = None;
                            confirm_handled_this_frame = true;
                            commands.push(CouchCommand::ReturnToLibrary);
                        }
                        let stay = form_secondary_button(ui, "Stay");
                        zone.register_with_rect(stay.id, stay.rect);
                        state.stay_button_id = state.confirm_leave_match.then_some(stay.id);
                        let current_focus = ui.memory(|m| m.focused());
                        let focus_on_trigger_or_none = current_focus.is_none()
                            || current_focus == state.leave_match_trigger_id
                            || current_focus == Some(resume_id);
                        let mut stay_activated = stay.clicked();
                        if state.focus_stay_next_frame {
                            if stay.has_focus() || !focus_on_trigger_or_none {
                                state.focus_stay_next_frame = false;
                                state.leave_match_trigger_id = None;
                            } else {
                                // Transfer focus immediately to Stay and bring the prompt
                                // into view. Paint Stay's focus ring on this very first
                                // confirmation frame in directional mode and handle a
                                // rapid Confirm/Space arriving before egui commits focus
                                // (including when PendingEguiFocus re-requests the stale
                                // footer Leave Match trigger) or after a pointer->gamepad
                                // handoff.
                                stay.request_focus();
                                ui.scroll_to_rect(stay.rect, Some(egui::Align::Center));
                                if focus.input_mode() != FocusInputMode::Pointer {
                                    paint_focus_ring_rect(ui, stay.rect, FORM_RADIUS_TRACK);
                                }
                                if ui.input(|i| {
                                    i.key_pressed(egui::Key::Space)
                                        || i.key_pressed(egui::Key::Enter)
                                }) {
                                    stay_activated = true;
                                }
                            }
                        }
                        if stay_activated {
                            state.confirm_leave_match = false;
                            state.focus_stay_next_frame = false;
                            state.leave_match_trigger_id = None;
                            state.stay_button_id = None;
                            state.focus_resume_next_frame = true;
                            confirm_handled_this_frame = true;
                            ui.ctx().memory_mut(|m| {
                                if let Some(fid) = m.focused() {
                                    m.surrender_focus(fid);
                                }
                            });
                        }
                    });
                });
        } else {
            state.stay_button_id = None;
        }

        ui.add_space(if tight {
            5.0
        } else if compact {
            8.0
        } else {
            14.0
        });

        let row_gap = if tight {
            3.0
        } else if compact {
            5.0
        } else {
            8.0
        };

        if snapshot.room.is_some() {
            let (room_preview, room_dot) = root_room_preview_parts(snapshot);
            if draw_rail_menu_row_accent(
                ui,
                "Online Room",
                &room_preview,
                room_dot,
                true,
                compact,
                tight,
                &mut zone,
            ) {
                state.quick_subview = QuickSubview::OnlineRoom;
            }
            ui.add_space(row_gap);
        }

        let save_preview = root_save_preview_parts(snapshot);
        if draw_rail_menu_row(ui, "Save States", &save_preview, None, compact, tight, &mut zone) {
            state.quick_subview = QuickSubview::SaveStates;
        }
        ui.add_space(row_gap);

        let display_preview = root_display_preview_parts(snapshot);
        if draw_rail_menu_row(ui, "Display", &display_preview, None, compact, tight, &mut zone) {
            state.quick_subview = QuickSubview::Display;
        }
        ui.add_space(row_gap);

        let audio_preview = [root_audio_preview(snapshot)];
        if draw_rail_menu_row(ui, "Audio", &audio_preview, None, compact, tight, &mut zone) {
            state.quick_subview = QuickSubview::Audio;
        }
        ui.add_space(row_gap);

        let controls_preview = [root_controls_preview(snapshot)];
        if draw_rail_menu_row(
            ui,
            "Controls",
            &controls_preview,
            None,
            compact,
            tight,
            &mut zone,
        ) {
            state.quick_subview = QuickSubview::Controls;
        }
        ui.add_space(row_gap);

        let cheats_preview = [root_cheats_preview(snapshot)];
        if draw_rail_menu_row(ui, "Cheats", &cheats_preview, None, compact, tight, &mut zone) {
            state.quick_subview = QuickSubview::Cheats;
        }
        if snapshot.room.is_none() {
            ui.add_space(row_gap);
            let (room_preview, room_dot) = root_room_preview_parts(snapshot);
            if draw_rail_menu_row(
                ui,
                "Online Room",
                &room_preview,
                room_dot,
                compact,
                tight,
                &mut zone,
            ) {
                state.quick_subview = QuickSubview::OnlineRoom;
            }
        } else {
            ui.add_space(if tight {
                4.0
            } else if compact {
                7.0
            } else {
                10.0
            });
            outcome.ptt_held |= draw_rail_voice_strip(ui, snapshot, compact, &mut zone, commands);
        }

        if snapshot.visuals.instant_replay {
            ui.add_space(row_gap);
            let clip = draw_rail_action_button(ui, super::enhancements_panel::SAVE_CLIP, compact);
            zone.register(clip.id);
            if activated_by_click_or_gamepad(ui, &clip) {
                commands.push(CouchCommand::SaveInstantReplay);
            }
        }

        ui.add_space(4.0);
        focus.register_zone(zone);
    });

    // Pinned bottom footer: End Match / Quit to Library + menu gesture + adaptive input legend.
    let mut footer = child_at(ui, footer_rect);
    footer.spacing_mut().item_spacing.y = 0.0;
    hline(&footer, rect, footer.cursor().top());
    footer.add_space(if compact { 6.0 } else { 8.0 });
    let footer_label = if snapshot.in_match {
        if snapshot.room.is_some_and(|r| r.is_host) {
            "End Match"
        } else {
            "Leave Match"
        }
    } else {
        "Quit to Library"
    };
    let footer_action_enabled =
        !(state.confirm_leave_match && snapshot.in_match) && !confirm_handled_this_frame;
    let quit = draw_rail_action_button_enabled(&mut footer, footer_label, compact, footer_action_enabled);
    if footer_action_enabled && activated_by_click_or_gamepad(&footer, &quit) {
        if snapshot.in_match {
            state.confirm_leave_match = true;
            state.focus_stay_next_frame = true;
            state.leave_match_trigger_id = Some(quit.id);
            quit.surrender_focus();
            footer.ctx().request_repaint();
        } else {
            commands.push(CouchCommand::ReturnToLibrary);
        }
    }
    footer.add_space(if compact { 5.0 } else { 6.0 });
    let menu_hint = [format!("Menu: {}", glyph_set.menu_open_gesture())];
    let (menu_rect, _) = footer.allocate_exact_size(
        Vec2::new(footer.available_width(), 18.0),
        Sense::hover(),
    );
    paint_dot_separated_text_bounded(
        footer.painter(),
        menu_rect.center(),
        Align2::CENTER_CENTER,
        &menu_hint,
        legend_font.clone(),
        TEXT_SECONDARY,
        menu_rect.width(),
    );
    footer.add_space(if compact { 3.0 } else { 4.0 });
    let legend_h = 19.0 * (legend_lines.len().max(1) as f32);
    let (legend_rect, _) = footer.allocate_exact_size(
        Vec2::new(footer.available_width(), legend_h),
        Sense::hover(),
    );
    let line_h = legend_rect.height() / (legend_lines.len().max(1) as f32);
    for (idx, line_parts) in legend_lines.iter().enumerate() {
        let cy = legend_rect.top() + line_h * (idx as f32 + 0.5);
        paint_dot_separated_text_bounded(
            footer.painter(),
            Pos2::new(legend_rect.center().x, cy),
            Align2::CENTER_CENTER,
            line_parts,
            legend_font.clone(),
            TEXT_MUTED,
            legend_rect.width(),
        );
    }

    outcome
}

fn paint_right_edge_vignette(ui: &Ui, rail_rect: Rect, progress: f32) {
    let strips = 12usize;
    let total_w = RAIL_VIGNETTE_WIDTH_PT.min(rail_rect.left().max(0.0));
    if total_w <= 1.0 {
        return;
    }
    let strip_w = total_w / strips as f32;
    let painter = ui.painter();
    for i in 0..strips {
        let t = (i + 1) as f32 / strips as f32;
        let alpha = (t * t * 108.0 * progress).round() as u8;
        if alpha == 0 {
            continue;
        }
        let x0 = rail_rect.left() - total_w + i as f32 * strip_w;
        let x1 = (x0 + strip_w + 0.5).min(rail_rect.left());
        let strip = Rect::from_min_max(
            Pos2::new(x0, rail_rect.top()),
            Pos2::new(x1, rail_rect.bottom()),
        );
        painter.rect_filled(
            strip,
            CornerRadius::ZERO,
            color_with_alpha(RAIL_SCRIM, alpha),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_subview(
    ui: &mut Ui,
    rail_rect: Rect,
    inner: Rect,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    compact: bool,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
    outcome: &mut QuickDrawerOutcome,
) {
    let glyph_set = snapshot.glyph_set;
    let is_display = state.quick_subview == QuickSubview::Display;
    draw_rail_subview_header(ui, snapshot, state, commands);
    ui.add_space(if compact { 6.0 } else { 10.0 });
    hline(ui, rail_rect, ui.cursor().top());
    ui.add_space(if compact { 8.0 } else { 12.0 });

    let available = ui.available_rect_before_wrap();
    let footer_height = if is_display {
        if compact { 64.0 } else { 72.0 }
    } else if compact {
        30.0
    } else {
        34.0
    };
    let (body_rect, footer_rect) = available.split_top_bottom_at_y(
        (available.bottom() - footer_height).max(available.top()),
    );
    let mut body = child_at(ui, body_rect);
    scroll(
        &mut body,
        ("fn64-esc-rail-subview", state.quick_subview),
        |ui| match state.quick_subview {
        QuickSubview::Root => {}
        QuickSubview::SaveStates => {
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
            draw_display_subview(
                ui,
                snapshot,
                compact,
                &mut state.advanced_engine_open,
                &mut zone,
                commands,
                outcome,
            );
            focus.register_zone(zone);
        }
        QuickSubview::Audio => {
            let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
            outcome.ptt_held = draw_audio_subview(ui, snapshot, state, &mut zone, commands);
            focus.register_zone(zone);
        }
        QuickSubview::Controls => {
            super::controller_panel::draw_with_focus(ui, snapshot, commands, focus);
        }
        QuickSubview::Cheats => {
            draw_cheats_subview(ui, snapshot, &mut state.cheat_input, commands);
        }
        QuickSubview::OnlineRoom => {
            outcome.ptt_held = draw_online_room_subview(ui, snapshot, state, focus, commands);
        }
    });

    let _ = inner;
    if footer_rect.is_positive() {
        let mut footer = child_at(ui, footer_rect);
        footer.spacing_mut().item_spacing.y = 0.0;
        if is_display {
            hline(&footer, rail_rect, footer.cursor().top());
            footer.add_space(if compact { 6.0 } else { 8.0 });
            draw_display_live_readout_card(&mut footer, snapshot, compact);
            footer.add_space(if compact { 4.0 } else { 6.0 });
            let back_cap = glyph_set.cap_label(UiAction::Back);
            let parts = [format!("{back_cap} Back"), "Changes apply live".to_owned()];
            let (legend_rect, _) = footer.allocate_exact_size(
                Vec2::new(footer.available_width(), 20.0),
                Sense::hover(),
            );
            paint_dot_separated_text(
                footer.painter(),
                legend_rect.center(),
                Align2::CENTER_CENTER,
                &parts,
                font_legend(),
                TEXT_MUTED,
            );
        } else {
            hline(&footer, rail_rect, footer.cursor().top());
            footer.add_space(6.0);
            let back_cap = glyph_set.cap_label(UiAction::Back);
            let parts: Vec<String> = if glyph_set.is_gamepad() {
                let select_cap = glyph_set.cap_label(UiAction::Select);
                vec![format!("{select_cap} Select"), format!("{back_cap} Back")]
            } else {
                vec![format!("{back_cap} Back")]
            };
            let (legend_rect, _) = footer.allocate_exact_size(
                Vec2::new(footer.available_width(), 20.0),
                Sense::hover(),
            );
            paint_dot_separated_text(
                footer.painter(),
                legend_rect.center(),
                Align2::CENTER_CENTER,
                &parts,
                font_legend(),
                TEXT_MUTED,
            );
        }
    }
}

/// Greedily wrap dot-separated segments onto multiple lines so long online
/// bindings (e.g. `R-Shift Push-to-Talk`) never clip horizontally in a 320 pt rail.
fn wrap_dot_separated_lines(
    painter: &egui::Painter,
    parts: &[String],
    font: &egui::FontId,
    max_width: f32,
) -> Vec<Vec<String>> {
    if parts.is_empty() {
        return Vec::new();
    }
    let dot_gap = 12.0;
    let limit = max_width.max(40.0);
    let mut lines: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut current_w = 0.0f32;
    for part in parts {
        let w = painter
            .layout_no_wrap(part.clone(), font.clone(), TEXT_MUTED)
            .size()
            .x;
        let needed = if current.is_empty() { w } else { dot_gap + w };
        if !current.is_empty() && current_w + needed > limit {
            lines.push(std::mem::take(&mut current));
            current.push(part.clone());
            current_w = w;
        } else {
            current.push(part.clone());
            current_w += needed;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Paint one or more text segments separated by crisp `1.25px` vector dots,
/// clamping single oversized segments to `max_width` so text never overflows.
fn paint_dot_separated_text_bounded(
    painter: &egui::Painter,
    anchor: Pos2,
    align: Align2,
    parts: &[String],
    font: egui::FontId,
    color: Color32,
    max_width: f32,
) -> f32 {
    if parts.is_empty() {
        return 0.0;
    }
    let limit = max_width.max(24.0);
    let galleys: Vec<_> = parts
        .iter()
        .map(|p| {
            let mut job = egui::text::LayoutJob::simple_singleline(p.clone(), font.clone(), color);
            job.wrap = egui::text::TextWrapping::truncate_at_width(limit);
            painter.layout_job(job)
        })
        .collect();
    let dot_gap = 12.0;
    let total_w: f32 = galleys.iter().map(|g| g.size().x).sum::<f32>()
        + dot_gap * (galleys.len().saturating_sub(1) as f32);
    let max_h = galleys
        .iter()
        .map(|g| g.size().y)
        .fold(0.0f32, f32::max);
    let start_x = match align.x() {
        egui::Align::Min => anchor.x,
        egui::Align::Center => anchor.x - total_w * 0.5,
        egui::Align::Max => anchor.x - total_w,
    };
    let center_y = match align.y() {
        egui::Align::Min => anchor.y + max_h * 0.5,
        egui::Align::Center => anchor.y,
        egui::Align::Max => anchor.y - max_h * 0.5,
    };
    let mut x = start_x;
    for (idx, galley) in galleys.into_iter().enumerate() {
        let w = galley.size().x;
        let h = galley.size().y;
        painter.galley(Pos2::new(x, center_y - h * 0.5), galley, color);
        x += w;
        if idx + 1 < parts.len() {
            painter.circle_filled(Pos2::new(x + dot_gap * 0.5, center_y), 1.3, color);
            x += dot_gap;
        }
    }
    total_w
}

/// Paint one or more text segments separated by crisp `1.25px` vector dots
/// (zero Unicode middot characters in text galleys).
fn paint_dot_separated_text(
    painter: &egui::Painter,
    anchor: Pos2,
    align: Align2,
    parts: &[String],
    font: egui::FontId,
    color: Color32,
) -> f32 {
    if parts.is_empty() {
        return 0.0;
    }
    let galleys: Vec<_> = parts
        .iter()
        .map(|p| painter.layout_no_wrap(p.clone(), font.clone(), color))
        .collect();
    let dot_gap = 12.0;
    let total_w: f32 = galleys.iter().map(|g| g.size().x).sum::<f32>()
        + dot_gap * (galleys.len().saturating_sub(1) as f32);
    let max_h = galleys
        .iter()
        .map(|g| g.size().y)
        .fold(0.0f32, f32::max);
    let start_x = match align.x() {
        egui::Align::Min => anchor.x,
        egui::Align::Center => anchor.x - total_w * 0.5,
        egui::Align::Max => anchor.x - total_w,
    };
    let center_y = match align.y() {
        egui::Align::Min => anchor.y + max_h * 0.5,
        egui::Align::Center => anchor.y,
        egui::Align::Max => anchor.y - max_h * 0.5,
    };
    let mut x = start_x;
    for (idx, galley) in galleys.into_iter().enumerate() {
        let w = galley.size().x;
        let h = galley.size().y;
        painter.galley(Pos2::new(x, center_y - h * 0.5), galley, color);
        x += w;
        if idx + 1 < parts.len() {
            painter.circle_filled(Pos2::new(x + dot_gap * 0.5, center_y), 1.3, color);
            x += dot_gap;
        }
    }
    total_w
}

fn draw_rail_engine_strip(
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
    let live_fps = snapshot
        .live_stats
        .and_then(|s| s.present_fps)
        .or(snapshot.fps)
        .filter(|v| v.is_finite() && *v > 0.0);
    let mut pill_parts = vec![pill.label.clone()];
    match (pill.tone, live_fps) {
        (EnginePillTone::Native, Some(fps)) => pill_parts.push(format!("{fps:.0} FPS")),
        (EnginePillTone::InstantPlay, Some(fps)) if !snapshot.native.is_ready() => {
            pill_parts.push(format!("{fps:.0} FPS"));
        }
        _ => {}
    }
    let (dot_color, bg_fill, stroke_color, text_color) = match pill.tone {
        EnginePillTone::Native => (READY, READY_BG, READY_BORDER, READY_TEXT),
        EnginePillTone::Building => (BUILDING, BUILDING_BG, BUILDING_BORDER, TEXT),
        EnginePillTone::Failed => (ALERT, ALERT_BG, ALERT_BORDER_STRONG, ALERT),
        EnginePillTone::InstantPlay => (TEXT_MUTED, RAIL_CARD_BG, HAIRLINE_STRONG, TEXT_SECONDARY),
    };
    ui.horizontal_wrapped(|ui| {
        ui.add_space(2.0);
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.spacing_mut().item_spacing.y = 4.0;
        let resp = egui::Frame::new()
            .fill(bg_fill)
            .stroke(Stroke::new(1.0, stroke_color))
            .corner_radius(CornerRadius::same(RADIUS_LG))
            .inner_margin(egui::Margin::symmetric(9, 3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    status_dot(ui, dot_color);
                    let font = font_caption_mono();
                    let text_w: f32 = pill_parts
                        .iter()
                        .map(|p| {
                            ui.painter()
                                .layout_no_wrap(p.clone(), font.clone(), text_color)
                                .size()
                                .x
                        })
                        .sum::<f32>()
                        + 12.0 * (pill_parts.len().saturating_sub(1) as f32);
                    let (trect, _) =
                        ui.allocate_exact_size(Vec2::new(text_w.ceil(), 16.0), Sense::hover());
                    paint_dot_separated_text(
                        ui.painter(),
                        Pos2::new(trect.left(), trect.center().y),
                        Align2::LEFT_CENTER,
                        &pill_parts,
                        font,
                        text_color,
                    );
                });
            })
            .response;
        if let Some(detail) = pill.detail.as_deref() {
            let _ = resp.on_hover_text(detail);
        }
        if let Some(link) = snapshot.room.and_then(|room| room.link) {
            egui::Frame::new()
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(RADIUS_LG))
                .inner_margin(egui::Margin::symmetric(9, 3))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("Delay {} ms", link.delay_ms))
                            .font(font_caption_mono())
                            .color(TEXT_SECONDARY),
                    );
                });
        }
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
                .font(font_caption())
                .color(TEXT_MUTED),
        );
    } else if let Some(note) = pill.detail.as_deref() {
        let color = if pill.tone == EnginePillTone::Failed {
            ALERT
        } else {
            TEXT_MUTED
        };
        ui.label(RichText::new(note).font(font_caption()).color(color));
    }
}

fn draw_rail_subview_header(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    commands: &mut Vec<CouchCommand>,
) {
    let title = match state.quick_subview {
        QuickSubview::Root => "",
        QuickSubview::SaveStates => "Save States",
        QuickSubview::Display => "Display",
        QuickSubview::Audio => "Audio",
        QuickSubview::Controls => "Controls",
        QuickSubview::Cheats => "Cheats",
        QuickSubview::OnlineRoom => "Online Room",
    };
    ui.horizontal(|ui| {
        let back_size = Vec2::new((ui.available_width() - 64.0).max(120.0), 32.0);
        let (rect, response) = ui.allocate_exact_size(back_size, Sense::CLICK | Sense::FOCUSABLE);
        if response.hovered() || response.has_focus() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(FORM_RADIUS_PILL), RAIL_CARD_HOVER);
        }
        paint_focus_ring(ui, &response);
        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 10.0, rect.center().y),
            Vec2::splat(16.0),
        );
        paint_icon(ui.painter(), icon_rect, Icon::ArrowLeft, TEXT);
        ui.painter().text(
            Pos2::new(icon_rect.right() + 8.0, rect.center().y),
            Align2::LEFT_CENTER,
            title,
            font_title(),
            TEXT,
        );
        if activated_by_click_or_gamepad(ui, &response) {
            state.return_to_quick_root();
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if state.quick_subview == QuickSubview::Display {
                let reset = ui.add(
                    egui::Button::new(
                        RichText::new("Reset")
                            .font(font_caption_medium())
                            .color(TEXT_SECONDARY),
                    )
                    .frame(false),
                );
                paint_focus_ring(ui, &reset);
                if reset.clicked() {
                    if snapshot.can_restore {
                        commands.push(CouchCommand::RestorePreset);
                    } else {
                        commands.push(CouchCommand::ApplyPreset(VisualPreset::CrispHd));
                    }
                }
            } else if state.quick_subview == QuickSubview::SaveStates
                && !snapshot.glyph_set.is_gamepad()
            {
                if let Some(states) = snapshot
                    .save_states
                    .as_ref()
                    .filter(|s| matches!(s.availability, SaveStatesAvailability::Available))
                {
                    if let (Some(save), Some(load)) =
                        (states.bindings.save_key, states.bindings.load_key)
                    {
                        ui.label(
                            RichText::new(format!("{save} / {load}"))
                                .font(font_caption_mono())
                                .color(TEXT_MUTED),
                        );
                    }
                }
            }
        });
    });
}

fn activated_by_click_or_gamepad(ui: &Ui, response: &egui::Response) -> bool {
    response.clicked()
        || (response.has_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)))
}

fn draw_resume_button(
    ui: &mut Ui,
    request_focus: bool,
    glyph_set: InputGlyphSet,
    compact: bool,
    tight: bool,
) -> (egui::Id, bool) {
    let height = if tight {
        32.0
    } else if compact {
        34.0
    } else {
        42.0
    };
    let outer_pad = if tight { 1.0 } else { 2.0 };
    let (outer, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), height + outer_pad * 2.0),
        Sense::hover(),
    );
    let rect = outer.shrink2(Vec2::new(2.0, outer_pad));
    let response = ui.interact(
        rect,
        ui.make_persistent_id("fn64-esc-rail-resume"),
        Sense::CLICK | Sense::FOCUSABLE,
    );
    if request_focus {
        response.request_focus();
    }
    let fill = if response.hovered() || response.has_focus() {
        Color32::WHITE
    } else {
        CTA_BG
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(FORM_RADIUS_TRACK), fill);
    paint_focus_ring(ui, &response);
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 20.0, rect.center().y),
        Vec2::splat(11.0),
    );
    paint_icon(ui.painter(), icon_rect, Icon::Play, CTA_FG);
    ui.painter().text(
        Pos2::new(rect.left() + 34.0, rect.center().y),
        Align2::LEFT_CENTER,
        "Resume",
        font_body_semibold(),
        CTA_FG,
    );

    // Single-device-pure Back/Resume keycap badge on the right edge (Esc on KB, B/Circle on pad).
    let cap_label = glyph_set.cap_label(UiAction::Back);
    let cap_galley = ui.painter().layout_no_wrap(
        cap_label.to_owned(),
        font_caption_mono(),
        CTA_BADGE_TEXT,
    );
    let badge_w = (cap_galley.size().x + 14.0).max(28.0);
    let badge = Rect::from_center_size(
        Pos2::new(rect.right() - 10.0 - badge_w * 0.5, rect.center().y),
        Vec2::new(badge_w, 22.0),
    );
    let badge_radius = if glyph_set.is_gamepad() {
        RADIUS_PILL
    } else {
        RADIUS_XS
    };
    ui.painter().rect(
        badge,
        CornerRadius::same(badge_radius),
        CTA_BADGE_BG,
        Stroke::new(1.0, CTA_BADGE_BORDER),
        StrokeKind::Inside,
    );
    let cap_pos = Align2::CENTER_CENTER.align_size_within_rect(cap_galley.size(), badge);
    ui.painter().galley(cap_pos.min, cap_galley, CTA_BADGE_TEXT);
    (response.id, activated_by_click_or_gamepad(ui, &response))
}

fn draw_rail_menu_row(
    ui: &mut Ui,
    title: &str,
    preview_parts: &[String],
    dot: Option<Color32>,
    compact: bool,
    tight: bool,
    zone: &mut FocusZone,
) -> bool {
    draw_rail_menu_row_accent(ui, title, preview_parts, dot, false, compact, tight, zone)
}

#[allow(clippy::too_many_arguments)]
fn draw_rail_menu_row_accent(
    ui: &mut Ui,
    title: &str,
    preview_parts: &[String],
    dot: Option<Color32>,
    emerald_accent: bool,
    compact: bool,
    tight: bool,
    zone: &mut FocusZone,
) -> bool {
    let height = if tight {
        32.0
    } else if compact {
        34.0
    } else {
        44.0
    };
    let (outer, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    let rect = outer.shrink2(Vec2::new(2.0, 0.0));
    let response = ui.interact(
        rect,
        ui.make_persistent_id(("fn64-rail-row", title)),
        Sense::CLICK | Sense::FOCUSABLE,
    );
    zone.register_enabled_with_rect(response.id, true, rect);
    let fill = if emerald_accent {
        if response.hovered() || response.has_focus() {
            READY_ROW_HOVER
        } else {
            READY_ROW_BG
        }
    } else if response.hovered() || response.has_focus() {
        RAIL_CARD_HOVER
    } else {
        RAIL_CARD_BG
    };
    let stroke = if response.has_focus() {
        focus_ring_stroke(current_ui_scale_mode(ui.ctx()))
    } else if emerald_accent {
        Stroke::new(1.0, READY_ROW_BORDER)
    } else if response.hovered() {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(FORM_RADIUS_TRACK),
        fill,
        stroke,
        StrokeKind::Inside,
    );

    let title_x = if emerald_accent && dot.is_some() {
        ui.painter().circle_filled(
            Pos2::new(rect.left() + 14.0, rect.center().y),
            3.2,
            dot.unwrap_or(READY),
        );
        rect.left() + 25.0
    } else {
        rect.left() + 14.0
    };

    let chev = Rect::from_center_size(
        Pos2::new(rect.right() - 14.0, rect.center().y),
        Vec2::splat(11.0),
    );
    paint_icon(ui.painter(), chev, Icon::ChevronRight, TEXT_MUTED);

    let preview_right = chev.left() - 6.0;
    let preview_w = paint_dot_separated_text(
        ui.painter(),
        Pos2::new(preview_right, rect.center().y),
        Align2::RIGHT_CENTER,
        preview_parts,
        if emerald_accent {
            font_caption_mono()
        } else {
            font_caption()
        },
        if emerald_accent {
            READY_TEXT
        } else {
            TEXT_MUTED
        },
    );
    let mut right_edge = preview_right - preview_w;
    if !emerald_accent {
        if let Some(dot_color) = dot {
            ui.painter().circle_filled(
                Pos2::new(right_edge - 8.0, rect.center().y),
                3.0,
                dot_color,
            );
            right_edge -= 14.0;
        }
    }
    let title_max_w = (right_edge - title_x - 10.0).max(24.0);
    let mut title_job = egui::text::LayoutJob::simple_singleline(
        title.to_owned(),
        font_label(),
        TEXT,
    );
    title_job.wrap = egui::text::TextWrapping::truncate_at_width(title_max_w);
    let title_galley = ui.painter().layout_job(title_job);
    ui.painter().galley(
        Pos2::new(title_x, rect.center().y - title_galley.size().y * 0.5),
        title_galley,
        TEXT,
    );

    activated_by_click_or_gamepad(ui, &response)
}

fn draw_rail_action_button(ui: &mut Ui, label: &str, compact: bool) -> egui::Response {
    draw_rail_action_button_enabled(ui, label, compact, true)
}

fn draw_rail_action_button_enabled(
    ui: &mut Ui,
    label: &str,
    compact: bool,
    enabled: bool,
) -> egui::Response {
    let height = if compact { 32.0 } else { 38.0 };
    let (outer, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    let rect = outer.shrink2(Vec2::new(2.0, 0.0));
    let sense = if enabled {
        Sense::CLICK | Sense::FOCUSABLE
    } else {
        Sense::hover()
    };
    let response = ui.interact(rect, ui.make_persistent_id(("fn64-rail-action", label)), sense);
    let fill = if !enabled {
        SURFACE
    } else if response.hovered() || response.has_focus() {
        RAIL_CARD_HOVER
    } else {
        RAIL_CARD_BG
    };
    let stroke = if !enabled {
        Stroke::new(1.0, HAIRLINE)
    } else if response.has_focus() {
        focus_ring_stroke(current_ui_scale_mode(ui.ctx()))
    } else {
        Stroke::new(1.0, HAIRLINE_STRONG)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(FORM_RADIUS_TRACK),
        fill,
        stroke,
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_label(),
        if enabled { TEXT } else { TEXT_MUTED },
    );
    response
}

fn root_save_preview_parts(snapshot: &GameSnapshot<'_>) -> Vec<String> {
    let Some(states) = snapshot.save_states.as_ref() else {
        return vec!["Unavailable".to_owned()];
    };
    if !matches!(states.availability, SaveStatesAvailability::Available) {
        return vec!["Unavailable".to_owned()];
    }
    let active = states.active;
    match states.cards[active.index()] {
        SlotCardState::Filled { relative_time, .. } => {
            vec![format!("Slot {}", active.label()), relative_time.to_owned()]
        }
        SlotCardState::Loading { status, .. } => vec![status.to_owned()],
        SlotCardState::Empty => vec![format!("Slot {} Empty", active.label())],
        SlotCardState::Unavailable { .. } => vec!["Unavailable".to_owned()],
    }
}

fn root_display_preview_parts(snapshot: &GameSnapshot<'_>) -> Vec<String> {
    let enh = super::enhancements_panel::effective_enhancements(snapshot);
    let preset = if enh.studio_monitor_crt || snapshot.visuals.filter == ViewFilter::StudioMonitorCrt
    {
        "CRT"
    } else if enh.remaster_lighting {
        "Remaster"
    } else if snapshot.visuals.resolution != InternalResolution::Original {
        "Crisp HD"
    } else {
        "Authentic"
    };
    let aspect = match snapshot.visuals.aspect {
        GameAspect::FourThree => "4:3",
        GameAspect::Wide16x9 => "16:9",
        GameAspect::Ultra21x9 => "21:9",
        GameAspect::Fill => "Fill",
    };
    vec![preset.to_owned(), aspect.to_owned()]
}

fn root_audio_preview(snapshot: &GameSnapshot<'_>) -> String {
    match snapshot.game_audio {
        Some(audio) if audio.muted => "Muted".to_owned(),
        Some(audio) => format!("{}%", audio.volume_percent),
        None => "Unavailable".to_owned(),
    }
}

fn root_controls_preview(snapshot: &GameSnapshot<'_>) -> String {
    if let Some(studio) = snapshot.controller_studio {
        let name = studio.pad_preview.device_name.trim();
        if !name.is_empty() {
            return format!("P{} {}", studio.active_port(), short_label(name, 14));
        }
        return format!("P{} {}", studio.active_port(), studio.active_preset.label());
    }
    if let Some(acc) = &snapshot.accessories {
        if let Some(name) = acc.ports[0].device_name.filter(|s| !s.is_empty()) {
            return format!("P1 {}", short_label(name, 14));
        }
        return format!("P1 {}", acc.active_p1.label());
    }
    "P1 Keyboard".to_owned()
}

fn short_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let prefix: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{prefix}...")
    }
}

fn root_cheats_preview(snapshot: &GameSnapshot<'_>) -> String {
    if let Some(room) = &snapshot.room {
        if !room.cheat_labels.is_empty() {
            return format!("Host ({})", room.cheat_labels.len());
        }
        return "Disabled".to_owned();
    }
    if snapshot.in_match {
        return "Disabled".to_owned();
    }
    match snapshot.offline_cheats {
        Some(cheats) => {
            let active = cheats.entries.iter().filter(|e| e.enabled).count();
            if active > 0 {
                format!("{active} Active")
            } else {
                "Off".to_owned()
            }
        }
        None => "Off".to_owned(),
    }
}

fn root_room_preview_parts(snapshot: &GameSnapshot<'_>) -> (Vec<String>, Option<Color32>) {
    match &snapshot.room {
        Some(room) => {
            let seated = room.members.iter().filter(|m| m.seat.is_some()).count();
            let mut parts = vec![room.code.to_owned(), format!("{seated}/4")];
            let ping = room
                .link
                .map(|l| l.ping_ms)
                .or_else(|| room.members.iter().filter_map(|m| m.ping_ms).max());
            if let Some(ms) = ping.filter(|&ms| ms > 0) {
                parts.push(format!("{ms} ms"));
            }
            (parts, Some(READY))
        }
        None if snapshot.standalone_mode => (vec!["Offline".to_owned()], None),
        None => (vec!["Solo".to_owned()], None),
    }
}

fn root_input_legend_parts(snapshot: &GameSnapshot<'_>, glyph_set: InputGlyphSet) -> Vec<String> {
    if glyph_set.is_gamepad() {
        let select = glyph_set.cap_label(UiAction::Select);
        let back = glyph_set.cap_label(UiAction::Back);
        return vec![format!("{select} Select"), format!("{back} Resume")];
    }
    let mut parts = vec!["Esc Resume".to_owned()];
    let save_states_available = snapshot
        .save_states
        .as_ref()
        .is_some_and(|s| matches!(s.availability, SaveStatesAvailability::Available));
    if snapshot.room.is_some() && (snapshot.in_match || !save_states_available) {
        if let Some(chat_key) = snapshot
            .quick_chat_key_label
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("off"))
        {
            parts.push(format!("{chat_key} Quick Chat"));
        }
        if let Some(ptt) = snapshot
            .controls
            .map(|c| c.ptt_key_label)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("off"))
        {
            parts.push(format!("{ptt} Push-to-Talk"));
        }
        return parts;
    }
    if let Some(states) = snapshot
        .save_states
        .as_ref()
        .filter(|s| matches!(s.availability, SaveStatesAvailability::Available))
    {
        if let Some(save) = states.bindings.save_key {
            parts.push(format!("{save} Save"));
        }
        if let Some(load) = states.bindings.load_key {
            parts.push(format!("{load} Load"));
        }
    }
    parts
}

fn draw_display_subview(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    compact: bool,
    advanced_engine_open: &mut bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
    outcome: &mut QuickDrawerOutcome,
) {
    let enh = super::enhancements_panel::effective_enhancements(snapshot);
    let gap = if compact { 8.0 } else { 14.0 };

    // 1. Visual Preset: Authentic / Crisp HD / Remaster
    let active_preset = if enh.remaster_lighting {
        VisualPreset::Remaster
    } else if snapshot.visuals.resolution != InternalResolution::Original {
        VisualPreset::CrispHd
    } else {
        VisualPreset::Original
    };
    rail_field_label(ui, "Visual Preset");
    if let Some(preset) = form_segmented(
        ui,
        "rail-visual-preset",
        active_preset,
        &[
            (VisualPreset::Original, "Authentic"),
            (VisualPreset::CrispHd, "Crisp HD"),
            (VisualPreset::Remaster, "Remaster"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        Some(zone),
    ) {
        commands.push(CouchCommand::ApplyPreset(preset));
    }
    if let Some(msg) = snapshot.preset_message {
        ui.add_space(4.0);
        ui.label(RichText::new(msg).font(font_caption()).color(TEXT_MUTED));
    }

    ui.add_space(gap);

    // 2. Resolution: 1x / 2x / 4x
    let active_res = match snapshot.visuals.resolution {
        InternalResolution::Original => InternalResolution::Original,
        InternalResolution::Double => InternalResolution::Double,
        InternalResolution::Quadruple => InternalResolution::Quadruple,
        InternalResolution::Auto => match snapshot.visuals.resolved_scale {
            Some(1) => InternalResolution::Original,
            Some(4) => InternalResolution::Quadruple,
            _ => InternalResolution::Double,
        },
    };
    rail_field_label(ui, "Resolution");
    if let Some(res) = form_segmented(
        ui,
        "rail-resolution",
        active_res,
        &[
            (InternalResolution::Original, "1x"),
            (InternalResolution::Double, "2x"),
            (InternalResolution::Quadruple, "4x"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        Some(zone),
    ) {
        commands.push(CouchCommand::SetResolution(res));
    }

    ui.add_space(gap);

    // 3. Aspect Ratio: 4:3 / 16:9
    let active_aspect = match snapshot.visuals.aspect {
        GameAspect::Wide16x9 | GameAspect::Ultra21x9 => GameAspect::Wide16x9,
        GameAspect::FourThree | GameAspect::Fill => GameAspect::FourThree,
    };
    rail_field_label(ui, "Aspect Ratio");
    if let Some(aspect) = form_segmented(
        ui,
        "rail-aspect",
        active_aspect,
        &[
            (GameAspect::FourThree, "4:3"),
            (GameAspect::Wide16x9, "16:9"),
        ],
        FormSegmentedOptions::full_width()
            .with_height(30.0)
            .with_enabled(enh.widescreen.is_available())
            .with_disabled_reason(enh.widescreen.reason()),
        Some(zone),
    ) {
        commands.push(CouchCommand::SetAspect(aspect));
    }

    ui.add_space(gap);

    // 4. Anti-Aliasing: Off / 4x MSAA
    rail_field_label(ui, "Anti-Aliasing");
    if let Some(msaa) = form_segmented(
        ui,
        "rail-msaa",
        snapshot.visuals.msaa,
        &[
            (crate::MsaaMode::Off, "Off"),
            (crate::MsaaMode::X4, "4x MSAA"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        Some(zone),
    ) {
        commands.push(CouchCommand::SetMsaa(msaa));
    }

    ui.add_space(gap + 2.0);

    // 5. CRT Filter toggle card (shared form_toggle_row)
    let crt_on = matches!(
        snapshot.visuals.filter,
        ViewFilter::StudioMonitorCrt | ViewFilter::CrtScanlines | ViewFilter::ApertureGrille
    ) || enh.studio_monitor_crt;
    let crt_avail = enh.studio_monitor_crt_availability;
    if let Some(next) = form_toggle_row(
        ui,
        "rail-crt-filter",
        "CRT Filter",
        crt_on,
        FormToggleOptions::default()
            .with_status_text(Some(if crt_on { "On" } else { "Off" }))
            .with_enabled(crt_avail.is_available())
            .with_disabled_reason(crt_avail.reason()),
        Some(zone),
    ) {
        commands.push(CouchCommand::SetFilter(if next {
            ViewFilter::StudioMonitorCrt
        } else {
            ViewFilter::Clean
        }));
    }

    ui.add_space(if compact { 6.0 } else { 8.0 });

    // 6. Widescreen HUD / Solo Crop toggle card (Presentation-only: stays available in-match).
    let crop = snapshot.visuals.solo_screen_crop;
    let crop_active = crop != crate::settings::SoloScreenCrop::Off;
    let crop_enabled = snapshot
        .enhancements
        .is_none_or(|state| state.solo_screen_crop_availability.is_available());
    let crop_reason = snapshot
        .enhancements
        .and_then(|state| state.solo_screen_crop_availability.reason());
    let crop_state_label = if crop_active { "Auto" } else { "Off" };
    if let Some(_next) = form_toggle_row(
        ui,
        "rail-solo-crop-toggle",
        "Widescreen HUD / Solo Crop",
        crop_active,
        FormToggleOptions::default()
            .with_status_text(Some(crop_state_label))
            .with_enabled(crop_enabled)
            .with_disabled_reason(crop_reason),
        Some(zone),
    ) {
        commands.push(CouchCommand::ToggleSoloScreenCrop);
    }

    ui.add_space(if compact { 8.0 } else { 14.0 });

    // Quiet collapsed disclosure for power-user display/texture/engine tools.
    // Calls draw_advanced_with_focus so Look Preset, Resolution, Widescreen,
    // and CRT are never duplicated below the primary Display rail.
    let _ = form_disclosure(
        ui,
        "fn64-rail-display-advanced",
        "More Display, Textures & Engine",
        None,
        false,
        Some(zone),
        |ui, inner_zone| {
            let mut z = inner_zone;
            ui.spacing_mut().item_spacing.y = 6.0;
            if crop_active {
                let crop_choices: Vec<(crate::settings::SoloScreenCrop, &str)> =
                    crate::settings::SoloScreenCrop::ALL
                        .iter()
                        .map(|&mode| (mode, mode.label()))
                        .collect();
                if let Some(mode) = form_select_row(
                    ui,
                    "rail-solo-screen-crop",
                    crop,
                    &crop_choices,
                    true,
                    z.as_deref_mut(),
                ) {
                    commands.push(CouchCommand::SetSoloScreenCrop(mode));
                }
                ui.add_space(4.0);
            }
            if let Some(z_ref) = z.as_deref_mut() {
                super::enhancements_panel::draw_advanced_with_focus(ui, snapshot, z_ref, commands);
            }
            ui.add_space(6.0);
            draw_textures_section(ui, snapshot, z.as_deref_mut(), commands);
            ui.add_space(6.0);
            draw_export_tab(
                ui,
                snapshot,
                advanced_engine_open,
                z.as_deref_mut(),
                commands,
            );
            if crate::overlay::diagnostic_action(ui, snapshot.diagnostics) {
                commands.push(CouchCommand::ExportDiagnosticZip);
            }
            ui.add_space(6.0);
            let full_settings = form_secondary_button(ui, "Open Full Settings");
            if let Some(z_ref) = z {
                z_ref.register_with_rect(full_settings.id, full_settings.rect);
            }
            if full_settings.clicked() {
                outcome.close_quick = true;
                commands.push(CouchCommand::OpenAdvancedSettings);
            }
        },
    );
}

fn rail_field_label(ui: &mut Ui, label: &str) {
    ui.label(
        RichText::new(label)
            .font(font_caption_medium())
            .color(TEXT_SECONDARY),
    );
    ui.add_space(5.0);
}

fn draw_display_live_readout_card(ui: &mut Ui, snapshot: &GameSnapshot<'_>, compact: bool) {
    let raster = snapshot
        .visuals
        .predicted_raster
        .or_else(|| snapshot.live_stats.and_then(|s| s.predicted_raster))
        .unwrap_or(match snapshot.visuals.resolution {
            InternalResolution::Original => (320, 240),
            InternalResolution::Double => (640, 480),
            InternalResolution::Quadruple => (1280, 960),
            InternalResolution::Auto => match snapshot.visuals.resolved_scale {
                Some(4) => (1280, 960),
                Some(1) => (320, 240),
                _ => (640, 480),
            },
        });
    let fps_str = snapshot
        .live_stats
        .and_then(|s| s.present_fps)
        .or(snapshot.fps)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or_else(|| "-- FPS".to_owned(), |v| format!("{v:.1} FPS"));
    let backend = snapshot
        .live_stats
        .and_then(|s| s.graphics_backend)
        .unwrap_or("wgpu");
    let parts = [
        format!("{}x{}", raster.0, raster.1),
        fps_str,
        backend.to_owned(),
    ];

    let card_h = if compact { 30.0 } else { 32.0 };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), card_h), Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_MD),
        RAIL_CARD_BG,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );
    let font = font_caption_mono();
    let text_w: f32 = parts
        .iter()
        .map(|p| {
            ui.painter()
                .layout_no_wrap(p.clone(), font.clone(), TEXT_SECONDARY)
                .size()
                .x
        })
        .sum::<f32>()
        + 12.0 * (parts.len().saturating_sub(1) as f32);
    let content_w = 14.0 + text_w;
    let start_x = rect.center().x - content_w * 0.5;
    ui.painter()
        .circle_filled(Pos2::new(start_x + 3.0, rect.center().y), 3.2, READY);
    paint_dot_separated_text(
        ui.painter(),
        Pos2::new(start_x + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        &parts,
        font,
        TEXT_SECONDARY,
    );
}

fn draw_audio_subview(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    if let Some(audio) = snapshot.game_audio {
        card_frame()
            .fill(RAIL_CARD_BG)
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let mut vol = f32::from(audio.volume_percent);
                let out = form_slider_row(
                    ui,
                    "rail-game-volume",
                    "Game Volume",
                    &mut vol,
                    FormSliderOptions::range(0.0, 100.0)
                        .with_step(1.0)
                        .with_readout_width(48.0),
                    Some(zone),
                );
                state.volume_slider = Some(out.response.id);
                if out.changed || out.commit {
                    let percent = vol.round().clamp(0.0, 100.0) as u8;
                    commands.push(CouchCommand::GameAudio(GameAudioChange::Volume {
                        percent,
                        commit: out.commit,
                    }));
                }
            });
        ui.add_space(10.0);
        // Use warm amber (BUILDING) when muted instead of green READY so a muted
        // audio state never reads visually as "audio on / healthy".
        if let Some(muted) = form_toggle_row(
            ui,
            "rail-mute-game-audio",
            "Mute Game Audio",
            audio.muted,
            FormToggleOptions::default()
                .with_status_text(Some(if audio.muted { "Muted" } else { "Off" }))
                .with_active_tint(Some(BUILDING)),
            Some(zone),
        ) {
            commands.push(CouchCommand::GameAudio(GameAudioChange::Mute(muted)));
        }
    } else {
        card_frame().fill(RAIL_CARD_BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Game audio unavailable").color(TEXT_MUTED));
        });
    }

    if let Some(latency) = snapshot.latency {
        ui.add_space(14.0);
        rail_field_label(ui, "Audio Latency");
        if let Some(preset) = form_segmented(
            ui,
            "rail-audio-latency",
            latency.preset,
            &[
                (LatencyPresetChoice::Safe, "Safe (80 ms)"),
                (LatencyPresetChoice::Low, "Low (40 ms)"),
            ],
            FormSegmentedOptions::full_width().with_height(30.0),
            Some(zone),
        ) {
            commands.push(CouchCommand::SetLatencyPreset(preset));
        }
        ui.add_space(6.0);
        if latency.audio_available {
            let delta = latency.audio_underrun_delta.unwrap_or(0);
            let plain_summary = if delta > 0 {
                "Audio hiccups detected — try Safe (80 ms)."
            } else {
                "Audio buffer steady."
            };
            ui.label(
                RichText::new(plain_summary)
                    .font(font_caption())
                    .color(if delta > 0 { BUILDING } else { TEXT_SECONDARY }),
            );
            let technical = format!(
                "Queue target: {} ms / Underruns +{delta}",
                latency.audio_target_ms
            );
            ui.label(
                RichText::new(technical)
                    .font(font_caption_mono())
                    .color(TEXT_MUTED),
            );
        } else {
            ui.label(
                RichText::new("Audio output inactive.")
                    .font(font_caption())
                    .color(TEXT_MUTED),
            );
        }
    }

    if snapshot.room.is_some() {
        ui.add_space(14.0);
        rail_field_label(ui, "Room Voice");
        return drawer_voice(ui, snapshot, commands);
    }
    false
}

fn draw_cheats_subview(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    cheat_input: &mut String,
    commands: &mut Vec<CouchCommand>,
) {
    if let Some(room) = &snapshot.room {
        if !room.cheat_labels.is_empty() {
            super::room::draw_cheats(ui, room);
            ui.add_space(8.0);
        }
        card_frame().fill(RAIL_CARD_BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Offline cheats are disabled during online matches.")
                    .font(font_caption())
                    .color(TEXT_SECONDARY),
            );
        });
        return;
    }
    if snapshot.in_match {
        card_frame().fill(RAIL_CARD_BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Offline cheats are disabled during online matches.")
                    .font(font_caption())
                    .color(TEXT_SECONDARY),
            );
        });
        return;
    }
    if let Some(cheats) = snapshot.offline_cheats {
        draw_offline_cheats_section(ui, None, cheats, cheat_input, true, commands);
    } else {
        card_frame().fill(RAIL_CARD_BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Offline cheats require a ROM profile.")
                    .font(font_caption())
                    .color(TEXT_MUTED),
            );
        });
    }
}

fn draw_online_room_subview(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    state: &mut DrawerState,
    focus: &mut FocusGraph,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let mut ptt_held = false;
    let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOM);

    if let Some(room) = &snapshot.room {
        super::room::draw_cheats(ui, room);
        ui.add_space(6.0);
    }

    // Solo Screen crop control directly accessible in Online Room (works in-match and solo).
    // Uses shared form_toggle_row so long crop labels never collide with the title.
    let crop = snapshot.visuals.solo_screen_crop;
    let crop_active = crop != crate::settings::SoloScreenCrop::Off;
    if let Some(_next) = form_toggle_row(
        ui,
        "room-solo-crop-toggle",
        "Solo Screen Crop",
        crop_active,
        FormToggleOptions::default().with_status_text(Some(if crop_active { "On" } else { "Off" })),
        Some(&mut zone),
    ) {
        commands.push(CouchCommand::ToggleSoloScreenCrop);
    }
    if crop_active {
        ui.add_space(4.0);
        let crop_choices: Vec<(crate::settings::SoloScreenCrop, &str)> =
            crate::settings::SoloScreenCrop::ALL
                .iter()
                .map(|&mode| (mode, mode.label()))
                .collect();
        if let Some(mode) = form_select_row(
            ui,
            "room-solo-screen-crop",
            crop,
            &crop_choices,
            true,
            Some(&mut zone),
        ) {
            commands.push(CouchCommand::SetSoloScreenCrop(mode));
        }
    }

    ui.add_space(10.0);

    if let Some(room) = &snapshot.room {
        card_frame().fill(RAIL_CARD_BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                status_dot(ui, READY);
                ui.label(
                    RichText::new(format!("Room {}", room.code))
                        .font(font_label_semibold())
                        .color(TEXT),
                );
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                let copy = form_secondary_button(ui, "Copy Room Link");
                zone.register_with_rect(copy.id, copy.rect);
                if copy.clicked() {
                    commands.push(CouchCommand::CopyRoomLink);
                }
                if room.phase == RoomPhase::Playing {
                    let label = if room.is_host {
                        "End Match"
                    } else {
                        "Leave Match"
                    };
                    let end = destructive_button(ui, label);
                    zone.register_with_rect(end.id, end.rect);
                    if end.clicked() {
                        commands.push(CouchCommand::EndMatch);
                    }
                }
            });
        });

        ui.add_space(8.0);
        for (index, port) in snapshot.ports.iter().enumerate() {
            egui::Frame::new()
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(FORM_RADIUS_TRACK))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.horizontal(|ui| {
                        port_badge(ui, index, port);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            if port.occupant == PortOccupant::Empty {
                                ui.label(RichText::new("Open slot").color(TEXT_MUTED));
                            } else {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(port.name)
                                            .font(font_label_semibold())
                                            .color(TEXT),
                                    )
                                    .truncate(),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(port_status(port))
                                            .font(font_caption())
                                            .color(TEXT_MUTED),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                        if port.occupant == PortOccupant::Empty {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let invite = form_compact_button(ui, "Invite", 26.0, false);
                                    zone.register_with_rect(invite.id, invite.rect);
                                    if invite.clicked() {
                                        commands.push(CouchCommand::InvitePort {
                                            port: index as u8 + 1,
                                        });
                                    }
                                },
                            );
                        }
                    });
                    if let Some(member) = room
                        .members
                        .iter()
                        .find(|m| !m.me && m.seat == Some(index as u8 + 1))
                    {
                        member_controls(ui, room, member, Some(&mut zone), commands);
                    }
                });
            ui.add_space(4.0);
        }
        for member in room.members.iter().filter(|member| member.seat.is_none()) {
            egui::Frame::new()
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(FORM_RADIUS_TRACK))
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.label(
                        RichText::new(format!("Watching: {}", member.name))
                            .font(font_caption())
                            .color(TEXT_MUTED),
                    );
                    if !member.me {
                        member_controls(ui, room, member, Some(&mut zone), commands);
                    }
                });
            ui.add_space(4.0);
        }
        if let Some(link) = room.link {
            ui.add_space(4.0);
            link_indicator(ui, link);
        }
        if let Some(notice) = room.notice {
            ui.add_space(4.0);
            notice_card(ui, notice);
        }
        ui.add_space(6.0);
        ptt_held = drawer_voice(ui, snapshot, commands);
        if let Some(status) = room.voice.and_then(|voice| voice.status) {
            ui.label(RichText::new(status).small().color(BUILDING));
        }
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
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                ui.label(
                    RichText::new(format!("Push-to-Talk: Key {key_lbl} / Pad {pad_lbl}"))
                        .font(font_caption_mono())
                        .color(TEXT_MUTED),
                );
                if controls.ptt_listening_keyboard {
                    ui.label(
                        RichText::new("Press a key...")
                            .font(font_caption_mono())
                            .color(BUILDING),
                    );
                    let cancel = form_compact_button(ui, "Cancel", 26.0, false);
                    zone.register_with_rect(cancel.id, cancel.rect);
                    if cancel.clicked() {
                        commands.push(CouchCommand::CancelButtonRemap);
                    }
                } else {
                    let bind = form_compact_button(ui, "Bind PTT Key", 26.0, false);
                    zone.register_with_rect(bind.id, bind.rect);
                    if bind.clicked() {
                        commands.push(CouchCommand::BeginPttRemap { gamepad: false });
                    }
                }
            });
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new("ROOM CHAT")
                .font(font_caption_semibold())
                .color(TEXT_MUTED),
        );
        if snapshot.chat.is_empty() {
            ui.label(RichText::new("No messages yet.").color(TEXT_MUTED));
        } else {
            chat_lines(ui, "fn64-rail-room-chat", snapshot.chat, 160.0);
        }
        ui.add_space(6.0);
        chat_composer(ui, !room.muted_by_host(), &mut state.chat_input, commands);
    } else if snapshot.standalone_mode {
        card_frame().fill(RAIL_CARD_BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Open fn64 to host or join online rooms.")
                    .font(font_caption())
                    .color(TEXT_MUTED),
            );
        });
    } else {
        card_frame().fill(RAIL_CARD_BG).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Playing Solo")
                    .font(font_label_semibold())
                    .color(TEXT),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new("Host or join an online room from the Library Online tab.")
                    .font(font_caption())
                    .color(TEXT_MUTED),
            );
        });
    }
    focus.register_zone(zone);
    ptt_held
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

fn scroll(ui: &mut Ui, id: impl std::hash::Hash + std::fmt::Debug, add: impl FnOnce(&mut Ui)) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show(ui, add);
}

fn section(ui: &mut Ui, label: &str) {
    ui.add_space(8.0);
    ui.label(
        RichText::new(label)
            .font(font_caption_semibold())
            .color(TEXT_MUTED),
    );
}

#[cfg(test)]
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
    if let Some(value) = form_segmented(
        ui,
        "test-visuals-res",
        visuals.resolution,
        &[
            (InternalResolution::Auto, "Auto"),
            (InternalResolution::Original, "1x"),
            (InternalResolution::Double, "2x"),
            (InternalResolution::Quadruple, "4x"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        None,
    ) {
        commands.push(CouchCommand::SetResolution(value));
    }
    if let Some((w, h)) = visuals.predicted_raster {
        let note = match (
            visuals.resolution == InternalResolution::Auto,
            visuals.resolved_scale,
            visuals.raster_budget_capped,
        ) {
            (true, Some(scale), true) => format!("Auto -> {scale}x / {w}x{h} (8.4M px cap)"),
            (true, Some(scale), false) => format!("Auto -> {scale}x / {w}x{h}"),
            _ => format!("Predicted raster: {w}x{h}"),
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
        if let Some(value) = form_segmented(
            ui,
            "test-visuals-aspect",
            visuals.aspect,
            &[
                (GameAspect::FourThree, "4:3"),
                (GameAspect::Wide16x9, "16:9"),
                (GameAspect::Ultra21x9, "21:9"),
                (GameAspect::Fill, "Fill"),
            ],
            FormSegmentedOptions::full_width().with_height(30.0),
            None,
        ) {
            commands.push(CouchCommand::SetAspect(value));
        }
        ui.small(match visuals.aspect {
            GameAspect::Wide16x9 | GameAspect::Ultra21x9 => {
                "True widescreen 3D widens HLE perspective scenes (uses 2x minimum internal scale; 2D HUD stays centered; LLE/2D falls back to 4:3)."
            }
            GameAspect::Fill => "Fill stretches the image without changing the view.",
            GameAspect::FourThree => {
                "Original 4:3 framing. 16:9 and 21:9 widen HLE 3D scenes at 2x minimum scale."
            }
        });
    }
    section(ui, "FILTER");
    if let Some(value) = form_segmented(
        ui,
        "test-visuals-filter",
        visuals.filter,
        &[
            (ViewFilter::Clean, "Clean"),
            (ViewFilter::CrtScanlines, "Scanlines"),
            (ViewFilter::ApertureGrille, "Grille"),
            (ViewFilter::StudioMonitorCrt, "Studio Monitor CRT"),
            (ViewFilter::N64Blur, "Hardware VI Blur"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        None,
    ) {
        commands.push(CouchCommand::SetFilter(value));
    }
    section(ui, "SYNC & CAPTURE");
    if let Some(next) = form_toggle_row(
        ui,
        "test-visuals-replay",
        "Instant replay",
        visuals.instant_replay,
        FormToggleOptions::default(),
        None,
    ) {
        commands.push(CouchCommand::SetInstantReplay(next));
    }
    if ui
        .add_enabled_ui(visuals.instant_replay, |ui| {
            form_compact_button(ui, super::enhancements_panel::SAVE_CLIP, 30.0, false)
        })
        .inner
        .clicked()
    {
        commands.push(CouchCommand::SaveInstantReplay);
    }
    if let Some(next) = form_toggle_row(
        ui,
        "test-visuals-vsync",
        "V-Sync",
        visuals.vsync,
        FormToggleOptions::default()
            .with_enabled(visuals.vsync_locked.is_none())
            .with_disabled_reason(visuals.vsync_locked),
        None,
    ) {
        commands.push(CouchCommand::SetVsync(next));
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
        if let Some(value) = form_segmented(
            ui,
            "test-visuals-latency",
            latency.preset,
            &[
                (LatencyPresetChoice::Safe, "Safe (80 ms)"),
                (LatencyPresetChoice::Low, "Low (40 ms)"),
            ],
            FormSegmentedOptions::full_width().with_height(30.0),
            None,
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
            if let Some(value) = form_segmented(
                ui,
                "test-visuals-present",
                latency.selected_present_mode,
                &options,
                FormSegmentedOptions::full_width().with_height(30.0),
                None,
            ) {
                commands.push(CouchCommand::SetPresentMode(value));
            }
        }
    }
}

#[cfg(test)]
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
                        .font(font_label())
                        .color(TEXT),
                )
                .changed()
            {
                commands.push(CouchCommand::SetSmoothMotion(enabled));
            }
            ui.label(
                RichText::new(crate::model::SMOOTH_3D_MOTION_DISCLOSURE)
                    .font(font_caption())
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
                        .font(font_caption_mono())
                        .color(READY),
                    );
                } else if let Some(reason) = sm.inactive_reason {
                    ui.label(
                        RichText::new(format!("Inactive: {reason}"))
                            .font(font_caption())
                            .color(BUILDING),
                    );
                }
            } else if let Some(reason) = sm.inactive_reason {
                ui.label(
                    RichText::new(reason)
                        .font(font_caption())
                        .color(TEXT_MUTED),
                );
            }
        });
}

fn draw_textures_section(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    section(ui, "LOCAL TEXTURES");
    let Some(pack) = snapshot.textures else {
        ui.label(
            RichText::new("Texture packs need a game profile.")
                .font(font_caption())
                .color(TEXT_MUTED),
        );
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
        .corner_radius(CornerRadius::same(RADIUS_MD))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let prompt = if pack.drop_hovered {
                "Drop folder, .zip, .rtz, or .nrm to load textures"
            } else {
                "Drop an RT64/fn64 folder, .rtz, .zip, or .nrm here."
            };
            let color = if pack.drop_hovered { READY } else { TEXT_MUTED };
            ui.label(RichText::new(prompt).font(font_caption()).color(color));
        });

    ui.add_space(4.0);
    let can_edit = pack.indexed.is_some() && !pack.busy;
    if let Some(next) = form_toggle_row(
        ui,
        "textures-enable-overrides",
        "Enable overrides",
        pack.overrides_enabled,
        FormToggleOptions::default().with_enabled(can_edit),
        zone.as_deref_mut(),
    ) {
        commands.push(CouchCommand::Texture(TextureAction::SetOverridesEnabled(
            next,
        )));
    }
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        let add_pack = ui
            .add_enabled_ui(can_edit, |ui| {
                form_compact_button(ui, "Add Pack...", 30.0, false)
            })
            .inner;
        if let Some(z) = zone.as_deref_mut() {
            z.register_enabled_with_rect(add_pack.id, can_edit, add_pack.rect);
        }
        if add_pack.clicked() {
            commands.push(CouchCommand::Texture(TextureAction::AddPack));
        }
        let choose = ui
            .add_enabled_ui(can_edit, |ui| {
                form_compact_button(ui, "Choose Folder...", 30.0, false)
            })
            .inner;
        if let Some(z) = zone.as_deref_mut() {
            z.register_enabled_with_rect(choose.id, can_edit, choose.rect);
        }
        if choose.clicked() {
            commands.push(CouchCommand::Texture(TextureAction::ChooseFolder));
        }
        if pack.busy {
            let cancel = form_compact_button(ui, "Cancel", 30.0, true);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(cancel.id, cancel.rect);
            }
            if cancel.clicked() {
                commands.push(CouchCommand::Texture(TextureAction::Cancel));
            }
        }
    });
    if let Some(pack_name) = pack.pack_name.filter(|n| !n.is_empty()) {
        let label = match pack.pack_format {
            Some(fmt) if !fmt.is_empty() => format!("{pack_name} ({fmt})"),
            _ => pack_name.to_owned(),
        };
        ui.label(
            RichText::new(label)
                .font(font_caption_medium())
                .color(TEXT),
        );
    }
    if pack.busy {
        ui.label(RichText::new("Working...").font(font_caption()).color(TEXT_MUTED));
    } else if pack.import_preview.is_some() {
        ui.label(
            RichText::new("Open Advanced to review or cancel this import.")
                .font(font_caption())
                .color(TEXT_SECONDARY),
        );
    } else if pack.rejected_preview || pack.message_is_error {
        ui.label(
            RichText::new("Couldn't load this pack. See Advanced for details.")
                .font(font_caption())
                .color(ALERT),
        );
    } else if let Some(reason) = pack.inactive_reason {
        ui.label(RichText::new(reason).font(font_caption()).color(TEXT_MUTED));
    } else if let Some(count) = pack.indexed {
        let summary = if pack.loaded_on_gpu > 0 {
            format!("{count} textures available ({} loaded)", pack.loaded_on_gpu)
        } else {
            format!("{count} textures available")
        };
        ui.label(
            RichText::new(summary)
                .font(font_caption_mono())
                .color(TEXT_SECONDARY),
        );
    }
    ui.add_space(4.0);
    let _ = form_disclosure(
        ui,
        "textures-advanced-disclosure",
        "Advanced",
        None,
        false,
        zone,
        |ui, inner_zone| draw_texture_tools(ui, pack, inner_zone, commands),
    );
}

fn draw_texture_tools(
    ui: &mut Ui,
    pack: super::model::LocalTextures<'_>,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    let can_edit = pack.indexed.is_some() && !pack.busy;
    if let Some(next) = form_toggle_row(
        ui,
        "textures-dump",
        "Dump textures",
        pack.dumping,
        FormToggleOptions::default()
            .with_enabled(can_edit)
            .with_fill(Some(SURFACE)),
        zone.as_deref_mut(),
    ) {
        commands.push(CouchCommand::Texture(TextureAction::SetDump(next)));
    }
    if let Some(count) = pack.indexed {
        let mut summary = format!("{count} indexed overrides");
        if pack.loaded_on_gpu > 0 {
            summary.push_str(&format!(" ({} loaded)", pack.loaded_on_gpu));
        }
        if pack.generation > 0 {
            summary.push_str(&format!(" / gen {}", pack.generation));
        }
        ui.label(
            RichText::new(summary)
                .font(font_caption_mono())
                .color(TEXT_SECONDARY),
        );
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        for (name, action) in [
            ("Open Texture Folder", TextureAction::OpenFolder),
            ("Copy Path", TextureAction::CopyPath),
            ("Reload", TextureAction::Reload),
        ] {
            let available = (action != TextureAction::Reload || pack.indexed.is_some()) && !pack.busy;
            let btn = form_compact_button_enabled(ui, name, 28.0, false, available);
            if let Some(z) = zone.as_deref_mut() {
                z.register_enabled_with_rect(btn.id, available, btn.rect);
            }
            if btn.clicked() {
                commands.push(CouchCommand::Texture(action));
            }
        }
        if !pack.default_folder {
            let reset = form_compact_button_enabled(ui, "Use Default", 28.0, false, can_edit);
            if let Some(z) = zone.as_deref_mut() {
                z.register_enabled_with_rect(reset.id, can_edit, reset.rect);
            }
            if reset.clicked() {
                commands.push(CouchCommand::Texture(TextureAction::ResetFolder));
            }
        }
    });
    ui.add(
        egui::Label::new(
            RichText::new(pack.folder)
                .font(font_caption_mono())
                .color(TEXT_MUTED),
        )
        .selectable(true)
        .wrap(),
    );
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
                .font(font_caption_mono())
                .color(TEXT_MUTED),
        );
    }
    ui.label(
        RichText::new(format!("Dumps in {}", pack.dumps))
            .font(font_caption())
            .color(TEXT_MUTED),
    );
    if pack.observed_tiles > 0 || pack.observations_invalidated.is_some() {
        ui.label(
            RichText::new(format!("Observed tiles (session): {}", pack.observed_tiles))
                .font(font_caption_mono())
                .color(TEXT_MUTED),
        );
    }
    if let Some(inv) = pack.observations_invalidated {
        ui.label(
            RichText::new(inv)
                .font(font_caption())
                .color(TEXT_SECONDARY),
        );
    }
    if let Some(tree_hash) = pack.last_import_tree_hash {
        let short_tree = &tree_hash[..tree_hash.len().min(12)];
        ui.label(
            RichText::new(format!("Imported tree: {short_tree}..."))
                .font(font_caption_mono())
                .color(READY),
        );
    }

    ui.add_space(4.0);
    ui.label(
        RichText::new("IMPORT & INSPECT PACKS")
            .font(font_caption_semibold())
            .color(TEXT_MUTED),
    );
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        for (name, action) in [
            ("Import Pack...", TextureImportAction::ChooseSourceFolder),
            ("Inspect .nrm...", TextureImportAction::ChooseNrmArchive),
            ("Pair Dump...", TextureImportAction::ChooseManualPair),
        ] {
            let btn = ui
                .add_enabled_ui(can_edit, |ui| form_compact_button(ui, name, 28.0, false))
                .inner;
            if let Some(z) = zone.as_deref_mut() {
                z.register_enabled_with_rect(btn.id, can_edit, btn.rect);
            }
            if btn.clicked() {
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
                    .font(font_caption_semibold())
                    .color(if preview.inspection_only {
                        TEXT_SECONDARY
                    } else {
                        READY
                    }),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(preview.source_label)
                        .font(font_caption())
                        .color(TEXT_MUTED),
                )
                .truncate(),
            );
            if let Some(nrm) = preview.nrm_info {
                let mut id_line = format!("{} v{}", nrm.id, nrm.version);
                if !nrm.game_id.is_empty() {
                    id_line.push_str(&format!(" / game_id: {}", nrm.game_id));
                }
                ui.label(RichText::new(id_line).font(font_caption_mono()).color(TEXT));
                if let Some(name) = nrm.display_name {
                    ui.label(RichText::new(name).font(font_caption()).color(TEXT));
                }
                if !nrm.authors.is_empty() {
                    ui.label(
                        RichText::new(format!("Authors: {}", nrm.authors))
                            .font(font_caption())
                            .color(TEXT_MUTED),
                    );
                }
                if !nrm.dependencies.is_empty() {
                    ui.label(
                        RichText::new(format!("Dependencies: {}", nrm.dependencies))
                            .font(font_caption())
                            .color(TEXT_SECONDARY),
                    );
                }
                if !nrm.unknown_fields.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "Unknown fields (not granted): {}",
                            nrm.unknown_fields
                        ))
                        .font(font_caption())
                        .color(TEXT_MUTED),
                    );
                }
                if let Some(reason) = nrm.metadata_only_reason {
                    ui.label(
                        RichText::new(reason)
                            .font(font_caption())
                            .color(TEXT_SECONDARY),
                    );
                }
            }

            let counts_line = format!(
                "Proven {} - Manual {} - Unmatched {} - Ambiguous {} - Unsupported {} - Invalid {} - Unsafe {}",
                preview.proven_count,
                preview.manual_count,
                preview.unmatched_count,
                preview.ambiguous_count,
                preview.unsupported_count,
                preview.invalid_count,
                preview.unsafe_count
            );
            ui.label(RichText::new(counts_line).font(font_caption_mono()).color(TEXT));
            if preview.coalesced_duplicates > 0 {
                ui.label(
                    RichText::new(format!(
                        "Coalesced {} byte-identical duplicate(s).",
                        preview.coalesced_duplicates
                    ))
                    .font(font_caption())
                    .color(TEXT_MUTED),
                );
            }

            for row in preview.rows {
                let tone = match row.category {
                    "proven" | "manual" => READY,
                    "unmatched" | "ambiguous" | "unsupported" => TEXT_SECONDARY,
                    _ => ALERT,
                };
                let key_suffix = row
                    .target_key
                    .map(|k| format!(" -> {}...", &k[..k.len().min(12)]))
                    .unwrap_or_default();
                ui.label(
                    RichText::new(format!(
                        "[{}] {}{}: {}",
                        row.category, row.source_path, key_suffix, row.detail
                    ))
                    .font(font_caption())
                    .color(tone),
                );
            }
            if preview.total_rows > preview.displayed_cap {
                ui.label(
                    RichText::new(format!(
                        "Showing first {} of {} total rows.",
                        preview.displayed_cap, preview.total_rows
                    ))
                    .font(font_caption())
                    .color(TEXT_MUTED),
                );
            }
            if preview.page_count > 1 {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let can_prev = preview.page_index > 0 && !pack.busy;
                    let prev = ui
                        .add_enabled_ui(can_prev, |ui| {
                            form_compact_button(ui, "Prev", 26.0, false)
                        })
                        .inner;
                    if prev.clicked() {
                        commands.push(CouchCommand::Texture(TextureAction::Import(
                            TextureImportAction::PrevPage,
                        )));
                    }
                    ui.label(
                        RichText::new(format!(
                            "Page {}/{}",
                            preview.page_index + 1,
                            preview.page_count
                        ))
                        .font(font_caption_mono())
                        .color(TEXT_MUTED),
                    );
                    let can_next = preview.page_index + 1 < preview.page_count && !pack.busy;
                    let next = ui
                        .add_enabled_ui(can_next, |ui| {
                            form_compact_button(ui, "Next", 26.0, false)
                        })
                        .inner;
                    if next.clicked() {
                        commands.push(CouchCommand::Texture(TextureAction::Import(
                            TextureImportAction::NextPage,
                        )));
                    }
                });
            }

            if preview.requires_subset_approval && !preview.inspection_only {
                if let Some(next) = form_toggle_row(
                    ui,
                    "textures-subset-approval",
                    "Exclude unmatched/unsupported rows and import proven subset",
                    preview.subset_approved,
                    FormToggleOptions::default()
                        .with_enabled(!pack.busy)
                        .with_fill(Some(SURFACE)),
                    zone.as_deref_mut(),
                ) {
                    commands.push(CouchCommand::Texture(TextureAction::Import(
                        TextureImportAction::ToggleSubsetApproval(next),
                    )));
                }
            }

            if let Some(reason) = preview.confirm_blocked_reason {
                ui.label(
                    RichText::new(reason)
                        .font(font_caption())
                        .color(TEXT_SECONDARY),
                );
            }

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                let can_confirm = preview.can_confirm && !pack.busy;
                let confirm = ui
                    .add_enabled_ui(can_confirm, |ui| {
                        form_primary_button(ui, "Confirm Import")
                    })
                    .inner;
                if let Some(z) = zone.as_deref_mut() {
                    z.register_enabled_with_rect(confirm.id, can_confirm, confirm.rect);
                }
                if confirm.clicked() {
                    commands.push(CouchCommand::Texture(TextureAction::Import(
                        TextureImportAction::Confirm,
                    )));
                }
                let cancel = ui
                    .add_enabled_ui(!pack.busy, |ui| {
                        form_secondary_button(ui, "Cancel Import")
                    })
                    .inner;
                if let Some(z) = zone {
                    z.register_enabled_with_rect(cancel.id, !pack.busy, cancel.rect);
                }
                if cancel.clicked() {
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
            RichText::new("Last scan rejected - previous pack kept active.")
                .font(font_caption())
                .color(ALERT),
        );
    }

    if pack.invalid_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Invalid files ({})", pack.invalid_total))
                .font(font_caption_semibold())
                .color(ALERT),
        );
        for bad in pack.invalid {
            ui.label(
                RichText::new(format!(
                    "{}: {} - {}",
                    bad.file_name, bad.category, bad.detail
                ))
                .font(font_caption())
                .color(ALERT),
            );
        }
        if pack.invalid_total > pack.invalid.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more invalid",
                    pack.invalid_total - pack.invalid.len()
                ))
                .font(font_caption())
                .color(TEXT_MUTED),
            );
        }
    }

    if pack.conflicts_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Format conflicts ({})", pack.conflicts_total))
                .font(font_caption_semibold())
                .color(TEXT_SECONDARY),
        );
        for conflict in pack.conflicts {
            ui.label(
                RichText::new(format!(
                    "{} shadows {}",
                    conflict.winner_file, conflict.shadowed_file
                ))
                .font(font_caption())
                .color(TEXT_MUTED),
            );
        }
        if pack.conflicts_total > pack.conflicts.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more conflicts",
                    pack.conflicts_total - pack.conflicts.len()
                ))
                .font(font_caption())
                .color(TEXT_MUTED),
            );
        }
    }

    if pack.matched_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Matched keys ({})", pack.matched_total))
                .font(font_caption_semibold())
                .color(TEXT_MUTED),
        );
        for item in pack.matched {
            let short_hash = &item.hash[..item.hash.len().min(12)];
            let label = if item.width > 0 && item.height > 0 {
                format!(
                    "{short_hash}... - {} - {}x{}",
                    item.format, item.width, item.height
                )
            } else {
                format!("{short_hash}... - {} - validating...", item.format)
            };
            ui.label(RichText::new(label).font(font_caption_mono()).color(TEXT));
        }
        if pack.matched_total > pack.matched.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more matched",
                    pack.matched_total - pack.matched.len()
                ))
                .font(font_caption())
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
    let confirm_id = ui.make_persistent_id(("fn64-cheats-clear-confirm", game_id));
    if cheats.entries.is_empty() {
        ui.ctx().data_mut(|d| d.remove::<bool>(confirm_id));
    }
    let clear_armed = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(confirm_id).unwrap_or(false));

    section(ui, "OFFLINE CHEATS (GAMESHARK)");
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Offline only")
                    .font(font_caption_semibold())
                    .color(BUILDING),
            );
            ui.label(
                RichText::new("Saved per game without modifying your ROM.")
                    .font(font_caption())
                    .color(TEXT_MUTED),
            );
        });
        let _ = form_multiline_input(
            ui,
            ("offline-cheats-input", game_id),
            cheat_input,
            FormTextInputOptions::default()
                .with_placeholder("[Cheat Label]\n80100000 0063")
                .with_mono(true)
                .with_desired_rows(3),
            None,
        );
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            if !cheats.entries.is_empty() {
                if clear_armed {
                    if destructive_button(ui, "Confirm Clear All").clicked() {
                        ui.ctx().data_mut(|d| d.remove::<bool>(confirm_id));
                        commands.push(CouchCommand::ClearOfflineCheats { id: target_id() });
                    }
                    if form_secondary_button(ui, "Cancel").clicked() {
                        ui.ctx().data_mut(|d| d.remove::<bool>(confirm_id));
                    }
                } else if destructive_button(ui, "Clear All").clicked() {
                    ui.ctx().data_mut(|d| d.insert_temp(confirm_id, true));
                }
            }
            let can_add = !cheat_input.trim().is_empty();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled_ui(can_add, |ui| form_primary_button(ui, "Add Codes"))
                    .inner
                    .clicked()
                {
                    let source = cheat_input.clone();
                    cheat_input.clear();
                    commands.push(CouchCommand::AddOfflineCheatBlock {
                        id: target_id(),
                        source,
                    });
                }
            });
        });
        if let Some(status) = cheats.status {
            ui.label(
                RichText::new(status)
                    .font(font_caption())
                    .color(if cheats.status_is_error { ALERT } else { READY }),
            );
        }
        if cheats.restart_required && allow_restart_button {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Restart the game to apply cheat changes.")
                        .font(font_caption())
                        .color(BUILDING),
                );
                if form_compact_button(ui, "Restart Now", 30.0, false).clicked() {
                    commands.push(CouchCommand::RestartForAccessory);
                }
            });
        }
        if cheats.entries.is_empty() {
            ui.label(
                RichText::new("No offline cheats added for this game yet.")
                    .font(font_caption())
                    .color(TEXT_MUTED),
            );
        } else {
            for entry in cheats.entries {
                let lines_word = if entry.line_count == 1 { "line" } else { "lines" };
                let lines_badge = format!("{} {lines_word}", entry.line_count);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let remove_reserve = 74.0;
                    let toggle_w = (ui.available_width() - remove_reserve).max(120.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(toggle_w, 38.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(toggle_w);
                            if let Some(next) = form_toggle_row(
                                ui,
                                ("offline-cheat-row", game_id, entry.label),
                                entry.label,
                                entry.enabled,
                                FormToggleOptions::default()
                                    .with_status_text(Some(&lines_badge))
                                    .with_fill(Some(SURFACE)),
                                None,
                            ) {
                                commands.push(CouchCommand::ToggleOfflineCheat {
                                    id: target_id(),
                                    label: entry.label.to_owned(),
                                    enabled: next,
                                });
                            }
                        },
                    );
                    if form_compact_button(ui, "Remove", 32.0, true).clicked() {
                        commands.push(CouchCommand::RemoveOfflineCheat {
                            id: target_id(),
                            label: entry.label.to_owned(),
                        });
                    }
                });
            }
        }
    });
}

fn draw_export_tab(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    advanced_engine_open: &mut bool,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    section(ui, "NATIVE ENGINE");
    let match_first = snapshot.in_match && snapshot.native.is_ready();
    if snapshot.engine == EngineMode::LocalNativeAot {
        ui.horizontal(|ui| {
            status_dot(ui, READY);
            ui.label(
                RichText::new("Native AOT active")
                    .font(font_label())
                    .color(TEXT),
            );
        });
    } else {
        native_status(ui, snapshot.native, true);
        if snapshot.native.in_progress() {
            ui.label(
                RichText::new("Native builds apply after a restart, not mid-session.")
                    .font(font_caption())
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
            let btn = form_secondary_button(ui, label);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(btn.id, btn.rect);
            }
            if btn.clicked() {
                commands.push(CouchCommand::SetEngineMode(EngineMode::LocalNativeAot));
            }
        }
    }
    automatic_native_switch(ui, snapshot.automatic_native, commands);
    if snapshot.engine == EngineMode::LocalNativeAot {
        ui.add_space(6.0);
        let row = form_menu_row(
            ui,
            "drawer-advanced-compatibility-fallback",
            "Advanced / Compatibility Fallback",
            FormMenuRowOptions::default().with_chevron(true),
            zone.as_deref_mut(),
        );
        if row.activated {
            *advanced_engine_open = !*advanced_engine_open;
        }
        if *advanced_engine_open {
            ui.label(
                RichText::new("Only needed if this game has an issue on Native AOT.")
                    .font(font_caption())
                    .color(TEXT_MUTED),
            );
            if match_first {
                ui.label(
                    RichText::new("Leave the match to switch engines.")
                        .font(font_caption())
                        .color(TEXT_MUTED),
                );
            } else {
                let fallback_btn = form_secondary_button(ui, "Switch to Compatibility Fallback");
                if let Some(z) = zone.as_deref_mut() {
                    z.register_with_rect(fallback_btn.id, fallback_btn.rect);
                }
                if fallback_btn.clicked() {
                    commands.push(CouchCommand::SetEngineMode(EngineMode::InstantPlay));
                }
            }
        }
    }
    ui.add_space(10.0);
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let ready = matches!(
            snapshot.export,
            ExportStatus::Ready | ExportStatus::Done { .. } | ExportStatus::Failed { .. }
        );
        let export_btn = ui
            .add_enabled_ui(ready, |ui| {
                form_primary_button(ui, "Export Standalone App")
            })
            .inner;
        if let Some(z) = zone {
            z.register_enabled_with_rect(export_btn.id, ready, export_btn.rect);
        }
        if export_btn.clicked() {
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

pub(super) fn draw_controls_body(
    ui: &mut Ui,
    controls: ControlsState<'_>,
    glyph_set: InputGlyphSet,
    mut zone: Option<&mut FocusZone>,
    commands: &mut Vec<CouchCommand>,
) {
    ui.spacing_mut().item_spacing.y = 6.0;
    let profile_sub = if controls.per_game_profile {
        "Custom controls for this game only; unchanged buttons use your global setup."
    } else {
        "Using your global controller setup."
    };
    if let Some(next) = form_toggle_row(
        ui,
        "controls-per-game-profile",
        "Per-game profile",
        controls.per_game_profile,
        FormToggleOptions::default()
            .with_subtitle(Some(profile_sub))
            .with_enabled(controls.can_use_per_game)
            .with_fill(Some(SURFACE)),
        zone.as_deref_mut(),
    ) {
        commands.push(CouchCommand::SetPerGameInputProfile(next));
    }
    if controls.per_game_profile {
        let reset = form_compact_button(ui, "Reset to Global", 30.0, false);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(reset.id, reset.rect);
        }
        if reset.clicked() {
            commands.push(CouchCommand::SetPerGameInputProfile(false));
        }
    }

    section(ui, "RIGHT STICK -> C-BUTTONS");
    let mut thresh_pct = (controls.right_stick_threshold * 100.0).round().clamp(15.0, 90.0);
    let thresh_out = form_slider_row(
        ui,
        "controls-rstick-threshold",
        "Threshold",
        &mut thresh_pct,
        FormSliderOptions::range(15.0, 90.0)
            .with_step(1.0)
            .with_readout_width(48.0),
        zone.as_deref_mut(),
    );
    if thresh_out.changed || thresh_out.commit {
        commands.push(CouchCommand::SetRightStickThresholdPercent(
            thresh_pct.round().clamp(15.0, 90.0) as u8,
        ));
    }

    let mut hyst_pct = (controls.right_stick_hysteresis * 100.0)
        .round()
        .clamp(0.0, 40.0);
    let hyst_out = form_slider_row(
        ui,
        "controls-rstick-hysteresis",
        "Release Buffer",
        &mut hyst_pct,
        FormSliderOptions::range(0.0, 40.0)
            .with_step(1.0)
            .with_readout_width(48.0),
        zone.as_deref_mut(),
    );
    if hyst_out.changed || hyst_out.commit {
        commands.push(CouchCommand::SetRightStickHysteresisPercent(
            hyst_pct.round().clamp(0.0, 40.0) as u8,
        ));
    }

    if let Some(next) = form_toggle_row(
        ui,
        "controls-rstick-invert-x",
        "Invert X",
        controls.right_stick_invert_x,
        FormToggleOptions::default().with_fill(Some(SURFACE)),
        zone.as_deref_mut(),
    ) {
        commands.push(CouchCommand::SetRightStickInvertX(next));
    }
    if let Some(next) = form_toggle_row(
        ui,
        "controls-rstick-invert-y",
        "Invert Y",
        controls.right_stick_invert_y,
        FormToggleOptions::default().with_fill(Some(SURFACE)),
        zone.as_deref_mut(),
    ) {
        commands.push(CouchCommand::SetRightStickInvertY(next));
    }

    section(ui, "MOUSE ROUTING (OPT-IN)");
    if let Some(mode) = form_segmented(
        ui,
        "controls-mouse-mode",
        controls.mouse_mode,
        &[
            (MouseRouteMode::Off, "Off"),
            (MouseRouteMode::CButtons, "C-Btns"),
            (MouseRouteMode::AnalogStick, "Stick"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        zone.as_deref_mut(),
    ) {
        commands.push(CouchCommand::SetMouseRouteMode(mode));
    }
    if controls.mouse_mode != MouseRouteMode::Off {
        let mut sens_pct = (controls.mouse_sensitivity * 100.0)
            .round()
            .clamp(10.0, 500.0);
        let sens_out = form_slider_row(
            ui,
            "controls-mouse-sensitivity",
            "Sensitivity",
            &mut sens_pct,
            FormSliderOptions::range(10.0, 500.0)
                .with_step(5.0)
                .with_readout_width(52.0),
            zone.as_deref_mut(),
        );
        if sens_out.changed || sens_out.commit {
            commands.push(CouchCommand::SetMouseSensitivityPercent(
                sens_pct.round().clamp(10.0, 500.0) as u16,
            ));
        }
        if let Some(next) = form_toggle_row(
            ui,
            "controls-mouse-invert-x",
            "Invert Mouse X",
            controls.mouse_invert_x,
            FormToggleOptions::default().with_fill(Some(SURFACE)),
            zone.as_deref_mut(),
        ) {
            commands.push(CouchCommand::SetMouseInvertX(next));
        }
        if let Some(next) = form_toggle_row(
            ui,
            "controls-mouse-invert-y",
            "Invert Mouse Y",
            controls.mouse_invert_y,
            FormToggleOptions::default().with_fill(Some(SURFACE)),
            zone.as_deref_mut(),
        ) {
            commands.push(CouchCommand::SetMouseInvertY(next));
        }
        if !glyph_set.is_gamepad() {
            ui.label(
                RichText::new(if controls.mouse_captured {
                    "Mouse captured (Esc, Tab, or focus loss releases)."
                } else {
                    "Close drawer (Tab) and click game to capture. Esc or focus loss releases."
                })
                .font(font_caption())
                .color(TEXT_MUTED),
            );
        }
    }

    if !glyph_set.is_gamepad() {
        section(ui, "FAST-FORWARD (HOLD)");
        if let Some(hotkey) = form_segmented(
            ui,
            "controls-fast-forward",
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
            FormSegmentedOptions::full_width().with_height(30.0),
            zone,
        ) {
            commands.push(CouchCommand::SetFastForwardHotkey(hotkey));
        }
    }
    if let Some(reason) = controls.fast_forward_blocked {
        ui.label(
            RichText::new(reason)
                .font(font_caption())
                .color(TEXT_SECONDARY),
        );
    } else if controls.fast_forward_active {
        ui.label(
            RichText::new("Fast-forward active (audio muted).")
                .font(font_caption())
                .color(READY),
        );
    } else if !glyph_set.is_gamepad() {
        ui.small("Hold key to accelerate eligible offline play.");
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

        let viewport = crate::couch::layout::compute_command_rail_rect((1280, 720), 1.0);
        let drawer = Rect::from_min_size(
            pos2(viewport.x as f32, viewport.y as f32),
            vec2(viewport.width as f32, viewport.height as f32),
        );
        let snapshot = GameSnapshot {
            glyph_set: InputGlyphSet::StandardAbxy,
            ..Default::default()
        };
        for (quick_subview, heading, footer_text) in [
            (QuickSubview::Display, "Visual Preset", "Changes apply live"),
            (QuickSubview::Controls, "LAYOUT PRESET", "B Back"),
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
                        delta: vec2(0.0, -48.0),
                        modifiers: Default::default(),
                    });
                }
                let mut output = ctx.run_ui(input, |ui| {
                    super::draw_quick_drawer(
                        ui,
                        drawer,
                        &snapshot,
                        &mut state,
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
                (label(heading).top(), label(footer_text))
            };
            let (_before, hints) = frame(false);
            frame(true);
            let (_after, scrolled_hints) = frame(false);
            assert_eq!(hints, scrolled_hints);
        }
    }

    #[test]
    fn keyboard_shortcuts_stay_out_of_gamepad_display_chat_settings_and_controls() {
        use super::super::model::{RoomInfo, VisualsState};
        use super::super::theme::apply_couch_theme;
        use super::{DrawerState, InputGlyphSet, ViewFilter};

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
                    ui.set_width(320.0);
                    let mut commands = Vec::new();
                    super::draw_visuals_display_controls(ui, &snap, &mut commands);
                    let mut focus = super::FocusGraph::new();
                    super::draw_online_room_subview(
                        ui,
                        &snap,
                        &mut DrawerState::default(),
                        &mut focus,
                        &mut commands,
                    );
                    super::draw_controls_body(ui, controls, glyph_set, None, &mut commands);
                });
                output.textures_delta.clear();
                let mut labels = Vec::new();
                for shape in &output.shapes {
                    collect_shape_text(&shape.shape, &mut labels);
                }
                let text = labels.join(" ");
                for title in [
                    "Solo Screen Crop",
                    "Hardware VI Blur",
                    "ROOM CHAT",
                    "Settings",
                    "Sensitivity",
                ] {
                    assert!(text.contains(title), "missing {title} in {text}");
                }
                for key in ["F1", "F8", "Tab", "Esc", "Space", "Hold key", "`"] {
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
        ui.open_controls_subview();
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

        let mut frame = ui.run_game((1280, 1400), 1.0, &snapshot);
        let texts = extract_texts(&frame);
        frame.full_output.textures_delta.clear();
        assert!(
            texts.iter().any(|t| t == "Controls"),
            "expected Controls header in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("PORT 1 PAK & RUMBLE")),
            "expected pak & rumble section in {texts:?}"
        );
        assert!(
            frame.commands.is_empty()
                || frame
                    .commands
                    .iter()
                    .all(|c| !matches!(c, CouchCommand::RestorePakBackup { .. }))
        );
    }

    #[test]
    fn p1_14_leave_match_prompt_focuses_stay_and_confirm_dismisses_without_reopening() {
        use super::super::model::InputGlyphSet;
        use crate::GamepadNavEvent;

        let mut ui = CouchUi::new();
        ui.set_quick_drawer_open(true);
        let snap = GameSnapshot {
            in_match: true,
            glyph_set: InputGlyphSet::StandardAbxy,
            ..GameSnapshot::default()
        };

        // Initial paint registers the root controls and focuses Resume.
        let mut frame = ui.run_game((1280, 720), 1.0, &snap);
        frame.full_output.textures_delta.clear();

        // Wrap backwards from Resume to footer "Leave Match" and activate it.
        let _ = ui.handle_gamepad_nav(GamepadNavEvent::Up);
        let mut moved = ui.run_game((1280, 720), 1.0, &snap);
        moved.full_output.textures_delta.clear();

        let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let mut activated = ui.run_game((1280, 720), 1.0, &snap);
        activated.full_output.textures_delta.clear();
        assert!(
            activated.commands.is_empty(),
            "opening confirmation must not emit ReturnToLibrary"
        );

        // Next frame renders the confirmation prompt and transfers focus immediately to Stay.
        let mut confirm_frame = ui.run_game((1280, 720), 1.0, &snap);
        let confirm_texts = extract_texts(&confirm_frame);
        confirm_frame.full_output.textures_delta.clear();
        assert!(confirm_texts
            .iter()
            .any(|t| t == "Leave this online match and return to Library?"));
        assert!(confirm_texts.iter().any(|t| t == "Stay"));

        // Pressing A / Confirm right after opening Leave Match MUST activate Stay
        // (dismissing the prompt cleanly) and must NOT reopen the prompt or leave.
        let _ = ui.handle_gamepad_nav(GamepadNavEvent::Activate);
        let mut after_confirm = ui.run_game((1280, 720), 1.0, &snap);
        after_confirm.full_output.textures_delta.clear();
        assert!(
            after_confirm.commands.is_empty(),
            "Confirm on Stay must not leave the match: {:?}",
            after_confirm.commands
        );
        let mut post_dismiss = ui.run_game((1280, 720), 1.0, &snap);
        let post_texts = extract_texts(&post_dismiss);
        post_dismiss.full_output.textures_delta.clear();
        assert!(post_dismiss.commands.is_empty());
        assert!(
            !post_texts
                .iter()
                .any(|t| t == "Leave this online match and return to Library?"),
            "Confirm after opening Leave Match must dismiss via Stay, not keep/reopen prompt"
        );
    }

    #[test]
    fn p1_13_controls_jargon_replaced_with_plain_labels() {
        use super::super::theme::apply_couch_theme;
        use super::InputGlyphSet;

        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let controls = ControlsState {
            per_game_profile: true,
            can_use_per_game: true,
            right_stick_threshold: 0.55,
            right_stick_hysteresis: 0.12,
            ..ControlsState::default()
        };
        let mut output = ctx.run_ui(Default::default(), |ui| {
            ui.set_width(320.0);
            let mut commands = Vec::new();
            super::draw_controls_body(
                ui,
                controls,
                InputGlyphSet::KeyboardMouse,
                None,
                &mut commands,
            );
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for shape in &output.shapes {
            collect_shape_text(&shape.shape, &mut texts);
        }
        let joined = texts.join(" | ");
        assert!(joined.contains("Release Buffer"), "missing plain Release Buffer label: {joined}");
        assert!(!joined.contains("Hysteresis"), "jargon 'Hysteresis' still visible: {joined}");
        assert!(!joined.contains("input.toml"), "jargon 'input.toml' still visible: {joined}");
    }
}
